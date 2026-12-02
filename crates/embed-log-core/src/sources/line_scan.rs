//! Finds complete raw console lines in a UART byte stream, before any decoding.
//!
//! A line is only considered from its start: the first byte of the stream or the byte
//! after an LF. Binary payload can hold any byte, so a line that holds a control byte
//! (other than CR and TAB) or grows past the limit is given up and passed through; the
//! next LF starts a new candidate. Non-matching bytes are returned in order, so the
//! caller feeds them to its parser unchanged.

use std::time::Duration;

use tokio::time::Instant;

/// The scanner state between reads.
#[derive(Debug)]
pub struct LineScan {
    /// Bytes of the line that has started and is not complete yet.
    pub(crate) pending: Vec<u8>,
    line_start: bool,
    /// When the first byte of `pending` arrived.
    pub(crate) since: Option<Instant>,
}

impl Default for LineScan {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            line_start: true,
            since: None,
        }
    }
}

/// What one read produced.
#[derive(Debug, PartialEq, Eq)]
pub enum Scanned {
    /// No line matched. These bytes go to the parser as they are.
    Passed(Vec<u8>),
    /// A line matched. `passthrough` precedes it, `raw` is the line with its line ending,
    /// `line` is the same without it, and the bytes after it start at `rest` of the read.
    Matched {
        passthrough: Vec<u8>,
        line: String,
        raw: Vec<u8>,
        rest: usize,
    },
}

impl LineScan {
    /// Scan one read. `matches` sees each complete line (without CR/LF) that is valid UTF-8.
    /// The state is reset after a match, so the caller decides what happens to the rest.
    pub fn scan(
        &mut self,
        bytes: &[u8],
        max_line: usize,
        matches: &mut dyn FnMut(&str) -> bool,
    ) -> Scanned {
        let mut passthrough = Vec::new();
        for (index, &byte) in bytes.iter().enumerate() {
            if !self.line_start {
                passthrough.push(byte);
                if byte == b'\n' {
                    self.line_start = true;
                }
                continue;
            }
            self.since.get_or_insert_with(Instant::now);
            self.pending.push(byte);
            if byte == b'\n' {
                let line = std::str::from_utf8(&self.pending)
                    .ok()
                    .map(|s| s.trim_end_matches(['\r', '\n']).to_string());
                if let Some(line) = line.filter(|s| matches(s)) {
                    let raw = std::mem::take(&mut self.pending);
                    *self = Self::default();
                    return Scanned::Matched {
                        passthrough,
                        line,
                        raw,
                        rest: index + 1,
                    };
                }
                passthrough.append(&mut self.pending);
                self.since = None;
            } else if (byte < 0x20 && !matches!(byte, b'\r' | b'\t'))
                || self.pending.len() > max_line
            {
                passthrough.append(&mut self.pending);
                self.since = None;
                self.line_start = false;
            }
        }
        Scanned::Passed(passthrough)
    }

    /// Take the unfinished line back (to feed it to the parser) and start from a line start.
    pub fn flush(&mut self) -> Vec<u8> {
        let pending = std::mem::take(&mut self.pending);
        *self = Self::default();
        pending
    }

    /// The unfinished line has been waiting for its LF for `timeout` or longer.
    pub fn expired(&self, timeout: Duration) -> bool {
        self.since.is_some_and(|start| start.elapsed() >= timeout)
    }

    /// Stop looking at the rest of the current line; the next LF starts a new candidate.
    pub fn give_up(&mut self) {
        self.line_start = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_all(chunks: &[&[u8]], wanted: &str) -> (Vec<u8>, Option<(String, Vec<u8>)>) {
        let mut scan = LineScan::default();
        let mut passed = Vec::new();
        for chunk in chunks {
            match scan.scan(chunk, 64, &mut |line| line == wanted) {
                Scanned::Passed(bytes) => passed.extend(bytes),
                Scanned::Matched {
                    passthrough,
                    line,
                    raw,
                    rest,
                } => {
                    passed.extend(passthrough);
                    assert!(rest <= chunk.len());
                    return (passed, Some((line, raw)));
                }
            }
        }
        (passed, None)
    }

    #[test]
    fn a_line_split_across_reads_matches_and_everything_else_passes_in_order() {
        let (passed, hit) = scan_all(&[b"boot\r\nID", b"-1\r", b"\nafter"], "ID-1");
        assert_eq!(passed, b"boot\r\n");
        assert_eq!(hit, Some(("ID-1".into(), b"ID-1\r\n".to_vec())));
    }

    #[test]
    fn rest_points_just_after_the_line_feed() {
        let mut scan = LineScan::default();
        let read = b"x\nID\nrest";
        let Scanned::Matched { rest, .. } = scan.scan(read, 64, &mut |l| l == "ID") else {
            panic!("no match")
        };
        assert_eq!(&read[rest..], b"rest");
    }

    #[test]
    fn a_marker_must_start_a_line_and_binary_bytes_do_not_hide_the_next_one() {
        // The binary run has no LF, so its tail is not a line start; the CRLF prefix is.
        let (_, hit) = scan_all(&[b"\x01\x02ID-1\n"], "ID-1");
        assert_eq!(hit, None);
        let (_, hit) = scan_all(&[b"\x01\x02\r\nID-1\r\n"], "ID-1");
        assert_eq!(hit.map(|h| h.0), Some("ID-1".into()));
    }

    #[test]
    fn control_bytes_and_overlong_lines_pass_through_unchanged() {
        let mut long = vec![b'a'; 100];
        long.extend(b"\nID\n");
        let mut scan = LineScan::default();
        let Scanned::Matched { passthrough, .. } = scan.scan(&long, 64, &mut |l| l == "ID") else {
            panic!("no match")
        };
        assert_eq!(
            passthrough,
            vec![b'a'; 100]
                .into_iter()
                .chain(*b"\n")
                .collect::<Vec<_>>()
        );
        let (passed, hit) = scan_all(&[b"a\x00b\nID\n"], "ID");
        assert_eq!(passed, b"a\x00b\n");
        assert!(hit.is_some());
    }

    #[test]
    fn flush_returns_the_unfinished_line_and_restarts_at_a_line_start() {
        let mut scan = LineScan::default();
        assert_eq!(
            scan.scan(b"AB", 64, &mut |_| false),
            Scanned::Passed(vec![])
        );
        assert_eq!(scan.flush(), b"AB");
        assert!(scan.since.is_none());
        assert!(matches!(
            scan.scan(b"ID\n", 64, &mut |l| l == "ID"),
            Scanned::Matched { .. }
        ));
    }

    #[test]
    fn an_unfinished_line_expires_and_can_be_given_up() {
        let mut scan = LineScan::default();
        scan.scan(b"AB", 64, &mut |_| false);
        assert!(!scan.expired(Duration::from_secs(60)));
        scan.since = Some(Instant::now() - Duration::from_secs(61));
        assert!(scan.expired(Duration::from_secs(60)));
        let _ = scan.flush();
        scan.give_up();
        // After giving up, the rest of that line passes and the next LF restarts matching.
        let Scanned::Matched { passthrough, .. } = scan.scan(b"ID\nID\n", 64, &mut |l| l == "ID")
        else {
            panic!("no match")
        };
        assert_eq!(passthrough, b"ID\n");
    }
}
