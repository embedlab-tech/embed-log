//! Session recording files of an instrument source. Contract, sections 2 and 3.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use embed_log_instrument::query::{Range, Stats, Window};
use embed_log_instrument::record::{encode, Levels, Triple};
use serde_json::{json, Value};

use super::history::RecordingIndex;
use super::{Channel, ChannelKind, Gap, GapReason, InstrumentInfo};
use crate::session::manager::atomic_write_file;

pub(super) fn host_ms_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

#[derive(Debug, Clone)]
pub(super) struct SettingRecord {
    pub at: u64,
    pub output: bool,
    pub voltage_mv: u32,
    pub requested_by: String,
    pub confirmed: bool,
}

/// The files and metadata of one recording session.
pub(super) struct Recorder {
    source: String,
    driver: String,
    model: String,
    channels: Vec<Channel>,
    interval_ns: u64,
    analog_count: usize,
    max_session_size_bytes: u64,
    dir: PathBuf,
    samples_file: File,
    levels_file: File,
    samples_bytes: u64,
    intervals: u64,
    full: bool,
    gaps: Vec<Gap>,
    settling: Vec<(u64, u64)>,
    settings: Vec<SettingRecord>,
    clock: Vec<(u64, f64)>,
    captures: Vec<Value>,
    last_json_write: Instant,
    next_clock_second_ns: u64,
    pending_gap_clock_t: Option<u64>,
    anchor_t: u64,
    anchor_host_ms: f64,
    index: RecordingIndex,
}

impl Recorder {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        dir: &Path,
        source: &str,
        driver: &str,
        info: &InstrumentInfo,
        interval_ns: u64,
        max_session_size_bytes: u64,
        initial_setting: Option<SettingRecord>,
    ) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let samples_file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(dir.join(format!("{source}.samples")))?;
        let levels_file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(dir.join(format!("{source}.levels")))?;
        let analog_count = info
            .channels
            .iter()
            .filter(|channel| channel.kind == ChannelKind::Analog)
            .count()
            .max(1);
        let mut settings = Vec::new();
        if let Some(setting) = &initial_setting {
            settings.push(setting.clone());
        }
        let start_host_ms = host_ms_now();
        let channel_specs: Vec<(String, ChannelKind)> = info
            .channels
            .iter()
            .map(|channel| (channel.id.clone(), channel.kind))
            .collect();
        let samples_path = dir.join(format!("{source}.samples"));
        let mut index = RecordingIndex::new(&channel_specs, interval_ns, &samples_path);
        if let Some(setting) = &initial_setting {
            index.voltage(
                setting.at,
                if setting.output {
                    setting.voltage_mv
                } else {
                    0
                },
            );
        }
        let mut recorder = Self {
            source: source.to_string(),
            driver: driver.to_string(),
            model: info.model.clone(),
            channels: info.channels.clone(),
            interval_ns,
            analog_count,
            max_session_size_bytes,
            dir: dir.to_path_buf(),
            samples_file,
            levels_file,
            samples_bytes: 0,
            intervals: 0,
            full: false,
            gaps: Vec::new(),
            settling: Vec::new(),
            settings,
            clock: vec![(0, start_host_ms)],
            captures: Vec::new(),
            last_json_write: Instant::now(),
            next_clock_second_ns: 1_000_000_000,
            pending_gap_clock_t: None,
            anchor_t: 0,
            anchor_host_ms: start_host_ms,
            index,
        };
        recorder.write_json();
        Ok(recorder)
    }

    pub fn add_setting(&mut self, setting: SettingRecord) {
        if self.settings.last().is_some_and(|last| {
            last.at == setting.at
                && last.output == setting.output
                && last.voltage_mv == setting.voltage_mv
                && last.requested_by == setting.requested_by
                && last.confirmed == setting.confirmed
        }) {
            return;
        }
        let at = setting.at;
        let voltage = if setting.output {
            setting.voltage_mv
        } else {
            0
        };
        self.index.voltage(at, voltage);
        self.settings.push(setting);
    }

    pub fn add_settling_range(&mut self, from: u64, to: u64) {
        if to > from {
            self.settling.push((from, to));
            self.index.settling(Range { from, to });
        }
    }

    pub(super) fn stats(&self, channel: &str, range: Range) -> Option<Stats> {
        self.index.stats(channel, range)
    }

    pub(super) fn window(&self, channel: &str, range: Range, px: usize) -> Option<Window> {
        self.index.window(channel, range, px)
    }

    pub(super) fn recorded_end(&self) -> u64 {
        self.index.recorded_end()
    }

    pub fn captures_json(&self) -> Vec<Value> {
        self.captures.clone()
    }

    /// Write one capture file and record it in `samples.json`. Returns its file name.
    pub fn save_capture(&mut self, from: u64, to: u64, bytes: &[u8]) -> Result<String, String> {
        let file = format!("{}.capture-{:03}.bin", self.source, self.captures.len() + 1);
        let path = self.dir.join(&file);
        atomic_write_file(&path, bytes)
            .map_err(|error| format!("write capture {}: {error}", path.display()))?;
        self.captures
            .push(json!({"file": file, "from": from, "to": to}));
        self.write_json();
        Ok(file)
    }

    fn push_clock_pair(&mut self, t: u64, host_ms: f64) {
        let pos = self.clock.partition_point(|&(entry_t, _)| entry_t < t);
        if pos > 0 && self.clock[pos - 1].0 == t {
            self.clock[pos - 1].1 = host_ms;
        } else if pos < self.clock.len() && self.clock[pos].0 == t {
            self.clock[pos].1 = host_ms;
        } else {
            self.clock.insert(pos, (t, host_ms));
        }
    }

    pub(super) fn host_at(&self, t: u64) -> f64 {
        let delta_ns = t as i128 - self.anchor_t as i128;
        self.anchor_host_ms + delta_ns as f64 / 1_000_000.0
    }

    pub(super) fn json_value(&self) -> Value {
        let mut pairs = self.clock.clone();
        let end_ns = self.intervals.saturating_mul(self.interval_ns);
        if end_ns > 0 {
            let host_ms = host_ms_now();
            if pairs.last().is_some_and(|&(t, _)| t >= end_ns) {
                if let Some((_t, host)) = pairs.iter_mut().find(|(t, _)| *t == end_ns) {
                    *host = host_ms;
                } else {
                    pairs.push((end_ns, host_ms));
                    pairs.sort_by_key(|&(t, _)| t);
                }
            } else {
                pairs.push((end_ns, host_ms));
            }
        }
        let clock: Vec<Value> = pairs
            .iter()
            .map(|(t, host_ms)| json!([t, host_ms]))
            .collect();
        let gaps: Vec<Value> = self
            .gaps
            .iter()
            .map(|gap| {
                json!({
                    "from": gap.from,
                    "to": gap.to,
                    "lost": gap.lost,
                    "reason": match gap.reason {
                        GapReason::Samples => "samples",
                        GapReason::Disconnected => "disconnected",
                    },
                })
            })
            .collect();
        let settling: Vec<Value> = self
            .settling
            .iter()
            .map(|(from, to)| json!({"from": from, "to": to}))
            .collect();
        let settings: Vec<Value> = self
            .settings
            .iter()
            .map(|setting| {
                json!({
                    "at": setting.at,
                    "output": setting.output,
                    "voltage_mv": setting.voltage_mv,
                    "requested_by": setting.requested_by,
                    "confirmed": setting.confirmed,
                })
            })
            .collect();
        json!({
            "version": 1,
            "source": self.source,
            "driver": self.driver,
            "model": self.model,
            "interval_ns": self.interval_ns,
            "channels": self.channels,
            "intervals": self.intervals,
            "clock": clock,
            "gaps": gaps,
            "settling": settling,
            "settings": settings,
            "captures": self.captures,
            "full": self.full,
        })
    }

    pub fn write_json(&mut self) {
        let path = self.dir.join(format!("{}.samples.json", self.source));
        if let Ok(bytes) = serde_json::to_vec(&self.json_value()) {
            if let Err(error) = atomic_write_file(&path, &bytes) {
                tracing::warn!("[{}] write {}: {error}", self.source, path.display());
            }
        }
        self.last_json_write = Instant::now();
    }

    fn maybe_write_json(&mut self) {
        if self.last_json_write.elapsed().as_secs() >= 1 {
            self.write_json();
        }
    }

    pub fn flush_json(&mut self) {
        self.write_json();
    }

    /// Writes one block of intervals and levels. Returns the warning when the size limit stops recording.
    pub fn record_block(
        &mut self,
        triples: &[Triple],
        levels: &[Levels],
        base_interval: u64,
        gap: Option<Gap>,
    ) -> Option<String> {
        if self.full {
            self.maybe_write_json();
            return None;
        }
        let intervals = triples.len() / self.analog_count;
        let interval_bytes = self.analog_count * 12;
        let mut warning = None;
        let mut fit = intervals;
        if intervals > 0 && interval_bytes > 0 {
            let remaining = self
                .max_session_size_bytes
                .saturating_sub(self.samples_bytes);
            fit = ((remaining / interval_bytes as u64) as usize).min(intervals);
            if fit < intervals {
                self.full = true;
                warning = Some(format!(
                    "recording stopped: max_session_size {} bytes reached; log lines and controls continue",
                    self.max_session_size_bytes
                ));
            }
            if fit > 0 {
                let bytes = encode(&triples[..fit * self.analog_count]);
                if let Err(error) = self.samples_file.write_all(&bytes) {
                    tracing::warn!("[{}] write samples: {error}", self.source);
                }
                self.samples_bytes += bytes.len() as u64;
                self.intervals += fit as u64;
                let end_interval = base_interval.saturating_add(fit as u64);
                let mut level_bytes = Vec::new();
                for level in levels {
                    let interval = level.interval as u64;
                    if interval >= base_interval && interval < end_interval {
                        level_bytes.extend_from_slice(&level.to_bytes());
                    }
                }
                if !level_bytes.is_empty() {
                    if let Err(error) = self.levels_file.write_all(&level_bytes) {
                        tracing::warn!("[{}] write levels: {error}", self.source);
                    }
                }
                self.index.append_block(
                    &triples[..fit * self.analog_count],
                    levels,
                    base_interval,
                    fit as u64,
                );
            }
        }
        if gap.is_some() && fit == intervals {
            if let Some(gap) = gap {
                self.gaps.push(gap);
                self.index.gap(Range {
                    from: gap.from,
                    to: gap.to,
                });
                self.pending_gap_clock_t = Some(gap.to);
            }
        }
        if gap.is_none() && intervals > 0 && fit > 0 {
            let recorded_ns = base_interval
                .saturating_add(fit as u64)
                .saturating_mul(self.interval_ns);
            let first_block = self.anchor_t == 0;
            self.anchor_t = recorded_ns;
            self.anchor_host_ms = host_ms_now();
            if first_block {
                let host_ms = self.host_at(0);
                self.push_clock_pair(0, host_ms);
            }
        }
        if gap.is_none() && intervals > 0 {
            if let Some(t) = self.pending_gap_clock_t.take() {
                let host_ms = self.host_at(t);
                self.push_clock_pair(t, host_ms);
            }
        }
        let recorded_ns = base_interval
            .saturating_add(fit as u64)
            .saturating_mul(self.interval_ns);
        while self.next_clock_second_ns <= recorded_ns {
            let boundary = self.next_clock_second_ns;
            let host_ms = self.host_at(boundary);
            self.push_clock_pair(boundary, host_ms);
            self.next_clock_second_ns = self.next_clock_second_ns.saturating_add(1_000_000_000);
        }
        if warning.is_some() {
            self.write_json();
        } else {
            self.maybe_write_json();
        }
        warning
    }
}
