//! Instrument sources: one shared runtime for every driver. Contract, sections 4, 5 and 7.
//!
//! A driver only supplies calibrated samples and accepts typed commands. Reading runs in
//! its own thread; summary lines go through the normal log channel, samples never do.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use chrono::Local;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::config::policy::{
    check_policy, format_duration_ns, InstrumentMode, InstrumentPolicy, OnExit, PolicyCheck,
    PolicyRule, PolicyValue,
};
use crate::models::LogEntry;
use embed_log_instrument::query::Window;
pub use embed_log_instrument::query::{Range, Stats};
use embed_log_instrument::record::{Levels, Reducer, Triple};

mod history;
mod http;
mod ppk2;
mod recording;
mod sim;
pub use history::{
    host_to_recording_t, load_session_recording, recording_clock, stats_json, LoadedRecording,
};
pub use http::api_instrument_question_handler;
pub use ppk2::Ppk2Driver;
use recording::{host_ms_now, Recorder, SettingRecord};
pub use sim::SimDriver;

#[derive(Debug, thiserror::Error)]
pub enum InstrumentError {
    #[error("disconnected")]
    Disconnected,
    #[error("stopped")]
    Stopped,
    #[error("{0}")]
    Other(String),
}

pub type InstrumentResult<T> = std::result::Result<T, InstrumentError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelKind {
    Analog,
    Digital,
}

#[derive(Debug, Clone, Serialize)]
pub struct Channel {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub kind: ChannelKind,
    /// Samples per second of this channel.
    pub rate: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ControlKind {
    Switch,
    Number,
}

#[derive(Debug, Clone, Serialize)]
pub struct Control {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: ControlKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstrumentInfo {
    pub model: String,
    pub channels: Vec<Channel>,
    pub controls: Vec<Control>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ControlValue {
    Switch(bool),
    Number(i64),
}

impl ControlValue {
    pub fn as_json(self) -> serde_json::Value {
        match self {
            Self::Switch(value) => serde_json::json!(value),
            Self::Number(value) => serde_json::json!(value),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Confirmed,
    Sent,
}

impl Applied {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Sent => "sent",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Sample {
    /// Calibrated values of the analog channels, in channel order.
    pub amps: Vec<f32>,
    /// Digital levels; bit 0 is D0.
    pub levels: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapReason {
    Samples,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    pub from: u64,
    pub to: u64,
    pub lost: Option<u64>,
    pub reason: GapReason,
}

/// The next block of calibrated samples, or a gap.
#[derive(Debug, Clone)]
pub enum SampleBlock {
    Samples(Vec<Sample>),
    Gap(Gap),
}

/// The interface every instrument driver implements.
pub trait InstrumentDriver: Send {
    fn info(&self) -> &InstrumentInfo;
    fn start(&mut self) -> InstrumentResult<()>;
    fn read(&mut self) -> InstrumentResult<SampleBlock>;
    /// Returns once the command has been handed to the device.
    fn set(&mut self, control: &str, value: ControlValue) -> InstrumentResult<Applied>;
    /// Stops an ongoing measurement stream and leaves the device in its safe state, when needed.
    fn reset_safe(&mut self) -> InstrumentResult<()> {
        Ok(())
    }
}

/// The state shared with the rest of the server.
#[derive(Debug, Clone, Serialize)]
pub struct InstrumentState {
    pub connected: bool,
    pub output: bool,
    pub voltage_mv: u32,
    pub settling: bool,
    pub requested_by: String,
    pub confirmed: bool,
    pub current: Option<f64>,
}

/// Fixed-size full-detail buffer of the most recent samples.
struct RawRing {
    analog_count: usize,
    bytes_per_sample: usize,
    capacity_slots: usize,
    buf: Vec<u8>,
    end_index: u64,
}

impl RawRing {
    fn new(rate: u64, recent_ns: u64, analog_count: usize) -> Self {
        let analog_count = analog_count.max(1);
        let bytes_per_sample = analog_count * 4 + 1;
        let capacity_slots = ((recent_ns as u128 * rate.max(1) as u128) / 1_000_000_000) as usize;
        let buf = vec![0u8; capacity_slots.saturating_mul(bytes_per_sample)];
        Self {
            analog_count,
            bytes_per_sample,
            capacity_slots,
            buf,
            end_index: 0,
        }
    }

    fn reset(&mut self) {
        self.end_index = 0;
    }

    fn encode_samples(&self, samples: &[Sample]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(samples.len() * self.bytes_per_sample);
        for sample in samples {
            for channel in 0..self.analog_count {
                let value = sample.amps.get(channel).copied().unwrap_or(f32::NAN);
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            bytes.push(sample.levels);
        }
        bytes
    }

    fn nan_record(&self) -> Vec<u8> {
        let mut record = Vec::with_capacity(self.bytes_per_sample);
        for _ in 0..self.analog_count {
            record.extend_from_slice(&f32::NAN.to_le_bytes());
        }
        record.push(0);
        record
    }

    fn append_encoded(&mut self, encoded: &[u8], count: u64) {
        if count == 0 {
            return;
        }
        let cap = self.capacity_slots;
        if cap == 0 {
            self.end_index = self.end_index.saturating_add(count);
            return;
        }
        let copy_slots = (count as usize).min(cap);
        let encoded_slots = encoded.len() / self.bytes_per_sample;
        let mut src_slot = encoded_slots.saturating_sub(copy_slots);
        let new_end = self.end_index.saturating_add(count);
        let first_abs = new_end.saturating_sub(copy_slots as u64);
        let mut dst_slot = (first_abs % cap as u64) as usize;
        let mut remaining = copy_slots;
        while remaining > 0 {
            let n = remaining.min(cap - dst_slot);
            let src_off = src_slot * self.bytes_per_sample;
            let dst_off = dst_slot * self.bytes_per_sample;
            let bytes = n * self.bytes_per_sample;
            self.buf[dst_off..dst_off + bytes].copy_from_slice(&encoded[src_off..src_off + bytes]);
            src_slot += n;
            remaining -= n;
            dst_slot = 0;
        }
        self.end_index = new_end;
    }

    fn append_lost(&mut self, count: u64) {
        if count == 0 {
            return;
        }
        let cap = self.capacity_slots;
        if cap == 0 {
            self.end_index = self.end_index.saturating_add(count);
            return;
        }
        let nan = self.nan_record();
        let copy_slots = (count as usize).min(cap);
        let new_end = self.end_index.saturating_add(count);
        let first_abs = new_end.saturating_sub(copy_slots as u64);
        let mut dst_slot = (first_abs % cap as u64) as usize;
        let chunk_slots = copy_slots.min(4096);
        let chunk = nan.repeat(chunk_slots);
        let mut remaining = copy_slots;
        while remaining > 0 {
            let n = remaining.min(cap - dst_slot).min(chunk_slots);
            let dst_off = dst_slot * self.bytes_per_sample;
            let bytes = n * self.bytes_per_sample;
            self.buf[dst_off..dst_off + bytes].copy_from_slice(&chunk[..bytes]);
            remaining -= n;
            dst_slot = (dst_slot + n) % cap;
        }
        self.end_index = new_end;
    }

    fn stored_slots(&self) -> u64 {
        self.end_index.min(self.capacity_slots as u64)
    }

    fn extract(&self, from_index: u64, to_index: u64) -> Vec<u8> {
        let cap = self.capacity_slots;
        if cap == 0 || to_index <= from_index {
            return Vec::new();
        }
        let count = (to_index - from_index) as usize;
        let mut out = Vec::with_capacity(count * self.bytes_per_sample);
        let mut slot = (from_index % cap as u64) as usize;
        let mut remaining = count;
        while remaining > 0 {
            let n = remaining.min(cap - slot);
            let src_off = slot * self.bytes_per_sample;
            let bytes = n * self.bytes_per_sample;
            out.extend_from_slice(&self.buf[src_off..src_off + bytes]);
            remaining -= n;
            slot = 0;
        }
        out
    }
}

fn append_repeated(out: &mut Vec<u8>, record: &[u8], count: usize) {
    if record.is_empty() || count == 0 {
        return;
    }
    let chunk_slots = count.min(4096);
    let chunk = record.repeat(chunk_slots);
    let mut remaining = count;
    while remaining > 0 {
        let n = remaining.min(chunk_slots);
        out.extend_from_slice(&chunk[..n * record.len()]);
        remaining -= n;
    }
}

struct ActiveCapture {
    start_index: u64,
    end_index: u64,
    from_ns: u64,
    to_ns: u64,
    bytes: Vec<u8>,
    samples: u64,
    lost: u64,
}

#[derive(Debug, Clone)]
struct CaptureOutcome {
    file: String,
    from_ns: u64,
    to_ns: u64,
    samples: u64,
    lost: u64,
}

type CaptureResult = Result<CaptureOutcome, InstrumentFailure>;

struct SharedState {
    connected: bool,
    output: bool,
    voltage_mv: u32,
    settling: bool,
    requested_by: String,
    confirmed: bool,
    current: Option<f64>,
    /// The intervals of the last second: recording time and (avg, min, max) of `current`.
    recent: VecDeque<(u64, Triple)>,
    /// Recording time at the end of the last processed interval.
    recorded_ns: u64,
    /// Start of the active settling period, and the intervals watched to detect its end.
    settle_start_ns: u64,
    settle_window: VecDeque<(u64, f32)>,
    /// Whether a voltage value has been sent to the device since the last connection.
    voltage_sent: bool,
    /// Reduction of incoming samples and the recording time (interval index) in this session.
    reducer: Reducer,
    base: u64,
    /// The session recording files, once a session directory is known.
    recorder: Option<Recorder>,
    /// Recording time and host time when a read error lost the connection.
    disconnect_outage: Option<(u64, f64)>,
    /// The last `recent` seconds of full detail, fixed size.
    raw: RawRing,
    /// A capture currently collecting samples from now.
    capture: Option<ActiveCapture>,
    /// Completed capture answer waiting for the command handler.
    capture_result: Option<CaptureResult>,
}

impl SharedState {
    fn append_raw_samples(&mut self, samples: &[Sample]) {
        let count = samples.len() as u64;
        if count == 0 {
            return;
        }
        let old_end = self.raw.end_index;
        let encoded = self.raw.encode_samples(samples);
        let bytes_per_sample = self.raw.bytes_per_sample;
        if let Some(capture) = self.capture.as_mut() {
            let from = old_end.max(capture.start_index);
            let to = old_end.saturating_add(count).min(capture.end_index);
            if to > from {
                let off = ((from - old_end) as usize) * bytes_per_sample;
                let len = ((to - from) as usize) * bytes_per_sample;
                capture.bytes.extend_from_slice(&encoded[off..off + len]);
                capture.samples += to - from;
            }
        }
        self.raw.append_encoded(&encoded, count);
    }

    fn append_lost_samples(&mut self, count: u64) {
        if count == 0 {
            return;
        }
        let old_end = self.raw.end_index;
        let nan = self.raw.nan_record();
        if let Some(capture) = self.capture.as_mut() {
            let from = old_end.max(capture.start_index);
            let to = old_end.saturating_add(count).min(capture.end_index);
            if to > from {
                let slots = (to - from) as usize;
                append_repeated(&mut capture.bytes, &nan, slots);
                capture.samples += slots as u64;
                capture.lost += slots as u64;
            }
        }
        self.raw.append_lost(count);
    }

    fn try_finish_capture(&mut self) {
        let ready = self
            .capture
            .as_ref()
            .is_some_and(|capture| self.raw.end_index >= capture.end_index);
        if !ready {
            return;
        }
        let Some(capture) = self.capture.take() else {
            return;
        };
        let expected = capture.end_index.saturating_sub(capture.start_index);
        let result = match self.recorder.as_mut() {
            Some(recorder) => recorder
                .save_capture(capture.from_ns, capture.to_ns, &capture.bytes)
                .map(|file| CaptureOutcome {
                    file,
                    from_ns: capture.from_ns,
                    to_ns: capture.to_ns,
                    samples: expected,
                    lost: capture.lost,
                })
                .map_err(|message| InstrumentFailure::not_available(message, json!({}))),
            None => Err(InstrumentFailure::not_available(
                "no session recording is available for capture".to_string(),
                json!({}),
            )),
        };
        self.capture_result = Some(result);
    }

    fn close_settling_range(&mut self, to: u64) {
        if self.settling {
            if let Some(recorder) = self.recorder.as_mut() {
                recorder.add_settling_range(self.settle_start_ns, to);
            }
        }
    }

    fn begin_settling(&mut self) {
        if self.settling {
            self.close_settling_range(self.recorded_ns);
        }
        self.settling = true;
        self.settle_start_ns = self.recorded_ns;
        self.settle_window.clear();
        self.recent.clear();
        self.current = None;
    }

    fn apply_command(
        &mut self,
        control: &str,
        value: ControlValue,
        applied: Applied,
        requested_by: &str,
    ) {
        match (control, value) {
            ("output", ControlValue::Switch(false)) => {
                self.close_settling_range(self.recorded_ns);
                self.output = false;
                self.settling = false;
                self.settle_window.clear();
                self.settle_start_ns = 0;
            }
            ("output", ControlValue::Switch(true)) => {
                self.output = true;
                self.begin_settling();
            }
            ("voltage", ControlValue::Number(mv)) => {
                self.voltage_mv = mv as u32;
                self.begin_settling();
            }
            _ => {}
        }
        self.requested_by = requested_by.to_string();
        self.confirmed = applied == Applied::Confirmed;
        if let Some(recorder) = self.recorder.as_mut() {
            recorder.add_setting(SettingRecord {
                at: self.recorded_ns,
                output: self.output,
                voltage_mv: self.voltage_mv,
                requested_by: requested_by.to_string(),
                confirmed: self.confirmed,
            });
        }
        self.current = current_value(&self.recent, self.connected, self.settling);
    }

    fn snapshot(&self) -> InstrumentState {
        InstrumentState {
            connected: self.connected,
            output: self.output,
            voltage_mv: self.voltage_mv,
            settling: self.settling,
            requested_by: self.requested_by.clone(),
            confirmed: self.confirmed,
            current: self.current,
        }
    }
}

pub struct RuntimeConfig {
    pub driver: String,
    pub mode: InstrumentMode,
    pub voltage_mv: u32,
    pub on_exit: OnExit,
    pub interval_ns: u64,
    pub recent_ns: u64,
    pub max_session_size_bytes: u64,
    pub policy: Option<InstrumentPolicy>,
}

/// A refused instrument command, ready for the CLI and control WebSocket.
#[derive(Debug, Clone)]
pub struct InstrumentFailure {
    pub code: &'static str,
    pub message: String,
    pub details: Value,
}

impl InstrumentFailure {
    pub fn to_json(&self) -> Value {
        json!({
            "code": self.code,
            "message": self.message,
            "details": self.details,
        })
    }

    fn invalid_value(message: String, details: Value) -> Self {
        Self {
            code: "INVALID_VALUE",
            message,
            details,
        }
    }

    fn not_connected(message: String, details: Value) -> Self {
        Self {
            code: "NOT_CONNECTED",
            message,
            details,
        }
    }

    fn not_available(message: String, details: Value) -> Self {
        Self {
            code: "NOT_AVAILABLE",
            message,
            details,
        }
    }
}

fn policy_failure(source: &str, rule: &PolicyRule) -> InstrumentFailure {
    InstrumentFailure {
        code: "POLICY_DENIED",
        message: format!("{source}: {}", rule.message),
        details: json!({
            "rule": rule.rule,
            "value": rule.value,
            "min": rule.min,
            "max": rule.max,
        }),
    }
}

fn count_lost_samples(bytes: &[u8], bytes_per_sample: usize) -> u64 {
    bytes
        .chunks_exact(bytes_per_sample)
        .filter(|slot| {
            slot.len() >= 5 && f32::from_le_bytes([slot[0], slot[1], slot[2], slot[3]]).is_nan()
        })
        .count() as u64
}

/// The answer to a successful set command.
#[derive(Debug, Clone)]
pub struct SetOutcome {
    pub source: String,
    pub control: String,
    pub value: Value,
    pub applied: Applied,
    pub state: InstrumentState,
    pub changed: bool,
    pub message: String,
}

/// One runtime that works for every driver. It never asks which driver it has.
pub struct InstrumentRuntime {
    source_name: String,
    driver: Mutex<Box<dyn InstrumentDriver>>,
    info: InstrumentInfo,
    config: RuntimeConfig,
    state: Mutex<SharedState>,
    shutdown_flag: AtomicBool,
    log_tx: Mutex<Option<mpsc::Sender<LogEntry>>>,
}

impl InstrumentRuntime {
    pub fn new(
        source_name: String,
        driver: Box<dyn InstrumentDriver>,
        config: RuntimeConfig,
    ) -> Self {
        let info = driver.info().clone();
        let channels = info
            .channels
            .iter()
            .filter(|channel| channel.kind == ChannelKind::Analog)
            .count()
            .max(1);
        let rate = info
            .channels
            .iter()
            .find(|channel| channel.kind == ChannelKind::Analog)
            .map(|channel| channel.rate)
            .unwrap_or(0);
        let reducer = Reducer::new(rate, config.interval_ns, channels);
        let raw = RawRing::new(rate as u64, config.recent_ns, channels);
        Self {
            source_name,
            driver: Mutex::new(driver),
            info,
            state: Mutex::new(SharedState {
                connected: false,
                output: false,
                voltage_mv: config.voltage_mv,
                settling: false,
                requested_by: "config".to_string(),
                confirmed: false,
                current: None,
                recent: VecDeque::new(),
                recorded_ns: 0,
                settle_start_ns: 0,
                settle_window: VecDeque::new(),
                voltage_sent: false,
                reducer,
                base: 0,
                recorder: None,
                disconnect_outage: None,
                raw,
                capture: None,
                capture_result: None,
            }),
            config,
            shutdown_flag: AtomicBool::new(false),
            log_tx: Mutex::new(None),
        }
    }

    pub fn set_log_sender(&self, tx: mpsc::Sender<LogEntry>) {
        *self.log_tx.lock().unwrap() = Some(tx);
    }

    pub fn state(&self) -> InstrumentState {
        self.state.lock().unwrap().snapshot()
    }

    fn open_recorder(
        &self,
        state: &mut SharedState,
        dir: PathBuf,
        initial_setting: Option<SettingRecord>,
    ) {
        state.recorder = None;
        match Recorder::open(
            &dir,
            &self.source_name,
            &self.config.driver,
            &self.info,
            self.config.interval_ns,
            self.config.max_session_size_bytes,
            initial_setting,
        ) {
            Ok(recorder) => state.recorder = Some(recorder),
            Err(error) => tracing::warn!("[{}] recording unavailable: {error}", self.source_name),
        }
    }

    /// Start writing the recording files into the session directory.
    pub fn set_session_dir(&self, dir: PathBuf) {
        let mut state = self.state.lock().unwrap();
        let initial_setting = SettingRecord {
            at: 0,
            output: state.output,
            voltage_mv: state.voltage_mv,
            requested_by: state.requested_by.clone(),
            confirmed: state.confirmed,
        };
        self.open_recorder(&mut state, dir, Some(initial_setting));
        state.reducer = Reducer::new(
            self.analog_rate() as u32,
            self.config.interval_ns,
            self.analog_channel_count(),
        );
        state.base = 0;
        state.recorded_ns = 0;
        state.settle_start_ns = 0;
        state.settle_window.clear();
        state.recent.clear();
        state.disconnect_outage = None;
        state.raw.reset();
        state.capture = None;
        state.capture_result = None;
        state.current = current_value(&state.recent, state.connected, state.settling);
    }

    /// Finish the old recording and start a new one at t = 0 in the new session.
    pub fn reset_session(&self, dir: PathBuf) {
        let mut state = self.state.lock().unwrap();
        if let Some(recorder) = state.recorder.as_mut() {
            recorder.flush_json();
        }
        let initial_setting = SettingRecord {
            at: 0,
            output: state.output,
            voltage_mv: state.voltage_mv,
            requested_by: state.requested_by.clone(),
            confirmed: state.confirmed,
        };
        self.open_recorder(&mut state, dir, Some(initial_setting));
        state.reducer = Reducer::new(
            self.analog_rate() as u32,
            self.config.interval_ns,
            self.analog_channel_count(),
        );
        state.base = 0;
        state.recorded_ns = 0;
        state.settle_start_ns = 0;
        state.settle_window.clear();
        state.recent.clear();
        state.disconnect_outage = None;
        state.raw.reset();
        state.capture = None;
        state.capture_result = None;
        state.current = current_value(&state.recent, state.connected, state.settling);
    }

    /// Manifest entry naming the recording files of this source.
    pub fn manifest_entry(&self) -> Value {
        let captures = self
            .state
            .lock()
            .unwrap()
            .recorder
            .as_ref()
            .map(Recorder::captures_json)
            .unwrap_or_default();
        json!({
            "source": self.source_name,
            "driver": self.config.driver,
            "model": self.info.model,
            "files": [
                format!("{}.samples", self.source_name),
                format!("{}.levels", self.source_name),
                format!("{}.samples.json", self.source_name),
            ],
            "captures": captures,
            "policy": self.policy_json(),
            "controls": self.controls_json(),
        })
    }

    fn channels_json(&self) -> Vec<Value> {
        self.info
            .channels
            .iter()
            .map(|channel| {
                json!({
                    "id": channel.id,
                    "unit": channel.unit,
                    "kind": channel.kind,
                    "rate": channel.rate,
                })
            })
            .collect()
    }

    fn policy_json(&self) -> Value {
        self.config
            .policy
            .as_ref()
            .and_then(|policy| serde_json::to_value(policy).ok())
            .unwrap_or(Value::Null)
    }

    fn controls_json(&self) -> Value {
        let controls: Vec<Value> = self
            .info
            .controls
            .iter()
            .map(|control| {
                json!({
                    "id": control.id,
                    "type": control.kind,
                    "unit": control.unit,
                    "min": control.min,
                    "max": control.max,
                    "allowed": self.allowed_for_control(&control.id),
                })
            })
            .collect();
        json!(controls)
    }

    /// Recorded time of the latest recorded interval, or None without a session.
    pub fn recorded_end(&self) -> Option<u64> {
        self.state
            .lock()
            .unwrap()
            .recorder
            .as_ref()
            .map(Recorder::recorded_end)
    }

    /// Current recording metadata, including the live gaps, settling and settings.
    pub fn recording_json(&self) -> Option<Value> {
        self.state
            .lock()
            .unwrap()
            .recorder
            .as_ref()
            .map(Recorder::json_value)
    }

    /// Statistics over the live recording.
    pub fn stats_for(&self, channel: &str, range: Range) -> Result<Option<Stats>, String> {
        let state = self.state.lock().unwrap();
        let recorder = state
            .recorder
            .as_ref()
            .ok_or_else(|| format!("{} has no session recording", self.source_name))?;
        Ok(recorder.stats(channel, range))
    }

    /// Window over the live recording.
    pub fn window_for(
        &self,
        channel: &str,
        range: Range,
        px: usize,
    ) -> Result<Option<Window>, String> {
        let state = self.state.lock().unwrap();
        let recorder = state
            .recorder
            .as_ref()
            .ok_or_else(|| format!("{} has no session recording", self.source_name))?;
        Ok(recorder.window(channel, range, px))
    }

    /// The `info` answer for the live session.
    pub fn info_json(&self) -> Option<Value> {
        let (mut value, end, state) = {
            let state = self.state.lock().unwrap();
            let recorder = state.recorder.as_ref()?;
            (
                recorder.json_value(),
                recorder.recorded_end(),
                state.snapshot(),
            )
        };
        if let Some(object) = value.as_object_mut() {
            object.remove("intervals");
            object.insert("end".to_string(), json!(end));
            object.insert("live".to_string(), json!(true));
            object.insert("mode".to_string(), json!(self.config.mode.as_str()));
            object.insert("policy".to_string(), self.policy_json());
            object.insert("controls".to_string(), self.controls_json());
            object.insert(
                "state".to_string(),
                serde_json::to_value(state).unwrap_or(Value::Null),
            );
        }
        Some(value)
    }

    /// Write the current state line into the active session's log stream.
    pub fn log_current_state(&self) {
        let tx = self.log_tx.lock().unwrap().clone();
        if let Some(tx) = tx {
            if let Err(error) = tx.try_send(LogEntry::new(
                Local::now(),
                self.source_name.clone(),
                self.state_line(),
            )) {
                tracing::warn!(
                    "[{}] state line after rotation not queued: {error}",
                    self.source_name
                );
            }
        }
    }

    fn allowed_for_control(&self, control: &str) -> Value {
        let Some(policy) = self.config.policy.as_ref() else {
            return Value::Null;
        };
        match control {
            "output" if policy.output.is_some() => json!(true),
            "voltage" | "voltage_mv" => match policy.voltage_mv.as_ref() {
                Some(range) => json!({"min": range.min, "max": range.max}),
                None => Value::Null,
            },
            _ => Value::Null,
        }
    }

    pub fn list_json(&self) -> Value {
        let state = self.state();
        json!({
            "source": self.source_name,
            "driver": self.config.driver,
            "model": self.info.model,
            "connected": state.connected,
            "output": state.output,
            "voltage_mv": state.voltage_mv,
        })
    }

    pub fn describe_json(&self) -> Value {
        let state = self.state();
        json!({
            "source": self.source_name,
            "driver": self.config.driver,
            "model": self.info.model,
            "mode": self.config.mode.as_str(),
            "connected": state.connected,
            "channels": self.channels_json(),
            "controls": self.controls_json(),
            "policy": self.policy_json(),
            "state": state,
        })
    }

    /// Parse a control WebSocket value and send it with the shared checks.
    pub fn submit_json(
        &self,
        control: &str,
        value_json: &Value,
        origin: &str,
    ) -> Result<SetOutcome, InstrumentFailure> {
        let Some(control_def) = self
            .info
            .controls
            .iter()
            .find(|available| available.id == control)
        else {
            let names = self
                .info
                .controls
                .iter()
                .map(|available| available.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(InstrumentFailure::invalid_value(
                format!(
                    "{} has no control {control:?}; available controls: {}",
                    self.source_name, names
                ),
                json!({"source": self.source_name, "control": control, "available": names}),
            ));
        };
        let value = match control_def.kind {
            ControlKind::Switch => match value_json.as_bool() {
                Some(on) => ControlValue::Switch(on),
                None => {
                    return Err(InstrumentFailure::invalid_value(
                        format!("{} {} expects true or false", self.source_name, control),
                        json!({"source": self.source_name, "control": control, "value": value_json}),
                    ))
                }
            },
            ControlKind::Number => match value_json.as_i64() {
                Some(mv) => ControlValue::Number(mv),
                None => {
                    return Err(InstrumentFailure::invalid_value(
                        format!("{} {} expects whole millivolts", self.source_name, control),
                        json!({"source": self.source_name, "control": control, "value": value_json}),
                    ))
                }
            },
        };
        self.submit(control, value, origin)
    }

    fn validate_control_value(
        &self,
        control: &str,
        value: ControlValue,
    ) -> Result<(), InstrumentFailure> {
        let Some(control_def) = self
            .info
            .controls
            .iter()
            .find(|available| available.id == control)
        else {
            let names = self
                .info
                .controls
                .iter()
                .map(|available| available.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(InstrumentFailure::invalid_value(
                format!(
                    "{} has no control {control:?}; available controls: {}",
                    self.source_name, names
                ),
                json!({"source": self.source_name, "control": control, "available": names}),
            ));
        };
        match (control_def.kind, value) {
            (ControlKind::Switch, ControlValue::Switch(_)) => Ok(()),
            (ControlKind::Switch, ControlValue::Number(_)) => {
                Err(InstrumentFailure::invalid_value(
                    format!("{} {} expects true or false", self.source_name, control),
                    json!({"source": self.source_name, "control": control, "value": value.as_json()}),
                ))
            }
            (ControlKind::Number, ControlValue::Number(mv)) => {
                if let (Some(min), Some(max)) = (control_def.min, control_def.max) {
                    if mv < min || mv > max {
                        let unit = control_def.unit.as_deref().unwrap_or("");
                        let message = format!(
                            "{} {} must be between {min} and {max} {} (got {mv} {})",
                            self.source_name, control, unit, unit
                        );
                        return Err(InstrumentFailure::invalid_value(
                            message,
                            json!({
                                "source": self.source_name,
                                "control": control,
                                "value": mv,
                                "min": min,
                                "max": max,
                            }),
                        ));
                    }
                }
                Ok(())
            }
            (ControlKind::Number, ControlValue::Switch(_)) => {
                Err(InstrumentFailure::invalid_value(
                    format!("{} {} expects whole millivolts", self.source_name, control),
                    json!({"source": self.source_name, "control": control, "value": value.as_json()}),
                ))
            }
        }
    }

    /// Check policy and state, then send one typed control command.
    pub fn submit(
        &self,
        control: &str,
        value: ControlValue,
        origin: &str,
    ) -> Result<SetOutcome, InstrumentFailure> {
        self.validate_control_value(control, value)?;

        let policy_value = match value {
            ControlValue::Switch(on) => PolicyValue::Output(on),
            ControlValue::Number(mv) => PolicyValue::VoltageMv(mv as u32),
        };
        if let PolicyCheck::Broken(rule) =
            check_policy(self.config.policy.as_ref(), control, policy_value)
        {
            return Err(policy_failure(&self.source_name, &rule));
        }

        let deadline = Instant::now() + Duration::from_secs(1);
        let (connected, same_value, applied, voltage_mv, voltage_sent) = loop {
            let state = self.state.lock().unwrap();
            let connected = state.connected;
            let outage = state.disconnect_outage.is_some();
            if connected || outage {
                let same_value = match (control, value) {
                    ("output", ControlValue::Switch(on)) => state.output == on,
                    ("voltage", ControlValue::Number(mv)) => state.voltage_mv == mv as u32,
                    _ => false,
                };
                let applied = if state.confirmed {
                    Applied::Confirmed
                } else {
                    Applied::Sent
                };
                break (
                    connected,
                    same_value,
                    applied,
                    state.voltage_mv,
                    state.voltage_sent,
                );
            }
            drop(state);
            if Instant::now() >= deadline {
                break (false, false, Applied::Sent, 0, false);
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if !connected {
            return Err(InstrumentFailure::not_connected(
                format!("{} is not connected; no command was sent", self.source_name),
                json!({"source": self.source_name}),
            ));
        }
        if same_value {
            return Ok(SetOutcome {
                source: self.source_name.clone(),
                control: control.to_string(),
                value: value.as_json(),
                applied,
                state: self.state(),
                changed: false,
                message: String::new(),
            });
        }

        let mut driver = loop {
            match self.driver.try_lock() {
                Ok(driver) => break driver,
                Err(TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(InstrumentFailure {
                            code: "NOT_AVAILABLE",
                            message: format!(
                                "{} command could not be sent within 1 s; nothing was sent",
                                self.source_name
                            ),
                            details: json!({"source": self.source_name, "timeout_ms": 1000}),
                        });
                    }
                    std::hint::spin_loop();
                }
                Err(TryLockError::Poisoned(_)) => {
                    return Err(InstrumentFailure {
                        code: "NOT_AVAILABLE",
                        message: format!("{} driver lock is unavailable", self.source_name),
                        details: json!({"source": self.source_name}),
                    })
                }
            }
        };
        if self.shutdown_flag.load(Ordering::SeqCst) {
            return Err(InstrumentFailure::not_connected(
                format!("{} is stopped; no command was sent", self.source_name),
                json!({"source": self.source_name}),
            ));
        }
        if !self.state.lock().unwrap().connected {
            return Err(InstrumentFailure::not_connected(
                format!("{} is not connected; no command was sent", self.source_name),
                json!({"source": self.source_name}),
            ));
        }

        let send_error = |error: InstrumentError| InstrumentFailure {
            code: "NOT_AVAILABLE",
            message: format!("{} could not send {control}: {error}", self.source_name),
            details: json!({"source": self.source_name, "control": control}),
        };

        let applied = match (control, value) {
            ("output", ControlValue::Switch(on)) => {
                if on && !voltage_sent {
                    driver
                        .set("voltage", ControlValue::Number(voltage_mv as i64))
                        .map_err(send_error)?;
                }
                driver
                    .set("output", ControlValue::Switch(on))
                    .map_err(send_error)?
            }
            ("voltage", ControlValue::Number(mv)) => driver
                .set("voltage", ControlValue::Number(mv))
                .map_err(send_error)?,
            _ => unreachable!("validated control"),
        };
        drop(driver);

        let mut state = self.state.lock().unwrap();
        state.apply_command(control, value, applied, origin);
        if control == "voltage"
            || (control == "output" && matches!(value, ControlValue::Switch(true)) && !voltage_sent)
        {
            state.voltage_sent = true;
        }
        let message = Self::state_line_locked(&state);
        drop(state);

        Ok(SetOutcome {
            source: self.source_name.clone(),
            control: control.to_string(),
            value: value.as_json(),
            applied,
            state: self.state(),
            changed: true,
            message,
        })
    }

    /// Save full detail captured from now for `duration_ms` milliseconds.
    pub async fn capture_json(&self, duration_ms: u64) -> Result<Value, InstrumentFailure> {
        self.begin_capture_json(duration_ms)?;
        self.wait_capture_json().await
    }

    /// Validate and start a capture synchronously, reserving the instrument.
    pub fn begin_capture_json(&self, duration_ms: u64) -> Result<(), InstrumentFailure> {
        let requested_ns = duration_ms.saturating_mul(1_000_000);
        if duration_ms == 0 {
            return Err(InstrumentFailure::invalid_value(
                format!("{} capture needs a positive duration", self.source_name),
                json!({"source": self.source_name, "duration_ms": duration_ms}),
            ));
        }
        if let PolicyCheck::Broken(rule) = check_policy(
            self.config.policy.as_ref(),
            "capture",
            PolicyValue::DurationMs(duration_ms),
        ) {
            return Err(policy_failure(&self.source_name, &rule));
        }
        let rate = self.analog_rate().max(1);
        let count = ((requested_ns as u128 * rate as u128) / 1_000_000_000) as u64;
        if count == 0 {
            return Err(InstrumentFailure::invalid_value(
                format!(
                    "{} capture duration is shorter than one sample",
                    self.source_name
                ),
                json!({"source": self.source_name, "duration_ms": duration_ms}),
            ));
        }
        {
            let mut state = self.state.lock().unwrap();
            if !state.connected {
                return Err(InstrumentFailure::not_connected(
                    format!("{} is not connected; no capture started", self.source_name),
                    json!({"source": self.source_name}),
                ));
            }
            if state.capture.is_some() || state.capture_result.is_some() {
                return Err(InstrumentFailure {
                    code: "CAPTURE_BUSY",
                    message: format!("{} already has a capture running", self.source_name),
                    details: json!({"source": self.source_name}),
                });
            }
            if state.recorder.is_none() {
                return Err(InstrumentFailure::not_available(
                    format!(
                        "{} has no session recording; capture is unavailable",
                        self.source_name
                    ),
                    json!({"source": self.source_name}),
                ));
            }
            let start_index = state.raw.end_index;
            let end_index = start_index.saturating_add(count);
            let from_ns = (start_index as u128 * 1_000_000_000 / rate as u128) as u64;
            let to_ns = (end_index as u128 * 1_000_000_000 / rate as u128) as u64;
            let bytes_per_sample = state.raw.bytes_per_sample;
            state.capture = Some(ActiveCapture {
                start_index,
                end_index,
                from_ns,
                to_ns,
                bytes: Vec::with_capacity((count as usize).saturating_mul(bytes_per_sample)),
                samples: 0,
                lost: 0,
            });
            state.capture_result = None;
        }
        Ok(())
    }

    /// Wait for the active capture to finish and report its answer.
    pub async fn wait_capture_json(&self) -> Result<Value, InstrumentFailure> {
        loop {
            if self.shutdown_flag.load(Ordering::SeqCst) {
                let mut state = self.state.lock().unwrap();
                state.capture = None;
                return Err(InstrumentFailure::not_connected(
                    format!("{} stopped before the capture finished", self.source_name),
                    json!({"source": self.source_name}),
                ));
            }
            let result = self.state.lock().unwrap().capture_result.take();
            if let Some(result) = result {
                return result.map(|outcome| {
                    json!({
                        "ok": true,
                        "source": self.source_name,
                        "file": outcome.file,
                        "from": outcome.from_ns,
                        "to": outcome.to_ns,
                        "samples": outcome.samples,
                        "lost": outcome.lost,
                    })
                });
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Save the last `last_ms` milliseconds of full detail kept in memory.
    pub fn save_json(&self, last_ms: u64) -> Result<Value, InstrumentFailure> {
        let requested_ns = last_ms.saturating_mul(1_000_000);
        if last_ms == 0 {
            return Err(InstrumentFailure::invalid_value(
                format!("{} save needs a positive duration", self.source_name),
                json!({"source": self.source_name, "last_ms": last_ms}),
            ));
        }
        if let PolicyCheck::Broken(rule) = check_policy(
            self.config.policy.as_ref(),
            "save",
            PolicyValue::DurationMs(last_ms),
        ) {
            return Err(policy_failure(&self.source_name, &rule));
        }
        let recent_ns = self.config.recent_ns;
        if requested_ns > recent_ns {
            return Err(InstrumentFailure::not_available(
                format!(
                    "{} keeps only {} of full detail; save asked for {}",
                    self.source_name,
                    format_duration_ns(recent_ns),
                    format_duration_ns(requested_ns)
                ),
                json!({
                    "source": self.source_name,
                    "asked_ns": requested_ns,
                    "kept_ns": recent_ns,
                }),
            ));
        }
        let rate = self.analog_rate().max(1);
        let requested_slots = ((requested_ns as u128 * rate as u128) / 1_000_000_000) as u64;
        if requested_slots == 0 {
            return Err(InstrumentFailure::invalid_value(
                format!(
                    "{} save duration is shorter than one sample",
                    self.source_name
                ),
                json!({"source": self.source_name, "last_ms": last_ms}),
            ));
        }
        let mut state = self.state.lock().unwrap();
        if state.recorder.is_none() {
            return Err(InstrumentFailure::not_available(
                format!(
                    "{} has no session recording; save is unavailable",
                    self.source_name
                ),
                json!({"source": self.source_name}),
            ));
        }
        let available_slots = state.raw.stored_slots();
        if requested_slots > available_slots {
            let available_ns = (available_slots as u128 * 1_000_000_000 / rate as u128) as u64;
            return Err(InstrumentFailure::not_available(
                format!(
                    "{} has only {} recorded; save asked for {}",
                    self.source_name,
                    format_duration_ns(available_ns),
                    format_duration_ns(requested_ns)
                ),
                json!({
                    "source": self.source_name,
                    "asked_ns": requested_ns,
                    "available_ns": available_ns,
                }),
            ));
        }
        let end_index = state.raw.end_index;
        let start_index = end_index - requested_slots;
        let bytes_per_sample = state.raw.bytes_per_sample;
        let bytes = state.raw.extract(start_index, end_index);
        let lost = count_lost_samples(&bytes, bytes_per_sample);
        let from_ns = (start_index as u128 * 1_000_000_000 / rate as u128) as u64;
        let to_ns = (end_index as u128 * 1_000_000_000 / rate as u128) as u64;
        let file = match state.recorder.as_mut() {
            Some(recorder) => recorder
                .save_capture(from_ns, to_ns, &bytes)
                .map_err(|message| {
                    InstrumentFailure::not_available(message, json!({"source": self.source_name}))
                })?,
            None => unreachable!("checked recorder above"),
        };
        Ok(json!({
            "ok": true,
            "source": self.source_name,
            "file": file,
            "from": from_ns,
            "to": to_ns,
            "samples": requested_slots,
            "lost": lost,
        }))
    }

    fn state_line_locked(state: &SharedState) -> String {
        format!(
            "output={} voltage={}mV requested_by={}",
            if state.output { "on" } else { "off" },
            state.voltage_mv,
            state.requested_by
        )
    }

    /// Record a change on the normal log channel from async control handlers.
    pub async fn write_log_line(&self, message: &str) {
        let tx = self.log_tx.lock().unwrap().clone();
        if let Some(tx) = tx {
            let _ = tx
                .send(LogEntry::new(
                    Local::now(),
                    self.source_name.clone(),
                    message.to_string(),
                ))
                .await;
        }
    }

    fn analog_channel_count(&self) -> usize {
        self.info
            .channels
            .iter()
            .filter(|channel| channel.kind == ChannelKind::Analog)
            .count()
            .max(1)
    }

    fn analog_rate(&self) -> u64 {
        self.info
            .channels
            .iter()
            .find(|channel| channel.kind == ChannelKind::Analog)
            .map(|channel| channel.rate)
            .unwrap_or(0) as u64
    }

    fn read_block(&self) -> InstrumentResult<SampleBlock> {
        if self.shutdown_flag.load(Ordering::SeqCst) {
            return Err(InstrumentError::Stopped);
        }
        let mut driver = match self.driver.lock() {
            Ok(driver) => driver,
            Err(_) => return Err(InstrumentError::Other("driver lock poisoned".to_string())),
        };
        if self.shutdown_flag.load(Ordering::SeqCst) {
            return Err(InstrumentError::Stopped);
        }
        driver.read()
    }

    fn set_command(
        &self,
        control: &str,
        value: ControlValue,
        requested_by: &str,
    ) -> InstrumentResult<Applied> {
        if self.shutdown_flag.load(Ordering::SeqCst) {
            return Err(InstrumentError::Stopped);
        }
        let mut driver = match self.driver.lock() {
            Ok(driver) => driver,
            Err(_) => return Err(InstrumentError::Other("driver lock poisoned".to_string())),
        };
        let applied = driver.set(control, value)?;
        drop(driver);
        self.state
            .lock()
            .unwrap()
            .apply_command(control, value, applied, requested_by);
        Ok(applied)
    }

    fn log_line(&self, tx: &mpsc::Sender<LogEntry>, message: String) {
        let _ = tx.blocking_send(LogEntry::new(
            Local::now(),
            self.source_name.clone(),
            message,
        ));
    }

    fn state_line(&self) -> String {
        Self::state_line_locked(&self.state.lock().unwrap())
    }

    /// Connect and put the device in its safe state: `output off` is sent first.
    fn connect(&self, tx: &mpsc::Sender<LogEntry>) -> bool {
        let mut reported = String::new();
        loop {
            if self.shutdown_flag.load(Ordering::SeqCst) {
                return false;
            }
            let started = match self.driver.lock() {
                Ok(mut driver) => driver.start(),
                Err(_) => Err(InstrumentError::Other("driver lock poisoned".to_string())),
            };
            match started {
                Ok(()) => {
                    if self.shutdown_flag.load(Ordering::SeqCst) {
                        return false;
                    }
                    let reconnect_host_ms = host_ms_now();
                    let outage = {
                        let mut state = self.state.lock().unwrap();
                        state
                            .disconnect_outage
                            .take()
                            .map(|(from_ns, disconnect_host_ms)| {
                                let host_at_from = state
                                    .recorder
                                    .as_ref()
                                    .map(|recorder| recorder.host_at(from_ns))
                                    .unwrap_or(disconnect_host_ms);
                                let elapsed_ms = (reconnect_host_ms - host_at_from).max(0.0);
                                (from_ns, elapsed_ms)
                            })
                    };
                    if let Some((from_ns, elapsed_ms)) = outage {
                        let elapsed_ns = (elapsed_ms * 1_000_000.0).round() as u64;
                        let gap = Gap {
                            from: from_ns,
                            to: from_ns.saturating_add(elapsed_ns),
                            lost: None,
                            reason: GapReason::Disconnected,
                        };
                        if let Some(warning) = self.process_gap(gap) {
                            self.log_line(tx, warning);
                        }
                    }
                    match self.set_command("output", ControlValue::Switch(false), "config") {
                        Ok(_) => {
                            let mut state = self.state.lock().unwrap();
                            state.connected = true;
                            state.current =
                                current_value(&state.recent, state.connected, state.settling);
                            drop(state);
                            self.log_line(tx, self.state_line());
                            return true;
                        }
                        Err(error) => {
                            tracing::warn!("[{}] output off failed: {error}", self.source_name);
                            {
                                let mut state = self.state.lock().unwrap();
                                state.connected = false;
                                state.current = None;
                            }
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
                Err(error) => {
                    {
                        let mut state = self.state.lock().unwrap();
                        state.connected = false;
                        state.current = None;
                    }
                    // Tried ten times a second: say each reason once.
                    let reason = format!("not connected: {error}");
                    if reason != reported {
                        self.log_line(tx, reason.clone());
                        reported = reason;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    fn mark_disconnected(&self, tx: &mpsc::Sender<LogEntry>) {
        {
            let mut state = self.state.lock().unwrap();
            let was_connected = state.connected;
            let recorded_ns = state.recorded_ns;
            state.close_settling_range(recorded_ns);
            state.connected = false;
            state.current = None;
            state.settling = false;
            state.settle_window.clear();
            state.recent.clear();
            state.voltage_sent = false;
            drop(state);
            if was_connected {
                self.log_line(tx, "disconnected".to_string());
            }
        }
    }

    fn begin_disconnect_outage(&self) {
        let mut state = self.state.lock().unwrap();
        let from_ns = state.recorded_ns;
        state.disconnect_outage = Some((from_ns, host_ms_now()));
    }

    fn record_intervals_locked(
        &self,
        state: &mut SharedState,
        triples: Vec<Triple>,
        levels: Vec<Levels>,
        gap: Option<Gap>,
    ) -> Option<String> {
        let channels = self.analog_channel_count();
        let intervals = triples.len() / channels;
        let interval_ns = self.config.interval_ns;
        let window_ns = 10_000_000u64.max(interval_ns);
        let base = state.base;
        for offset in 0..intervals {
            let index = base + offset as u64;
            let triple = triples[offset * channels];
            let time = index.saturating_mul(interval_ns);
            let end = time.saturating_add(interval_ns);
            if state.settling {
                let settle_start = state.settle_start_ns;
                if time < settle_start {
                    continue;
                }
                if time >= settle_start.saturating_add(1_000_000_000) {
                    state.settling = false;
                    state.settle_window.clear();
                    if let Some(recorder) = state.recorder.as_mut() {
                        recorder.add_settling_range(
                            settle_start,
                            settle_start.saturating_add(1_000_000_000),
                        );
                    }
                    state.recent.push_back((time, triple));
                } else {
                    state.settle_window.push_back((time, triple[0]));
                    while let Some((entry_time, _)) = state.settle_window.front() {
                        if entry_time.saturating_add(interval_ns) <= end.saturating_sub(window_ns) {
                            state.settle_window.pop_front();
                        } else {
                            break;
                        }
                    }
                    let covered = state
                        .settle_window
                        .front()
                        .is_some_and(|(first, _)| end.saturating_sub(*first) >= window_ns);
                    let mut finite = true;
                    let mut sum = 0.0;
                    for (_, amps) in &state.settle_window {
                        if !amps.is_finite() {
                            finite = false;
                            break;
                        }
                        sum += *amps as f64;
                    }
                    let avg = sum / state.settle_window.len().max(1) as f64;
                    if covered && finite && avg > 1e-6 {
                        state.settling = false;
                        state.settle_window.clear();
                        if let Some(recorder) = state.recorder.as_mut() {
                            recorder.add_settling_range(settle_start, end);
                        }
                    }
                }
            } else {
                state.recent.push_back((time, triple));
            }
        }
        state.base = base.saturating_add(intervals as u64);
        state.recorded_ns = state.base.saturating_mul(interval_ns);
        if let Some((latest, _)) = state.recent.back().copied() {
            let cutoff = latest.saturating_sub(1_000_000_000);
            while let Some((time, _)) = state.recent.front() {
                if *time < cutoff {
                    state.recent.pop_front();
                } else {
                    break;
                }
            }
        }
        state.current = current_value(&state.recent, state.connected, state.settling);
        if let Some(recorder) = state.recorder.as_mut() {
            recorder.record_block(&triples, &levels, base, gap)
        } else {
            None
        }
    }

    fn process_samples(&self, samples: Vec<Sample>) -> Option<String> {
        let mut state = self.state.lock().unwrap();
        state.append_raw_samples(&samples);
        for sample in samples {
            state.reducer.push(&sample.amps, sample.levels);
        }
        let triples = state.reducer.take_intervals();
        let levels = state.reducer.take_levels();
        let warning = self.record_intervals_locked(&mut state, triples, levels, None);
        state.try_finish_capture();
        warning
    }

    fn process_gap(&self, gap: Gap) -> Option<String> {
        let rate = self.analog_rate().max(1);
        let lost = gap.lost.unwrap_or_else(|| {
            if gap.to > gap.from {
                ((gap.to - gap.from) as u128 * rate as u128 / 1_000_000_000) as u64
            } else {
                0
            }
        });
        let mut state = self.state.lock().unwrap();
        state.append_lost_samples(lost);
        state.reducer.lose(lost);
        let triples = state.reducer.take_intervals();
        let levels = state.reducer.take_levels();
        let warning = self.record_intervals_locked(&mut state, triples, levels, Some(gap));
        state.try_finish_capture();
        warning
    }

    fn summary_message(&self) -> String {
        let state = self.state.lock().unwrap();
        if !state.connected {
            return "disconnected".to_string();
        }
        if state.settling {
            return "current unavailable: settling".to_string();
        }
        let finite: Vec<Triple> = state
            .recent
            .iter()
            .filter(|(_, triple)| triple.iter().all(|value| value.is_finite()))
            .map(|(_, triple)| *triple)
            .collect();
        if finite.is_empty() {
            return "current unavailable: no samples".to_string();
        }
        let avg = finite.iter().map(|triple| triple[0] as f64).sum::<f64>() / finite.len() as f64;
        let min = finite
            .iter()
            .map(|triple| triple[1] as f64)
            .fold(f64::INFINITY, f64::min);
        let max = finite
            .iter()
            .map(|triple| triple[2] as f64)
            .fold(f64::NEG_INFINITY, f64::max);
        format!(
            "avg={} min={} max={}",
            format_amps(avg),
            format_amps(min),
            format_amps(max)
        )
    }

    fn run_reader(&self, tx: mpsc::Sender<LogEntry>) {
        loop {
            if self.shutdown_flag.load(Ordering::SeqCst) || tx.is_closed() {
                break;
            }
            if !self.connect(&tx) {
                break;
            }
            loop {
                if self.shutdown_flag.load(Ordering::SeqCst) || tx.is_closed() {
                    return;
                }
                match self.read_block() {
                    Ok(SampleBlock::Samples(samples)) => {
                        if let Some(warning) = self.process_samples(samples) {
                            self.log_line(&tx, warning);
                        }
                    }
                    Ok(SampleBlock::Gap(gap)) => {
                        if let Some(warning) = self.process_gap(gap) {
                            self.log_line(&tx, warning);
                        }
                        if gap.reason == GapReason::Disconnected {
                            self.mark_disconnected(&tx);
                            break;
                        }
                        if gap.reason == GapReason::Samples {
                            let message = match gap.lost {
                                Some(lost) => format!("{lost} samples lost"),
                                None => "samples lost".to_string(),
                            };
                            self.log_line(&tx, message);
                        }
                    }
                    Err(InstrumentError::Stopped) => return,
                    Err(InstrumentError::Disconnected) => {
                        self.begin_disconnect_outage();
                        self.mark_disconnected(&tx);
                        break;
                    }
                    Err(error) => {
                        tracing::warn!("[{}] instrument read error: {error}", self.source_name);
                        self.begin_disconnect_outage();
                        self.mark_disconnected(&tx);
                        break;
                    }
                }
            }
        }
    }

    /// Safe state on a normal exit: send `output off` unless `on_exit: keep`.
    pub async fn shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        if self.config.on_exit == OnExit::Keep {
            let mut state = self.state.lock().unwrap();
            if let Some(recorder) = state.recorder.as_mut() {
                recorder.flush_json();
            }
            return;
        }
        let applied = match self.driver.lock() {
            Ok(mut driver) => {
                let applied = driver.set("output", ControlValue::Switch(false));
                if let Err(error) = driver.reset_safe() {
                    tracing::warn!("[{}] device safe reset failed: {error}", self.source_name);
                }
                applied
            }
            Err(_) => Err(InstrumentError::Other("driver lock poisoned".to_string())),
        };
        {
            let mut state = self.state.lock().unwrap();
            match applied {
                Ok(applied) => {
                    state.apply_command("output", ControlValue::Switch(false), applied, "config")
                }
                Err(error) => {
                    tracing::warn!("[{}] output off failed: {error}", self.source_name);
                }
            }
            state.settling = false;
            state.current = None;
            if let Some(recorder) = state.recorder.as_mut() {
                recorder.flush_json();
            }
        }
        let message = self.state_line();
        let tx = self.log_tx.lock().unwrap().clone();
        if let Some(tx) = tx {
            let _ = tx
                .send(LogEntry::new(
                    Local::now(),
                    self.source_name.clone(),
                    message,
                ))
                .await;
        }
    }
}

fn current_value(recent: &VecDeque<(u64, Triple)>, connected: bool, settling: bool) -> Option<f64> {
    if !connected || settling {
        return None;
    }
    let mut sum = 0.0;
    let mut count = 0usize;
    for (_, triple) in recent {
        if triple.iter().all(|value| value.is_finite()) {
            sum += triple[0] as f64;
            count += 1;
        }
    }
    if count == 0 {
        None
    } else {
        Some(sum / count as f64)
    }
}

/// Current in a fitting unit, e.g. `12.4uA`, `8.3mA`, `1.20A`.
fn format_amps(amps: f64) -> String {
    let abs = amps.abs();
    if abs < 1e-3 {
        format!("{:.1}uA", amps * 1e6)
    } else if abs < 1.0 {
        format!("{:.1}mA", amps * 1e3)
    } else {
        format!("{:.2}A", amps)
    }
}

/// A log source whose summary lines use the normal log channel, while samples
/// stay outside the log stream and its commit lock.
pub struct InstrumentSource {
    name: String,
    runtime: Arc<InstrumentRuntime>,
}

impl InstrumentSource {
    pub fn new(name: String, runtime: Arc<InstrumentRuntime>) -> Self {
        Self { name, runtime }
    }
}

#[async_trait::async_trait]
impl crate::sources::LogSource for InstrumentSource {
    async fn run(self: Box<Self>, tx: mpsc::Sender<LogEntry>) -> anyhow::Result<()> {
        let runtime = self.runtime.clone();
        runtime.set_log_sender(tx.clone());
        let reader_runtime = runtime.clone();
        let reader_tx = tx.clone();
        let name = self.name.clone();
        std::thread::Builder::new()
            .name(format!("instrument-{name}"))
            .spawn(move || reader_runtime.run_reader(reader_tx))
            .map_err(|error| anyhow::anyhow!("spawn instrument reader: {error}"))?;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if tx.is_closed() {
                break;
            }
            let message = runtime.summary_message();
            if tx
                .send(LogEntry::new(Local::now(), name.clone(), message))
                .await
                .is_err()
            {
                break;
            }
        }
        Ok(())
    }

    fn source_name(&self) -> &str {
        &self.name
    }

    fn source_type(&self) -> &str {
        "instrument"
    }
}

/// Publish instrument state changes over `/ws`, at most 30 times a second.
pub fn spawn_instrument_updates(
    broadcast_tx: tokio::sync::broadcast::Sender<crate::net::live::LiveMessage>,
    instruments: Arc<std::collections::HashMap<String, Arc<InstrumentRuntime>>>,
    session_manager: Option<Arc<std::sync::Mutex<crate::session::SessionManager>>>,
) {
    if instruments.is_empty() {
        return;
    }
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(33));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last: std::collections::HashMap<String, (u64, String)> =
            std::collections::HashMap::new();
        loop {
            interval.tick().await;
            let session = session_manager
                .as_ref()
                .and_then(|manager| {
                    manager
                        .lock()
                        .ok()
                        .map(|manager| manager.session_id().to_string())
                })
                .unwrap_or_default();
            for (source, runtime) in instruments.iter() {
                let end = runtime.recorded_end().unwrap_or(0);
                let state = runtime.state();
                let state_value = serde_json::to_value(&state).unwrap_or(Value::Null);
                let state_key = serde_json::to_string(&state_value).unwrap_or_default();
                if last.get(source).is_some_and(|(last_end, last_state)| {
                    *last_end == end && last_state == &state_key
                }) {
                    continue;
                }
                last.insert(source.clone(), (end, state_key));
                let message = crate::net::live::LiveEvent::new(json!({
                    "type": "instrument",
                    "session": session,
                    "source": source,
                    "end": end,
                    "state": state_value,
                }));
                let _ = broadcast_tx.send(message);
            }
        }
    });
}

/// The only place that maps a configured driver name to its implementation.
pub fn create_driver(
    driver: &str,
    mode: InstrumentMode,
    voltage_mv: u32,
    path: &str,
) -> InstrumentResult<Box<dyn InstrumentDriver>> {
    match driver {
        "sim" => Ok(Box::new(SimDriver::from_file(
            std::path::Path::new(path),
            mode,
            voltage_mv,
        )?)),
        "ppk2" => Ok(Box::new(Ppk2Driver::new(mode, voltage_mv, path))),
        other => Err(InstrumentError::Other(format!(
            "driver {other:?} unsupported (use 'ppk2' or 'sim')"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::policy::InstrumentMode;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    struct FakeDriver {
        info: InstrumentInfo,
        sent: Arc<Mutex<Vec<(String, ControlValue)>>>,
        fail_next_off: Arc<AtomicBool>,
    }

    impl FakeDriver {
        fn new(
            sent: Arc<Mutex<Vec<(String, ControlValue)>>>,
            fail_next_off: Arc<AtomicBool>,
        ) -> Self {
            Self {
                info: InstrumentInfo {
                    model: "fake".to_string(),
                    channels: vec![Channel {
                        id: "current".to_string(),
                        unit: Some("A".to_string()),
                        kind: ChannelKind::Analog,
                        rate: 100_000,
                    }],
                    controls: vec![Control {
                        id: "output".to_string(),
                        kind: ControlKind::Switch,
                        unit: None,
                        min: None,
                        max: None,
                    }],
                },
                sent,
                fail_next_off,
            }
        }
    }

    impl InstrumentDriver for FakeDriver {
        fn info(&self) -> &InstrumentInfo {
            &self.info
        }

        fn start(&mut self) -> InstrumentResult<()> {
            Ok(())
        }

        fn read(&mut self) -> InstrumentResult<SampleBlock> {
            Ok(SampleBlock::Samples(Vec::new()))
        }

        fn set(&mut self, control: &str, value: ControlValue) -> InstrumentResult<Applied> {
            if control == "output"
                && value == ControlValue::Switch(false)
                && self.fail_next_off.swap(false, Ordering::SeqCst)
            {
                return Err(InstrumentError::Other("off rejected".to_string()));
            }
            self.sent.lock().unwrap().push((control.to_string(), value));
            Ok(Applied::Sent)
        }
    }

    fn config() -> RuntimeConfig {
        RuntimeConfig {
            driver: "fake".to_string(),
            mode: InstrumentMode::Source,
            voltage_mv: 3000,
            on_exit: OnExit::Off,
            interval_ns: 1_000_000,
            recent_ns: 60_000_000_000,
            max_session_size_bytes: 500_000_000,
            policy: None,
        }
    }

    #[test]
    fn shutdown_on_a_tokio_thread_logs_output_off_without_panicking() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let fail_next_off = Arc::new(AtomicBool::new(false));
        let runtime = InstrumentRuntime::new(
            "power".to_string(),
            Box::new(FakeDriver::new(sent.clone(), fail_next_off)),
            config(),
        );
        let (tx, mut rx) = mpsc::channel(8);
        runtime.set_log_sender(tx);
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio.block_on(async {
            runtime.shutdown().await;
        });
        assert_eq!(
            *sent.lock().unwrap(),
            vec![("output".to_string(), ControlValue::Switch(false))]
        );
        let line = rx.try_recv().expect("exit state line");
        assert!(line.message.contains("output=off"));
        assert!(line.message.contains("voltage=3000mV"));
    }

    #[test]
    fn failed_output_off_is_not_accepted_as_a_connection_and_is_retried() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let fail_next_off = Arc::new(AtomicBool::new(true));
        let driver = FakeDriver::new(sent.clone(), fail_next_off.clone());
        let runtime = InstrumentRuntime::new("power".to_string(), Box::new(driver), config());
        let (tx, mut rx) = mpsc::channel(8);

        assert!(runtime.connect(&tx), "connects once output off succeeds");
        let state = runtime.state();
        assert!(state.connected);
        assert!(!state.output);
        assert_eq!(
            *sent.lock().unwrap(),
            vec![("output".to_string(), ControlValue::Switch(false))]
        );
        assert_eq!(
            rx.try_recv().unwrap().message,
            "output=off voltage=3000mV requested_by=config"
        );

        runtime.mark_disconnected(&tx);
        fail_next_off.store(true, Ordering::SeqCst);
        assert!(runtime.connect(&tx), "reconnects after retrying output off");
        assert_eq!(sent.lock().unwrap().len(), 2);
        assert!(runtime.state().connected);
        assert!(!runtime.state().output);
    }

    #[test]
    fn output_on_settles_before_current_and_summary_exclude_settling_samples() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scenario_path: PathBuf = std::env::temp_dir().join(format!(
            "embed-log-sim-settle-{}-{stamp}.json",
            std::process::id()
        ));
        std::fs::write(
            &scenario_path,
            r#"{"rate":100000,"load_ohm":1000,"settle_ms":400,"confirms":false}"#,
        )
        .unwrap();
        let driver = SimDriver::from_file(&scenario_path, InstrumentMode::Source, 3000).unwrap();
        let runtime = Arc::new(InstrumentRuntime::new(
            "power".to_string(),
            Box::new(driver),
            config(),
        ));
        let (tx, _rx) = mpsc::channel(64);
        runtime.set_log_sender(tx.clone());
        let reader_runtime = runtime.clone();
        let reader_tx = tx.clone();
        let reader = std::thread::spawn(move || reader_runtime.run_reader(reader_tx));

        let deadline = Instant::now() + Duration::from_secs(2);
        while !runtime.state().connected && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(runtime.state().connected);

        runtime
            .set_command("output", ControlValue::Switch(true), "cli")
            .unwrap();
        let state = runtime.state();
        assert!(state.output);
        assert!(state.settling, "output on starts settling");
        assert_eq!(state.current, None);
        assert_eq!(runtime.summary_message(), "current unavailable: settling");
        assert_eq!(
            runtime.state_line(),
            "output=on voltage=3000mV requested_by=cli"
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let state = runtime.state();
            if !state.settling && state.current.is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "settling did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
        let state = runtime.state();
        let current = state.current.unwrap();
        assert!(
            (current - 0.003).abs() < 0.001,
            "settling zeros excluded: {current}"
        );
        let summary = runtime.summary_message();
        assert!(
            summary.starts_with("avg=3.0mA"),
            "summary excludes settling samples: {summary}"
        );
        assert!(
            !summary.contains("0.0uA"),
            "settling zeros not averaged: {summary}"
        );

        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio.block_on(async {
            runtime.shutdown().await;
        });
        reader.join().unwrap();
        let _ = std::fs::remove_file(&scenario_path);
    }
}
