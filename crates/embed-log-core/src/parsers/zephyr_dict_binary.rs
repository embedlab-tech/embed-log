//! Standard Zephyr v3 dictionary binary records, optionally mixed with console text.
//!
//! Uses the same record decoder as the HEX parser. No wire framing is added.
//! Acquisition is heuristic: initial data can be lost, and arbitrary binary
//! console output or corruption cannot be classified without ambiguity.
use super::{
    decode_package, read_uint_sized, take_one_message, Database, DecodeError, LoadState,
    TakeResult, MSG_TYPE_DROPPED, MSG_TYPE_NORMAL,
};
use crate::parsers::traits::StreamParser;
use std::time::Duration;

const INCOMPLETE_RECORD_IDLE_DEADLINE: Duration = Duration::from_secs(5);

// Without a dictionary the pointer and timestamp sizes are unknown, so a record
// is framed for the most common Zephyr target: little-endian, 32-bit pointers
// and timestamps. A target that differs still loses nothing: the offline
// decoder feeds the concatenated bytes to the real parser, which re-acquires.
const ASSUMED_PTR_SIZE: usize = 4;
const ASSUMED_TIMESTAMP_SIZE: usize = 4;
/// Package and hexdump sections of a typical record stay below this. Larger ones are
/// still records (lengths are u16), but are only waited for if the header looks binary.
const ASSUMED_USUAL_SECTION: usize = 2048;

enum AssumedFrame {
    NeedMore,
    Record(usize),
    NotARecord,
    /// Plausible header but an unusually long record that does not look binary: it may be
    /// console text after a stray NUL, or a real record. Carries the declared total length.
    Uncertain(usize),
}

/// Bytes of an unclear record start, kept aside while the same bytes are also shown as text,
/// so a real record is never lost to the guess that it was text.
struct Shadow {
    bytes: Vec<u8>,
    total: usize,
}

/// A record header has several control bytes (zero high bytes of lengths, source and
/// timestamp); console text has none.
fn looks_binary(header: &[u8]) -> bool {
    header
        .iter()
        .filter(|&&b| b < 0x20 && !matches!(b, b'\t' | b'\r' | b'\n' | 0x1b))
        .count()
        >= 3
}

fn assumed_frame(bytes: &[u8]) -> AssumedFrame {
    match bytes[0] {
        MSG_TYPE_DROPPED => {
            if bytes.len() < 3 {
                AssumedFrame::NeedMore
            } else {
                AssumedFrame::Record(3)
            }
        }
        MSG_TYPE_NORMAL => {
            if bytes.len() >= 2 && bytes[1] >> 4 > 4 {
                return AssumedFrame::NotARecord;
            }
            if bytes.len() < 6 {
                return AssumedFrame::NeedMore;
            }
            let package = u16::from_le_bytes([bytes[2], bytes[3]]) as usize;
            let data = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
            if package < 4 + ASSUMED_PTR_SIZE {
                return AssumedFrame::NotARecord;
            }
            // Both lengths are u16, so a real record can be up to ~128 KiB: never refuse
            // one for its size. An unusually long one has to look like a record header
            // before we simply wait for it; otherwise it is unclear and handled as such.
            let word = 6 + ASSUMED_PTR_SIZE + ASSUMED_TIMESTAMP_SIZE;
            if package > ASSUMED_USUAL_SECTION || data > ASSUMED_USUAL_SECTION {
                if bytes.len() < word {
                    return AssumedFrame::NeedMore;
                }
                if !looks_binary(&bytes[1..word]) {
                    return AssumedFrame::Uncertain(word + package + data);
                }
            }
            // The timestamp is 4 or 8 bytes and only the missing dictionary knows which. A
            // package starts with its end-of-args count (at least 2 words), so a smaller
            // byte where the package should begin is the zero upper half of a 64-bit one.
            // shortcut: a 64-bit timestamp whose upper half is not zero looks 32-bit and
            // loses its last 4 bytes; upgrade by taking the width from the firmware.
            if bytes.len() <= word {
                return AssumedFrame::NeedMore;
            }
            let timestamp = if bytes[word] < 2 {
                8
            } else {
                ASSUMED_TIMESTAMP_SIZE
            };
            let total = word - ASSUMED_TIMESTAMP_SIZE + timestamp + package + data;
            if bytes.len() < total {
                AssumedFrame::NeedMore
            } else {
                AssumedFrame::Record(total)
            }
        }
        _ => AssumedFrame::NotARecord,
    }
}

fn raw_line(bytes: &[u8]) -> String {
    use base64::Engine;
    format!(
        "{}{}",
        crate::parsers::RAW_LINE_PREFIX,
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

fn capture_line(bytes: &[u8]) -> String {
    use base64::Engine;
    format!(
        "{}{}",
        crate::parsers::CAPTURE_LINE_PREFIX,
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

fn idle_capture_line(idle_for: Duration) -> String {
    format!(
        "{}{}:{}",
        crate::parsers::CAPTURE_LINE_PREFIX,
        crate::parsers::CAPTURE_IDLE,
        idle_for.as_millis()
    )
}

pub struct ZephyrDictBinaryParser {
    state: LoadState,
    pending: Vec<u8>,
    synchronized: bool,
    skipped: usize,
    reported_load_error: bool,
    console_text: Vec<u8>,
    records: usize,
    shadow: Option<Shadow>,
    capture: bool,
}

impl ZephyrDictBinaryParser {
    pub fn try_new(database_path: &str) -> Result<Self, String> {
        let parser = Self::new(database_path);
        if let LoadState::Failed(err) = &parser.state {
            return Err(err.clone());
        }
        Ok(parser)
    }

    pub fn new(database_path: &str) -> Self {
        Self {
            state: match Database::load(database_path) {
                Ok(db) => LoadState::Ready(db),
                Err(err) => LoadState::Failed(err),
            },
            pending: Vec::new(),
            synchronized: false,
            skipped: 0,
            reported_load_error: false,
            console_text: Vec::new(),
            records: 0,
            shadow: None,
            capture: false,
        }
    }

    /// Write the received bytes to the log as `[dict-capture:v1]` lines (see the constant).
    pub fn with_raw_capture(mut self, capture: bool) -> Self {
        self.capture = capture;
        self
    }

    /// No dictionary: keep console text readable and store every dictionary
    /// record as one Base64 line, so nothing is lost and it can be decoded later.
    fn feed_without_dictionary(&mut self, data: &[u8], lines: &mut Vec<String>) {
        self.pending.extend_from_slice(data);
        let mut shadow = self.shadow.take();
        let mut offset = 0;
        while offset < self.pending.len() {
            let bytes = &self.pending[offset..];
            let byte = bytes[0];
            let mut step = 1;
            // Inside an unclear long record the bytes are only shown as text, not re-framed.
            if shadow.is_none() && (byte == MSG_TYPE_NORMAL || byte == MSG_TYPE_DROPPED) {
                match assumed_frame(bytes) {
                    AssumedFrame::NeedMore => break,
                    AssumedFrame::Record(len) => {
                        flush_binary_console(&mut self.console_text, lines);
                        lines.push(raw_line(&bytes[..len]));
                        step = len;
                    }
                    AssumedFrame::Uncertain(total) => {
                        if shadow.is_none() {
                            shadow = Some(Shadow {
                                bytes: Vec::new(),
                                total,
                            });
                        }
                    }
                    // A stray NUL/SOH in console output: dropped, as it always was.
                    AssumedFrame::NotARecord => {}
                }
            } else if byte >= 0x20 || matches!(byte, b'\t' | b'\r' | b'\n' | 0x1b) {
                push_binary_console(&mut self.console_text, byte, lines);
            }
            if let Some(unclear) = shadow.as_mut() {
                unclear.bytes.extend_from_slice(&bytes[..step]);
                if unclear.bytes.len() >= unclear.total {
                    // The declared length has arrived: keep those bytes too, whatever they
                    // were shown as.
                    flush_binary_console(&mut self.console_text, lines);
                    lines.push(raw_line(&unclear.bytes[..unclear.total]));
                    shadow = None;
                }
            }
            offset += step;
        }
        self.shadow = shadow;
        self.pending.drain(..offset);
    }

    fn consume(&mut self, lines: &mut Vec<String>, expired: bool) {
        let LoadState::Ready(db) = &self.state else {
            return;
        };
        let mut offset = 0;
        while offset < self.pending.len() {
            let bytes = &self.pending[offset..];
            // Console text can occur at EVERY record boundary. Keep the
            // acquired dictionary confidence across text, including ANSI/UTF-8.
            // Never scan for text inside a validated self-length-prefixed record.
            if bytes[0] != MSG_TYPE_NORMAL && bytes[0] != MSG_TYPE_DROPPED {
                if bytes[0] >= 0x20 || matches!(bytes[0], b'\t' | b'\r' | b'\n' | 0x1b) {
                    push_binary_console(&mut self.console_text, bytes[0], lines);
                } else {
                    self.skipped += 1;
                }
                offset += 1;
                continue;
            }
            // A standalone three-byte dropped-message record is ambiguous on
            // initial attachment. Acquire with a complete normal record first.
            if bytes[0] == MSG_TYPE_DROPPED && !self.synchronized {
                offset += 1;
                self.skipped += 1;
                continue;
            }
            if bytes[0] == MSG_TYPE_NORMAL {
                if bytes.len() < 2 {
                    if !expired {
                        break;
                    }
                    offset += 1;
                    self.skipped += 1;
                    continue;
                }
                let level = if db.little_endian {
                    bytes[1] >> 4
                } else {
                    bytes[1] & 15
                };
                if level > 4 {
                    offset += 1;
                    self.skipped += 1;
                    continue;
                }
                let prefix = 6 + db.ptr_size();
                if bytes.len() < prefix {
                    if !expired {
                        break;
                    }
                    offset += 1;
                    self.skipped += 1;
                    continue;
                }
                let pkg_len = read_uint_sized(&bytes[2..4], db.little_endian, 2).unwrap();
                let source =
                    read_uint_sized(&bytes[6..prefix], db.little_endian, db.ptr_size()).unwrap();
                let known = db.log_instances.contains_key(&source.to_string());
                // LOG_RAW uses a null source and a dictionary/package format.
                // Accept it after acquisition, not as an initial noise oracle.
                let raw = self.synchronized && level == 0 && source == 0;
                if pkg_len < (4 + db.ptr_size()) as u64 || (!known && !raw) {
                    offset += 1;
                    self.skipped += 1;
                    continue;
                }
            }
            match take_one_message(bytes, db) {
                TakeResult::NeedMore => {
                    // During acquisition a bogus length from a different ELF
                    // must not mask a later complete, known record. Never scan
                    // inside an acquired record: its hexdump can contain one.
                    if !self.synchronized && !known_package(bytes, db) {
                        if let Some(next) = (1..bytes.len()).find(|&i| {
                            known_normal_record(&bytes[i..], db)
                                && matches!(
                                    take_one_message(&bytes[i..], db),
                                    TakeResult::Consumed { .. }
                                )
                        }) {
                            offset += next;
                            self.skipped += next;
                            continue;
                        }
                    }
                    if !expired {
                        break;
                    }
                    offset += 1;
                    self.skipped += 1;
                }
                TakeResult::Consumed { len, mut output } => {
                    self.records += 1;
                    flush_binary_console(&mut self.console_text, lines);
                    if self.skipped != 0 {
                        lines.push(format!(
                            "[zephyr-dict: skipped {} bytes while acquiring stream]",
                            self.skipped
                        ));
                        self.skipped = 0;
                    }
                    self.synchronized = true;
                    offset += len;
                    lines.append(&mut output);
                }
                TakeResult::Stop => {
                    if self.synchronized {
                        lines.push("[zephyr-dict: invalid record; synchronization lost]".into());
                    }
                    self.synchronized = false;
                    offset += 1;
                    self.skipped += 1;
                }
            }
        }
        self.pending.drain(..offset);
    }
}

impl StreamParser for ZephyrDictBinaryParser {
    fn decoded_records(&self) -> usize {
        self.records
    }

    fn feed(&mut self, data: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        if let LoadState::Failed(err) = &self.state {
            if !self.reported_load_error {
                self.reported_load_error = true;
                lines.push(format!(
                    "[zephyr-dict: database not loaded ({err}); dictionary decoding disabled, preserving console text]"
                ));
            }
            // Without a dictionary the record width is a guess (timestamp 4 or 8 bytes) and a
            // wrong guess loses bytes from the per-record lines, so keep the bytes too,
            // whatever raw_capture says. The offline decoder replays these, not the records.
            // Each piece goes out with the lines found in it, as with a dictionary, so the
            // decoder pairs capture and live lines piece by piece.
            for chunk in data.chunks(4096) {
                lines.push(capture_line(chunk));
                self.feed_without_dictionary(chunk, &mut lines);
            }
            return lines;
        }
        for chunk in data.chunks(4096) {
            if self.capture {
                lines.push(capture_line(chunk));
            }
            self.pending.extend_from_slice(chunk);
            self.consume(&mut lines, false);
            // Wire length fields are u16; even a maximum-sized record is less
            // than 132 KiB. Bound memory independently of UART read sizes.
            if self.pending.len() > 256 * 1024 {
                self.pending.clear();
                self.synchronized = false;
                lines.push("[zephyr-dict: buffer limit exceeded; synchronization lost]".into());
            }
        }
        lines
    }

    fn on_idle(&mut self, idle_for: Duration) -> Vec<String> {
        let mut lines = Vec::new();
        if matches!(self.state, LoadState::Failed(_)) {
            // A record that stalls is stored as it is, so the offline decoder sees every byte.
            let abandons = idle_for >= INCOMPLETE_RECORD_IDLE_DEADLINE
                && (self.shadow.is_some() || !self.pending.is_empty());
            if idle_for >= INCOMPLETE_RECORD_IDLE_DEADLINE {
                // Bytes kept aside for an unclear long record are stored too: a real record
                // that arrived after stray text would otherwise be lost with the session.
                if let Some(unclear) = self.shadow.take() {
                    flush_binary_console(&mut self.console_text, &mut lines);
                    lines.push(raw_line(&unclear.bytes));
                }
                if !self.pending.is_empty() {
                    flush_binary_console(&mut self.console_text, &mut lines);
                    lines.push(raw_line(&self.pending));
                    self.pending.clear();
                }
            }
            flush_binary_console(&mut self.console_text, &mut lines);
            if abandons || !lines.is_empty() {
                lines.insert(0, idle_capture_line(idle_for));
            }
            return lines;
        }
        // shortcut: valid data delayed beyond 5 s can be lost; only explicit
        // framing/reset signals could make bounded recovery lossless.
        if idle_for >= INCOMPLETE_RECORD_IDLE_DEADLINE && !self.pending.is_empty() {
            self.synchronized = false;
            lines.push(
                "[zephyr-dict: incomplete record abandoned after 5 s idle; synchronization lost; valid delayed data may be lost]".into(),
            );
            self.consume(&mut lines, true);
        }
        flush_binary_console(&mut self.console_text, &mut lines);
        if self.skipped != 0 {
            lines.push(format!(
                "[zephyr-dict: skipped {} bytes while acquiring stream]",
                self.skipped
            ));
            self.skipped = 0;
        }
        // A short idle that released text matters too: without it a replay would join
        // "left" and "right" that the live decoder printed as two lines.
        if self.capture && !lines.is_empty() {
            lines.insert(0, idle_capture_line(idle_for));
        }
        lines
    }
}

/// A validated package establishes a payload boundary even on the first
/// record. Do not mistake an entire nested record in its hexdump for recovery.
fn known_package(bytes: &[u8], db: &Database) -> bool {
    let start = 6 + db.ptr_size() + if db.timestamp_64bit { 8 } else { 4 };
    if bytes.len() < start {
        return false;
    }
    let len = read_uint_sized(&bytes[2..4], db.little_endian, 2).unwrap() as usize;
    bytes
        .get(start..start + len)
        .is_some_and(|pkg| !matches!(decode_package(pkg, db), Err(DecodeError::Structure(_))))
}

/// Restrict acquisition lookahead to ordinary records from this database.
/// LOG_RAW/drop markers are too weak to distinguish from arbitrary payload.
fn known_normal_record(bytes: &[u8], db: &Database) -> bool {
    let prefix = 6 + db.ptr_size();
    if bytes.len() < prefix || bytes[0] != MSG_TYPE_NORMAL {
        return false;
    }
    let level = if db.little_endian {
        bytes[1] >> 4
    } else {
        bytes[1] & 15
    };
    if !(1..=4).contains(&level) {
        return false;
    }
    let source = read_uint_sized(&bytes[6..prefix], db.little_endian, db.ptr_size()).unwrap();
    db.log_instances.contains_key(&source.to_string())
}

fn flush_binary_console(text: &mut Vec<u8>, lines: &mut Vec<String>) {
    if !text.is_empty() {
        let line = crate::parsers::console_text(text);
        let line = line.trim_end_matches('\r');
        if !line.is_empty() {
            lines.push(line.to_owned());
        }
        text.clear();
    }
}

fn push_binary_console(text: &mut Vec<u8>, byte: u8, lines: &mut Vec<String>) {
    if byte == b'\n' {
        flush_binary_console(text, lines);
    } else {
        text.push(byte);
        if text.len() >= 64 * 1024 {
            flush_binary_console(text, lines);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ZephyrDictParser;
    use super::*;
    use std::io::Write;
    /// Build a minimal version-3 database.json with the given string
    /// mappings (address -> string) and one log source named "app".
    fn write_test_db(dir: &std::path::Path, string_mappings: &[(u64, &str)]) -> String {
        let mappings: serde_json::Map<String, serde_json::Value> = string_mappings
            .iter()
            .map(|(addr, s)| (addr.to_string(), serde_json::json!(s)))
            .collect();
        let db = serde_json::json!({
            "version": 3,
            "target": { "bits": 32, "little_endianness": true },
            "arch": "arm",
            "kconfigs": {},
            "log_subsys": { "log_instances": { "1": { "source_id": 1, "name": "app", "level": 4, "addr": 0 } } },
            "string_mappings": mappings,
            "sections": {},
        });
        let path = dir.join("database.json");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(serde_json::to_string(&db).unwrap().as_bytes())
            .unwrap();
        path.display().to_string()
    }

    /// Lines of a parser without a dictionary, minus the byte-capture lines it always adds.
    fn feed_plain(parser: &mut ZephyrDictBinaryParser, data: &[u8]) -> Vec<String> {
        drop_capture(parser.feed(data))
    }

    fn idle_plain(parser: &mut ZephyrDictBinaryParser, idle: Duration) -> Vec<String> {
        drop_capture(parser.on_idle(idle))
    }

    fn drop_capture(lines: Vec<String>) -> Vec<String> {
        lines
            .into_iter()
            .filter(|l| !l.starts_with(crate::parsers::CAPTURE_LINE_PREFIX))
            .collect()
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("embed-log-zephyr-dict-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Encode one v3 NORMAL message: fmt string + args resolved via static
    /// string_mappings (no inline string table needed).
    fn encode_normal_message(
        level: u8,
        source_id: u32,
        timestamp: u32,
        fmt_str_ptr: u32,
        arg_bytes: &[u8],
        extra_data: &[u8],
    ) -> Vec<u8> {
        // domain=0, level in bits 4..7 (little-endian layout)
        let domain_lvl = (level << 4) & 0xF0;

        // package = [end_of_args_units, num_packed(0), num_ro(0), num_rw(0),
        //            fmt_str_ptr(ptr_size), ...args...]
        let hdr_len = 4 + 4; // 32-bit ptr
        let arg_list_len = arg_bytes.len();
        let end_of_args_abs = hdr_len + arg_list_len;
        assert_eq!(end_of_args_abs % 4, 0, "test arg list must be int-aligned");
        let end_of_args_units = (end_of_args_abs / 4) as u8;

        let mut package = vec![
            end_of_args_units,
            0, // num_packed_strings
            0, // num_ro_str_indexes
            0, // num_rw_str_indexes
        ];
        package.extend_from_slice(&fmt_str_ptr.to_le_bytes());
        package.extend_from_slice(arg_bytes);
        // no inline string table needed since strings are statically resolved

        let pkg_len = package.len() as u16;
        let data_len = extra_data.len() as u16;

        let mut msg = Vec::new();
        msg.push(MSG_TYPE_NORMAL);
        msg.push(domain_lvl);
        msg.extend_from_slice(&pkg_len.to_le_bytes());
        msg.extend_from_slice(&data_len.to_le_bytes());
        msg.extend_from_slice(&source_id.to_le_bytes()); // 32-bit source ptr
        msg.extend_from_slice(&timestamp.to_le_bytes()); // 32-bit timestamp
        msg.extend_from_slice(&package);
        msg.extend_from_slice(extra_data);
        msg
    }

    fn feed_hex(parser: &mut ZephyrDictParser, message: &[u8]) -> Vec<String> {
        let hex: String = message.iter().map(|byte| format!("{byte:02x}")).collect();
        parser.feed(format!("##ZLOGV1##{hex}\n").as_bytes())
    }

    #[test]
    fn factory_selects_binary_and_hex_without_auto_detection() {
        let dir = temp_dir("dictionary-factory");
        let db = write_test_db(&dir, &[(0x1000, "factory ok\n")]);
        let binary = encode_normal_message(3, 1, 12, 0x1000, &[], &[]);
        let hex = format!(
            "##ZLOGV1##{}\n",
            binary
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        for (name, bytes) in [
            ("zephyr-dict", binary.as_slice()),
            ("zephyr-dict-hex", hex.as_bytes()),
        ] {
            let config = crate::config::models::ParserConfig {
                parser_type: name.into(),
                database: Some(db.clone().into()),
                ..Default::default()
            };
            let mut parser = crate::parsers::create_parser(&config);
            assert!(
                parser
                    .feed(bytes)
                    .iter()
                    .any(|line| line.contains("app: factory ok")),
                "{name}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn binary_console_preserves_text_and_raw_records_for_every_chunk() {
        let dir = temp_dir("bin-console-chunks");
        let db = write_test_db(&dir, &[(0x1000, "boot ok\n"), (0x2000, "raw ok\n")]);
        let normal = encode_normal_message(3, 1, 12, 0x1000, &[], &(0..=255).collect::<Vec<u8>>());
        let raw = encode_normal_message(0, 0, 13, 0x2000, &[], &[]);
        let mut hex_wire = normal.clone();
        hex_wire.extend(&raw);
        hex_wire.extend([1, 3, 0]);
        let mut hex = ZephyrDictParser::new(&db);
        let reference = hex.feed(
            format!(
                "##ZLOGV1##{}\n",
                hex_wire
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            )
            .as_bytes(),
        );
        let mut wire = b"deadbeef\r\n\x1b[1;1f012345\r\n".to_vec();
        wire.extend(&normal);
        wire.extend(b"device> ");
        wire.extend(&raw);
        wire.extend(b"za\xc5\xbc\xc3\xb3\xc5\x82\xc4\x87\r\n");
        wire.extend([1, 3, 0]);
        let split = reference.len() - 2; // raw log and dropped-message notification
        let mut expected = vec!["deadbeef".to_string(), "\x1b[1;1f012345".into()];
        expected.extend_from_slice(&reference[..split]);
        expected.push("device> ".into());
        expected.push(reference[split].clone());
        expected.push("zażółć".into());
        expected.push(reference[split + 1].clone());
        for size in 1..=wire.len() {
            let mut parser = ZephyrDictBinaryParser::new(&db);
            let got: Vec<_> = wire.chunks(size).flat_map(|c| parser.feed(c)).collect();
            assert_eq!(got, expected, "chunk {size}");
        }
    }

    #[test]
    fn binary_console_reacquires_after_mid_record_attachment() {
        let dir = temp_dir("bin-console-attach");
        let db = write_test_db(&dir, &[(0x1000, "recovered\n")]);
        let normal = encode_normal_message(3, 1, 12, 0x1000, &[], &[]);
        for offset in 1..normal.len() {
            let mut wire = normal[offset..].to_vec();
            wire.extend(b"help\r\n");
            wire.extend(&normal);
            wire.extend(b"deadbeef\n");
            let mut parser = ZephyrDictBinaryParser::new(&db);
            let got: Vec<_> = wire.chunks(1).flat_map(|c| parser.feed(c)).collect();
            assert!(
                got.iter().any(|l| l.contains("<inf> app: recovered")),
                "offset {offset}: {got:?}"
            );
            assert!(got.iter().any(|l| l == "deadbeef"));
        }
    }

    #[test]
    fn binary_matches_hex_for_every_chunk_size() {
        let dir = temp_dir("binary-equivalence");
        let db = write_test_db(&dir, &[(0x1000, "count=%d\n"), (0x2000, "payload\n")]);
        let mut bytes = encode_normal_message(3, 1, 42, 0x1000, &(-7i32).to_le_bytes(), &[]);
        bytes.extend([MSG_TYPE_DROPPED, 5, 0]);
        bytes.extend(encode_normal_message(
            4,
            1,
            43,
            0x2000,
            &[],
            &[0, 10, 13, 27, 255],
        ));
        let expected = feed_hex(&mut ZephyrDictParser::new(&db), &bytes);
        assert!(expected.iter().any(|line| line.contains("count=-7")));
        assert!(expected
            .iter()
            .any(|line| line.contains("5 messages dropped")));
        for size in 1..=bytes.len() {
            let mut parser = ZephyrDictBinaryParser::new(&db);
            let got: Vec<_> = bytes
                .chunks(size)
                .flat_map(|part| parser.feed(part))
                .collect();
            assert_eq!(got, expected, "chunk size {size}");
            assert!(parser.pending.is_empty());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn binary_skips_boot_noise_without_inventing_drop_counts() {
        let dir = temp_dir("binary-boot");
        let db = write_test_db(&dir, &[(0x1000, "boot")]);
        let mut parser = ZephyrDictBinaryParser::new(&db);
        let mut bytes = vec![1, 0x23, 0x45, 0xff, b'\n'];
        bytes.extend(encode_normal_message(3, 1, 1, 0x1000, &[], &[]));
        let lines = parser.feed(&bytes);
        // In mixed mode printable boot bytes are retained as console text,
        // not counted as silently discarded binary input.
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "#E\u{fffd}");
        assert!(lines[1].contains("skipped 1 bytes"));
        assert!(lines[2].contains("app: boot"));
        assert!(!lines.iter().any(|s| s.contains("messages dropped")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn binary_reports_corruption_and_reacquires_a_known_record() {
        let dir = temp_dir("binary-corrupt");
        let db = write_test_db(&dir, &[(0x1000, "ok")]);
        let bytes = encode_normal_message(3, 1, 1, 0x1000, &[], &[]);
        let mut parser = ZephyrDictBinaryParser::new(&db);
        assert_eq!(parser.feed(&bytes).len(), 1);
        // A valid-looking header but an out-of-bounds cbprintf argument
        // list is detectable corruption. Arbitrary text bytes alone are not.
        let mut damaged = bytes.clone();
        damaged[14] = 0xff;
        damaged.extend(&bytes);
        let lines = parser.feed(&damaged);
        assert!(lines.iter().any(|s| s.contains("synchronization lost")));
        assert!(lines.last().unwrap().contains("app: ok"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn binary_missing_dictionary_reports_once_and_junk_is_bounded() {
        let mut failed = ZephyrDictBinaryParser::new("/nonexistent/binary-dictionary.json");
        assert_eq!(feed_plain(&mut failed, &[0, 0, 0]).len(), 1);
        assert!(feed_plain(&mut failed, &[0, 0]).is_empty());
        assert_eq!(
            feed_plain(&mut failed, b"shell ready\r\n"),
            vec!["shell ready"]
        );
        assert!(feed_plain(&mut failed, b"uart:~$ ").is_empty());
        assert_eq!(
            idle_plain(&mut failed, Duration::from_secs(1)),
            vec!["uart:~$ "]
        );
        assert!(idle_plain(&mut failed, Duration::from_secs(2)).is_empty());
        feed_plain(&mut failed, &vec![b'x'; 1024 * 1024]);
        assert!(failed.console_text.len() < 64 * 1024);
        let dir = temp_dir("binary-bound");
        let db = write_test_db(&dir, &[(0x1000, "ok")]);
        let mut parser = ZephyrDictBinaryParser::new(&db);
        parser.feed(&vec![0xff; 1024 * 1024]);
        assert!(parser.pending.len() < 256 * 1024);
        assert!(parser.console_text.len() < 64 * 1024);
        let msg = encode_normal_message(3, 1, 1, 0x1000, &[], &[]);
        assert!(parser.feed(&msg).last().unwrap().contains("app: ok"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn raw_payload(line: &str) -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(line.strip_prefix(crate::parsers::RAW_LINE_PREFIX).unwrap())
            .unwrap()
    }

    #[test]
    fn without_a_dictionary_records_become_base64_lines_and_console_text_stays_readable() {
        let record = encode_normal_message(3, 1, 7, 0x1000, &[], &[]);
        let mut stream = b"shell ready\r\n".to_vec();
        stream.extend(&record);
        stream.extend(b"tail\r\n");
        let mut failed = ZephyrDictBinaryParser::new("/nonexistent/binary-dictionary.json");
        let lines = feed_plain(&mut failed, &stream);
        assert!(lines[0].contains("database not loaded"));
        assert_eq!(lines[1], "shell ready");
        assert!(lines[2].starts_with(crate::parsers::RAW_LINE_PREFIX));
        assert_eq!(
            raw_payload(&lines[2]),
            record,
            "every byte of the record is kept"
        );
        assert_eq!(lines[3], "tail");
        assert_eq!(lines.len(), 4);
        assert!(
            lines.iter().all(|line| line.is_ascii()),
            "only printable ASCII"
        );

        // The same stream in arbitrary pieces gives the same lines.
        let mut piecewise = ZephyrDictBinaryParser::new("/nonexistent/binary-dictionary.json");
        let mut again = Vec::new();
        for byte in &stream {
            again.extend(feed_plain(&mut piecewise, &[*byte]));
        }
        assert_eq!(again, lines);

        // A record that stalls is stored as it is after the idle deadline.
        let mut stalled = ZephyrDictBinaryParser::new("/nonexistent/binary-dictionary.json");
        feed_plain(&mut stalled, &record[..9]);
        let flushed = idle_plain(&mut stalled, INCOMPLETE_RECORD_IDLE_DEADLINE);
        assert_eq!(flushed.len(), 1);
        assert_eq!(raw_payload(&flushed[0]), &record[..9]);
        assert!(idle_plain(&mut stalled, INCOMPLETE_RECORD_IDLE_DEADLINE).is_empty());
    }

    /// What the session `.log` holds: every parser line under one timestamp prefix.
    fn log_of(lines: &[String]) -> String {
        lines.iter().map(|l| format!("[T] {l}\n")).collect()
    }

    #[test]
    fn raw_capture_replays_exactly_what_the_live_decoder_saw() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("raw-capture");
        let db = write_test_db(&dir, &[(0x1000, "hello"), (0x2000, "world")]);
        // Boot noise, a record whose declared length never arrives (the decoder waits for
        // it), more records, and finally silence: the idle abandon is part of what happened.
        let mut stream = vec![0u8];
        stream.extend(b"boot\r\n");
        let mut stalled = encode_normal_message(3, 1, 9, 0x1000, &[], &[]);
        stalled[4] = 0x60;
        stalled[5] = 0xEA;
        stream.extend(&stalled);
        for n in 1..=3u32 {
            stream.extend(encode_normal_message(3, 1, n, 0x2000, &[], &[]));
            stream.extend(format!("console {n}\r\n").as_bytes());
        }

        let mut live = ZephyrDictBinaryParser::new(&db).with_raw_capture(true);
        let mut lines = Vec::new();
        for piece in stream.chunks(7) {
            lines.extend(live.feed(piece));
        }
        lines.extend(live.on_idle(INCOMPLETE_RECORD_IDLE_DEADLINE));
        let live_text: Vec<&String> = lines
            .iter()
            .filter(|l| !l.starts_with(crate::parsers::CAPTURE_LINE_PREFIX))
            .collect();
        assert!(
            lines
                .iter()
                .any(|l| l == &format!("{}@idle:5000", crate::parsers::CAPTURE_LINE_PREFIX)),
            "the idle abandon is recorded"
        );
        assert!(
            live_text.iter().any(|l| l.contains("abandoned")),
            "the stream really stalled: {live_text:?}"
        );

        let (decoded, report) =
            decode_log_with_database(&log_of(&lines), "zephyr-dict", &db).unwrap();
        let replayed: Vec<&str> = decoded
            .lines()
            .map(|l| l.strip_prefix("[T] ").unwrap())
            .collect();
        assert_eq!(
            replayed,
            live_text.iter().map(|l| l.as_str()).collect::<Vec<_>>(),
            "replaying the capture gives the live output, once"
        );
        assert_eq!(report.raw_bytes, stream.len());
        assert_eq!(report.dropped_live_lines, live_text.len());

        // Off by default: no capture lines at all.
        let mut plain = ZephyrDictBinaryParser::new(&db);
        assert!(!plain
            .feed(&stream)
            .iter()
            .any(|l| l.starts_with(crate::parsers::CAPTURE_LINE_PREFIX)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn raw_capture_replay_keeps_short_idle_boundaries() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("raw-capture-short-idle");
        let db = write_test_db(&dir, &[(0x1000, "hello")]);
        let mut live = ZephyrDictBinaryParser::new(&db).with_raw_capture(true);
        let mut lines = live.feed(&encode_normal_message(3, 1, 1, 0x1000, &[], &[]));
        lines.extend(live.feed(b"left"));
        lines.extend(live.on_idle(Duration::from_secs(1)));
        lines.extend(live.feed(b"right\n"));
        let (decoded, _) = decode_log_with_database(&log_of(&lines), "zephyr-dict", &db).unwrap();
        let out: Vec<&str> = decoded.lines().collect();
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(
            out[1].ends_with("left") && out[2].ends_with("right"),
            "{out:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn raw_capture_decode_keeps_lines_it_cannot_replay() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("raw-capture-foreign-lines");
        let db = write_test_db(&dir, &[(0x1000, "hello")]);
        let record = encode_normal_message(3, 1, 1, 0x1000, &[], &[]);
        let mut live = ZephyrDictBinaryParser::new(&db).with_raw_capture(true);
        let mut lines = vec!["Boot OK".to_string()];
        lines.extend(live.feed(&record));
        lines.push("[TX::UI] ping".into());
        // The same text sent as TX must not be mistaken for the live copy of an RX line.
        lines.extend(live.feed(b"right\n"));
        lines.insert(lines.len() - 1, "[TX::UI] right".into());
        lines.push("mentions [dict-capture:v1] in text".into());
        let (decoded, report) =
            decode_log_with_database(&log_of(&lines), "zephyr-dict", &db).unwrap();
        let out: Vec<&str> = decoded.lines().collect();
        assert_eq!(out.len(), 6, "{out:?}");
        assert!(out[0].ends_with("Boot OK") && out[1].ends_with("app: hello"));
        assert!(out[2].ends_with("[TX::UI] ping") && out[5].ends_with("in text"));
        assert_eq!(
            out.iter().filter(|l| l.ends_with("[TX::UI] right")).count(),
            1
        );
        assert_eq!(out.iter().filter(|l| l.ends_with("] right")).count(), 2);
        assert_eq!(report.dropped_live_lines, 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn raw_payloads(lines: &[String], prefix: &str) -> Vec<u8> {
        use base64::Engine;
        lines
            .iter()
            .filter_map(|l| l.strip_prefix(prefix))
            .flat_map(|b| base64::engine::general_purpose::STANDARD.decode(b).unwrap())
            .collect()
    }

    /// A record whose timestamp is 64-bit: four more zero bytes where the package starts.
    fn record_64bit_timestamp(upper: u8) -> Vec<u8> {
        let mut record = encode_normal_message(
            3,
            1,
            7,
            0x1000,
            &[],
            &[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 1, 2],
        );
        for _ in 0..4 {
            record.insert(14, upper);
        }
        record
    }

    #[test]
    fn no_dictionary_keeps_every_byte_of_a_64bit_timestamp_record() {
        let record = record_64bit_timestamp(0);
        let mut parser = ZephyrDictBinaryParser::new("/nonexistent/db.json");
        let lines = parser.feed(&record);
        assert_eq!(
            raw_payloads(&lines, crate::parsers::RAW_LINE_PREFIX),
            record
        );
    }

    #[test]
    fn no_dictionary_keeps_every_byte_even_when_the_timestamp_width_is_misjudged() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("no-dictionary-64bit");
        let db = db_64bit_timestamp(&dir);
        // A non-zero upper half hides the 64-bit width from the guess; the capture lines
        // still hold every byte, so the log decodes with the dictionary afterwards.
        let record = record_64bit_timestamp(7);
        let mut stream = b"boot\r\n".to_vec();
        stream.extend(&record);
        stream.extend(b"tail\r\n");
        let mut parser = ZephyrDictBinaryParser::new("/nonexistent/db.json");
        let mut lines = Vec::new();
        for piece in stream.chunks(5) {
            lines.extend(parser.feed(piece));
        }
        assert_eq!(
            raw_payloads(&lines, crate::parsers::CAPTURE_LINE_PREFIX),
            stream
        );
        let (decoded, report) =
            decode_log_with_database(&log_of(&lines), "zephyr-dict", &db).unwrap();
        assert_eq!(report.records, 1, "{decoded}");
        assert!(decoded.contains("app: hello"), "{decoded}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_capture_line_without_a_timestamp_prefix_is_still_replayed() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("capture-no-prefix");
        let db = write_test_db(&dir, &[(0x1000, "hello")]);
        let mut live = ZephyrDictBinaryParser::new(&db).with_raw_capture(true);
        let lines = live.feed(&encode_normal_message(3, 1, 1, 0x1000, &[], &[]));
        for log in [lines.join("\n") + "\n", log_of(&lines)] {
            let (decoded, report) = decode_log_with_database(&log, "zephyr-dict", &db).unwrap();
            assert_eq!(report.records, 1, "{log}");
            assert!(decoded.contains("app: hello"), "{decoded}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn db_64bit_timestamp(dir: &std::path::Path) -> String {
        let db = write_test_db(dir, &[(0x1000, "hello")]);
        let json = std::fs::read_to_string(&db).unwrap();
        let patched = json.replace(
            "\"kconfigs\":{}",
            "\"kconfigs\":{\"CONFIG_LOG_TIMESTAMP_64BIT\":\"y\"}",
        );
        assert_ne!(json, patched);
        std::fs::write(&db, patched).unwrap();
        db
    }

    /// The text of every output line, timestamp prefix removed, in order.
    fn texts(decoded: &str) -> Vec<&str> {
        decoded
            .lines()
            .map(|l| l.strip_prefix("[T] ").unwrap_or(l))
            .collect()
    }

    #[test]
    fn a_misframed_live_text_line_is_not_kept_next_to_the_replayed_record() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("misframed-live-text");
        let db = db_64bit_timestamp(&dir);
        // The record ends in printable bytes and a non-zero upper timestamp half hides its
        // width, so the live no-dictionary parser showed "ABCDready" as console text.
        let mut record = encode_normal_message(3, 1, 7, 0x1000, &[], b"ABCD");
        for _ in 0..4 {
            record.insert(14, 7);
        }
        let mut stream = record;
        stream.extend(b"ready\r\n");
        let lines = ZephyrDictBinaryParser::new("/nonexistent/db.json").feed(&stream);
        assert!(lines.iter().any(|l| l == "ABCDready"), "{lines:?}");
        let (decoded, _) = decode_log_with_database(&log_of(&lines), "zephyr-dict", &db).unwrap();
        let out = texts(&decoded);
        assert_eq!(out.len(), 4, "{out:?}");
        assert!(out[0].contains("database not loaded"));
        assert!(out[1].ends_with("<inf> app: hello"), "{out:?}");
        assert!(out[2].ends_with("|ABCD"), "{out:?}");
        assert_eq!(out[3], "ready");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_line_shared_by_both_parsers_does_not_decode_the_record_twice() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("shared-line");
        let db = write_test_db(&dir, &[(0x1000, "hello")]);
        // One read: console text, a record, console text.
        let mut stream = b"boot\r\n".to_vec();
        stream.extend(encode_normal_message(3, 1, 1, 0x1000, &[], &[1, 2, 3, 4]));
        stream.extend(b"ready\r\n");
        let expected = ZephyrDictBinaryParser::new(&db).feed(&stream);
        assert_eq!(expected.len(), 4, "{expected:?}");

        let lines = ZephyrDictBinaryParser::new("/nonexistent/db.json").feed(&stream);
        let (decoded, report) =
            decode_log_with_database(&log_of(&lines), "zephyr-dict", &db).unwrap();
        assert_eq!(report.records, 1, "{decoded}");
        let out: Vec<&str> = texts(&decoded)
            .into_iter()
            .filter(|l| !l.contains("database not loaded"))
            .collect();
        assert_eq!(out, expected.iter().map(String::as_str).collect::<Vec<_>>());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_read_over_the_chunk_size_without_a_dictionary_decodes_the_record_once() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("read-over-chunk");
        let db = write_test_db(&dir, &[(0x1000, "hello")]);
        // One 4103-byte read (UDP sources deliver these): the record straddles the 4096 mark.
        let mut stream = vec![b'x'; 4090];
        stream.extend(b"\r\n");
        stream.extend(encode_normal_message(3, 1, 1, 0x1000, &[], &[1, 2, 3, 4]));
        stream.extend(b"ready\r\n");
        assert!(stream.len() > 4096);
        let expected = ZephyrDictBinaryParser::new(&db).feed(&stream);
        assert_eq!(expected.len(), 4, "{expected:?}");

        let lines = ZephyrDictBinaryParser::new("/nonexistent/db.json").feed(&stream);
        let (decoded, report) =
            decode_log_with_database(&log_of(&lines), "zephyr-dict", &db).unwrap();
        assert_eq!(report.records, 1, "{decoded}");
        let out: Vec<&str> = texts(&decoded)
            .into_iter()
            .filter(|l| !l.contains("database not loaded"))
            .collect();
        assert_eq!(out, expected.iter().map(String::as_str).collect::<Vec<_>>());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_console_line_with_trailing_spaces_does_not_decode_the_record_twice() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("trailing-spaces");
        let db = write_test_db(&dir, &[(0x1000, "hello")]);
        let mut stream = b"boot  \r\n".to_vec();
        stream.extend(encode_normal_message(3, 1, 1, 0x1000, &[], &[1, 2, 3, 4]));
        stream.extend(b"ready\r\n");
        let expected = ZephyrDictBinaryParser::new(&db).feed(&stream);
        assert_eq!(expected.len(), 4, "{expected:?}");

        // The sources trim_end() every line before it is logged.
        let lines = ZephyrDictBinaryParser::new("/nonexistent/db.json").feed(&stream);
        let log: String = lines
            .iter()
            .map(|l| format!("[T] {}\n", l.trim_end()))
            .collect();
        let (decoded, report) = decode_log_with_database(&log, "zephyr-dict", &db).unwrap();
        assert_eq!(report.records, 1, "{decoded}");
        let out: Vec<&str> = texts(&decoded)
            .into_iter()
            .filter(|l| !l.contains("database not loaded"))
            .map(str::trim_end)
            .collect();
        let want: Vec<&str> = expected.iter().map(|l| l.trim_end()).collect();
        assert_eq!(out, want);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_blank_console_line_that_the_source_skips_does_not_decode_the_record_twice() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("blank-line");
        let db = write_test_db(&dir, &[(0x1000, "hello")]);
        let mut stream = b"  \r\n".to_vec();
        stream.extend(encode_normal_message(3, 1, 1, 0x1000, &[], &[1, 2, 3, 4]));
        stream.extend(b"ready\r\n");
        let expected = ZephyrDictBinaryParser::new(&db).feed(&stream);
        let lines = ZephyrDictBinaryParser::new("/nonexistent/db.json").feed(&stream);
        // The sources trim_end() a line and skip it when nothing is left.
        let log: String = lines
            .iter()
            .map(|l| l.trim_end())
            .filter(|l| !l.is_empty())
            .map(|l| format!("[T] {l}\n"))
            .collect();
        let (decoded, report) = decode_log_with_database(&log, "zephyr-dict", &db).unwrap();
        assert_eq!(report.records, 1, "{decoded}");
        let out: Vec<&str> = texts(&decoded)
            .into_iter()
            .filter(|l| !l.contains("database not loaded"))
            .map(str::trim_end)
            .filter(|l| !l.is_empty())
            .collect();
        let want: Vec<&str> = expected
            .iter()
            .map(|l| l.trim_end())
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(want.len(), 3, "{want:?}");
        assert_eq!(out, want);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_operator_command_that_mentions_a_marker_is_kept_in_place() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("command-with-marker");
        let db = write_test_db(&dir, &[(0x1000, "hello")]);
        let mut live = ZephyrDictBinaryParser::new(&db).with_raw_capture(true);
        let mut lines = live.feed(&encode_normal_message(3, 1, 1, 0x1000, &[], &[]));
        lines.push("[TX::UI] echo [dict-raw:v1] example".into());
        lines.extend(live.feed(b"ready\r\n"));
        let (decoded, _) = decode_log_with_database(&log_of(&lines), "zephyr-dict", &db).unwrap();
        let out = texts(&decoded);
        assert_eq!(out.len(), 3, "{out:?}");
        assert!(out[0].ends_with("<inf> app: hello"));
        assert_eq!(out[1], "[TX::UI] echo [dict-raw:v1] example");
        assert_eq!(out[2], "ready");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn console_text_that_looks_like_a_timestamp_is_not_listed_twice() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("console-text-like-timestamp");
        let db = write_test_db(&dir, &[(0x1000, "hello")]);
        let mut live = ZephyrDictBinaryParser::new(&db).with_raw_capture(true);
        let mut lines = live.feed(&encode_normal_message(3, 1, 1, 0x1000, &[], &[]));
        lines.extend(live.feed(b"[app] hello\r\n"));
        // A log without timestamp prefixes: "[app] " must not be read as one.
        let log: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let (decoded, _) = decode_log_with_database(&log, "zephyr-dict", &db).unwrap();
        let out = texts(&decoded);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(out[0].ends_with("<inf> app: hello"));
        assert_eq!(out[1], "[app] hello");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn decoding_stored_raw_lines_matches_live_decoding() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("raw-decode");
        let db = write_test_db(&dir, &[(0x1000, "hello"), (0x2000, "world")]);
        let mut stream = b"shell ready\r\n".to_vec();
        for (n, string) in [(1u32, 0x1000u32), (2, 0x2000), (3, 0x1000)] {
            stream.extend(encode_normal_message(3, 1, n, string, &[], &[]));
            stream.extend(format!("console {n}\r\n").as_bytes());
        }
        stream.extend([MSG_TYPE_DROPPED, 5, 0]);

        let mut live = ZephyrDictBinaryParser::new(&db);
        let expected = live.feed(&stream);
        assert!(expected.iter().any(|line| line.contains("app: world")));

        // What the session .log holds when the dictionary was missing.
        let mut failed = ZephyrDictBinaryParser::new("/nonexistent/binary-dictionary.json");
        let mut log = String::new();
        for line in feed_plain(&mut failed, &stream) {
            log.push_str(&format!("[2026-11-26 17:05:26.787] {line}\n"));
        }
        let (decoded, report) = decode_log_with_database(&log, "zephyr-dict", &db).unwrap();
        let lines: Vec<&str> = decoded
            .lines()
            .map(|line| line.strip_prefix("[2026-11-26 17:05:26.787] ").unwrap())
            .filter(|line| !line.contains("database not loaded"))
            .collect();
        assert_eq!(
            lines,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(report.raw_lines, 4);
        // Three log records and one drop marker, no parser notices.
        assert_eq!((report.decoded_lines, report.notices), (4, 0));

        // A different firmware's dictionary is reported, not shown as plausible text.
        let other = dir.join("other.json");
        let mut other_db: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&db).unwrap()).unwrap();
        let instances = other_db["log_subsys"]["log_instances"]["1"].take();
        other_db["log_subsys"]["log_instances"] = serde_json::json!({ "9": instances });
        std::fs::write(&other, other_db.to_string()).unwrap();
        let error =
            decode_log_with_database(&log, "zephyr-dict", other.to_str().unwrap()).unwrap_err();
        assert!(error.contains("does not match"), "{error}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hex_logs_are_already_ascii_and_decode_offline() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("raw-decode-hex");
        let db = write_test_db(&dir, &[(0x1000, "hello")]);
        let record = encode_normal_message(3, 1, 7, 0x1000, &[], &[]);
        let hex: String = record.iter().map(|b| format!("{b:02x}")).collect();
        let mut failed = ZephyrDictParser::new("/nonexistent/database.json");
        let log: String = failed
            .feed(format!("shell ready\r\n##ZLOGV1##{hex}\r\n").as_bytes())
            .iter()
            .map(|line| format!("[ts] {line}\n"))
            .collect();
        assert!(
            log.contains(&format!("##ZLOGV1##{hex}")),
            "the hex record is kept"
        );
        let (decoded, report) = decode_log_with_database(&log, "zephyr-dict-hex", &db).unwrap();
        assert!(decoded.contains("[ts] shell ready\n"));
        assert!(decoded.contains("app: hello"), "{decoded}");
        assert_eq!(report.raw_lines, 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_valid_record_is_stored_byte_for_byte_whatever_its_length() {
        // Lengths are u16, so a record can carry a hexdump well past 2 KiB.
        for extra in [0usize, 255, 2047, 2048, 2049, 3000, 20_000, 65_000] {
            let data: Vec<u8> = (0..extra).map(|i| (i % 251) as u8).collect();
            let record = encode_normal_message(3, 1, 7, 0x1000, &[], &data);
            let mut stream = b"shell ready\r\n".to_vec();
            stream.extend(&record);
            stream.extend(b"tail\r\n");
            let mut failed = ZephyrDictBinaryParser::new("/nonexistent/binary-dictionary.json");
            let lines = feed_plain(&mut failed, &stream);
            let raw: Vec<&String> = lines
                .iter()
                .filter(|l| l.starts_with(crate::parsers::RAW_LINE_PREFIX))
                .collect();
            assert_eq!(raw.len(), 1, "{extra}: one record, one line: {lines:?}");
            assert_eq!(raw_payload(raw[0]), record, "{extra}: bytes differ");
            assert_eq!(lines.iter().filter(|l| *l == "shell ready").count(), 1);
            assert_eq!(lines.last().unwrap(), "tail");
            assert_eq!(
                lines.len(),
                4,
                "{extra}: no stray text from the record: {lines:?}"
            );
        }
    }

    #[test]
    fn a_long_record_is_kept_whatever_its_source_id() {
        for source in [1u32, 65_535, 0x0001_0000, 0x4142_4344, 0xFFFF_FFFF] {
            for extra in [2049usize, 5000, 60_000] {
                let data: Vec<u8> = (0..extra).map(|i| (i % 251) as u8).collect();
                let record = encode_normal_message(3, source, 7, 0x1000, &[], &data);
                let mut failed = ZephyrDictBinaryParser::new("/nonexistent/binary-dictionary.json");
                let lines = feed_plain(&mut failed, &record);
                let raw: Vec<&String> = lines
                    .iter()
                    .filter(|l| l.starts_with(crate::parsers::RAW_LINE_PREFIX))
                    .collect();
                assert_eq!(raw.len(), 1, "source {source:#x}, {extra} B: {lines:?}");
                assert_eq!(raw_payload(raw[0]), record, "source {source:#x}, {extra} B");
                assert_eq!(
                    lines.len(),
                    2,
                    "source {source:#x}: nothing else, no stray text"
                );
            }
        }
    }

    #[test]
    fn a_long_record_whose_header_does_not_look_binary_is_still_kept() {
        // Large source id and timestamp, printable length bytes: nothing in the header says
        // "binary". It may be shown as text too, but its bytes must be stored intact.
        for extra in [2049usize, 20_000, 40_000] {
            let data: Vec<u8> = (0..extra).map(|i| (i % 251) as u8).collect();
            let record = encode_normal_message(3, 0xFFFF_FFFF, 0x4142_4344, 0x1000, &[], &data);
            let mut stream = b"before\r\n".to_vec();
            stream.extend(&record);
            stream.extend(b"after\r\n");
            let mut failed = ZephyrDictBinaryParser::new("/nonexistent/binary-dictionary.json");
            let lines = feed_plain(&mut failed, &stream);
            let raw: Vec<&String> = lines
                .iter()
                .filter(|l| l.starts_with(crate::parsers::RAW_LINE_PREFIX))
                .collect();
            assert!(
                raw.iter().any(|l| raw_payload(l) == record),
                "{extra} B: the record is stored intact ({} raw lines)",
                raw.len()
            );
        }
    }

    #[test]
    fn a_record_after_unclear_text_is_stored_when_the_stream_goes_idle() {
        // NUL + text can look like the start of a long record; a real record follows and
        // then the session goes quiet.
        let record = encode_normal_message(3, 1, 7, 0x1000, &[], b"payload");
        let mut stream = b"\x00 READY for input\r\n".to_vec();
        stream.extend(&record);
        let mut failed = ZephyrDictBinaryParser::new("/nonexistent/binary-dictionary.json");
        let mut lines = feed_plain(&mut failed, &stream);
        lines.extend(idle_plain(&mut failed, INCOMPLETE_RECORD_IDLE_DEADLINE));
        let stored: Vec<u8> = lines
            .iter()
            .filter(|l| l.starts_with(crate::parsers::RAW_LINE_PREFIX))
            .flat_map(|l| raw_payload(l))
            .collect();
        assert!(
            stored.windows(record.len()).any(|w| w == record.as_slice()),
            "the record's bytes are recoverable from the stored lines"
        );
    }

    #[test]
    fn a_stray_nul_before_console_text_still_does_not_swallow_the_text() {
        // The long-record allowance must not make text after a NUL look like a record.
        let mut failed = ZephyrDictBinaryParser::new("/nonexistent/binary-dictionary.json");
        let lines = feed_plain(&mut failed, b"\0PROMPT> ready for input\r\nnext line\r\n");
        assert!(
            lines.contains(&"PROMPT> ready for input".to_string()),
            "{lines:?}"
        );
        assert!(lines.contains(&"next line".to_string()), "{lines:?}");
        assert!(!lines
            .iter()
            .any(|l| l.starts_with(crate::parsers::RAW_LINE_PREFIX)));
    }

    #[test]
    fn console_text_from_a_mismatched_dictionary_is_not_a_successful_decode() {
        use crate::parsers::raw_decode::decode_log_with_database;
        let dir = temp_dir("raw-decode-text");
        let db = write_test_db(&dir, &[(0x1000, "hello")]);
        // A record of a source this dictionary does not know, carrying printable text and a
        // newline: the parser can only pass that through as console text.
        let record = encode_normal_message(3, 9, 7, 0x1000, &[], b"printable text\n");
        let mut failed = ZephyrDictBinaryParser::new("/nonexistent/binary-dictionary.json");
        let log: String = failed
            .feed(&record)
            .iter()
            .map(|line| format!("[ts] {line}\n"))
            .collect();
        let error = decode_log_with_database(&log, "zephyr-dict", &db).unwrap_err();
        assert!(error.contains("does not match"), "{error}");
        // The matching one decodes it.
        let good = write_test_db(&dir, &[(0x1000, "hello")]);
        let ok_record = encode_normal_message(3, 1, 7, 0x1000, &[], b"printable text\n");
        let ok_log: String = ZephyrDictBinaryParser::new("/nonexistent/binary-dictionary.json")
            .feed(&ok_record)
            .iter()
            .map(|line| format!("[ts] {line}\n"))
            .collect();
        let (_, report) = decode_log_with_database(&ok_log, "zephyr-dict", &good).unwrap();
        assert_eq!(report.records, 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
