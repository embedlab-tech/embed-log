//! `embed-log trace` — import, inspect and export Zephyr CTF traces.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::Local;
use clap::Subcommand;
use embed_log_core::instrument::{host_to_recording_t, recording_clock, Range};
use embed_log_core::trace_lib::{Gap, GapReason, Metadata, Trace, Viewer};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::instrument::{
    fitting_prefix, format_amps_opt, format_charge, format_energy, pick_recording,
};
use super::sessions::{
    relocate_manifest, resolve_session, resolve_sessions_dir, LogDirArgs, SessionRecord,
};

#[derive(Clone, Debug, clap::Args)]
pub(crate) struct TraceReadArgs {
    /// Source inside a session that holds several traces.
    #[arg(long)]
    source: Option<String>,
    /// Metadata file for a bare .ctf trace (or beside it as <name>.metadata).
    #[arg(long)]
    metadata: Option<PathBuf>,
    /// Set from the group's --dir and --config.
    #[arg(skip)]
    log_dir: LogDirArgs,
}

/// The trace a command works on: `trace summary ID` or `trace summary --session ID`.
#[derive(Clone, Debug, clap::Args)]
pub(crate) struct TraceArg {
    /// Session id, session directory, or .ctf file.
    #[arg(
        id = "trace",
        value_name = "TRACE",
        required_unless_present = "session"
    )]
    positional: Option<String>,
    /// The same as the positional trace.
    #[arg(
        id = "session",
        long = "session",
        value_name = "SESSION",
        conflicts_with = "trace"
    )]
    flag: Option<String>,
}

impl TraceArg {
    fn get(&self) -> &str {
        self.positional
            .as_deref()
            .or(self.flag.as_deref())
            .unwrap_or_default()
    }
}

#[derive(Subcommand)]
pub(crate) enum TraceCommand {
    /// Import a raw .ctf trace and its metadata as a new session.
    Import {
        /// Raw .ctf trace file to import.
        file: PathBuf,
        /// TSDL metadata of the build that wrote the trace.
        #[arg(long)]
        metadata: PathBuf,
        /// Source name. Defaults to the trace file name without its extension.
        #[arg(long)]
        source: Option<String>,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Print the summary of a session trace or bare .ctf file.
    Summary {
        #[command(flatten)]
        trace: TraceArg,
        #[command(flatten)]
        read: TraceReadArgs,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Print span statistics, optionally for one label.
    Spans {
        #[command(flatten)]
        trace: TraceArg,
        /// Only this span label.
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        read: TraceReadArgs,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Charge and energy of each span, or between two times, from the current recorded beside the trace.
    Energy {
        #[command(flatten)]
        trace: TraceArg,
        /// Print every run of this span label.
        #[arg(long, conflicts_with_all = ["from", "to"])]
        name: Option<String>,
        /// Start of a range, relative to the first event, with a unit (for example 1.2s).
        #[arg(long, requires = "to")]
        from: Option<String>,
        /// End of the range.
        #[arg(long, requires = "from")]
        to: Option<String>,
        /// Current recording, where the session has several.
        #[arg(long)]
        power: Option<String>,
        #[command(flatten)]
        read: TraceReadArgs,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Explain why a thread was blocked, and who ran meanwhile.
    Blocked {
        #[command(flatten)]
        trace: TraceArg,
        /// Thread name.
        #[arg(long)]
        thread: String,
        #[command(flatten)]
        read: TraceReadArgs,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Print raw trace events as evidence.
    Events {
        #[command(flatten)]
        trace: TraceArg,
        /// First matching event index.
        #[arg(long, default_value_t = 0)]
        from: u64,
        /// Maximum events returned.
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Only events with this name.
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        read: TraceReadArgs,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Show events around one event index, relative time, or log sequence.
    Around {
        #[command(flatten)]
        trace: TraceArg,
        /// Event index to centre on.
        #[arg(long, required_unless_present_any = ["time", "log_seq"], conflicts_with_all = ["time", "log_seq"])]
        event: Option<u64>,
        /// Time relative to the first event, with a unit (for example 75us).
        #[arg(long, required_unless_present_any = ["event", "log_seq"], conflicts_with_all = ["event", "log_seq"])]
        time: Option<String>,
        /// Session-global sequence of a log line.
        #[arg(long, required_unless_present_any = ["event", "time"], conflicts_with_all = ["event", "time"])]
        log_seq: Option<u64>,
        /// Events before the target.
        #[arg(long, default_value_t = 20)]
        before: usize,
        /// Events after the target.
        #[arg(long, default_value_t = 20)]
        after: usize,
        #[command(flatten)]
        read: TraceReadArgs,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Map a trace moment and a log line to each other.
    Link {
        #[command(flatten)]
        trace: TraceArg,
        /// Session-global sequence of the log line.
        #[arg(long, required_unless_present_any = ["event", "time"], conflicts_with_all = ["event", "time"])]
        log_seq: Option<u64>,
        /// Event index in the trace.
        #[arg(long, required_unless_present_any = ["log_seq", "time"], conflicts_with_all = ["log_seq", "time"])]
        event: Option<u64>,
        /// Time relative to the first event, with a unit (for example 75us).
        #[arg(long, required_unless_present_any = ["log_seq", "event"], conflicts_with_all = ["log_seq", "event"])]
        time: Option<String>,
        #[command(flatten)]
        read: TraceReadArgs,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Compare the quantities two traces can report.
    Diff {
        /// First trace.
        a: String,
        /// Second trace.
        b: String,
        #[command(flatten)]
        read: TraceReadArgs,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Check rules against a trace.
    Check {
        #[command(flatten)]
        trace: TraceArg,
        /// Rule such as `span.frame.max < 1ms` (repeatable).
        #[arg(long = "rule", required = true)]
        rules: Vec<String>,
        #[command(flatten)]
        read: TraceReadArgs,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Export a trace as Perfetto/Chrome trace JSON.
    Export {
        #[command(flatten)]
        trace: TraceArg,
        /// Output path for the Chrome trace JSON.
        #[arg(long)]
        perfetto: PathBuf,
        #[command(flatten)]
        read: TraceReadArgs,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}

pub(crate) fn cmd_trace(log_dir: LogDirArgs, command: TraceCommand) -> Result<()> {
    let located = |mut read: TraceReadArgs| {
        read.log_dir = log_dir.clone();
        read
    };
    match command {
        TraceCommand::Import {
            file,
            metadata,
            source,
            json,
        } => import_trace(&file, &metadata, source.as_deref(), &log_dir, json),
        TraceCommand::Summary { trace, read, json } => {
            summary_trace(trace.get(), &located(read), json)
        }
        TraceCommand::Spans {
            trace,
            name,
            read,
            json,
        } => spans_trace(trace.get(), name.as_deref(), &located(read), json),
        TraceCommand::Energy {
            trace,
            name,
            from,
            to,
            power,
            read,
            json,
        } => energy_trace(
            trace.get(),
            name.as_deref(),
            from.as_deref().zip(to.as_deref()),
            power.as_deref(),
            &located(read),
            json,
        ),
        TraceCommand::Blocked {
            trace,
            thread,
            read,
            json,
        } => blocked_trace(trace.get(), &thread, &located(read), json),
        TraceCommand::Events {
            trace,
            from,
            limit,
            name,
            read,
            json,
        } => events_trace(
            trace.get(),
            from,
            limit,
            name.as_deref(),
            &located(read),
            json,
        ),
        TraceCommand::Around {
            trace,
            event,
            time,
            log_seq,
            before,
            after,
            read,
            json,
        } => around_trace(
            trace.get(),
            event,
            time.as_deref(),
            log_seq,
            before,
            after,
            &located(read),
            json,
        ),
        TraceCommand::Link {
            trace,
            log_seq,
            event,
            time,
            read,
            json,
        } => link_trace(
            trace.get(),
            log_seq,
            event,
            time.as_deref(),
            &located(read),
            json,
        ),
        TraceCommand::Diff { a, b, read, json } => diff_trace(&a, &b, &located(read), json),
        TraceCommand::Check {
            trace,
            rules,
            read,
            json,
        } => check_trace(trace.get(), &rules, &located(read), json),
        TraceCommand::Export {
            trace,
            perfetto,
            read,
            json,
        } => export_trace(trace.get(), &perfetto, &located(read), json),
    }
}

impl TraceCommand {
    pub(crate) fn machine_output(&self) -> bool {
        match self {
            TraceCommand::Import { json, .. }
            | TraceCommand::Summary { json, .. }
            | TraceCommand::Spans { json, .. }
            | TraceCommand::Energy { json, .. }
            | TraceCommand::Blocked { json, .. }
            | TraceCommand::Events { json, .. }
            | TraceCommand::Around { json, .. }
            | TraceCommand::Link { json, .. }
            | TraceCommand::Diff { json, .. }
            | TraceCommand::Check { json, .. }
            | TraceCommand::Export { json, .. } => *json,
        }
    }
}

/// The `<source>.trace.json` sidecar of section 5.
#[derive(Debug, Default, Deserialize)]
struct TraceInfo {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    gaps: Vec<InfoGap>,
    #[serde(default)]
    clocks: Vec<InfoClock>,
    #[serde(default)]
    host: Vec<InfoHost>,
}

#[derive(Debug, Default, Deserialize)]
struct InfoClock {
    #[serde(default)]
    ticks_per_sec: u32,
    #[serde(default)]
    boot_id: u64,
    #[serde(default)]
    trace_ns: u64,
    #[serde(default)]
    uptime_ticks: u64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct InfoHost {
    trace_ns: u64,
    host_ms: f64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct InfoGap {
    offset: u64,
    reason: InfoGapReason,
    #[serde(default)]
    events: Option<u32>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum InfoGapReason {
    Link,
    Device,
}

impl InfoGap {
    fn into_gap(self) -> Gap {
        Gap {
            offset: self.offset,
            reason: match self.reason {
                InfoGapReason::Link => GapReason::Link,
                InfoGapReason::Device => GapReason::Device,
            },
            events: self.events,
        }
    }
}

/// Events in a text answer, which has at most 100 lines.
const EVENT_LINES: usize = 99;

struct LoadedTrace {
    metadata: Metadata,
    bytes: Vec<u8>,
    trace: Trace,
    info: TraceInfo,
    source: String,
    session: Option<SessionRecord>,
}

impl LoadedTrace {
    fn events(&self) -> Result<Vec<Value>> {
        let mut output = Vec::new();
        for (index, event) in self.metadata.events(&self.bytes).enumerate() {
            let event = event.map_err(|error| anyhow::anyhow!("decode trace: {error}"))?;
            let mut fields = Map::new();
            for (name, value) in event.fields {
                fields.insert(name.to_string(), serde_json::to_value(value)?);
            }
            output.push(json!({
                "event": index,
                "time_ns": event.timestamp_ns,
                "name": event.name,
                "fields": Value::Object(fields),
            }));
        }
        Ok(output)
    }

    fn viewer(&self) -> Result<Viewer> {
        let gaps: Vec<Gap> = self.info.gaps.iter().map(|gap| gap.into_gap()).collect();
        let mut viewer = Viewer::new(self.metadata.clone());
        viewer
            .push(&self.bytes, &gaps)
            .map_err(|error| anyhow::anyhow!("decode trace: {error}"))?;
        if let Some(ticks) = self
            .info
            .clocks
            .last()
            .map(|clock| clock.ticks_per_sec)
            .filter(|ticks| *ticks > 0)
        {
            viewer.ticks_per_sec(ticks);
        }
        for host in &self.info.host {
            viewer.clock(host.trace_ns, host.host_ms);
        }
        Ok(viewer)
    }

    fn log_records(&self) -> Result<Option<Vec<LogRecord>>> {
        let Some(session) = &self.session else {
            return Ok(None);
        };
        let path = session
            .manifest
            .get("combined_file")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| session.dir.join("combined.jsonl"));
        if !path.is_file() {
            return Ok(Some(Vec::new()));
        }
        let text = fs::read_to_string(&path)
            .with_context(|| format!("read combined log {}", path.display()))?;
        let mut records = Vec::new();
        for (index, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(line).with_context(|| {
                format!("parse combined log {} line {}", path.display(), index + 1)
            })?;
            if value.get("source_kind").and_then(Value::as_str) == Some("merge") {
                continue;
            }
            if let Some(record) = LogRecord::from_value(&value) {
                records.push(record);
            }
        }
        Ok(Some(records))
    }
}

#[derive(Debug, Clone)]
struct LogRecord {
    sequence: u64,
    source_id: String,
    message: String,
    timestamp_iso: Option<String>,
    trace_source: Option<String>,
    trace_time_ns: Option<u64>,
}

impl LogRecord {
    fn from_value(value: &Value) -> Option<Self> {
        let sequence = value.get("sequence")?.as_u64()?;
        let source_id = value.get("source_id")?.as_str()?.to_string();
        let message = value.get("message")?.as_str()?.to_string();
        let timestamp_iso = value
            .get("timestamp_iso")
            .and_then(Value::as_str)
            .map(str::to_string);
        let trace = value.get("trace");
        let trace_source = trace
            .and_then(|trace| trace.get("source"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let trace_time_ns = trace
            .and_then(|trace| trace.get("time_ns"))
            .and_then(Value::as_u64);
        Some(Self {
            sequence,
            source_id,
            message,
            timestamp_iso,
            trace_source,
            trace_time_ns,
        })
    }

    fn json(&self) -> Value {
        json!({
            "sequence": self.sequence,
            "source_id": self.source_id,
            "message": self.message,
        })
    }

    fn receive_host_ms(&self) -> Result<f64> {
        let iso = self.timestamp_iso.as_deref().ok_or_else(|| {
            anyhow::anyhow!("log sequence {} has no timestamp_iso", self.sequence)
        })?;
        let when = chrono::DateTime::parse_from_rfc3339(iso).map_err(|error| {
            anyhow::anyhow!(
                "log sequence {} timestamp_iso {iso:?}: {error}",
                self.sequence
            )
        })?;
        Ok(when.timestamp() as f64 * 1000.0 + when.timestamp_subsec_nanos() as f64 / 1_000_000.0)
    }
}

#[derive(Debug, Clone, Copy)]
struct PlainMoment {
    time_ns: u64,
    uncertainty_ns: u64,
    outside: bool,
}

#[derive(Debug, Clone)]
struct Candidate<'a> {
    record: &'a LogRecord,
    moment: u64,
    exact: bool,
    uncertainty_ns: u64,
    outside: bool,
    /// Where the line arrived in the trace, when `moment` is the time written in the line.
    arrived_ns: Option<u64>,
}

impl Candidate<'_> {
    fn add_to(&self, answer: &mut Value) {
        answer["uncertainty_ns"] = json!(self.uncertainty_ns);
        answer["log"] = self.record.json();
        if let Some(arrived) = self.arrived_ns {
            answer["arrived_ns"] = json!(arrived);
        }
        if self.outside {
            answer["outside"] = Value::Bool(true);
        }
    }
}

fn parse_viewer_answer(viewer: &Viewer, question: Value) -> Result<Value, String> {
    let raw = viewer.query(&question.to_string());
    let value: Value =
        serde_json::from_str(&raw).map_err(|error| format!("invalid viewer answer: {error}"))?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        return Err(error.to_string());
    }
    Ok(value)
}

fn viewer_link_host(viewer: &Viewer, host_ms: f64) -> Result<Option<PlainMoment>, String> {
    match parse_viewer_answer(viewer, json!({"get": "link", "host_ms": host_ms})) {
        Ok(value) => Ok(Some(PlainMoment {
            time_ns: value.get("time").and_then(Value::as_u64).unwrap_or(0),
            uncertainty_ns: value
                .get("uncertainty_ns")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            outside: value
                .get("outside")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })),
        Err(error) if error.to_lowercase().contains("clock") => Ok(None),
        Err(error) => Err(error),
    }
}

fn viewer_link_time(viewer: &Viewer, time_ns: u64) -> Result<Option<f64>, String> {
    match parse_viewer_answer(viewer, json!({"get": "link", "time": time_ns})) {
        Ok(value) => Ok(value.get("host_ms").and_then(Value::as_f64)),
        Err(error) if error.to_lowercase().contains("clock") => Ok(None),
        Err(error) => Err(error),
    }
}

fn plain_moment(viewer: &Viewer, record: &LogRecord) -> Result<Option<PlainMoment>> {
    let host_ms = record.receive_host_ms()?;
    viewer_link_host(viewer, host_ms).map_err(|error| anyhow::anyhow!(error))
}

fn last_event_at_or_before(events: &[Value], time_ns: u64) -> Option<usize> {
    let mut found = None;
    for (index, event) in events.iter().enumerate() {
        let timestamp = event.get("time_ns").and_then(Value::as_u64).unwrap_or(0);
        if timestamp <= time_ns {
            found = Some(index);
        } else {
            break;
        }
    }
    found
}

fn find_record(records: &[LogRecord], sequence: u64) -> Result<&LogRecord> {
    records
        .iter()
        .find(|record| record.sequence == sequence)
        .ok_or_else(|| anyhow::anyhow!("sequence {sequence} does not exist in the session log"))
}

/// The uptime that Zephyr writes at the start of a log line, and how finely, both in ns.
/// `[0000008543]` counts milliseconds, or cycles on a slow clock; `[00:00:08.543,000]` is clear.
fn uptime_in_line(message: &str) -> Option<(u64, u64)> {
    let stamp = message.trim_start().strip_prefix('[')?.split(']').next()?;
    let digits = |text: &str| -> Option<u64> {
        (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| text.parse().ok())
            .flatten()
    };
    if stamp.len() >= 8 {
        if let Some(ms) = digits(stamp) {
            return Some((ms.checked_mul(1_000_000)?, 1_000_000));
        }
    }
    let (clock, fraction) = stamp.split_once('.')?;
    let (ms, us) = fraction.split_once(',')?;
    if ms.len() != 3 || us.len() != 3 {
        return None;
    }
    let mut parts = clock.split(':');
    let (hours, minutes, seconds) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let seconds = digits(hours)?.checked_mul(3600)? + digits(minutes)? * 60 + digits(seconds)?;
    let us = seconds.checked_mul(1_000_000)? + digits(ms)? * 1000 + digits(us)?;
    // Many boards count milliseconds and print the rest as 000; the others tick at 32 kHz or faster.
    let step = if us % 1000 == 0 { 1_000_000 } else { 31_000 };
    Some((us.checked_mul(1000)?, step))
}

/// When the firmware wrote a line that arrived in its trace, and how well that is known. Deferred logging
/// sends a line when the CPU is free, which can be seconds later. `None` if the line has no usable time.
fn written_at(clocks: &[InfoClock], message: &str, arrived_ns: u64) -> Option<(i128, u64)> {
    const LATEST_NS: i128 = 60_000_000_000;
    let (uptime, step) = uptime_in_line(message)?;
    let uptime = uptime as i128;
    let first = clocks.first()?;
    if first.ticks_per_sec == 0
        || clocks
            .iter()
            .any(|c| c.boot_id != first.boot_id || c.ticks_per_sec != first.ticks_per_sec)
    {
        return None;
    }
    // Pairs of uptime and trace time around the line, or the nearest one.
    let ticks = first.ticks_per_sec as i128;
    let pair = |clock: &InfoClock| {
        let at = clock.uptime_ticks as i128 * 1_000_000_000 / ticks;
        (at, clock.trace_ns as i128 - at)
    };
    let before = clocks.iter().map(pair).filter(|p| p.0 <= uptime).max();
    let after = clocks.iter().map(pair).filter(|p| p.0 > uptime).min();
    let (offset, unsure) = match (before, after) {
        (Some(a), Some(b)) => (
            a.1 + (b.1 - a.1) * (uptime - a.0) / (b.0 - a.0),
            (b.1 - a.1).abs(),
        ),
        // Two clocks of a board may drift apart by 200 ppm.
        (Some(p), None) | (None, Some(p)) => (p.1, (uptime - p.0).abs() / 5000),
        (None, None) => return None,
    };
    let unsure = unsure + step as i128 + 1_000_000_000 / ticks;
    let written = uptime + offset;
    let late = arrived_ns as i128 - written;
    // Written after it arrived, or very long before: another unit or another clock.
    (late >= -unsure && late <= LATEST_NS && unsure < 100_000_000)
        .then_some((written, unsure as u64))
}

/// Where a log line belongs in the trace. `None` without a clock.
fn place_line<'a>(
    loaded: &LoadedTrace,
    viewer: &Viewer,
    record: &'a LogRecord,
    first_ns: u64,
) -> Result<Option<Candidate<'a>>> {
    let sequence = record.sequence;
    let Some(trace_source) = &record.trace_source else {
        return Ok(plain_moment(viewer, record)?.map(|moment| Candidate {
            record,
            moment: moment.time_ns,
            exact: false,
            uncertainty_ns: moment.uncertainty_ns,
            outside: moment.outside,
            arrived_ns: None,
        }));
    };
    if trace_source != &loaded.source {
        bail!(
            "log sequence {sequence} belongs to trace {trace_source}, not {}",
            loaded.source
        );
    }
    let arrived = record
        .trace_time_ns
        .ok_or_else(|| anyhow::anyhow!("log sequence {sequence} has no trace time"))?;
    Ok(Some(
        match written_at(&loaded.info.clocks, &record.message, arrived) {
            Some((written, uncertainty_ns)) => Candidate {
                record,
                moment: written.max(first_ns as i128) as u64,
                exact: false,
                uncertainty_ns,
                outside: written < first_ns as i128,
                arrived_ns: Some(arrived),
            },
            None => Candidate {
                record,
                moment: arrived,
                exact: true,
                uncertainty_ns: 0,
                outside: false,
                arrived_ns: None,
            },
        },
    ))
}

fn nearest_log<'a>(
    loaded: &LoadedTrace,
    viewer: &Viewer,
    records: &'a [LogRecord],
    first_ns: u64,
    target_ns: u64,
) -> Option<Candidate<'a>> {
    records
        .iter()
        .filter_map(|record| place_line(loaded, viewer, record, first_ns).ok().flatten())
        .min_by_key(|candidate| candidate.moment.abs_diff(target_ns))
}

fn import_trace(
    file: &Path,
    metadata_path: &Path,
    source: Option<&str>,
    log_dir: &LogDirArgs,
    json_output: bool,
) -> Result<()> {
    let ctf_bytes = fs::read(file).with_context(|| format!("read trace {}", file.display()))?;
    let metadata_bytes = fs::read(metadata_path)
        .with_context(|| format!("read metadata {}", metadata_path.display()))?;
    let metadata_text = std::str::from_utf8(&metadata_bytes)
        .with_context(|| format!("metadata {} is not UTF-8", metadata_path.display()))?;
    let metadata = Metadata::parse(metadata_text)
        .map_err(|error| anyhow::anyhow!("metadata {}: {error}", metadata_path.display()))?;
    // Refuse a file that is not a trace before creating anything in the session root.
    Trace::build(&metadata, &ctf_bytes, &[])
        .map_err(|error| anyhow::anyhow!("{} is not a trace: {error}", file.display()))?;

    let source = match source {
        Some(source) => source.to_owned(),
        None => file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .unwrap_or("trace")
            .to_owned(),
    };
    ensure_safe_source(&source)?;

    let root = resolve_sessions_dir(log_dir)?;
    fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
    let session_id = allocate_session_id(&root);
    let session_dir = root.join(&session_id);
    let staging = root.join(format!(".{session_id}.importing"));
    if staging.exists() {
        fs::remove_dir_all(&staging)
            .with_context(|| format!("remove stale {}", staging.display()))?;
    }
    let result = (|| -> Result<()> {
        fs::create_dir_all(&staging)?;
        let ctf_name = format!("{source}.ctf");
        let metadata_name = format!("{source}.metadata");
        let info_name = format!("{source}.trace.json");
        fs::write(staging.join(&ctf_name), &ctf_bytes)?;
        fs::write(staging.join(&metadata_name), &metadata_bytes)?;
        let sidecar = json!({"version": 1, "gaps": [], "clocks": []});
        fs::write(
            staging.join(&info_name),
            serde_json::to_vec_pretty(&sidecar)?,
        )?;
        let manifest = json!({
            "session_id": session_id,
            "session_dir": session_dir.display().to_string(),
            "started_at": Local::now().to_rfc3339(),
            "sources": {},
            "source_files": {},
            "combined_file": session_dir.join("combined.jsonl").display().to_string(),
            "tabs": [],
            "pane_labels": {},
            "pane_kinds": {},
            "traces": [{
                "source": source,
                "ctf": ctf_name,
                "metadata": metadata_name,
                "info": info_name,
            }],
            "html_status": "pending",
        });
        fs::write(
            staging.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest)?,
        )?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    if let Err(error) = fs::rename(&staging, &session_dir) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error).with_context(|| format!("create session {}", session_dir.display()));
    }

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "session_id": session_id,
                "session_dir": session_dir.display().to_string(),
                "source": source,
            }))?
        );
    } else {
        println!(
            "imported trace {source} into session {session_id} ({})",
            session_dir.display()
        );
    }
    Ok(())
}

fn ensure_safe_source(source: &str) -> Result<()> {
    if source.is_empty() || source == "." || source == ".." || source.contains(['/', '\\']) {
        bail!("invalid source name {source:?}");
    }
    Ok(())
}

fn allocate_session_id(root: &Path) -> String {
    let base = Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
    for suffix in 0..1000 {
        let candidate = if suffix == 0 {
            base.clone()
        } else {
            format!("{base}_{suffix}")
        };
        if !root.join(&candidate).exists() {
            return candidate;
        }
    }
    format!("{base}_{}", std::process::id())
}

fn read_info(path: &Path) -> Result<TraceInfo> {
    if !path.is_file() {
        return Ok(TraceInfo::default());
    }
    let bytes = fs::read(path).with_context(|| format!("read trace info {}", path.display()))?;
    let info: TraceInfo = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse trace info {}", path.display()))?;
    if info.version != 0 && info.version != 1 {
        bail!(
            "trace info {} has unsupported version {}",
            path.display(),
            info.version
        );
    }
    Ok(info)
}

fn read_trace(ctf: &Path, metadata_path: &Path, info: &Path) -> Result<LoadedTrace> {
    let metadata_bytes = fs::read(metadata_path)
        .with_context(|| format!("read metadata {}", metadata_path.display()))?;
    let metadata_text = std::str::from_utf8(&metadata_bytes)
        .with_context(|| format!("metadata {} is not UTF-8", metadata_path.display()))?;
    let metadata = Metadata::parse(metadata_text)
        .map_err(|error| anyhow::anyhow!("metadata {}: {error}", metadata_path.display()))?;
    let bytes = fs::read(ctf).with_context(|| format!("read trace {}", ctf.display()))?;
    let info = read_info(info)?;
    let gaps: Vec<Gap> = info.gaps.iter().map(|gap| gap.into_gap()).collect();
    let trace = Trace::build(&metadata, &bytes, &gaps)
        .map_err(|error| anyhow::anyhow!("decode trace {}: {error}", ctf.display()))?;
    Ok(LoadedTrace {
        metadata,
        bytes,
        trace,
        info,
        source: ctf
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_string(),
        session: None,
    })
}

fn summary_trace(trace_arg: &str, read: &TraceReadArgs, json_output: bool) -> Result<()> {
    let loaded = load_trace(trace_arg, read)?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&loaded.trace.summary())?);
    } else {
        print_summary_text(&loaded.trace);
    }
    Ok(())
}

fn spans_trace(
    trace_arg: &str,
    name: Option<&str>,
    read: &TraceReadArgs,
    json_output: bool,
) -> Result<()> {
    let loaded = load_trace(trace_arg, read)?;
    let mut spans = serde_json::to_value(loaded.trace.spans())?;
    if let Some(name) = name {
        let selected = spans
            .as_object()
            .and_then(|map| map.get(name).cloned())
            .into_iter()
            .map(|value| (name.to_string(), value))
            .collect::<Map<String, Value>>();
        spans = Value::Object(selected);
    }
    if json_output {
        println!("{}", serde_json::to_string_pretty(&spans)?);
        return Ok(());
    }
    let mut lines = Vec::new();
    if loaded.trace.summary().gaps > 0 {
        lines.push("warning: trace has a gap; span statistics are incomplete".to_string());
    }
    if let Some(map) = spans.as_object() {
        for (label, stats) in map {
            let worst = stats["worst"]
                .as_array()
                .map(|events| {
                    events
                        .iter()
                        .filter_map(Value::as_u64)
                        .map(|event| event.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            lines.push(format!(
                "{label}: count={} incomplete={} min={} p50={} p99={} max={} worst={worst}",
                stats["count"],
                stats["incomplete"],
                format_time(stats["min_ns"].as_u64().unwrap_or(0)),
                format_time(stats["p50_ns"].as_u64().unwrap_or(0)),
                format_time(stats["p99_ns"].as_u64().unwrap_or(0)),
                format_time(stats["max_ns"].as_u64().unwrap_or(0)),
            ));
        }
    }
    if lines.is_empty() {
        lines.push("no spans".to_string());
    }
    print_bounded(lines, "lines");
    Ok(())
}

/// What a stretch of a trace cost, from the current recorded at the same time.
#[derive(Clone, Copy, Default)]
struct Cost {
    duration_ns: u64,
    measured_ns: u64,
    charge_c: Option<f64>,
    energy_j: Option<f64>,
}

impl Cost {
    fn average(&self) -> Option<f64> {
        (self.measured_ns > 0)
            .then(|| {
                self.charge_c
                    .map(|c| c / (self.measured_ns as f64 / 1_000_000_000.0))
            })
            .flatten()
    }

    /// Part of it lies outside the recording, or its samples were lost or still settling.
    fn partial(&self) -> bool {
        self.duration_ns.saturating_sub(self.measured_ns) > (self.duration_ns / 100).max(2_000_000)
    }

    fn add(&mut self, other: &Cost) {
        let sum = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (None, value) | (value, None) => value,
            (Some(a), Some(b)) => Some(a + b),
        };
        self.duration_ns += other.duration_ns;
        self.measured_ns += other.measured_ns;
        self.charge_c = sum(self.charge_c, other.charge_c);
        self.energy_j = sum(self.energy_j, other.energy_j);
    }

    fn json(&self) -> Value {
        json!({
            "duration_ns": self.duration_ns,
            "measured_ns": self.measured_ns,
            "avg": self.average(),
            "charge_c": self.charge_c,
            "energy_j": self.energy_j,
            "partial": self.partial(),
        })
    }

    fn text(&self) -> String {
        let mut text = format!(
            "time={} avg={} charge={} energy={}",
            format_time(self.duration_ns),
            format_amps_opt(self.average()),
            format_charge(self.charge_c, None),
            energy_text(self.energy_j),
        );
        if self.partial() {
            text.push_str(&format!(
                " (only {} of it measured)",
                format_time(self.measured_ns)
            ));
        }
        text
    }
}

/// Joules first, as on the page.
fn energy_text(energy_j: Option<f64>) -> String {
    match energy_j {
        Some(energy) => format!(
            "{} ({})",
            fitting_prefix(energy, "J"),
            format_energy(energy_j)
        ),
        None => "unavailable".to_string(),
    }
}

/// The stretches of a recording in which the instrument supplied the board.
fn output_on(metadata: &Value, end: u64) -> Vec<(u64, u64)> {
    let mut settings: Vec<(u64, bool)> = metadata["settings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|setting| Some((setting["at"].as_u64()?, setting["output"].as_bool()?)))
        .collect();
    settings.sort_by_key(|setting| setting.0);
    // Without a word about the output, the current counts.
    let (mut on, mut stretches) = (settings.is_empty().then_some(0), Vec::new());
    for (at, output) in settings {
        match (on, output) {
            (None, true) => on = Some(at),
            (Some(from), false) => {
                stretches.push((from, at));
                on = None;
            }
            _ => {}
        }
    }
    stretches.extend(on.map(|from| (from, end)));
    stretches
}

/// What of the stretches lies between two moments.
fn within(stretches: &[(u64, u64)], from: u64, to: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
    stretches
        .iter()
        .map(move |(start, end)| (from.max(*start), to.min(*end)))
        .filter(|(start, end)| end > start)
}

fn energy_trace(
    trace_arg: &str,
    name: Option<&str>,
    range: Option<(&str, &str)>,
    power: Option<&str>,
    read: &TraceReadArgs,
    json_output: bool,
) -> Result<()> {
    let loaded = load_trace(trace_arg, read)?;
    let Some(session) = &loaded.session else {
        bail!("a bare .ctf file has no current recording; give a session");
    };
    let (power, recording) = pick_recording(session, power)?;
    let clock = recording_clock(recording.metadata());
    let viewer = loaded.viewer()?;
    let first_ns = loaded
        .metadata
        .events(&loaded.bytes)
        .next()
        .and_then(|event| event.ok())
        .map_or(0, |event| event.timestamp_ns);
    // The clock of a trace is a straight line, so two moments give all the others.
    let last_ns = first_ns + loaded.trace.summary().duration_ns.max(1);
    let (mut hosts, mut uncertainty) = ([0.0; 2], 0);
    for (host, time_ns) in hosts.iter_mut().zip([first_ns, last_ns]) {
        let answer = parse_viewer_answer(&viewer, json!({"get": "link", "time": time_ns}))
            .map_err(|error| anyhow::anyhow!("trace and current cannot be aligned: {error}"))?;
        *host = answer["host_ms"]
            .as_f64()
            .filter(|_| !clock.is_empty())
            .ok_or_else(|| anyhow::anyhow!("trace and current cannot be aligned: no clock"))?;
        uncertainty = uncertainty.max(answer["uncertainty_ns"].as_u64().unwrap_or(0));
    }
    let slope = (hosts[1] - hosts[0]) / (last_ns - first_ns) as f64;
    let recorded_at = |time_ns: u64| {
        let host_ms = hosts[0] + (time_ns as f64 - first_ns as f64) * slope;
        host_to_recording_t(&clock, host_ms).min(recording.end())
    };
    // With the output off the board got its supply from elsewhere: that is no measurement of 0 A.
    let powered = output_on(recording.metadata(), recording.end());
    let (trace_from, trace_to) = (recorded_at(first_ns), recorded_at(last_ns));
    let on_ns: u64 = within(&powered, trace_from, trace_to)
        .map(|(from, to)| to - from)
        .sum();
    let off_ns = trace_to.saturating_sub(trace_from) - on_ns;
    if off_ns > 0 && on_ns == 0 {
        bail!("the output of {power} was off during the whole trace, so its current is not that of the traced board");
    }
    let cost = |start: u64, end: u64| {
        let mut cost = Cost {
            duration_ns: end.saturating_sub(start),
            ..Cost::default()
        };
        for (from, to) in within(&powered, recorded_at(start), recorded_at(end)) {
            if let Some(stats) = recording.stats("current", Range { from, to }) {
                cost.add(&Cost {
                    duration_ns: 0,
                    measured_ns: stats.measured_ns,
                    charge_c: stats.charge_c,
                    energy_j: stats.energy_j,
                });
            }
        }
        cost
    };

    let gaps = loaded.trace.summary().gaps;
    let mut lines = Vec::new();
    let mut answer = json!({"trace": loaded.source, "power": power, "gaps": gaps});
    if let Some((from, to)) = range {
        let start = first_ns + parse_relative_ns(from)?;
        let end = first_ns + parse_relative_ns(to)?;
        if end <= start {
            bail!("--to must be after --from");
        }
        let cost = cost(start, end);
        lines.push(format!("{from} to {to}: {}", cost.text()));
        answer["range"] = cost.json();
        answer["range"]["start_ns"] = json!(start);
    } else {
        let states = loaded.trace.states();
        let known: std::collections::BTreeSet<&str> = states
            .spans
            .iter()
            .map(|span| span.label.as_str())
            .collect();
        if let Some(name) = name.filter(|name| !known.contains(name)) {
            let known = known.into_iter().collect::<Vec<_>>().join(", ");
            bail!("no span {name:?} in this trace; spans: {known}");
        }
        let mut runs = Vec::new();
        let mut totals: BTreeMap<&str, (u64, Cost)> = BTreeMap::new();
        for span in &states.spans {
            if name.is_some_and(|name| name != span.label) {
                continue;
            }
            let cost = cost(span.start, span.end);
            let total = totals.entry(&span.label).or_default();
            total.0 += 1;
            total.1.add(&cost);
            if name.is_some() {
                let at = format_relative_time(span.start.saturating_sub(first_ns));
                lines.push(format!("{at} event={}: {}", span.event, cost.text()));
                let mut run = cost.json();
                run["start_ns"] = json!(span.start);
                run["event"] = json!(span.event);
                runs.push(run);
            }
        }
        let mut spans = Map::new();
        for (at, (label, (count, total))) in totals.iter().enumerate() {
            let mean = total.energy_j.map(|energy| energy / *count as f64);
            lines.insert(
                at,
                format!(
                    "{label}: count={count} {} per_run={}",
                    total.text(),
                    energy_text(mean)
                ),
            );
            let mut span = total.json();
            span["count"] = json!(count);
            span["energy_per_run_j"] = json!(mean);
            spans.insert(label.to_string(), span);
        }
        if lines.is_empty() {
            lines.push("no spans".to_string());
        }
        answer["spans"] = Value::Object(spans);
        if name.is_some() {
            answer["runs"] = json!(runs);
        }
    }
    answer["uncertainty_ns"] = json!(uncertainty);
    answer["clock_pairs"] = json!(loaded.info.host.len());
    answer["output_off_ns"] = json!(off_ns);
    if json_output {
        println!("{}", serde_json::to_string_pretty(&answer)?);
        return Ok(());
    }
    // A few clock pairs fit a line well by chance, which says little about how good it is.
    let pairs = loaded.info.host.len();
    let few = if pairs < 8 {
        format!(" at best, from only {pairs} clock pairs")
    } else {
        String::new()
    };
    let mut head = vec![format!(
        "current of {power}, aligned with the trace to ±{}{few}; values of spans of a few ms are rough",
        format_time(uncertainty)
    )];
    if gaps > 0 {
        head.push("warning: trace has a gap; spans may be missing".to_string());
    }
    if off_ns > 0 {
        head.push(format!(
            "warning: the output was off for {} of the trace; that time counts as not measured",
            format_time(off_ns)
        ));
    }
    head.extend(lines);
    print_bounded(head, "lines");
    Ok(())
}

fn blocked_trace(
    trace_arg: &str,
    thread: &str,
    read: &TraceReadArgs,
    json_output: bool,
) -> Result<()> {
    let loaded = load_trace(trace_arg, read)?;
    let report = match loaded.trace.blocked(thread) {
        Some(report) => report,
        None => {
            let known = loaded
                .trace
                .summary()
                .threads
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            bail!("unknown thread {thread:?}; known threads: {known}");
        }
    };
    if json_output {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let mut lines = Vec::new();
    if loaded.trace.summary().gaps > 0 {
        lines.push("warning: trace has a gap; block times are incomplete".to_string());
    }
    if report.reasons.is_empty() {
        lines.push(format!("thread {}: never blocked", report.thread));
    } else {
        lines.push(format!(
            "thread {}: {} blocked reason(s)",
            report.thread,
            report.reasons.len()
        ));
        for reason in &report.reasons {
            let kind = reason.reason.as_deref().unwrap_or("unknown");
            let object = reason
                .object
                .map(|object| format!(" object=0x{object:x}"))
                .unwrap_or_default();
            let holder = reason
                .holder
                .as_deref()
                .map(|holder| format!(" holder={holder}"))
                .unwrap_or_default();
            lines.push(format!(
                "  {kind}{object} count={} total={} max={} event={}{holder}",
                reason.count,
                format_time(reason.total_ns),
                format_time(reason.max_ns),
                reason.max_event,
            ));
            if !reason.ran.is_empty() {
                let ran = reason
                    .ran
                    .iter()
                    .map(|(name, ns)| format!("{name}={}", format_time(*ns)))
                    .collect::<Vec<_>>()
                    .join(" ");
                lines.push(format!("    ran: {ran}"));
            }
        }
    }
    let ready_ns = loaded
        .trace
        .summary()
        .threads
        .get(thread)
        .map_or(0, |times| times.ready_ns);
    if ready_ns > 0 {
        lines.push(format!(
            "not blocked, but waiting for the CPU while another thread had it: total={}",
            format_time(ready_ns)
        ));
    }
    print_bounded(lines, "lines");
    Ok(())
}

fn events_trace(
    trace_arg: &str,
    from: u64,
    limit: usize,
    name: Option<&str>,
    read: &TraceReadArgs,
    json_output: bool,
) -> Result<()> {
    let loaded = load_trace(trace_arg, read)?;
    let events = loaded.events()?;
    let first_ns = events
        .first()
        .and_then(|event| event["time_ns"].as_u64())
        .unwrap_or(0);
    let matching: Vec<&Value> = events
        .iter()
        .filter(|event| name.map_or(true, |name| event["name"].as_str() == Some(name)))
        .collect();
    let total = matching.len() as u64;
    let at_or_after: Vec<&Value> = matching
        .into_iter()
        .filter(|event| event["event"].as_u64().unwrap_or(0) >= from)
        .collect();
    let remaining = at_or_after.len() as u64;
    let selected: Vec<&Value> = at_or_after.into_iter().take(limit).collect();
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "total": total,
                "events": selected,
            }))?
        );
        return Ok(());
    }
    let shown = selected.len().min(EVENT_LINES);
    for line in render_events_text(&selected, first_ns, remaining, None) {
        println!("{line}");
    }
    if shown < selected.len() {
        eprintln!(
            "trace: text shows {shown} events at most; --json obeys --limit {limit}, --from {} goes on",
            selected[shown]["event"]
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn around_trace(
    trace_arg: &str,
    event: Option<u64>,
    time: Option<&str>,
    log_seq: Option<u64>,
    before: usize,
    after: usize,
    read: &TraceReadArgs,
    json_output: bool,
) -> Result<()> {
    let loaded = load_trace(trace_arg, read)?;
    let events = loaded.events()?;
    if events.is_empty() {
        bail!("trace has no events");
    }
    let first_ns = events[0]["time_ns"].as_u64().unwrap_or(0);
    let mut log_line: Option<Value> = None;
    let target = match (event, time, log_seq) {
        (Some(index), None, None) => {
            let index = usize::try_from(index).context("event index is too large")?;
            if index >= events.len() {
                bail!(
                    "event {index} does not exist; the trace has {} events",
                    events.len()
                );
            }
            index
        }
        (None, Some(time), None) => {
            let relative_ns = parse_relative_ns(time)?;
            let target_ns = first_ns.saturating_add(relative_ns);
            match last_event_at_or_before(&events, target_ns) {
                Some(index) => index,
                None => bail!("no event at or before {time}"),
            }
        }
        (None, None, Some(sequence)) => {
            let viewer = loaded.viewer()?;
            let records = loaded.log_records()?;
            let record = match records.as_deref() {
                Some(records) => find_record(records, sequence)?,
                None => bail!("session has no log for sequence {sequence}"),
            };
            let placed = place_line(&loaded, &viewer, record, first_ns)?
                .ok_or_else(|| anyhow::anyhow!("no clock pair is known (clock)"))?;
            let mut answer = json!({});
            placed.add_to(&mut answer);
            log_line = Some(answer);
            match last_event_at_or_before(&events, placed.moment) {
                Some(index) => index,
                None => bail!("no event at or before log sequence {sequence}"),
            }
        }
        _ => unreachable!("clap requires exactly one of --event, --time or --log-seq"),
    };
    let start = target.saturating_sub(before);
    let end = target
        .saturating_add(after)
        .saturating_add(1)
        .min(events.len());
    let selected: Vec<&Value> = events[start..end].iter().collect();
    if json_output {
        let mut output = json!({
            "total": events.len(),
            "events": selected,
        });
        if let Some(log) = log_line {
            for (name, value) in log.as_object().into_iter().flatten() {
                output[name] = value.clone();
            }
        }
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }
    if let Some(answer) = log_line {
        let log = &answer["log"];
        let arrived = match answer["arrived_ns"].as_u64() {
            Some(arrived) => format!(
                " (arrived {})",
                format_relative_time(arrived.saturating_sub(first_ns))
            ),
            None => String::new(),
        };
        let log_text = format!(
            "log seq={} {}{arrived} | {}",
            log["sequence"], log["source_id"], log["message"]
        );
        print_around_with_log(
            &log_text,
            &selected,
            first_ns,
            selected.len() as u64,
            target - start,
        );
    } else {
        print_events_text_around(&selected, first_ns, selected.len() as u64, target - start);
    }
    Ok(())
}

fn link_trace(
    trace_arg: &str,
    log_seq: Option<u64>,
    event: Option<u64>,
    time: Option<&str>,
    read: &TraceReadArgs,
    json_output: bool,
) -> Result<()> {
    let loaded = load_trace(trace_arg, read)?;
    let events = loaded.events()?;
    if events.is_empty() {
        bail!("trace has no events");
    }
    let viewer = loaded.viewer()?;
    let records = loaded.log_records()?;
    let first_ns = events[0]["time_ns"].as_u64().unwrap_or(0);
    let answer = if let Some(sequence) = log_seq {
        let record = match records.as_deref() {
            Some(records) => find_record(records, sequence)?,
            None => bail!("session has no log for sequence {sequence}"),
        };
        let placed = place_line(&loaded, &viewer, record, first_ns)?
            .ok_or_else(|| anyhow::anyhow!("no clock pair is known (clock)"))?;
        let time_ns = placed.moment;
        let event = last_event_at_or_before(&events, time_ns)
            .ok_or_else(|| anyhow::anyhow!("no event at or before log sequence {sequence}"))?;
        let host_ms = viewer_link_time(&viewer, time_ns).map_err(|error| anyhow::anyhow!(error))?;
        let mut output = json!({
            "time_ns": time_ns,
            "event": event,
            "host_ms": host_ms,
            "exact": placed.exact,
        });
        placed.add_to(&mut output);
        output
    } else {
        let (time_ns, event) = match (event, time) {
            (Some(index), None) => {
                let index = usize::try_from(index).context("event index is too large")?;
                if index >= events.len() {
                    bail!(
                        "event {index} does not exist; the trace has {} events",
                        events.len()
                    );
                }
                (events[index]["time_ns"].as_u64().unwrap_or(0), index)
            }
            (None, Some(time)) => {
                let relative_ns = parse_relative_ns(time)?;
                let time_ns = first_ns.saturating_add(relative_ns);
                let index = last_event_at_or_before(&events, time_ns)
                    .ok_or_else(|| anyhow::anyhow!("no event at or before {time}"))?;
                (time_ns, index)
            }
            _ => unreachable!("clap requires exactly one of --log-seq, --event or --time"),
        };
        let candidate = match records.as_deref() {
            Some(records) => nearest_log(&loaded, &viewer, records, first_ns, time_ns),
            None => None,
        };
        let host_ms = viewer_link_time(&viewer, time_ns).map_err(|error| anyhow::anyhow!(error))?;
        let mut output = json!({
            "time_ns": time_ns,
            "event": event,
            "host_ms": host_ms,
            "uncertainty_ns": Value::Null,
            "exact": false,
            "log": Value::Null,
        });
        if let Some(candidate) = candidate {
            output["exact"] = json!(candidate.exact);
            candidate.add_to(&mut output);
        }
        output
    };
    if json_output {
        println!("{}", serde_json::to_string_pretty(&answer)?);
    } else {
        print_link_text(&answer);
    }
    Ok(())
}

fn print_link_text(answer: &Value) {
    let time_ns = answer.get("time_ns").and_then(Value::as_u64).unwrap_or(0);
    let event = answer.get("event").and_then(Value::as_u64).unwrap_or(0);
    let host = match answer.get("host_ms").and_then(Value::as_f64) {
        Some(host) => format!("{host:.3}"),
        None => "-".to_string(),
    };
    let uncertainty = match answer.get("uncertainty_ns").and_then(Value::as_u64) {
        Some(value) => value.to_string(),
        None => "-".to_string(),
    };
    let exact = answer
        .get("exact")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut lines = vec![
        format!("time: {}", format_relative_time(time_ns)),
        format!("event: {event}"),
        format!("host_ms: {host}"),
        format!("uncertainty_ns: {uncertainty}"),
        format!("exact: {exact}"),
    ];
    if let Some(log) = answer.get("log").and_then(Value::as_object) {
        lines.push(format!(
            "log seq={} {} | {}",
            log.get("sequence").and_then(Value::as_u64).unwrap_or(0),
            log.get("source_id").and_then(Value::as_str).unwrap_or("?"),
            log.get("message").and_then(Value::as_str).unwrap_or(""),
        ));
    }
    if let Some(arrived) = answer.get("arrived_ns").and_then(Value::as_u64) {
        lines.push(format!("arrived: {}", format_relative_time(arrived)));
    }
    if answer.get("outside").and_then(Value::as_bool) == Some(true) {
        lines.push("outside: true".to_string());
    }
    print_bounded(lines, "lines");
}

fn diff_trace(a: &str, b: &str, read: &TraceReadArgs, json_output: bool) -> Result<()> {
    let before = load_trace(a, read)?;
    let after = load_trace(b, read)?;
    let changes = serde_json::to_value(before.trace.diff(&after.trace))?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&changes)?);
        return Ok(());
    }
    let mut lines = Vec::new();
    if let Some(changes) = changes.as_array() {
        for change in changes {
            lines.push(format!(
                "{}: {} -> {}",
                change["name"].as_str().unwrap_or("?"),
                format_optional_value(&change["before"]),
                format_optional_value(&change["after"]),
            ));
        }
    }
    if lines.is_empty() {
        lines.push("no differences".to_string());
    }
    print_bounded(lines, "changes");
    Ok(())
}

fn check_trace(
    trace_arg: &str,
    rules: &[String],
    read: &TraceReadArgs,
    json_output: bool,
) -> Result<()> {
    let loaded =
        load_trace(trace_arg, read).map_err(|error| crate::output::with_exit_code(&error, 3))?;
    let mut failed = false;
    let mut undecided = false;
    let mut results = Vec::new();
    for rule in rules {
        let result = loaded
            .trace
            .check(rule)
            .map_err(|error| crate::output::with_exit_code(&anyhow::anyhow!("{error}"), 3))?;
        let value = serde_json::to_value(result)?;
        match value["verdict"].as_str() {
            Some("fail") => failed = true,
            Some("undecided") => undecided = true,
            _ => {}
        }
        results.push(value);
    }
    let (verdict, exit_code) = if failed {
        ("fail", 1u8)
    } else if undecided {
        ("undecided", 2u8)
    } else {
        ("pass", 0u8)
    };
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "verdict": verdict,
                "rules": results,
            }))?
        );
    } else {
        let mut lines = Vec::new();
        for result in &results {
            let reason = result["reason"]
                .as_str()
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default();
            let value = result["value"]
                .is_null()
                .then(String::new)
                .unwrap_or_else(|| format!(" value={}", result["value"]));
            let event = result["event"]
                .as_u64()
                .map(|event| format!(" event={event}"))
                .unwrap_or_default();
            lines.push(format!(
                "{}: {}{value}{event}{reason}",
                result["rule"].as_str().unwrap_or("?"),
                result["verdict"].as_str().unwrap_or("?"),
            ));
        }
        lines.push(format!("verdict: {verdict}"));
        print_bounded(lines, "lines");
    }
    if exit_code != 0 {
        return Err(crate::output::silent_exit(exit_code));
    }
    Ok(())
}

fn export_trace(
    trace_arg: &str,
    output_path: &Path,
    read: &TraceReadArgs,
    json_output: bool,
) -> Result<()> {
    let loaded = load_trace(trace_arg, read)?;
    let states = serde_json::to_value(loaded.trace.states())?;
    let threads = states["threads"].as_object().cloned().unwrap_or_default();
    let thread_ids: BTreeMap<String, u64> = threads
        .keys()
        .enumerate()
        .map(|(index, name)| (name.clone(), index as u64 + 1))
        .collect();
    let mut trace_events = Vec::new();
    for (name, tid) in &thread_ids {
        trace_events.push(json!({
            "name": "thread_name",
            "ph": "M",
            "pid": 0,
            "tid": tid,
            "args": {"name": name},
        }));
    }
    for (name, intervals) in &threads {
        let tid = thread_ids.get(name).copied().unwrap_or(0);
        for interval in intervals.as_array().into_iter().flatten() {
            if interval["state"].as_str() == Some("running") {
                trace_events.push(complete_event(
                    "running",
                    "thread",
                    tid,
                    interval["start"].as_u64().unwrap_or(0),
                    interval["end"].as_u64().unwrap_or(0),
                    json!({"thread": name}),
                ));
            }
        }
    }
    for interrupt in states["isr"].as_array().into_iter().flatten() {
        let start = interrupt.get(0).and_then(Value::as_u64).unwrap_or(0);
        let end = interrupt.get(1).and_then(Value::as_u64).unwrap_or(start);
        trace_events.push(complete_event(
            "ISR",
            "isr",
            0,
            start,
            end,
            json!({"kind": "isr"}),
        ));
    }
    let mut next_tid = thread_ids.len() as u64 + 1;
    let mut span_groups: BTreeMap<Option<String>, Vec<&Value>> = BTreeMap::new();
    for span in states["spans"].as_array().into_iter().flatten() {
        let context = span["context"].as_str().map(str::to_owned);
        span_groups.entry(context).or_default().push(span);
    }
    for (context, spans) in &span_groups {
        let base = match context {
            Some(context) => format!("{context} spans"),
            None => "unknown spans".to_string(),
        };
        let mut lanes: Vec<(u64, Vec<(u64, u64)>)> = Vec::new();
        for span in spans {
            let start = span["start"].as_u64().unwrap_or(0);
            let end = span["end"].as_u64().unwrap_or(start);
            let lane = lanes
                .iter()
                .position(|(_, intervals)| !partly_overlaps(start, end, intervals));
            let lane = match lane {
                Some(lane) => lane,
                None => {
                    let tid = next_tid;
                    next_tid += 1;
                    let name = if lanes.is_empty() {
                        base.clone()
                    } else {
                        format!("{base} {}", lanes.len() + 1)
                    };
                    trace_events.push(json!({
                        "name": "thread_name",
                        "ph": "M",
                        "pid": 0,
                        "tid": tid,
                        "args": {"name": name},
                    }));
                    lanes.push((tid, Vec::new()));
                    lanes.len() - 1
                }
            };
            let tid = lanes[lane].0;
            lanes[lane].1.push((start, end));
            trace_events.push(complete_event(
                span["label"].as_str().unwrap_or("span"),
                "span",
                tid,
                start,
                end,
                json!({
                    "context": span["context"],
                    "event": span["event"],
                }),
            ));
        }
    }
    let count = trace_events.len();
    let document = json!({"traceEvents": trace_events});
    fs::write(output_path, serde_json::to_vec_pretty(&document)?)
        .with_context(|| format!("write {}", output_path.display()))?;
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "path": output_path.display().to_string(),
                "events": count,
            }))?
        );
    } else {
        println!("exported {count} events to {}", output_path.display());
    }
    Ok(())
}

fn partly_overlaps(start: u64, end: u64, intervals: &[(u64, u64)]) -> bool {
    intervals.iter().any(|&(other_start, other_end)| {
        (start < other_start && other_start < end && end < other_end)
            || (other_start < start && start < other_end && other_end < end)
    })
}

fn complete_event(
    name: &str,
    category: &str,
    tid: u64,
    start_ns: u64,
    end_ns: u64,
    args: Value,
) -> Value {
    json!({
        "name": name,
        "cat": category,
        "ph": "X",
        "ts": start_ns as f64 / 1000.0,
        "dur": end_ns.saturating_sub(start_ns) as f64 / 1000.0,
        "pid": 0,
        "tid": tid,
        "args": args,
    })
}

fn print_events_text_around(events: &[&Value], first_ns: u64, omitted_after: u64, center: usize) {
    for line in render_events_text(events, first_ns, omitted_after, Some(center)) {
        println!("{line}");
    }
}

fn print_around_with_log(
    log_text: &str,
    events: &[&Value],
    first_ns: u64,
    omitted_after: u64,
    center: usize,
) {
    println!("{log_text}");
    for line in render_events_text_limited(events, first_ns, omitted_after, Some(center), 98) {
        println!("{line}");
    }
}

fn render_events_text(
    events: &[&Value],
    first_ns: u64,
    omitted_after: u64,
    center: Option<usize>,
) -> Vec<String> {
    render_events_text_limited(events, first_ns, omitted_after, center, EVENT_LINES)
}

fn render_events_text_limited(
    events: &[&Value],
    first_ns: u64,
    omitted_after: u64,
    center: Option<usize>,
    cap: usize,
) -> Vec<String> {
    let printed = events.len().min(cap);
    let mut lines = Vec::new();
    if events.len() <= cap {
        for event in events {
            lines.push(event_text_line(first_ns, event));
        }
    } else {
        let start = match center {
            Some(center) if center < events.len() => {
                let mut start = center.saturating_sub(cap / 2);
                if start + cap > events.len() {
                    start = events.len() - cap;
                }
                start
            }
            _ => 0,
        };
        for event in &events[start..start + printed] {
            lines.push(event_text_line(first_ns, event));
        }
    }
    let omitted = omitted_after.saturating_sub(printed as u64);
    if omitted > 0 {
        lines.push(format!("... {omitted} more events omitted"));
    }
    lines
}

fn event_text_line(first_ns: u64, event: &Value) -> String {
    let number = event["event"].as_u64().unwrap_or(0);
    let time = event["time_ns"]
        .as_u64()
        .unwrap_or(0)
        .saturating_sub(first_ns);
    let name = event["name"].as_str().unwrap_or("");
    let fields = event["fields"]
        .as_object()
        .map(|fields| {
            fields
                .iter()
                .map(|(key, value)| {
                    let value = value
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| value.to_string());
                    format!("{key}={value}")
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let prefix = format!("{} event={number} {name}", format_relative_time(time));
    if fields.is_empty() {
        prefix
    } else {
        format!("{prefix} | {fields}")
    }
}

fn format_relative_time(ns: u64) -> String {
    let whole = ns / 1_000_000_000;
    let mut fraction = format!("{:09}", ns % 1_000_000_000);
    while fraction.len() > 6 && fraction.ends_with('0') {
        fraction.pop();
    }
    format!("+{whole}.{fraction}")
}

fn parse_relative_ns(text: &str) -> Result<u64> {
    let text = text.trim();
    let units = [
        ("ns", 1.0),
        ("us", 1_000.0),
        ("ms", 1_000_000.0),
        ("s", 1.0e9),
    ];
    let (number, factor) = units
        .iter()
        .find_map(|(suffix, factor)| text.strip_suffix(*suffix).map(|n| (n, *factor)))
        .ok_or_else(|| {
            anyhow::anyhow!("invalid time {text:?}: use a unit (ns, us, ms or s), for example 75us")
        })?;
    let value: f64 = number
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid time {text:?}"))?;
    if !value.is_finite() || value < 0.0 {
        bail!("invalid time {text:?}: must be a non-negative number");
    }
    Ok((value * factor).round() as u64)
}

fn format_optional_value(value: &Value) -> String {
    if value.is_null() {
        "-".to_string()
    } else {
        value.to_string()
    }
}

fn print_bounded(lines: Vec<String>, noun: &str) {
    const LIMIT: usize = 100;
    if lines.len() <= LIMIT {
        for line in lines {
            println!("{line}");
        }
        return;
    }
    let keep = LIMIT - 1;
    let omitted = lines.len() - keep;
    for line in lines.into_iter().take(keep) {
        println!("{line}");
    }
    println!("... {omitted} more {noun} omitted");
}

fn load_trace(trace_arg: &str, read: &TraceReadArgs) -> Result<LoadedTrace> {
    let path = Path::new(trace_arg);
    if path.is_file() {
        return load_bare_trace(path, read.metadata.as_deref());
    }
    if path.is_dir() {
        let manifest_path = path.join("manifest.json");
        if !manifest_path.is_file() {
            bail!(
                "not a session directory (no manifest.json): {}",
                path.display()
            );
        }
        let mut manifest: Value = serde_json::from_str(
            &fs::read_to_string(&manifest_path)
                .with_context(|| format!("read {}", manifest_path.display()))?,
        )
        .with_context(|| format!("parse {}", manifest_path.display()))?;
        relocate_manifest(&mut manifest, path);
        let id = manifest
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        return load_session_trace(
            &SessionRecord {
                id,
                dir: path.to_path_buf(),
                manifest,
            },
            read.source.as_deref(),
        );
    }
    if trace_arg.ends_with(".ctf") {
        bail!("trace file not found: {}", path.display());
    }
    let dir = resolve_sessions_dir(&read.log_dir)?;
    let session = resolve_session(&dir, trace_arg)?;
    load_session_trace(&session, read.source.as_deref())
}

fn load_bare_trace(path: &Path, metadata: Option<&Path>) -> Result<LoadedTrace> {
    let metadata_path = match metadata {
        Some(path) => path.to_path_buf(),
        None => path.with_extension("metadata"),
    };
    if !metadata_path.is_file() {
        bail!(
            "trace {} has no metadata file {} (pass --metadata FILE)",
            path.display(),
            metadata_path.display()
        );
    }
    let info_path = path.with_extension("trace.json");
    read_trace(path, &metadata_path, &info_path)
}

fn load_session_trace(session: &SessionRecord, source: Option<&str>) -> Result<LoadedTrace> {
    let entries = session
        .manifest
        .get("traces")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if entries.is_empty() {
        bail!("session {} has no traces", session.id);
    }
    let names: Vec<String> = entries
        .iter()
        .filter_map(|entry| entry.get("source").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    let entry = match source {
        Some(source) => entries
            .iter()
            .find(|entry| entry.get("source").and_then(Value::as_str) == Some(source))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "session {} has no trace source {source:?}; sources: {}",
                    session.id,
                    names.join(", ")
                )
            })?,
        None if entries.len() == 1 => &entries[0],
        None => bail!(
            "session {} has {} traces; pass --source NAME ({})",
            session.id,
            entries.len(),
            names.join(", ")
        ),
    };
    let relative = |field: &str| -> Result<PathBuf> {
        let name = entry
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("trace entry is missing {field:?}"))?;
        Ok(session.dir.join(name))
    };
    let ctf = relative("ctf")?;
    let metadata = relative("metadata")?;
    let info = match entry.get("info").and_then(Value::as_str) {
        Some(name) => session.dir.join(name),
        None => ctf.with_extension("trace.json"),
    };
    let source = entry
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut loaded = read_trace(&ctf, &metadata, &info)?;
    loaded.source = source;
    loaded.session = Some(session.clone());
    Ok(loaded)
}

fn print_summary_text(trace: &Trace) {
    let summary = trace.summary();
    let isr_percent = if summary.duration_ns > 0 {
        summary.isr_ns as f64 * 100.0 / summary.duration_ns as f64
    } else {
        0.0
    };
    let mut lines = vec![
        format!("duration: {}", format_time(summary.duration_ns)),
        format!("events: {}", summary.events),
        format!("gaps: {}", summary.gaps),
        format!("drops: {}", summary.drops),
        format!("isr: {} ({isr_percent:.2}%)", format_time(summary.isr_ns)),
    ];
    if summary.gaps > 0 {
        lines.push("warning: trace has a gap; values may be incomplete".to_string());
    }
    lines.push(format!("threads: {}", summary.threads.len()));
    let threads: Vec<(f64, String)> = summary
        .threads
        .iter()
        .map(|(name, times)| {
            (
                times.cpu_percent,
                format!(
                    "  {name}: cpu={:.2}% running={} ready={} blocked={} sleeping={} unknown={}",
                    times.cpu_percent,
                    format_time(times.running_ns),
                    format_time(times.ready_ns),
                    format_time(times.blocked_ns),
                    format_time(times.sleeping_ns),
                    format_time(times.unknown_ns),
                ),
            )
        })
        .collect();

    let mut blocks: Vec<(u64, String)> = Vec::new();
    for name in summary.threads.keys() {
        if let Some(report) = trace.blocked(name) {
            for reason in report.reasons {
                let kind = reason.reason.as_deref().unwrap_or("unknown");
                let holder = reason
                    .holder
                    .as_deref()
                    .map(|holder| format!(" holder={holder}"))
                    .unwrap_or_default();
                blocks.push((
                    reason.max_ns,
                    format!(
                        "  {name}: {kind} {} max={} count={} event={}{holder}",
                        format_time(reason.total_ns),
                        format_time(reason.max_ns),
                        reason.count,
                        reason.max_event
                    ),
                ));
            }
        }
    }

    let spans: Vec<(u64, String)> = trace
        .spans()
        .into_iter()
        .map(|(label, stats)| {
            (
                stats.max_ns,
                format!(
                    "  {label}: count={} p50={} p99={} max={} event={}",
                    stats.count,
                    format_time(stats.p50_ns),
                    format_time(stats.p99_ns),
                    format_time(stats.max_ns),
                    stats.worst.first().copied().unwrap_or(0)
                ),
            )
        })
        .collect();

    for line in summary_text_lines(lines, threads, blocks, spans) {
        println!("{line}");
    }
}

fn summary_text_lines(
    mut lines: Vec<String>,
    mut threads: Vec<(f64, String)>,
    mut blocks: Vec<(u64, String)>,
    mut spans: Vec<(u64, String)>,
) -> Vec<String> {
    const SECTION_LIMIT: usize = 20;
    let mut omitted = 0usize;

    threads.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    let shown = threads.len().min(SECTION_LIMIT);
    omitted += threads.len() - shown;
    lines.extend(threads.into_iter().take(shown).map(|(_, line)| line));

    if !blocks.is_empty() {
        blocks.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let shown = blocks.len().min(SECTION_LIMIT);
        omitted += blocks.len() - shown;
        lines.push("longest blocks:".to_string());
        lines.extend(blocks.into_iter().take(shown).map(|(_, line)| line));
    }

    if !spans.is_empty() {
        spans.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let shown = spans.len().min(SECTION_LIMIT);
        omitted += spans.len() - shown;
        lines.push("longest spans:".to_string());
        lines.extend(spans.into_iter().take(shown).map(|(_, line)| line));
    }

    if omitted > 0 {
        lines.push(format!("... {omitted} more entries omitted"));
    }
    lines
}

fn format_time(ns: u64) -> String {
    if ns >= 1_000_000_000 {
        format!("{:.3}s", ns as f64 / 1_000_000_000.0)
    } else if ns >= 1_000_000 {
        format!("{:.3}ms", ns as f64 / 1_000_000.0)
    } else if ns >= 1_000 {
        format!("{:.3}us", ns as f64 / 1_000.0)
    } else {
        format!("{ns}ns")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_keeps_blocks_and_spans_with_many_threads() {
        let header = vec!["threads: 300".to_string()];
        let threads = (0..300)
            .map(|n| (n as f64, format!("  t{n}: cpu={n:.2}%")))
            .collect();
        let blocks = (0..300)
            .map(|n| (n as u64, format!("  t{n}: mutex max={n}ns")))
            .collect();
        let spans = (0..300)
            .map(|n| (n as u64, format!("  s{n}: count=1 max={n}ns")))
            .collect();
        let lines = summary_text_lines(header, threads, blocks, spans);
        assert!(lines.len() <= 100);
        assert!(lines.iter().any(|line| line == "longest blocks:"));
        assert!(lines.iter().any(|line| line == "longest spans:"));
        assert_eq!(lines.last().unwrap(), "... 840 more entries omitted");
        assert!(lines.iter().any(|line| line.contains("t299")));
        assert!(lines.iter().any(|line| line.contains("s299")));
    }

    #[test]
    fn event_text_prints_seconds_at_trace_resolution() {
        let event = json!({
            "event": 7,
            "time_ns": 70_000u64,
            "name": "thread_switched_in",
            "fields": {}
        });
        assert_eq!(
            event_text_line(0, &event),
            "+0.000070 event=7 thread_switched_in"
        );
        let one_second = json!({
            "event": 8,
            "time_ns": 1_000_000_000u64,
            "name": "tick",
            "fields": {}
        });
        assert_eq!(event_text_line(0, &one_second), "+1.000000 event=8 tick");
        let one_ns = json!({
            "event": 9,
            "time_ns": 1u64,
            "name": "tick",
            "fields": {}
        });
        assert_eq!(event_text_line(0, &one_ns), "+0.000000001 event=9 tick");
    }

    #[test]
    fn events_text_omitted_count_is_not_doubled() {
        let events: Vec<Value> = (0..300)
            .map(|n| json!({"event": n, "time_ns": n * 1_000u64, "name": "e", "fields": {}}))
            .collect();
        let selected: Vec<&Value> = events.iter().collect();
        let lines = render_events_text(&selected, 0, selected.len() as u64, None);
        assert_eq!(lines.len(), 100);
        assert_eq!(lines.last().unwrap(), "... 201 more events omitted");

        let exact: Vec<Value> = (0..100)
            .map(|n| json!({"event": n, "time_ns": n * 1_000u64, "name": "e", "fields": {}}))
            .collect();
        let exact_refs: Vec<&Value> = exact.iter().collect();
        let exact_lines = render_events_text(&exact_refs, 0, exact_refs.len() as u64, None);
        assert_eq!(exact_lines.last().unwrap(), "... 1 more events omitted");
    }

    #[test]
    fn around_text_keeps_target_and_reports_true_omitted_count() {
        let events: Vec<Value> = (0..801)
            .map(|n| json!({"event": n, "time_ns": n * 1_000u64, "name": "e", "fields": {}}))
            .collect();
        let selected: Vec<&Value> = events.iter().collect();
        let lines = render_events_text(&selected, 0, selected.len() as u64, Some(400));
        assert_eq!(lines.len(), 100);
        assert_eq!(lines.last().unwrap(), "... 702 more events omitted");
        assert!(lines.iter().any(|line| line.contains("event=400 ")));

        let tail = render_events_text(&selected, 0, selected.len() as u64, Some(800));
        assert!(tail.iter().any(|line| line.contains("event=800 ")));
    }
}
