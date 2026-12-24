//! Offline decoding of `.log` text that holds undecoded dictionary records.
//!
//! Binary mode (`zephyr-dict`): a line `[ts] [dict-raw:v1] <base64>` carries the
//! bytes of one record that was captured while no dictionary was available.
//! HEX mode (`zephyr-dict-hex`): records are already ASCII (`##ZLOGV1##<hex>`),
//! so the line itself is the capture. Either way the bytes are fed to the real
//! parser in file order, so decoding is the same code path as live decoding.
//! Every other line is copied unchanged.
use super::{
    try_create_dictionary_parser, StreamParser, ZephyrDictBinaryParser, CAPTURE_IDLE,
    CAPTURE_LINE_PREFIX, RAW_LINE_PREFIX,
};
use crate::config::models::ParserConfig;
use base64::Engine;
use std::collections::VecDeque;
use std::time::Duration;

const HEX_MARKER: &str = "##ZLOGV1##";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DecodeReport {
    /// Lines that carried raw dictionary data.
    pub raw_lines: usize,
    /// Bytes fed to the parser from those lines.
    pub raw_bytes: usize,
    /// Dictionary records the parser decoded. Console text it passes through does not count.
    pub records: usize,
    /// Output lines from decoded records and other parser output.
    pub decoded_lines: usize,
    /// Parser notices such as skipped bytes or lost synchronization.
    pub notices: usize,
    /// Raw lines whose Base64 could not be read; kept as they were.
    pub invalid_lines: usize,
    /// Lines written by `parser.raw_capture` (a read of bytes, or an idle mark).
    pub capture_lines: usize,
    /// Live-decoded lines left out because the capture lines are replayed instead.
    pub dropped_live_lines: usize,
}

/// Decode with the dictionary at `database`. Fails when the data does not match it.
pub fn decode_log_with_database(
    input: &str,
    parser_type: &str,
    database: &str,
) -> Result<(String, DecodeReport), String> {
    let mut parser = try_create_dictionary_parser(&ParserConfig {
        parser_type: parser_type.into(),
        database: Some(database.to_string().into()),
        ..Default::default()
    })?;
    decode_log(input, parser.as_mut(), parser_type == "zephyr-dict-hex")
}

/// `flush`: lines released at the end of the input. They are not evidence that the
/// dictionary fits: a parser that never synchronized releases the leftover bytes
/// as junk text.
fn emit(
    lines: Vec<String>,
    prefix: &str,
    out: &mut String,
    report: &mut DecodeReport,
    flush: bool,
) {
    for line in lines {
        if flush || line.starts_with("[zephyr-dict:") {
            report.notices += 1;
        } else {
            report.decoded_lines += 1;
        }
        out.push_str(prefix);
        out.push_str(&line);
        out.push('\n');
    }
}

/// Offset of a capture record in a log line: only at the start of the text, after the
/// `[timestamp] ` prefix, so ordinary text that merely mentions the marker is not one.
fn capture_at(line: &str) -> Option<usize> {
    // A line that starts with the marker has no timestamp prefix: "[dict-capture:v1]" itself
    // would otherwise be taken for one.
    let at = if line.starts_with(CAPTURE_LINE_PREFIX) {
        0
    } else {
        text_start(line)
    };
    line[at..].starts_with(CAPTURE_LINE_PREFIX).then_some(at)
}

/// Where the text of a log line starts: after its `[timestamp] ` prefix, if it has one.
fn text_start(line: &str) -> usize {
    line.strip_prefix('[')
        .and_then(|rest| rest.find("] "))
        .map_or(0, |i| i + 3)
}

fn text_of(line: &str) -> &str {
    &line[text_start(line)..]
}

/// The live copy of an expected line, with or without a timestamp prefix (a log without one
/// may start with `[app] `, which looks like a prefix). The sources `trim_end()` a line before
/// it is logged, so trailing whitespace is not part of the comparison.
fn pop_if_copy(expected: &mut VecDeque<String>, line: &str) -> bool {
    let copy = expected.front().is_some_and(|e| {
        let e = e.trim_end();
        e == line.trim_end() || e == text_of(line).trim_end()
    });
    if copy {
        expected.pop_front();
    }
    copy
}

/// What a no-dictionary parser wrote for the log besides the capture itself. Its one notice
/// names the path it tried, which the re-run cannot know, so it is not expected here and
/// stays in the output as the record of that state.
fn without_capture(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .filter(|l| {
            !l.starts_with(CAPTURE_LINE_PREFIX)
                && !l.contains("database not loaded")
                && !l.trim_end().is_empty()
        })
        .collect()
}

/// The lines of `produced` that a source writes to the log: it skips one that is empty after
/// `trim_end()`, so nothing in the log would ever pair with it.
fn logged(produced: &[String]) -> impl Iterator<Item = String> + '_ {
    produced
        .iter()
        .filter(|l| !l.trim_end().is_empty())
        .cloned()
}

pub fn decode_log(
    input: &str,
    parser: &mut dyn StreamParser,
    hex: bool,
) -> Result<(String, DecodeReport), String> {
    let mut out = String::with_capacity(input.len());
    let mut report = DecodeReport::default();
    let mut prefix = String::new();
    // A log written with `parser.raw_capture` (or without a dictionary) holds the lines the
    // live parser decoded too. Replaying the capture reproduces them, so the live copy of each
    // is left out instead of appearing twice. Only a line equal to the next expected one is
    // dropped; anything else (a [TX] entry, a note) is not derived from the captured bytes.
    // Two things can have produced the live lines: a parser with the dictionary, which the
    // replay equals, or one without it, which `no_dictionary` re-runs.
    // shortcut: a log that changes between the two mid-way compares against a no-dictionary
    // run that started at the top; its worst case is a stray line, never lost data.
    let captured = !hex && input.lines().any(|l| capture_at(l).is_some());
    let mut replayed: VecDeque<String> = VecDeque::new();
    let mut live_no_dictionary: VecDeque<String> = VecDeque::new();
    let mut no_dictionary = ZephyrDictBinaryParser::new("");

    for original in input.split_inclusive('\n') {
        let line = original.trim_end_matches(['\n', '\r']);
        if captured {
            if let Some(at) = capture_at(line) {
                let payload = line[at + CAPTURE_LINE_PREFIX.len()..].trim();
                report.capture_lines += 1;
                prefix = line[..at].to_string();
                replayed.clear();
                live_no_dictionary.clear();
                let produced = if let Some(idle) = payload.strip_prefix(CAPTURE_IDLE) {
                    // A bare `@idle` is the earlier format: it always meant the long idle.
                    let ms = idle.strip_prefix(':').and_then(|m| m.parse().ok());
                    let idle = Duration::from_millis(ms.unwrap_or(6000));
                    live_no_dictionary.extend(without_capture(no_dictionary.on_idle(idle)));
                    parser.on_idle(idle)
                } else {
                    match base64::engine::general_purpose::STANDARD.decode(payload) {
                        Ok(bytes) if !bytes.is_empty() => {
                            report.raw_lines += 1;
                            report.raw_bytes += bytes.len();
                            live_no_dictionary.extend(without_capture(no_dictionary.feed(&bytes)));
                            parser.feed(&bytes)
                        }
                        _ => {
                            report.invalid_lines += 1;
                            out.push_str(original);
                            continue;
                        }
                    }
                };
                replayed.extend(logged(&produced));
                emit(produced, &prefix, &mut out, &mut report, false);
                continue;
            }
            // Both queues advance on a shared line (`boot` is in each): stopping at the first
            // would leave the other waiting for it and mistake the next raw line for a record.
            let from_replay = pop_if_copy(&mut replayed, line);
            let from_no_dictionary = pop_if_copy(&mut live_no_dictionary, line);
            if from_replay || from_no_dictionary {
                report.dropped_live_lines += 1;
                continue;
            }
            if text_of(line).starts_with(RAW_LINE_PREFIX) {
                // A record from before the capture started: decoded below like any raw line.
            } else {
                out.push_str(original);
                continue;
            }
        }
        let found = if hex {
            line.find(HEX_MARKER)
                .map(|at| (at, line.as_bytes()[at..].to_vec()))
        } else {
            line.find(RAW_LINE_PREFIX).map(|at| {
                let payload = line[at + RAW_LINE_PREFIX.len()..].trim();
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(payload)
                    .ok();
                (at, bytes.unwrap_or_default())
            })
        };
        let Some((at, mut bytes)) = found else {
            out.push_str(original);
            continue;
        };
        if bytes.is_empty() {
            report.invalid_lines += 1;
            out.push_str(original);
            continue;
        }
        report.raw_lines += 1;
        report.raw_bytes += bytes.len();
        prefix = line[..at].to_string();
        if hex {
            bytes.push(b'\n');
        }
        emit(parser.feed(&bytes), &prefix, &mut out, &mut report, false);
    }
    emit(
        parser.on_idle(Duration::from_secs(6)),
        &prefix,
        &mut out,
        &mut report,
        true,
    );

    report.records = parser.decoded_records();
    if report.raw_bytes > 0 && report.records == 0 {
        return Err(format!(
            "none of the {} raw dictionary lines could be decoded with this dictionary; \
             it does not match the firmware that produced the log (or the target is not \
             little-endian/32-bit)",
            report.raw_lines
        ));
    }
    Ok((out, report))
}
