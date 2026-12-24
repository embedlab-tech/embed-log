//! HTTP questions for traces and the live viewer cache (docs/trace-viewer.md, section HTTP).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::sync::{broadcast, mpsc};
use tracing::error;

use crate::net::live::{LiveEvent, LiveMessage};
use crate::net::ws_server::ServerState;
use crate::trace_lib::{Gap, GapReason, Metadata, Viewer};

/// How many old viewers are kept before the oldest is dropped.
const MAX_OLD_VIEWERS: usize = 8;
/// Progress is published at most ten times a second per source.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ProgressState {
    pub(crate) end: u64,
    pub(crate) events: u64,
    pub(crate) gaps: u64,
}

enum TraceUpdate {
    Start {
        session: String,
        source: String,
    },
    Reset {
        session: String,
        source: String,
    },
    End {
        session: String,
        source: String,
    },
    Push {
        session: String,
        source: String,
        bytes: Option<Vec<u8>>,
        progress: ProgressState,
    },
    Gap {
        session: String,
        source: String,
        gap: Option<Gap>,
        progress: ProgressState,
    },
    Ticks {
        session: String,
        source: String,
        ticks: u32,
    },
    Clock {
        session: String,
        source: String,
        time_ns: u64,
        host_ms: f64,
    },
    Rotate {
        session: String,
    },
}

impl TraceUpdate {
    /// The trace whose viewer takes this update, and the progress it brings. None for updates about a whole trace or session.
    fn content(&self) -> Option<((String, String), Option<ProgressState>)> {
        let (session, source, progress) = match self {
            TraceUpdate::Push {
                session,
                source,
                progress,
                ..
            }
            | TraceUpdate::Gap {
                session,
                source,
                progress,
                ..
            } => (session, source, Some(*progress)),
            TraceUpdate::Ticks {
                session, source, ..
            }
            | TraceUpdate::Clock {
                session, source, ..
            } => (session, source, None),
            _ => return None,
        };
        Some(((session.clone(), source.clone()), progress))
    }
}

struct QueuedUpdate {
    seq: u64,
    update: TraceUpdate,
}

struct ViewerSlot {
    viewer: Option<Viewer>,
    live: bool,
    /// The capture sequence whose snapshot the viewer holds; older queued updates are already in it.
    synced_seq: u64,
    progress: Option<ProgressState>,
    /// While the viewer is being loaded from the files: what capture sent since `synced_seq`.
    waiting: Option<Vec<QueuedUpdate>>,
}

struct HubInner {
    viewers: HashMap<(String, String), ViewerSlot>,
    dirty: HashSet<(String, String)>,
    /// The last progress published for each source.
    progress: HashMap<(String, String), ProgressState>,
    old_order: VecDeque<(String, String)>,
    current_session: String,
    broadcast_tx: broadcast::Sender<LiveMessage>,
}

impl HubInner {
    fn remember_old(&mut self, key: (String, String)) {
        if self.old_order.contains(&key) {
            return;
        }
        self.old_order.push_back(key);
        while self.old_order.len() > MAX_OLD_VIEWERS {
            if let Some(old) = self.old_order.pop_front() {
                self.viewers.remove(&old);
                self.dirty.remove(&old);
                self.progress.remove(&old);
            }
        }
    }
}

/// Shared cache of one Viewer per live trace and a few old ones, updated off the capture lock.
pub struct TraceHub {
    sender: mpsc::UnboundedSender<QueuedUpdate>,
    /// Capture sequence: every update is stamped when sent, so a disk snapshot can skip what it already holds.
    seq: AtomicU64,
    /// Traces whose bytes capture must send. Apart from `inner`, which a long question can hold: capture must never wait for one.
    opened: Mutex<HashSet<(String, String)>>,
    /// Held while a trace is read from its files, so that several first questions read it once.
    loading: Mutex<()>,
    inner: Arc<Mutex<HubInner>>,
}

fn parse_answer(text: String) -> Value {
    serde_json::from_str(&text).unwrap_or_else(|_| json!({"error": "invalid viewer answer"}))
}

fn progress_from_viewer(viewer: &Viewer) -> ProgressState {
    let lanes = parse_answer(viewer.query(r#"{"get": "lanes"}"#));
    ProgressState {
        end: lanes.get("end").and_then(Value::as_u64).unwrap_or(0),
        events: lanes.get("events").and_then(Value::as_u64).unwrap_or(0),
        gaps: lanes.get("gaps").and_then(Value::as_u64).unwrap_or(0),
    }
}

fn apply_update(inner: &mut HubInner, seq: u64, update: TraceUpdate) {
    if let Some((key, progress)) = update.content() {
        if let Some(slot) = inner.viewers.get_mut(&key) {
            if let Some(waiting) = slot.waiting.as_mut() {
                if seq > slot.synced_seq {
                    waiting.push(QueuedUpdate { seq, update });
                    if progress.is_some() {
                        slot.progress = progress;
                        inner.dirty.insert(key);
                    }
                }
                return;
            }
        }
    }
    match update {
        TraceUpdate::Start { session, source } | TraceUpdate::Reset { session, source } => {
            let key = (session.clone(), source);
            // A viewer opened after this update was sent already holds what follows it.
            if inner
                .viewers
                .get(&key)
                .is_some_and(|slot| seq <= slot.synced_seq)
            {
                return;
            }
            inner.viewers.insert(
                key.clone(),
                ViewerSlot {
                    viewer: None,
                    live: true,
                    synced_seq: 0,
                    progress: None,
                    waiting: None,
                },
            );
            inner.dirty.remove(&key);
            inner.progress.remove(&key);
            inner.current_session = session;
        }
        TraceUpdate::End { session, source } => {
            emit_progress(inner);
            let key = (session, source);
            if let Some(slot) = inner.viewers.get_mut(&key) {
                slot.live = false;
                if slot.viewer.is_some() {
                    inner.remember_old(key);
                }
            }
        }
        TraceUpdate::Push {
            session,
            source,
            bytes,
            progress,
        } => {
            let key = (session, source);
            let Some(slot) = inner.viewers.get_mut(&key) else {
                return;
            };
            if seq <= slot.synced_seq {
                return;
            }
            if let Some(bytes) = bytes {
                if let Some(viewer) = slot.viewer.as_mut() {
                    if viewer.push(&bytes, &[]).is_err() {
                        error!("[{}] trace viewer decode failed", key.0);
                    }
                }
            }
            slot.progress = Some(progress);
            inner.dirty.insert(key);
        }
        TraceUpdate::Gap {
            session,
            source,
            gap,
            progress,
        } => {
            let key = (session, source);
            let Some(slot) = inner.viewers.get_mut(&key) else {
                return;
            };
            if seq <= slot.synced_seq {
                return;
            }
            if let Some(gap) = gap {
                if let Some(viewer) = slot.viewer.as_mut() {
                    if viewer.push(&[], &[gap]).is_err() {
                        error!("[{}] trace viewer gap failed", key.0);
                    }
                }
            }
            slot.progress = Some(progress);
            inner.dirty.insert(key);
        }
        TraceUpdate::Ticks {
            session,
            source,
            ticks,
        } => {
            let key = (session, source);
            if let Some(slot) = inner.viewers.get_mut(&key) {
                if seq > slot.synced_seq {
                    if let Some(viewer) = slot.viewer.as_mut() {
                        viewer.ticks_per_sec(ticks);
                    }
                }
            }
        }
        TraceUpdate::Clock {
            session,
            source,
            time_ns,
            host_ms,
        } => {
            let key = (session, source);
            if let Some(slot) = inner.viewers.get_mut(&key) {
                if seq > slot.synced_seq {
                    if let Some(viewer) = slot.viewer.as_mut() {
                        viewer.clock(time_ns, host_ms);
                    }
                }
            }
        }
        TraceUpdate::Rotate { session } => {
            let old_keys: Vec<(String, String)> = inner
                .viewers
                .keys()
                .filter(|(old_session, _)| old_session != &session)
                .cloned()
                .collect();
            inner.current_session = session;
            inner.dirty.clear();
            inner.progress.clear();
            for key in old_keys {
                if let Some(slot) = inner.viewers.get_mut(&key) {
                    slot.live = false;
                }
                inner.remember_old(key);
            }
        }
    }
}

fn emit_progress(inner: &mut HubInner) {
    let keys: Vec<(String, String)> = inner.dirty.iter().cloned().collect();
    for key in keys {
        let computed = match inner.viewers.get(&key) {
            Some(slot) if slot.live && key.0 == inner.current_session => slot.progress,
            _ => None,
        };
        let Some(progress) = computed else {
            inner.dirty.remove(&key);
            continue;
        };
        let unchanged = inner
            .progress
            .get(&key)
            .is_some_and(|last| *last == progress);
        inner.dirty.remove(&key);
        if unchanged {
            continue;
        }
        inner.progress.insert(key.clone(), progress);
        let message = json!({
            "type": "trace",
            "session": key.0,
            "source": key.1,
            "end": progress.end,
            "events": progress.events,
            "gaps": progress.gaps,
        });
        let _ = inner.broadcast_tx.send(LiveEvent::new(message));
    }
}

impl TraceHub {
    pub fn new(broadcast_tx: broadcast::Sender<LiveMessage>) -> Self {
        let (sender, mut rx) = mpsc::unbounded_channel::<QueuedUpdate>();
        let inner = Arc::new(Mutex::new(HubInner {
            viewers: HashMap::new(),
            dirty: HashSet::new(),
            progress: HashMap::new(),
            old_order: VecDeque::new(),
            current_session: String::new(),
            broadcast_tx,
        }));
        let update_inner = Arc::clone(&inner);
        tokio::spawn(async move {
            while let Some(queued) = rx.recv().await {
                let mut guard = update_inner.lock().unwrap();
                apply_update(&mut guard, queued.seq, queued.update);
            }
        });
        let progress_inner = Arc::clone(&inner);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(PROGRESS_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let mut guard = progress_inner.lock().unwrap();
                emit_progress(&mut guard);
            }
        });
        Self {
            sender,
            seq: AtomicU64::new(0),
            opened: Mutex::new(HashSet::new()),
            loading: Mutex::new(()),
            inner,
        }
    }

    fn send(&self, update: TraceUpdate) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.sender.send(QueuedUpdate { seq, update });
    }

    /// Whether a live viewer has been opened, so capture knows whether bytes must be sent.
    pub fn has_viewer(&self, session: &str, source: &str) -> bool {
        self.opened
            .lock()
            .unwrap()
            .contains(&(session.to_string(), source.to_string()))
    }

    fn forget_viewer(&self, session: &str, source: &str) {
        self.opened
            .lock()
            .unwrap()
            .remove(&(session.to_string(), source.to_string()));
    }

    pub fn start_trace(&self, session: &str, source: &str, metadata_bytes: &[u8]) {
        self.start_trace_with_clocks(session, source, metadata_bytes, Vec::new());
    }

    pub fn start_trace_with_clocks(
        &self,
        session: &str,
        source: &str,
        _metadata_bytes: &[u8],
        _clocks: Vec<(u64, f64)>,
    ) {
        self.forget_viewer(session, source);
        self.send(TraceUpdate::Start {
            session: session.to_string(),
            source: source.to_string(),
        });
    }

    /// The device restarted: this trace is complete, another one takes over.
    pub fn end_trace(&self, session: &str, source: &str) {
        self.send(TraceUpdate::End {
            session: session.to_string(),
            source: source.to_string(),
        });
    }

    pub fn reset_trace(&self, session: &str, source: &str, _metadata_bytes: &[u8]) {
        self.forget_viewer(session, source);
        self.send(TraceUpdate::Reset {
            session: session.to_string(),
            source: source.to_string(),
        });
    }

    pub(crate) fn push_events(
        &self,
        session: &str,
        source: &str,
        bytes: Option<Vec<u8>>,
        progress: ProgressState,
    ) {
        self.send(TraceUpdate::Push {
            session: session.to_string(),
            source: source.to_string(),
            bytes,
            progress,
        });
    }

    pub(crate) fn push_gap(
        &self,
        session: &str,
        source: &str,
        gap: Option<Gap>,
        progress: ProgressState,
    ) {
        self.send(TraceUpdate::Gap {
            session: session.to_string(),
            source: source.to_string(),
            gap,
            progress,
        });
    }

    pub fn set_ticks(&self, session: &str, source: &str, ticks: u32) {
        self.send(TraceUpdate::Ticks {
            session: session.to_string(),
            source: source.to_string(),
            ticks,
        });
    }

    pub fn clock(&self, session: &str, source: &str, time_ns: u64, host_ms: f64) {
        self.send(TraceUpdate::Clock {
            session: session.to_string(),
            source: source.to_string(),
            time_ns,
            host_ms,
        });
    }

    pub fn rotate_session(&self, session: &str) {
        self.send(TraceUpdate::Rotate {
            session: session.to_string(),
        });
    }

    pub fn query_cached(&self, session: &str, source: &str, question: &Value) -> Option<Value> {
        let guard = self.inner.lock().unwrap();
        let slot = guard
            .viewers
            .get(&(session.to_string(), source.to_string()))?;
        let viewer = slot.viewer.as_ref()?;
        Some(parse_answer(viewer.query(&question.to_string())))
    }

    pub fn lanes_for(&self, session: &str, source: &str) -> Option<(bool, Value)> {
        let guard = self.inner.lock().unwrap();
        let slot = guard
            .viewers
            .get(&(session.to_string(), source.to_string()))?;
        if let Some(viewer) = slot.viewer.as_ref() {
            let lanes = parse_answer(viewer.query(r#"{"get": "lanes"}"#));
            return Some((slot.live, lanes));
        }
        let progress = slot.progress.unwrap_or_default();
        let lanes = json!({
            "start": 0,
            "end": progress.end,
            "events": progress.events,
            "ticks_per_sec": null,
            "gaps": progress.gaps,
            "threads": [],
            "contexts": [],
            "values": [],
        });
        Some((slot.live, lanes))
    }

    /// Call with the capture lock held, when the files are complete: from here on updates wait for the viewer that
    /// `finish_live_viewer` brings. Returns the capture sequence the files stand for.
    fn begin_live_viewer(&self, session: &str, source: &str) -> u64 {
        let key = (session.to_string(), source.to_string());
        self.opened.lock().unwrap().insert(key.clone());
        let seq = self.seq.load(Ordering::SeqCst);
        let mut guard = self.inner.lock().unwrap();
        let progress = guard.viewers.get(&key).and_then(|slot| slot.progress);
        guard.viewers.insert(
            key,
            ViewerSlot {
                viewer: None,
                live: true,
                synced_seq: seq,
                progress,
                waiting: Some(Vec::new()),
            },
        );
        seq
    }

    /// Install the viewer loaded since `begin_live_viewer`, and give it what capture sent meanwhile. Without a viewer
    /// (the files could not be read) the trace is as if nobody had asked.
    fn finish_live_viewer(
        &self,
        session: &str,
        source: &str,
        seq: u64,
        viewer: Option<(Viewer, ProgressState)>,
    ) {
        let key = (session.to_string(), source.to_string());
        let mut guard = self.inner.lock().unwrap();
        let inner = &mut *guard;
        let Some(slot) = inner.viewers.get_mut(&key) else {
            return;
        };
        // The trace was reset meanwhile: what was loaded is gone.
        if slot.synced_seq != seq || slot.waiting.is_none() {
            return;
        }
        let waiting = slot.waiting.take().unwrap_or_default();
        let Some((viewer, progress)) = viewer else {
            self.forget_viewer(session, source);
            return;
        };
        let live = slot.live;
        slot.viewer = Some(viewer);
        slot.progress = slot.progress.or(Some(progress));
        inner.dirty.insert(key.clone());
        for queued in waiting {
            apply_update(inner, queued.seq, queued.update);
        }
        if !live {
            inner.remember_old(key);
        }
    }

    pub fn cache_old(&self, session: &str, source: &str, viewer: Viewer) {
        let key = (session.to_string(), source.to_string());
        let mut guard = self.inner.lock().unwrap();
        // It started while its files were being read: the running trace stays.
        if guard.viewers.get(&key).is_some_and(|slot| slot.live) {
            return;
        }
        guard.viewers.insert(
            key.clone(),
            ViewerSlot {
                viewer: Some(viewer),
                live: false,
                synced_seq: 0,
                progress: None,
                waiting: None,
            },
        );
        guard.dirty.remove(&key);
        guard.progress.remove(&key);
        guard.remember_old(key);
    }
}

#[derive(Debug, Default, Deserialize)]
struct TraceInfoFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    gaps: Vec<GapInfo>,
    #[serde(default)]
    clocks: Vec<ClockInfo>,
    #[serde(default)]
    host: Vec<HostInfo>,
}

#[derive(Debug, Deserialize)]
struct HostInfo {
    trace_ns: u64,
    host_ms: f64,
}

#[derive(Debug, Deserialize)]
struct GapInfo {
    offset: u64,
    reason: String,
    #[serde(default)]
    events: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct ClockInfo {
    #[serde(default)]
    ticks_per_sec: u32,
}

fn entry_file(entry: &Value, key: &str) -> Result<String, String> {
    let name = entry
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("trace entry missing {key}"))?;
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || name.contains('\\')
    {
        return Err(format!("trace entry {key} is not a file name"));
    }
    Ok(name.to_string())
}

/// The state of a growing trace at one moment: how much of the event file belongs to it, and its `trace.json`.
struct Snapshot {
    events: u64,
    info: Option<String>,
}

impl Snapshot {
    fn take(session_dir: &Path, entry: &Value) -> Result<Self, String> {
        let ctf_file = entry_file(entry, "ctf")?;
        let events = fs::metadata(session_dir.join(&ctf_file))
            .map_err(|error| format!("read trace {ctf_file}: {error}"))?
            .len();
        let info = fs::read_to_string(session_dir.join(entry_file(entry, "info")?)).ok();
        Ok(Self { events, info })
    }
}

fn read_start(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn load_viewer(
    session_dir: &Path,
    entry: &Value,
    snapshot: Option<Snapshot>,
) -> Result<Viewer, String> {
    let metadata_file = entry_file(entry, "metadata")?;
    let ctf_file = entry_file(entry, "ctf")?;
    let info_file = entry_file(entry, "info")?;
    let metadata_bytes = fs::read(session_dir.join(&metadata_file))
        .map_err(|error| format!("read trace metadata {metadata_file}: {error}"))?;
    let metadata_text = std::str::from_utf8(&metadata_bytes)
        .map_err(|error| format!("metadata {metadata_file} is not UTF-8: {error}"))?;
    let metadata = Metadata::parse(metadata_text)
        .map_err(|error| format!("metadata {metadata_file}: {error}"))?;
    let limit = snapshot.as_ref().map_or(u64::MAX, |s| s.events);
    let bytes = read_start(&session_dir.join(&ctf_file), limit)
        .map_err(|error| format!("read trace {ctf_file}: {error}"))?;

    let info_path = session_dir.join(&info_file);
    let known = snapshot.and_then(|s| s.info);
    let info: TraceInfoFile = if known.is_some() || info_path.is_file() {
        let text = match known {
            Some(text) => text,
            None => fs::read_to_string(&info_path)
                .map_err(|error| format!("read trace info {info_file}: {error}"))?,
        };
        let parsed: TraceInfoFile = serde_json::from_str(&text)
            .map_err(|error| format!("parse trace info {info_file}: {error}"))?;
        if parsed.version != 0 && parsed.version != 1 {
            return Err(format!(
                "trace info {info_file} has unsupported version {}",
                parsed.version
            ));
        }
        parsed
    } else {
        TraceInfoFile::default()
    };

    let mut gaps = Vec::with_capacity(info.gaps.len());
    for gap in &info.gaps {
        let reason = match gap.reason.as_str() {
            "link" => GapReason::Link,
            "device" => GapReason::Device,
            other => {
                return Err(format!(
                    "trace info {info_file}: unknown gap reason {other:?}"
                ))
            }
        };
        gaps.push(Gap {
            offset: gap.offset,
            reason,
            events: gap.events,
        });
    }

    let whole = metadata.whole_events(&bytes);
    if whole < bytes.len() {
        let tail = &bytes[whole..];
        let framed = matches!(
            metadata.events(&[0, 0, 8, 0]).next(),
            Some(Err(error)) if error.reason == "packet smaller than its header"
        );
        match metadata.events(tail).next() {
            Some(Err(error)) => {
                let incomplete = if framed {
                    error.reason == "truncated packet" || error.reason == "truncated packet header"
                } else {
                    error.reason == "truncated event" || error.reason == "truncated event header"
                };
                if !incomplete {
                    return Err(format!(
                        "decode trace {ctf_file}: byte {}: {}",
                        whole + error.offset,
                        error.reason
                    ));
                }
            }
            Some(Ok(_)) | None => {
                return Err(format!(
                    "decode trace {ctf_file}: byte {whole}: bytes after whole events"
                ))
            }
        }
    }

    let mut viewer = Viewer::new(metadata);
    if let Some(ticks) = info
        .clocks
        .last()
        .map(|clock| clock.ticks_per_sec)
        .filter(|ticks| *ticks > 0)
    {
        viewer.ticks_per_sec(ticks);
    }
    viewer
        .push(&bytes[..whole], &gaps)
        .map_err(|error| format!("decode trace {ctf_file}: {error}"))?;
    for host in &info.host {
        viewer.clock(host.trace_ns, host.host_ms);
    }
    Ok(viewer)
}

fn current_session_id(state: &ServerState) -> Option<String> {
    state
        .session_manager
        .as_ref()
        .and_then(|manager| manager.lock().ok().map(|mgr| mgr.session_id().to_string()))
}

fn safe_component(name: &str) -> bool {
    if name.is_empty() || name.contains('\\') {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn resolve_session(state: &ServerState, session_arg: &str) -> Result<(String, PathBuf), String> {
    let session_id = if session_arg == "current" {
        current_session_id(state).ok_or_else(|| "session unavailable".to_string())?
    } else {
        if !safe_component(session_arg) {
            return Err(format!("unknown session {session_arg}"));
        }
        session_arg.to_string()
    };
    let dir = state.logs_root.join(&session_id);
    if !dir.is_dir() || !dir.join("manifest.json").is_file() {
        return Err(format!("unknown session {session_id}"));
    }
    Ok((session_id, dir))
}

fn read_manifest(session_dir: &Path) -> Result<Value, String> {
    let text = fs::read_to_string(session_dir.join("manifest.json"))
        .map_err(|error| format!("read manifest: {error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("parse manifest: {error}"))
}

fn manifest_traces(manifest: &Value) -> Vec<Value> {
    manifest
        .get("traces")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn query_field(name: &str, raw: &str) -> Value {
    let numeric = matches!(
        name,
        "from" | "to" | "px" | "at" | "after" | "limit" | "time" | "host_ms"
    );
    if numeric {
        if let Ok(number) = raw.parse::<u64>() {
            return json!(number);
        }
        if let Ok(number) = raw.parse::<i64>() {
            return json!(number);
        }
        if let Ok(number) = raw.parse::<f64>() {
            if number.is_finite() {
                return json!(number);
            }
        }
    }
    Value::String(raw.to_string())
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

/// Run something that reads files or decodes a trace away from the threads that serve capture and browsers.
async fn off_the_runtime(work: impl FnOnce() -> Response + Send + 'static) -> Response {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|failure| {
            error!("trace question failed: {failure}");
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "the question could not be answered"}),
            )
        })
}

pub async fn api_trace_list_handler(
    State(state): State<ServerState>,
    AxumPath(session_arg): AxumPath<String>,
) -> Response {
    off_the_runtime(move || trace_list(&state, session_arg)).await
}

fn trace_list(state: &ServerState, session_arg: String) -> Response {
    let (session_id, session_dir) = match resolve_session(state, &session_arg) {
        Ok(found) => found,
        Err(error) => return json_response(StatusCode::NOT_FOUND, json!({"error": error})),
    };
    let manifest = match read_manifest(&session_dir) {
        Ok(manifest) => manifest,
        Err(error) => return json_response(StatusCode::BAD_REQUEST, json!({"error": error})),
    };
    let mut traces = Vec::new();
    for entry in manifest_traces(&manifest) {
        let Some(source) = entry.get("source").and_then(Value::as_str) else {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": "trace entry missing source"}),
            );
        };
        match state.trace_hub.lanes_for(&session_id, source) {
            Some((live, lanes)) => traces.push(json!({
                "source": source,
                "live": live,
                "events": lanes.get("events").and_then(Value::as_u64).unwrap_or(0),
                "gaps": lanes.get("gaps").and_then(Value::as_u64).unwrap_or(0),
            })),
            None => match load_viewer(&session_dir, &entry, None) {
                Ok(viewer) => {
                    let lanes = parse_answer(viewer.query(r#"{"get": "lanes"}"#));
                    state.trace_hub.cache_old(&session_id, source, viewer);
                    let live = state.trace_manager.as_ref().is_some_and(|manager| {
                        let manager = manager.lock().unwrap();
                        manager.session_id() == session_id && manager.is_recording(source)
                    });
                    traces.push(json!({
                        "source": source,
                        "live": live,
                        "events": lanes.get("events").and_then(Value::as_u64).unwrap_or(0),
                        "gaps": lanes.get("gaps").and_then(Value::as_u64).unwrap_or(0),
                    }));
                }
                Err(error) => traces.push(json!({
                    "source": source,
                    "live": false,
                    "events": 0,
                    "gaps": 0,
                    "error": error,
                })),
            },
        }
    }
    json_response(
        StatusCode::OK,
        json!({"session": session_id, "traces": traces}),
    )
}

/// Read a trace from its files, keep it for the next questions, and answer the first one.
fn open_trace(
    state: &ServerState,
    session_id: &str,
    session_dir: &Path,
    source: &str,
    entry: &Value,
    question: &Value,
) -> Result<Value, String> {
    let hub = &state.trace_hub;
    // The capture lock is held only while the files and the sequence of updates have to stand still together, not
    // while the trace is read and decoded: that can take seconds, and the serial port does not wait.
    let live = match &state.trace_manager {
        Some(manager) => {
            let mut manager = manager.lock().unwrap();
            if manager.session_id() == session_id {
                manager.persist_trace_info();
                if manager.is_recording(source) {
                    let snapshot = Snapshot::take(session_dir, entry)?;
                    Some((hub.begin_live_viewer(session_id, source), snapshot))
                } else {
                    None
                }
            } else {
                None
            }
        }
        None => None,
    };
    let Some((seq, snapshot)) = live else {
        let viewer = load_viewer(session_dir, entry, None)?;
        let answer = parse_answer(viewer.query(&question.to_string()));
        hub.cache_old(session_id, source, viewer);
        return Ok(answer);
    };
    match load_viewer(session_dir, entry, Some(snapshot)) {
        Ok(viewer) => {
            let answer = parse_answer(viewer.query(&question.to_string()));
            let progress = progress_from_viewer(&viewer);
            hub.finish_live_viewer(session_id, source, seq, Some((viewer, progress)));
            Ok(answer)
        }
        Err(error) => {
            hub.finish_live_viewer(session_id, source, seq, None);
            Err(error)
        }
    }
}

fn trace_question(
    state: &ServerState,
    session_arg: String,
    source: String,
    question: String,
    query: HashMap<String, String>,
) -> Response {
    let (session_id, session_dir) = match resolve_session(state, &session_arg) {
        Ok(found) => found,
        Err(error) => return json_response(StatusCode::NOT_FOUND, json!({"error": error})),
    };
    let manifest = match read_manifest(&session_dir) {
        Ok(manifest) => manifest,
        Err(error) => return json_response(StatusCode::BAD_REQUEST, json!({"error": error})),
    };
    let entries = manifest_traces(&manifest);
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.get("source").and_then(Value::as_str) == Some(source.as_str()))
    else {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({"error": format!("unknown trace source {source}")}),
        );
    };

    let mut fields = Map::new();
    for (name, raw) in query {
        fields.insert(name.clone(), query_field(&name, &raw));
    }
    fields.insert("get".to_string(), Value::String(question));
    let question_value = Value::Object(fields);

    let hub = &state.trace_hub;
    let answer = match hub.query_cached(&session_id, &source, &question_value) {
        Some(answer) => answer,
        None => {
            let _loading = hub.loading.lock().unwrap();
            // Another question may have brought the trace meanwhile.
            match hub.query_cached(&session_id, &source, &question_value) {
                Some(answer) => answer,
                None => {
                    match open_trace(
                        state,
                        &session_id,
                        &session_dir,
                        &source,
                        entry,
                        &question_value,
                    ) {
                        Ok(answer) => answer,
                        Err(error) => {
                            return json_response(StatusCode::BAD_REQUEST, json!({"error": error}))
                        }
                    }
                }
            }
        }
    };

    let status = if answer.get("error").is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    json_response(status, answer)
}

pub async fn api_trace_question_handler(
    State(state): State<ServerState>,
    AxumPath((session_arg, source, question)): AxumPath<(String, String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    off_the_runtime(move || trace_question(&state, session_arg, source, question, query)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The list reads a trace from its files when the hub does not know it yet. If the trace starts meanwhile, what
    /// was read must not take the place of the running trace: nobody would hear of its progress again.
    #[tokio::test]
    async fn a_trace_that_starts_while_it_is_listed_stays_live() {
        let (broadcast_tx, mut messages) = broadcast::channel(16);
        let hub = TraceHub::new(broadcast_tx);
        let metadata = include_str!("../../../tests/acceptance/trace/data/metadata-v4.5.0");
        let read_as_finished = Viewer::new(Metadata::parse(metadata).unwrap());
        hub.start_trace("session", "dut", metadata.as_bytes());
        while hub.lanes_for("session", "dut").is_none() {
            tokio::task::yield_now().await;
        }
        hub.cache_old("session", "dut", read_as_finished);

        let progress = ProgressState {
            end: 5,
            events: 1,
            gaps: 0,
        };
        hub.push_events("session", "dut", None, progress);
        let message =
            tokio::time::timeout(std::time::Duration::from_secs(5), messages.recv()).await;
        let message = message.expect("no progress was sent").unwrap();
        assert_eq!(message.value()["end"], 5);
        assert!(hub.lanes_for("session", "dut").unwrap().0);
    }
}
