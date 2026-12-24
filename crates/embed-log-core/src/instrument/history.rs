//! Recording indices and queries for live and saved sessions. Contract, section 6.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use embed_log_instrument::query::{History, Intervals, Range, Stats, Window};
use embed_log_instrument::record::{decode, Levels, Triple};
use serde_json::{json, Value};

use super::ChannelKind;

const LOAD_CHUNK_INTERVALS: u64 = 4096;
const MAX_CACHED_RECORDINGS: usize = 8;

fn decode_triple(bytes: &[u8]) -> Triple {
    [
        f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        f32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        f32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
    ]
}

/// Reads analog triples from `.samples` lazily, keeping one open handle.
pub(crate) struct FileIntervals {
    path: PathBuf,
    channels: usize,
    file: Mutex<Option<File>>,
}

impl FileIntervals {
    pub(crate) fn new(path: impl Into<PathBuf>, channels: usize) -> Self {
        Self {
            path: path.into(),
            channels: channels.max(1),
            file: Mutex::new(None),
        }
    }
}

impl Intervals for FileIntervals {
    fn read(&self, first: u64, out: &mut [Triple]) {
        let channels = self.channels;
        let count = out.len() / channels;
        let mut guard = self.file.lock().unwrap();
        if guard.is_none() {
            if let Ok(file) = File::open(&self.path) {
                *guard = Some(file);
            }
        }
        let mut bytes = vec![0u8; count * channels * 12];
        let mut read = 0usize;
        if let Some(file) = guard.as_mut() {
            let offset = first.saturating_mul(channels as u64).saturating_mul(12);
            if file.seek(SeekFrom::Start(offset)).is_ok() {
                while read < bytes.len() {
                    match file.read(&mut bytes[read..]) {
                        Ok(0) => break,
                        Ok(n) => read += n,
                        Err(_) => break,
                    }
                }
            }
            for i in 0..count {
                for ch in 0..channels {
                    let idx = i * channels + ch;
                    let off = idx * 12;
                    out[idx] = if off + 12 <= read {
                        decode_triple(&bytes[off..off + 12])
                    } else {
                        [f32::NAN; 3]
                    };
                }
            }
        } else {
            out.fill([f32::NAN; 3]);
        }
    }
}

/// Expands sparse `.levels` summaries into the digital triples the index expects.
#[derive(Clone)]
pub(crate) struct DigitalIntervals {
    bit: u8,
    records: Arc<Mutex<Vec<Levels>>>,
}

impl DigitalIntervals {
    fn new(bit: u8, records: Arc<Mutex<Vec<Levels>>>) -> Self {
        Self { bit, records }
    }

    fn triple(summary: (u8, u8, u8), bit: u8) -> Triple {
        let mask = 1u8 << bit;
        let high = summary.0 & mask != 0;
        let low = summary.1 & mask != 0;
        if !high && !low {
            return [f32::NAN; 3];
        }
        let end = if summary.2 & mask != 0 { 1.0 } else { 0.0 };
        let min = if low { 0.0 } else { 1.0 };
        let max = if high { 1.0 } else { 0.0 };
        [end, min, max]
    }

    fn last_level(&self, start: u64, end: u64) -> Option<f32> {
        if end <= start {
            return None;
        }
        let records = self.records.lock().unwrap();
        let pos = records.partition_point(|record| (record.interval as u64) < end);
        let mask = 1u8 << self.bit;
        for idx in (0..pos).rev() {
            let record = records[idx];
            let rec_start = record.interval as u64;
            let next_start = records
                .get(idx + 1)
                .map(|next| next.interval as u64)
                .unwrap_or(end);
            if rec_start < end
                && next_start > start
                && ((record.seen_high | record.seen_low) & mask) != 0
            {
                return Some(if record.end & mask != 0 { 1.0 } else { 0.0 });
            }
        }
        None
    }
}

impl Intervals for DigitalIntervals {
    fn read(&self, first: u64, out: &mut [Triple]) {
        let records = self.records.lock().unwrap();
        let pos = records.partition_point(|record| (record.interval as u64) <= first);
        let mut summary = if pos > 0 {
            let record = records[pos - 1];
            (record.seen_high, record.seen_low, record.end)
        } else {
            (0, 0, 0)
        };
        let mut ri = pos;
        for (i, triple) in out.iter_mut().enumerate() {
            let idx = first + i as u64;
            while ri < records.len() && records[ri].interval as u64 <= idx {
                let record = records[ri];
                summary = (record.seen_high, record.seen_low, record.end);
                ri += 1;
            }
            *triple = Self::triple(summary, self.bit);
        }
    }
}

/// The query index for one recording: analog channels plus digital bits.
pub(crate) struct RecordingIndex {
    analog_ids: Vec<String>,
    digital_ids: Vec<String>,
    analog_count: usize,
    analog: History<FileIntervals>,
    digital_records: Arc<Mutex<Vec<Levels>>>,
    digital_sources: Vec<DigitalIntervals>,
    digital: Vec<History<DigitalIntervals>>,
    interval_ns: u64,
    intervals: u64,
    last_level_summary: (u8, u8, u8),
}

impl RecordingIndex {
    pub(crate) fn new(
        channels: &[(String, ChannelKind)],
        interval_ns: u64,
        samples_path: &Path,
    ) -> Self {
        let analog_ids: Vec<String> = channels
            .iter()
            .filter(|(_, kind)| *kind == ChannelKind::Analog)
            .map(|(id, _)| id.clone())
            .collect();
        let digital_ids: Vec<String> = channels
            .iter()
            .filter(|(_, kind)| *kind == ChannelKind::Digital)
            .map(|(id, _)| id.clone())
            .collect();
        let analog_count = analog_ids.len().max(1);
        let analog = History::new(
            FileIntervals::new(samples_path, analog_count),
            interval_ns,
            analog_count,
        );
        let digital_records = Arc::new(Mutex::new(Vec::new()));
        let digital_sources: Vec<DigitalIntervals> = (0..digital_ids.len())
            .map(|bit| DigitalIntervals::new(bit as u8, digital_records.clone()))
            .collect();
        let digital = digital_sources
            .iter()
            .cloned()
            .map(|source| History::new(source, interval_ns, 1))
            .collect();
        Self {
            analog_ids,
            digital_ids,
            analog_count,
            analog,
            digital_records,
            digital_sources,
            digital,
            interval_ns,
            intervals: 0,
            last_level_summary: (0, 0, 0),
        }
    }

    pub(crate) fn intervals(&self) -> u64 {
        self.intervals
    }

    pub(crate) fn interval_ns(&self) -> u64 {
        self.interval_ns
    }

    pub(crate) fn recorded_end(&self) -> u64 {
        self.intervals.saturating_mul(self.interval_ns)
    }

    /// Append the recorded intervals [base, base + fit) and their sparse levels.
    pub(crate) fn append_block(
        &mut self,
        triples: &[Triple],
        levels: &[Levels],
        base: u64,
        fit: u64,
    ) {
        if fit == 0 {
            return;
        }
        let needed = fit as usize * self.analog_count;
        if triples.len() < needed {
            return;
        }
        self.analog.append(&triples[..needed]);
        if !self.digital.is_empty() {
            let mut records_for_block: Vec<Levels> = levels
                .iter()
                .copied()
                .filter(|level| {
                    let interval = level.interval as u64;
                    interval >= base && interval < base + fit
                })
                .collect();
            records_for_block.sort_by_key(|level| level.interval);
            self.digital_records
                .lock()
                .unwrap()
                .extend(records_for_block.iter().copied());
            let bits = self.digital.len();
            let mut dense: Vec<Vec<Triple>> = (0..bits)
                .map(|_| Vec::with_capacity(fit as usize))
                .collect();
            let mut rec_idx = 0usize;
            let mut summary = self.last_level_summary;
            for offset in 0..fit {
                let interval = base + offset;
                while rec_idx < records_for_block.len()
                    && records_for_block[rec_idx].interval as u64 <= interval
                {
                    let record = records_for_block[rec_idx];
                    summary = (record.seen_high, record.seen_low, record.end);
                    rec_idx += 1;
                }
                for (bit, values) in dense.iter_mut().enumerate() {
                    values.push(DigitalIntervals::triple(summary, bit as u8));
                }
            }
            self.last_level_summary = summary;
            for (bit, history) in self.digital.iter_mut().enumerate() {
                history.append(&dense[bit]);
            }
        }
        self.intervals += fit;
    }

    pub(crate) fn gap(&mut self, range: Range) {
        if range.to > range.from {
            self.analog.gap(range);
            for history in self.digital.iter_mut() {
                history.gap(range);
            }
        }
    }

    pub(crate) fn settling(&mut self, range: Range) {
        if range.to > range.from {
            self.analog.settling(range);
            for history in self.digital.iter_mut() {
                history.settling(range);
            }
        }
    }

    pub(crate) fn voltage(&mut self, at: u64, millivolts: u32) {
        self.analog.voltage(at, millivolts);
        for history in self.digital.iter_mut() {
            history.voltage(at, millivolts);
        }
    }

    fn analog_channel_index(&self, channel: &str) -> Option<usize> {
        self.analog_ids.iter().position(|id| id == channel)
    }

    fn digital_channel_index(&self, channel: &str) -> Option<usize> {
        self.digital_ids.iter().position(|id| id == channel)
    }

    pub(crate) fn stats(&self, channel: &str, range: Range) -> Option<Stats> {
        if let Some(index) = self.analog_channel_index(channel) {
            self.analog.stats(index, range)
        } else if let Some(index) = self.digital_channel_index(channel) {
            self.digital[index].stats(0, range)
        } else {
            None
        }
    }

    pub(crate) fn window(&self, channel: &str, range: Range, px: usize) -> Option<Window> {
        if let Some(index) = self.analog_channel_index(channel) {
            self.analog.window(index, range, px)
        } else if let Some(index) = self.digital_channel_index(channel) {
            let mut window = self.digital[index].window(0, range, px)?;
            let column_intervals = window.column_ns / self.interval_ns;
            let first_interval = window.from / self.interval_ns;
            for (col_idx, column) in window.columns.iter_mut().enumerate() {
                if column.iter().any(|value| value.is_finite()) {
                    let start = first_interval.saturating_add(col_idx as u64 * column_intervals);
                    let end = start.saturating_add(column_intervals).min(self.intervals);
                    column[0] = self.digital_sources[index]
                        .last_level(start, end)
                        .unwrap_or(f32::NAN);
                }
            }
            Some(window)
        } else {
            None
        }
    }
}

/// A recording loaded from session files, ready for stats and windows.
pub struct LoadedRecording {
    entry: Value,
    metadata: Value,
    index: RecordingIndex,
}

impl LoadedRecording {
    pub fn metadata(&self) -> &Value {
        &self.metadata
    }

    pub fn entry(&self) -> &Value {
        &self.entry
    }

    pub fn intervals(&self) -> u64 {
        self.index.intervals()
    }

    pub fn interval_ns(&self) -> u64 {
        self.index.interval_ns()
    }

    pub fn end(&self) -> u64 {
        self.index.recorded_end()
    }

    pub fn stats(&self, channel: &str, range: Range) -> Option<Stats> {
        self.index.stats(channel, range)
    }

    pub fn window(&self, channel: &str, range: Range, px: usize) -> Option<Window> {
        self.index.window(channel, range, px)
    }
}

#[derive(Clone, Copy)]
struct DetailChannel {
    kind: ChannelKind,
    index: usize,
    rate: u64,
    analog_count: usize,
}

struct CaptureFile {
    file: String,
    from: u64,
    to: u64,
}

fn detail_channel(metadata: &Value, channel: &str) -> Result<Option<DetailChannel>, String> {
    let channels = metadata
        .get("channels")
        .and_then(Value::as_array)
        .ok_or_else(|| "samples json missing channels".to_string())?;
    let mut analog_count = 0usize;
    let mut digital_count = 0usize;
    let mut found = None;
    for entry in channels {
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "channel missing id".to_string())?;
        let kind = match entry.get("kind").and_then(Value::as_str) {
            Some("analog") => ChannelKind::Analog,
            Some("digital") => ChannelKind::Digital,
            _ => return Err(format!("channel {id} has an unknown kind")),
        };
        let rate = entry.get("rate").and_then(Value::as_u64).unwrap_or(0);
        let index = match kind {
            ChannelKind::Analog => {
                let index = analog_count;
                analog_count += 1;
                index
            }
            ChannelKind::Digital => {
                let index = digital_count;
                digital_count += 1;
                index
            }
        };
        if id == channel {
            found = Some((kind, index, rate));
        }
    }
    Ok(found.map(|(kind, index, rate)| DetailChannel {
        kind,
        index,
        rate,
        analog_count: analog_count.max(1),
    }))
}

fn capture_files(metadata: &Value) -> Result<Vec<CaptureFile>, String> {
    let mut files = Vec::new();
    if let Some(captures) = metadata.get("captures").and_then(Value::as_array) {
        for capture in captures {
            let Some(file) = capture.get("file").and_then(Value::as_str) else {
                continue;
            };
            let file = recording_file_name(file)?;
            let from = capture.get("from").and_then(Value::as_u64).unwrap_or(0);
            let to = capture.get("to").and_then(Value::as_u64).unwrap_or(0);
            files.push(CaptureFile { file, from, to });
        }
    }
    files.sort_by_key(|capture| capture.from);
    Ok(files)
}

fn captures_cover(captures: &[CaptureFile], range: Range) -> bool {
    let mut spans: Vec<(u64, u64)> = captures
        .iter()
        .filter(|capture| capture.to > capture.from)
        .map(|capture| (capture.from, capture.to))
        .collect();
    spans.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(spans.len());
    for (lo, hi) in spans {
        if let Some(last) = merged.last_mut() {
            if lo <= last.1 {
                if hi > last.1 {
                    last.1 = hi;
                }
                continue;
            }
        }
        merged.push((lo, hi));
    }
    merged
        .iter()
        .any(|&(lo, hi)| lo <= range.from && hi >= range.to)
}

#[derive(Clone, Copy)]
struct AnalogColumn {
    sum: f64,
    min: f32,
    max: f32,
    count: u64,
}

impl AnalogColumn {
    fn new() -> Self {
        Self {
            sum: 0.0,
            min: f32::INFINITY,
            max: f32::NEG_INFINITY,
            count: 0,
        }
    }

    fn add(&mut self, value: f32) {
        if !value.is_finite() {
            return;
        }
        self.sum += value as f64;
        if value < self.min {
            self.min = value;
        }
        if value > self.max {
            self.max = value;
        }
        self.count += 1;
    }

    fn triple(&self) -> Triple {
        if self.count == 0 {
            [f32::NAN; 3]
        } else {
            [(self.sum / self.count as f64) as f32, self.min, self.max]
        }
    }
}

#[derive(Clone, Copy)]
struct DigitalColumn {
    high: bool,
    low: bool,
    end: Option<bool>,
}

impl DigitalColumn {
    fn new() -> Self {
        Self {
            high: false,
            low: false,
            end: None,
        }
    }

    fn add(&mut self, level: bool) {
        self.high |= level;
        self.low |= !level;
        self.end = Some(level);
    }

    fn triple(&self) -> Triple {
        let Some(end) = self.end else {
            return [f32::NAN; 3];
        };
        [
            if end { 1.0 } else { 0.0 },
            if self.low { 0.0 } else { 1.0 },
            if self.high { 1.0 } else { 0.0 },
        ]
    }
}

/// Detail columns from the capture files, if captures cover the range and
/// the sample-based column width is below the recording interval.
pub(crate) fn detail_window(
    session_dir: &Path,
    metadata: &Value,
    channel: &str,
    range: Range,
    px: usize,
) -> Result<Option<Window>, String> {
    if !(16..=4096).contains(&px) || range.from >= range.to {
        return Ok(None);
    }
    let interval_ns = metadata
        .get("interval_ns")
        .and_then(Value::as_u64)
        .filter(|&value| value > 0)
        .ok_or_else(|| "samples json needs interval_ns".to_string())?;
    let Some(info) = detail_channel(metadata, channel)? else {
        return Ok(None);
    };
    if info.rate == 0 {
        return Ok(None);
    }
    let sample_ns = 1_000_000_000u64 / info.rate;
    if sample_ns == 0 {
        return Ok(None);
    }
    let length = range.to - range.from;
    let raw_below_interval =
        (length as u128) < ((px as u128 - 1).saturating_mul(interval_ns as u128));
    if !raw_below_interval || sample_ns >= interval_ns {
        return Ok(None);
    }
    let captures = capture_files(metadata)?;
    if !captures_cover(&captures, range) {
        return Ok(None);
    }
    let denom = (px as u128 - 1).saturating_mul(sample_ns as u128);
    let column_ns = (length as u128)
        .div_ceil(denom)
        .saturating_mul(sample_ns as u128);
    let column_ns = u64::try_from(column_ns).unwrap_or(u64::MAX);
    if column_ns == 0 {
        return Ok(None);
    }
    let window_from = range.from - range.from % column_ns;
    let columns_count = (range.to - window_from).div_ceil(column_ns) as usize;
    if columns_count == 0 || columns_count > px {
        return Ok(None);
    }
    let span_end = window_from.saturating_add((columns_count as u64).saturating_mul(column_ns));
    let bytes_per_sample = info.analog_count * 4 + 1;
    let mut analog_columns = if info.kind == ChannelKind::Analog {
        vec![AnalogColumn::new(); columns_count]
    } else {
        Vec::new()
    };
    let mut digital_columns = if info.kind == ChannelKind::Digital {
        vec![DigitalColumn::new(); columns_count]
    } else {
        Vec::new()
    };
    let mut covered_until: Option<u64> = None;
    for capture in &captures {
        let lo = capture.from.max(window_from);
        let hi = capture.to.min(span_end);
        if hi <= lo {
            continue;
        }
        if covered_until.is_some_and(|end| end >= hi) {
            continue;
        }
        let lo = match covered_until {
            Some(end) if end > lo => end,
            _ => lo,
        };
        if hi <= lo {
            continue;
        }
        covered_until = Some(covered_until.map_or(hi, |end| end.max(hi)));
        let path = session_dir.join(&capture.file);
        let file_samples = std::fs::metadata(&path)
            .map_err(|error| format!("read capture {}: {error}", capture.file))?
            .len()
            / bytes_per_sample as u64;
        if file_samples == 0 {
            continue;
        }
        let cap_start_idx =
            ((capture.from as u128) * (info.rate as u128)).div_ceil(1_000_000_000) as u64;
        let gi_start = (((lo as u128) * (info.rate as u128)).div_ceil(1_000_000_000)) as u64;
        let gi_end = (((hi as u128) * (info.rate as u128)).div_ceil(1_000_000_000)) as u64;
        let local_start = gi_start.saturating_sub(cap_start_idx);
        let local_end = gi_end.saturating_sub(cap_start_idx).min(file_samples);
        if local_end <= local_start {
            continue;
        }
        let mut file =
            File::open(&path).map_err(|error| format!("open capture {}: {error}", capture.file))?;
        file.seek(SeekFrom::Start(local_start * bytes_per_sample as u64))
            .map_err(|error| format!("seek capture {}: {error}", capture.file))?;
        let mut remaining = local_end - local_start;
        let mut global_idx = gi_start;
        let chunk_samples = 4096usize;
        let mut buffer = vec![0u8; chunk_samples * bytes_per_sample];
        while remaining > 0 {
            let take = remaining.min(chunk_samples as u64) as usize;
            let byte_len = take * bytes_per_sample;
            file.read_exact(&mut buffer[..byte_len])
                .map_err(|error| format!("read capture {}: {error}", capture.file))?;
            for record in buffer[..byte_len].chunks_exact(bytes_per_sample) {
                let t = ((global_idx as u128) * 1_000_000_000 / (info.rate as u128)) as u64;
                let col_idx = ((t - window_from) / column_ns) as usize;
                if col_idx < columns_count {
                    match info.kind {
                        ChannelKind::Analog => {
                            let off = info.index * 4;
                            let value = f32::from_le_bytes([
                                record[off],
                                record[off + 1],
                                record[off + 2],
                                record[off + 3],
                            ]);
                            analog_columns[col_idx].add(value);
                        }
                        ChannelKind::Digital => {
                            let analog =
                                f32::from_le_bytes([record[0], record[1], record[2], record[3]]);
                            if analog.is_finite() {
                                let levels = record[info.analog_count * 4];
                                let mask = 1u8.checked_shl(info.index as u32).unwrap_or(0);
                                digital_columns[col_idx].add(levels & mask != 0);
                            }
                        }
                    }
                }
                global_idx += 1;
            }
            remaining -= take as u64;
        }
    }
    let columns: Vec<Triple> = match info.kind {
        ChannelKind::Analog => analog_columns.iter().map(AnalogColumn::triple).collect(),
        ChannelKind::Digital => digital_columns.iter().map(DigitalColumn::triple).collect(),
    };
    Ok(Some(Window {
        from: window_from,
        column_ns,
        columns,
    }))
}

/// JSON answer shared by the HTTP route and the CLI.
pub fn stats_json(channel: &str, from: u64, to: u64, stats: &Stats) -> Value {
    json!({
        "channel": channel,
        "from": from,
        "to": to,
        "avg": stats.avg,
        "min": stats.min,
        "max": stats.max,
        "charge_c": stats.charge_c,
        "energy_j": stats.energy_j,
        "measured_ns": stats.measured_ns,
        "lost_ns": stats.lost_ns,
        "settling_ns": stats.settling_ns,
        "complete": stats.complete,
    })
}

pub(crate) fn safe_component(name: &str) -> bool {
    if name.is_empty() || name.contains('\\') {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

pub(crate) fn read_manifest(session_dir: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(session_dir.join("manifest.json"))
        .map_err(|error| format!("read manifest: {error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("parse manifest: {error}"))
}

pub(crate) fn find_recording_entry<'a>(manifest: &'a Value, source: &str) -> Option<&'a Value> {
    manifest
        .get("recordings")
        .and_then(Value::as_array)?
        .iter()
        .find(|entry| entry.get("source").and_then(Value::as_str) == Some(source))
}

fn recording_file_name(name: &str) -> Result<String, String> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || name.contains('\\')
    {
        return Err(format!("recording file {name:?} is not a file name"));
    }
    Ok(name.to_string())
}

/// `(samples, levels, samples_json)` file names of a recording entry.
pub(crate) fn recording_files(entry: &Value) -> Result<(String, String, String), String> {
    let files = entry
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| "recording entry missing files".to_string())?;
    let mut samples = None;
    let mut levels = None;
    let mut samples_json = None;
    for file in files {
        let Some(name) = file.as_str() else {
            continue;
        };
        let name = recording_file_name(name)?;
        if name.ends_with(".samples.json") {
            samples_json = Some(name);
        } else if name.ends_with(".samples") {
            samples = Some(name);
        } else if name.ends_with(".levels") {
            levels = Some(name);
        }
    }
    let samples = samples.ok_or_else(|| "recording entry missing .samples".to_string())?;
    let levels = levels.ok_or_else(|| "recording entry missing .levels".to_string())?;
    let samples_json =
        samples_json.ok_or_else(|| "recording entry missing .samples.json".to_string())?;
    Ok((samples, levels, samples_json))
}

pub(crate) fn read_samples_json(
    session_dir: &Path,
    samples_json_name: &str,
) -> Result<Value, String> {
    let text = std::fs::read_to_string(session_dir.join(samples_json_name))
        .map_err(|error| format!("read samples json {samples_json_name}: {error}"))?;
    serde_json::from_str(&text)
        .map_err(|error| format!("parse samples json {samples_json_name}: {error}"))
}

pub(crate) fn channel_specs(metadata: &Value) -> Result<Vec<(String, ChannelKind)>, String> {
    let channels = metadata
        .get("channels")
        .and_then(Value::as_array)
        .ok_or_else(|| "samples json missing channels".to_string())?;
    let mut specs = Vec::new();
    for channel in channels {
        let id = channel
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "channel missing id".to_string())?
            .to_string();
        let kind = match channel.get("kind").and_then(Value::as_str) {
            Some("analog") => ChannelKind::Analog,
            Some("digital") => ChannelKind::Digital,
            _ => return Err(format!("channel {id} has an unknown kind")),
        };
        specs.push((id, kind));
    }
    Ok(specs)
}

/// Parse `clock` pairs, sorted by recording time.
pub fn recording_clock(metadata: &Value) -> Vec<(u64, f64)> {
    let Some(clock) = metadata.get("clock").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut pairs: Vec<(u64, f64)> = clock
        .iter()
        .filter_map(|pair| {
            let pair = pair.as_array()?;
            let t = pair.first()?.as_u64()?;
            let host_ms = pair.get(1)?.as_f64()?;
            Some((t, host_ms))
        })
        .collect();
    pairs.sort_by_key(|&(t, _)| t);
    pairs
}

/// Convert a host receive time (ms since epoch) to recording time `t` (ns).
pub fn host_to_recording_t(clock: &[(u64, f64)], host_ms: f64) -> u64 {
    let Some(&(first_t, first_host)) = clock.first() else {
        return 0;
    };
    if host_ms <= first_host {
        return first_t;
    }
    for pair in clock.windows(2) {
        let (t0, h0) = pair[0];
        let (t1, h1) = pair[1];
        if host_ms <= h1 {
            let dt = t1.saturating_sub(t0) as f64;
            let dh = h1 - h0;
            if dh > 0.0 {
                let fraction = ((host_ms - h0) / dh).clamp(0.0, 1.0);
                return t0 + (dt * fraction).round() as u64;
            }
            return t1;
        }
    }
    let (last_t, last_host) = *clock.last().unwrap();
    let slope = if clock.len() >= 2 {
        let (prev_t, prev_host) = clock[clock.len() - 2];
        if last_host > prev_host {
            last_t.saturating_sub(prev_t) as f64 / (last_host - prev_host)
        } else {
            1_000_000.0
        }
    } else {
        1_000_000.0
    };
    let t = last_t as f64 + (host_ms - last_host) * slope;
    if t <= 0.0 {
        0
    } else {
        t.round() as u64
    }
}

fn load_recording(
    session_dir: &Path,
    entry: &Value,
    source: &str,
) -> Result<LoadedRecording, String> {
    let (samples_name, levels_name, samples_json_name) = recording_files(entry)?;
    let metadata = read_samples_json(session_dir, &samples_json_name)?;
    let interval_ns = metadata
        .get("interval_ns")
        .and_then(Value::as_u64)
        .filter(|&value| value > 0)
        .ok_or_else(|| "samples json needs interval_ns".to_string())?;
    let specs = channel_specs(&metadata)?;
    let analog_count = specs
        .iter()
        .filter(|(_, kind)| *kind == ChannelKind::Analog)
        .count()
        .max(1);
    let samples_path = session_dir.join(&samples_name);
    let levels_path = session_dir.join(&levels_name);
    let mut index = RecordingIndex::new(&specs, interval_ns, &samples_path);
    let bytes_per_interval = (analog_count * 12) as u64;
    let samples_size = std::fs::metadata(&samples_path)
        .map_err(|error| format!("read samples file {samples_name}: {error}"))?
        .len();
    let total_intervals = samples_size / bytes_per_interval;
    let levels_bytes = std::fs::read(&levels_path).unwrap_or_default();
    let mut levels: Vec<Levels> = levels_bytes
        .chunks_exact(8)
        .map(|bytes| {
            Levels::from_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ])
        })
        .collect();
    levels.sort_by_key(|level| level.interval);
    let mut samples_file = File::open(&samples_path)
        .map_err(|error| format!("open samples file {samples_name}: {error}"))?;
    let mut level_ptr = 0usize;
    let mut base = 0u64;
    while base < total_intervals {
        let fit = LOAD_CHUNK_INTERVALS.min(total_intervals - base);
        let byte_count = fit * bytes_per_interval;
        let mut bytes = vec![0u8; byte_count as usize];
        samples_file
            .read_exact(&mut bytes)
            .map_err(|error| format!("read samples file {samples_name}: {error}"))?;
        let triples = decode(&bytes, analog_count);
        while level_ptr < levels.len() && (levels[level_ptr].interval as u64) < base {
            level_ptr += 1;
        }
        let mut end_ptr = level_ptr;
        while end_ptr < levels.len() && (levels[end_ptr].interval as u64) < base + fit {
            end_ptr += 1;
        }
        index.append_block(&triples, &levels[level_ptr..end_ptr], base, fit);
        level_ptr = end_ptr;
        base += fit;
    }
    if let Some(gaps) = metadata.get("gaps").and_then(Value::as_array) {
        for gap in gaps {
            let from = gap.get("from").and_then(Value::as_u64).unwrap_or(0);
            let to = gap.get("to").and_then(Value::as_u64).unwrap_or(0);
            index.gap(Range { from, to });
        }
    }
    if let Some(settling) = metadata.get("settling").and_then(Value::as_array) {
        for range in settling {
            let from = range.get("from").and_then(Value::as_u64).unwrap_or(0);
            let to = range.get("to").and_then(Value::as_u64).unwrap_or(0);
            index.settling(Range { from, to });
        }
    }
    let mut settings: Vec<(u64, u32, bool)> = metadata
        .get("settings")
        .and_then(Value::as_array)
        .map(|settings| {
            settings
                .iter()
                .filter_map(|setting| {
                    let at = setting.get("at").and_then(Value::as_u64)?;
                    let voltage_mv = setting.get("voltage_mv").and_then(Value::as_u64)? as u32;
                    let output = setting.get("output").and_then(Value::as_bool)?;
                    Some((at, voltage_mv, output))
                })
                .collect()
        })
        .unwrap_or_default();
    settings.sort_by_key(|setting| setting.0);
    for (at, voltage_mv, output) in settings {
        index.voltage(at, if output { voltage_mv } else { 0 });
    }
    let _ = source;
    Ok(LoadedRecording {
        entry: entry.clone(),
        metadata,
        index,
    })
}

struct RecordingCache {
    entries: HashMap<(PathBuf, String), Arc<LoadedRecording>>,
    order: VecDeque<(PathBuf, String)>,
}

static RECORDING_CACHE: OnceLock<Mutex<RecordingCache>> = OnceLock::new();

/// Load a saved session recording, cached so repeated old-session questions stay cheap.
pub fn load_session_recording(
    logs_root: &Path,
    session_id: &str,
    source: &str,
) -> Result<Arc<LoadedRecording>, String> {
    if !safe_component(session_id) {
        return Err(format!("unknown session {session_id}"));
    }
    let dir = logs_root.join(session_id);
    if !dir.is_dir() || !dir.join("manifest.json").is_file() {
        return Err(format!("unknown session {session_id}"));
    }
    let manifest = read_manifest(&dir)?;
    let entry = find_recording_entry(&manifest, source)
        .ok_or_else(|| format!("unknown instrument source {source}"))?;
    let key = (dir.clone(), source.to_string());
    {
        let cache = RECORDING_CACHE.get_or_init(|| {
            Mutex::new(RecordingCache {
                entries: HashMap::new(),
                order: VecDeque::new(),
            })
        });
        let guard = cache.lock().unwrap();
        if let Some(loaded) = guard.entries.get(&key) {
            return Ok(loaded.clone());
        }
    }
    let loaded = Arc::new(load_recording(&dir, entry, source)?);
    {
        let cache = RECORDING_CACHE.get_or_init(|| {
            Mutex::new(RecordingCache {
                entries: HashMap::new(),
                order: VecDeque::new(),
            })
        });
        let mut guard = cache.lock().unwrap();
        guard.entries.insert(key.clone(), loaded.clone());
        guard.order.push_back(key.clone());
        while guard.order.len() > MAX_CACHED_RECORDINGS {
            if let Some(old) = guard.order.pop_front() {
                guard.entries.remove(&old);
            }
        }
    }
    Ok(loaded)
}
