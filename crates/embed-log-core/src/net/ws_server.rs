use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Path as AxumPath, Query, State, WebSocketUpgrade};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures::StreamExt;
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc};
use tower_http::services::ServeDir;
use tracing::{info, warn};

use crate::frontend_assets::FrontendAssets;
use crate::instrument::api_instrument_question_handler;
use crate::net::control_ws::{control_ws_handler, SourceInfo};
use crate::net::live::{LiveEvent, LiveMessage};
use crate::session::SessionManager;
use crate::sources::TxCommand;
use crate::trace_api::{api_trace_list_handler, api_trace_question_handler, TraceHub};

/// Callback type for session export requests.
pub type ExportCallback = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;
/// Callback type for session rotation; returns `(old_session, new_session)`.
pub type RotateCallback = Arc<
    dyn Fn(
            Option<String>,
        ) -> futures::future::BoxFuture<
            'static,
            Result<(serde_json::Value, serde_json::Value), String>,
        > + Send
        + Sync,
>;

#[derive(Default)]
pub struct SourceRuntimeStats {
    dequeued: AtomicU64,
    bytes: AtomicU64,
    first_seen_ms: AtomicU64,
    last_seen_ms: AtomicU64,
}

impl SourceRuntimeStats {
    pub fn record_dequeued(&self, bytes: usize) {
        let now = unix_millis();
        self.first_seen_ms
            .compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed)
            .ok();
        self.last_seen_ms.store(now, Ordering::Relaxed);
        self.dequeued.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    // ponytail: only the fields we actually track. Live queue depth/utilization
    // would need the producer side wired in too; add those back if a consumer
    // needs real backpressure telemetry.
    fn snapshot(&self, maxsize: usize) -> serde_json::Value {
        let dequeued = self.dequeued.load(Ordering::Relaxed);
        let first = self.first_seen_ms.load(Ordering::Relaxed);
        let last = self.last_seen_ms.load(Ordering::Relaxed);
        let elapsed_s = (last.saturating_sub(first) as f64 / 1000.0).max(0.001);
        serde_json::json!({
            "maxsize": maxsize,
            "dequeued": dequeued,
            "bytes": self.bytes.load(Ordering::Relaxed),
            "record_rate": if dequeued == 0 { 0.0 } else { dequeued as f64 / elapsed_s },
            "queue_pressure": null,
            "stream_gaps": 0,
            "firmware_drop_markers": 0,
        })
    }
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

pub struct RuntimeStats {
    sources: HashMap<String, Arc<SourceRuntimeStats>>,
    queue_size: usize,
}

impl RuntimeStats {
    pub fn new<I>(source_names: I, queue_size: usize) -> Self
    where
        I: IntoIterator<Item = String>,
    {
        let sources = source_names
            .into_iter()
            .map(|name| (name, Arc::new(SourceRuntimeStats::default())))
            .collect();
        Self {
            sources,
            queue_size,
        }
    }

    pub fn empty() -> Self {
        Self {
            sources: HashMap::new(),
            queue_size: 0,
        }
    }

    pub fn source(&self, name: &str) -> Option<Arc<SourceRuntimeStats>> {
        self.sources.get(name).cloned()
    }

    fn snapshot(&self) -> serde_json::Value {
        let sources = self
            .sources
            .iter()
            .map(|(name, stats)| (name.clone(), stats.snapshot(self.queue_size)))
            .collect::<serde_json::Map<_, _>>();
        serde_json::Value::Object(sources)
    }
}

/// The serial switch of one `embed-log run`, as [`ServerState`] keeps it.
///
/// The switch is Unix only (design section 8): where there is no pseudo-terminal there is nothing
/// to hold, the commands answer why, and the type collapses to nothing at all.
#[cfg(unix)]
pub type SerialHandle = Option<Arc<crate::serial::SerialSwitch>>;
/// There is no switch to report where there is no pty.
#[cfg(not(unix))]
pub type SerialHandle = ();

/// Shared state for the HTTP + WebSocket server.
#[derive(Clone)]
pub struct ServerState {
    /// Pre-serialized config message sent to every new WS client.
    ///
    /// This is mutable because session rotation changes the active session.
    /// New/reconnecting clients must receive the current session, not the
    /// process-start session.
    pub config_msg: Arc<Mutex<String>>,
    /// Broadcast channel for live messages, serialized once and shared.
    pub broadcast_tx: broadcast::Sender<LiveMessage>,
    /// Replay buffer for late-connecting clients (log entries). Its lock also orders
    /// the initial stream snapshot with record publication and session rotation.
    pub replay: Arc<Mutex<VecDeque<LiveMessage>>>,
    /// Callback to trigger HTML export.
    pub on_export: Option<ExportCallback>,
    /// Callback to rotate to a new session.
    pub on_rotate: Option<RotateCallback>,
    /// Current session artifact manager.
    pub session_manager: Option<Arc<Mutex<SessionManager>>>,
    /// Root directory where session folders live (e.g. `logs/`).
    pub logs_root: PathBuf,
    /// Live WebSocket client count.
    pub ws_client_count: Arc<AtomicUsize>,
    /// Runtime queue/source counters.
    pub stats: Arc<RuntimeStats>,
    /// Per-source input channels for synthetic TX/inject entries (LogEntry pipeline).
    pub source_txs: Arc<HashMap<String, mpsc::Sender<crate::models::LogEntry>>>,
    /// Per-source TX command channels for writing bytes to writable sources (e.g. UART).
    pub source_tx_senders: Arc<HashMap<String, mpsc::Sender<TxCommand>>>,
    pub dictionaries: Arc<HashMap<String, crate::sources::dictionary::DictionaryControl>>,
    /// Instrument runtimes by configured source name for the control API.
    pub instruments: Arc<HashMap<String, Arc<crate::instrument::InstrumentRuntime>>>,
    /// Source metadata for the control API (name → type, label, writable).
    pub source_metadata: Arc<HashMap<String, SourceInfo>>,
    /// Per-source line counters for stable `line_idx` in log entries.
    pub line_counters: Arc<HashMap<String, Arc<std::sync::atomic::AtomicU64>>>,
    /// Presentation-only virtual source name to physical member source ids.
    pub virtual_sources: Arc<HashMap<String, Vec<String>>>,
    /// Temporary process-local watches and their retained match state.
    pub watches: Arc<RwLock<HashMap<String, crate::net::watch::TemporaryWatch>>>,
    /// Monotonic watch identifier allocator for this process.
    pub watch_counter: Arc<AtomicU64>,
    /// Whether the /api/v1/control WebSocket endpoint is enabled.
    pub control_api: bool,
    /// Viewers for live traces and a few cached old ones.
    pub trace_hub: Arc<TraceHub>,
    /// Live trace capture state, locked when taking a file snapshot for a live question.
    pub trace_manager: Option<Arc<Mutex<crate::trace_live::TraceManager>>>,
    /// Configured serial tunnels, switched through the control API.
    ///
    /// The runtime builds these over [`ServerState::serial`], so a tunnel is a route of the one
    /// switch and `tunnel.status` and `serial.status` never disagree about it.
    pub tunnels: Arc<crate::tunnel::TunnelManager>,
    /// The switch the run owns for its whole life: `serial.status` reports it, the tests carry
    /// `None` (`Default`) because no run started for them.
    pub serial: SerialHandle,
}

/// Start the axum HTTP + WebSocket server.
///
/// Routes:
/// - `GET /ws` — WebSocket for live log streaming
/// - `GET /api/session/current` — current session info
/// - `POST /api/session/export` — trigger HTML export
/// - `GET /api/sessions` — list known sessions
/// - `GET /api/health` — health probe
/// - `GET /sessions/{id}/{file}` — serve session artifacts (HTML, logs)
/// - `GET /*` — serve frontend static files
pub async fn start_server(
    host: &str,
    port: u16,
    frontend_dir: Option<PathBuf>,
    state: ServerState,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind((host, port)).await?;
    let local_addr = listener.local_addr()?;
    info!("UI ready at http://{local_addr}/  (WebSocket: ws://{local_addr}/ws)");

    let mut api = Router::new().route("/ws", axum::routing::get(ws_handler));

    if state.control_api {
        info!("Control API at ws://{local_addr}/api/v1/control");
        api = api.route("/api/v1/control", axum::routing::get(control_ws_handler));
    }

    api = api
        .route("/api/health", axum::routing::get(api_health_handler))
        .route("/api/v1/status", axum::routing::get(api_status_handler))
        .route(
            "/api/session/current",
            axum::routing::get(api_current_session_handler),
        )
        .route(
            "/api/session/export",
            axum::routing::post(api_export_handler),
        )
        .route(
            "/api/session/marker",
            axum::routing::post(api_marker_handler),
        )
        .route(
            "/api/session/rotate",
            axum::routing::post(api_rotate_handler),
        )
        .route("/api/sessions", axum::routing::get(api_sessions_handler))
        .route("/api/stats", axum::routing::get(api_stats_handler))
        .route(
            "/api/v1/trace/{session}",
            axum::routing::get(api_trace_list_handler),
        )
        .route(
            "/api/v1/trace/{session}/{source}/{question}",
            axum::routing::get(api_trace_question_handler),
        )
        .route(
            "/api/v1/instrument/{session}/{source}/{question}",
            axum::routing::get(api_instrument_question_handler),
        )
        .route(
            "/sessions/{session_id}/{filename}",
            axum::routing::get(session_file_handler),
        );

    let app = if let Some(ref dir) = frontend_dir {
        if dir.join("index.html").exists() {
            api.fallback_service(ServeDir::new(dir.clone()))
        } else {
            api.fallback(embedded_fallback)
        }
    } else {
        api.fallback(embedded_fallback)
    }
    .layer(middleware::from_fn(no_cache_middleware))
    .with_state(state);

    axum::serve(listener, app).await?;
    Ok(())
}

/// Serve static files from embedded frontend assets. Falls back to index.html for SPA routing.
async fn embedded_fallback(uri: axum::http::Uri) -> impl IntoResponse {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };

    let content_type = if path.ends_with(".css") {
        "text/css; charset=utf-8".to_string()
    } else if path.ends_with(".js") {
        "application/javascript; charset=utf-8".to_string()
    } else if path.contains('.') {
        // Binary/other assets (fonts, images, ...): guess from extension
        // rather than mislabeling them as HTML, which browsers reject for
        // e.g. @font-face loads.
        mime_guess::from_path(path)
            .first_or_octet_stream()
            .to_string()
    } else {
        "text/html; charset=utf-8".to_string()
    };
    let content_type = content_type.as_str();

    if let Some(file) = FrontendAssets::get(path) {
        return Response::builder()
            .header("content-type", content_type)
            .header("cache-control", "no-cache")
            .body(axum::body::Body::from(file.data))
            .unwrap();
    }

    // SPA fallback
    if let Some(file) = FrontendAssets::get("index.html") {
        return Response::builder()
            .header("content-type", "text/html; charset=utf-8")
            .header("cache-control", "no-cache")
            .body(axum::body::Body::from(file.data))
            .unwrap();
    }

    (StatusCode::NOT_FOUND, "not found").into_response()
}

/// Middleware that adds no-cache headers to all responses.
/// Prevents the browser from caching frontend JS/CSS files.
async fn no_cache_middleware(request: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-cache, no-store, must-revalidate".parse().unwrap(),
    );
    response
}

// ── WebSocket handler ──

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<ServerState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws_client(socket, state))
}

struct StreamSnapshot {
    session_id: String,
    config: String,
    replay: Vec<LiveMessage>,
    rx: broadcast::Receiver<LiveMessage>,
}

fn session_message_id(msg: &serde_json::Value, kind: &str) -> Option<String> {
    if msg["type"].as_str() != Some(kind) {
        return None;
    }
    msg["session"]["id"].as_str().map(str::to_owned)
}

fn stream_snapshot(state: &ServerState, unless_session: Option<&str>) -> Option<StreamSnapshot> {
    let replay = state.replay.lock().unwrap();
    let config = state.config_msg.lock().unwrap().clone();
    let session_id = serde_json::from_str(&config)
        .ok()
        .and_then(|msg| session_message_id(&msg, "config"))
        .unwrap_or_default();
    if unless_session == Some(session_id.as_str()) {
        return None;
    }
    // Records are published under the replay lock (`publish_replayable`), so the
    // replay and the live receiver never overlap and never miss a record.
    Some(StreamSnapshot {
        session_id,
        config,
        replay: replay.iter().cloned().collect(),
        rx: state.broadcast_tx.subscribe(),
    })
}

async fn send_stream_snapshot(
    socket: &mut WebSocket,
    config: String,
    replay: Vec<LiveMessage>,
) -> Result<(), axum::Error> {
    socket.send(Message::Text(config.into())).await?;
    for message in replay {
        socket.send(message.ws_message()).await?;
    }
    Ok(())
}

async fn handle_ws_client(mut socket: WebSocket, state: ServerState) {
    state.ws_client_count.fetch_add(1, Ordering::Relaxed);
    let _client_count_guard = WsClientCountGuard {
        count: state.ws_client_count.clone(),
    };

    let StreamSnapshot {
        mut session_id,
        config,
        replay,
        mut rx,
    } = stream_snapshot(&state, None).unwrap();
    if send_stream_snapshot(&mut socket, config, replay)
        .await
        .is_err()
    {
        return;
    }

    let mut instrument_per_second: u32 = 10;
    let mut last_instrument: Option<Instant> = None;

    loop {
        tokio::select! {
            result = rx.recv() => {
                match result {
                    Ok(data) => {
                        if data.value()["type"] == "instrument" {
                            let interval = Duration::from_secs_f64(1.0 / instrument_per_second as f64);
                            let allowed = instrument_per_second >= 30
                                || last_instrument.map_or(true, |last| {
                                    last.elapsed() + Duration::from_millis(1) >= interval
                                });
                            if !allowed {
                                continue;
                            }
                            last_instrument = Some(Instant::now());
                        }
                        if let Some(rotated_id) =
                            session_message_id(data.value(), "session_rotated")
                        {
                            session_id = rotated_id;
                        }
                        if socket.send(data.ws_message()).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        // If lag crossed a rotation, the rotation event itself may be gone.
                        // Rebase before forwarding any new-session records or warnings.
                        if let Some(snapshot) = stream_snapshot(&state, Some(&session_id)) {
                            session_id = snapshot.session_id;
                            rx = snapshot.rx;
                            if send_stream_snapshot(&mut socket, snapshot.config, snapshot.replay)
                                .await.is_err() {
                                break;
                            }
                        }
                        warn!("WS client lagged, skipped {n} broadcast messages");
                        let notice = serde_json::json!({
                            "type": "stream_gap", "skipped": n, "session_id": session_id,
                        }).to_string();
                        if socket.send(Message::Text(notice.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            msg = socket.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                            if value.get("type").and_then(|value| value.as_str())
                                == Some("instrument.rate")
                            {
                                if let Some(per_second) =
                                    value.get("per_second").and_then(|value| value.as_u64())
                                {
                                    if (1..=30).contains(&per_second) {
                                        instrument_per_second = per_second as u32;
                                    }
                                }
                                continue;
                            }
                        }
                        let response = handle_client_command(&text, &state).await;
                        if let Some(resp) = response {
                            if socket.send(Message::Text(resp.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }
}

struct WsClientCountGuard {
    count: Arc<AtomicUsize>,
}

impl Drop for WsClientCountGuard {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Handle incoming WebSocket commands from the frontend.
async fn handle_client_command(text: &str, state: &ServerState) -> Option<String> {
    let cmd: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return None,
    };
    let cmd_type = cmd
        .get("cmd")
        .or_else(|| cmd.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    info!("WS command: {cmd_type}");

    match cmd_type {
        "export_session_html" => {
            let status = do_export_async(state).await;
            let status_str = status.to_string();
            let _ = state.broadcast_tx.send(LiveEvent::new(status));
            Some(status_str)
        }
        "save_markers" => Some(handle_save_markers(&cmd, state).await.to_string()),
        "clear_logs" => Some(handle_clear_logs(&cmd, state).to_string()),
        "send_raw" => Some(handle_send_raw(&cmd, state).await.to_string()),
        _ => None,
    }
}

async fn do_export_async(state: &ServerState) -> serde_json::Value {
    let state = state.clone();
    tokio::task::spawn_blocking(move || do_export(&state))
        .await
        .unwrap_or_else(|error| {
            serde_json::json!({
                "type": "session_html_status",
                "html_status": "error",
                "html_error": format!("export task failed: {error}"),
            })
        })
}

fn do_export(state: &ServerState) -> serde_json::Value {
    if let Some(ref export_fn) = state.on_export {
        match export_fn() {
            Ok(path) => {
                info!("session HTML exported: {path}");
                let session = current_session_value(state);
                let download_url = session
                    .get("id")
                    .and_then(|value| value.as_str())
                    .map(|id| format!("/sessions/{id}/session.html"));
                serde_json::json!({
                    "type": "session_html_status",
                    "html_status": "ready",
                    "html_path": path,
                    "download_url": download_url,
                    "session": session,
                })
            }
            Err(err) => {
                warn!("export failed: {err}");
                serde_json::json!({
                    "type": "session_html_status",
                    "html_status": "error",
                    "html_error": err,
                    "session": current_session_value(state),
                })
            }
        }
    } else {
        serde_json::json!({
            "type": "session_html_status",
            "html_status": "error",
            "html_error": "export not available",
            "session": current_session_value(state),
        })
    }
}

/// Result of [`update_markers`].
pub(crate) struct MarkerUpdate<T, R> {
    /// The session whose markers were saved.
    pub session_id: String,
    pub edited: T,
    /// `None` if the session rotated during the save.
    pub published: Option<R>,
}

/// Edit and save the current session's markers, then call `publish`.
///
/// The save syncs to disk, so it runs on a blocking thread and holds only the
/// marker store's lock: capture continues meanwhile. Updates are published in
/// the order they were saved. `edit` also receives the session's record count.
///
/// If the session rotates during the save, the markers stay with the session
/// they were made in and `publish` is not called.
pub(crate) async fn update_markers<T: Send + 'static, R: Send + 'static>(
    session_manager: Arc<Mutex<SessionManager>>,
    edit: impl FnOnce(&mut Vec<serde_json::Value>, u64) -> T + Send + 'static,
    publish: impl FnOnce(&SessionManager, Vec<serde_json::Value>, &T) -> R + Send + 'static,
) -> Result<MarkerUpdate<T, R>, String> {
    let lock_failed = || "session manager lock failed".to_string();
    tokio::task::spawn_blocking(move || {
        let (store, record_count) = {
            let manager = session_manager.lock().map_err(|_| lock_failed())?;
            (manager.markers().clone(), manager.record_count())
        };
        let _saving = store.lock();
        let mut markers = store.load();
        let edited = edit(&mut markers, record_count);
        store.save(&markers).map_err(|e| e.to_string())?;

        let manager = session_manager.lock().map_err(|_| lock_failed())?;
        let published = (manager.session_id() == store.session_id())
            .then(|| publish(&manager, markers, &edited));
        Ok(MarkerUpdate {
            session_id: store.session_id().to_string(),
            edited,
            published,
        })
    })
    .await
    .map_err(|e| format!("marker save task failed: {e}"))?
}

async fn handle_save_markers(cmd: &serde_json::Value, state: &ServerState) -> serde_json::Value {
    let new_markers = cmd
        .get("markers")
        .or_else(|| cmd.get("payload").and_then(|p| p.get("markers")))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let result = if let Some(manager) = &state.session_manager {
        let broadcast_tx = state.broadcast_tx.clone();
        update_markers(
            manager.clone(),
            move |markers, _| *markers = new_markers,
            move |manager, markers, _| {
                let payload = serde_json::json!({
                    "type": "markers_update",
                    "markers": markers,
                    "session": manager.build_session_info(),
                });
                let _ = broadcast_tx.send(LiveEvent::new(payload.clone()));
                payload
            },
        )
        .await
        .and_then(|update| {
            update
                .published
                .ok_or_else(|| "session rotated while saving markers".to_string())
        })
    } else {
        Err("session manager unavailable".to_string())
    };

    result.unwrap_or_else(|error| {
        serde_json::json!({
            "type": "markers_update",
            "ok": false,
            "error": error,
        })
    })
}

fn handle_clear_logs(cmd: &serde_json::Value, state: &ServerState) -> serde_json::Value {
    let pane = cmd
        .get("pane")
        .or_else(|| cmd.get("source_id"))
        .and_then(|v| v.as_str());
    let payload = serde_json::json!({
        "type": "clear_logs",
        "pane": pane,
        "scope": pane.unwrap_or("all"),
        "message": "[SYSTEM] logs cleared",
    });
    let _ = state.broadcast_tx.send(LiveEvent::new(payload.clone()));
    payload
}

async fn handle_send_raw(cmd: &serde_json::Value, state: &ServerState) -> serde_json::Value {
    let source = cmd
        .get("source_id")
        .or_else(|| cmd.get("source"))
        .or_else(|| cmd.get("pane"))
        .or_else(|| cmd.get("id"))
        .and_then(|v| v.as_str());
    let data = cmd
        .get("data")
        .or_else(|| cmd.get("text"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let origin = cmd.get("origin").and_then(|v| v.as_str()).unwrap_or("ui");

    // Validate: empty data
    if data.is_empty() {
        return serde_json::json!({
            "type": "send_raw_result",
            "ok": false,
            "error": "empty data",
        });
    }

    // Validate: source must be provided
    let Some(source) = source else {
        return serde_json::json!({
            "type": "send_raw_result",
            "ok": false,
            "error": "no source specified",
        });
    };

    // Try TX sender first (writable sources like UART).
    if let Some(tx_sender) = state.source_tx_senders.get(source) {
        let cmd = TxCommand {
            data: data.as_bytes().to_vec(),
            origin: origin.to_string(),
            line_ending: true,
            ack: None,
        };
        match tx_sender.send(cmd).await {
            Ok(()) => serde_json::json!({
                "type": "send_raw_result",
                "ok": true,
                "source_id": source,
                "bytes": data.len(),
            }),
            Err(_) => serde_json::json!({
                "type": "send_raw_result",
                "ok": false,
                "source_id": source,
                "error": "source write channel closed",
            }),
        }
    } else if state.source_txs.contains_key(source) {
        // Source exists but is not writable (e.g., UDP).
        serde_json::json!({
            "type": "send_raw_result",
            "ok": false,
            "source_id": source,
            "error": "source is not writable",
        })
    } else {
        serde_json::json!({
            "type": "send_raw_result",
            "ok": false,
            "source_id": source,
            "error": "unknown source",
        })
    }
}

fn current_session_value(state: &ServerState) -> serde_json::Value {
    state
        .session_manager
        .as_ref()
        .and_then(|manager| manager.lock().ok().map(|mgr| mgr.build_session_info()))
        .unwrap_or(serde_json::Value::Null)
}

// ── HTTP API handlers ──

async fn api_health_handler() -> impl IntoResponse {
    axum::Json(serde_json::json!({ "status": "ok" }))
}

/// GET /api/v1/status — lightweight readiness and source-capability discovery.
async fn api_status_handler(State(state): State<ServerState>) -> impl IntoResponse {
    let sources = state
        .source_metadata
        .iter()
        .map(|(name, source)| {
            let stats = state
                .stats
                .source(name)
                .map(|stats| stats.snapshot(state.stats.queue_size))
                .unwrap_or(serde_json::Value::Null);
            (
                name.clone(),
                serde_json::json!({
                    "type": source.source_type,
                    "label": source.label,
                    "writable": source.writable,
                    "available": true,
                    "virtual": state.virtual_sources.contains_key(name),
                    "members": state.virtual_sources.get(name),
                    "stats": stats,
                    "dictionary": state.dictionaries.get(name).map(|control| control.status()),
                }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let session = current_session_value(&state);
    axum::Json(serde_json::json!({
        "ok": true,
        "api_version": "v1",
        "version": env!("CARGO_PKG_VERSION"),
        "session_id": session.get("id").cloned().unwrap_or(serde_json::Value::Null),
        "control_api": state.control_api,
        "sources": sources,
    }))
}

async fn api_current_session_handler(State(state): State<ServerState>) -> impl IntoResponse {
    match state
        .session_manager
        .as_ref()
        .and_then(|manager| manager.lock().ok().map(|mgr| mgr.build_session_info()))
    {
        Some(session) => (StatusCode::OK, axum::Json(session)),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({ "error": "session unavailable" })),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
struct ExportQuery {
    #[serde(default)]
    download: bool,
}

/// POST /api/session/export — atomically publish canonical HTML. JSON callers
/// receive metadata; `?download=true` receives those exact published bytes.
async fn api_export_handler(
    State(state): State<ServerState>,
    Query(query): Query<ExportQuery>,
) -> Response {
    let status_payload = do_export_async(&state).await;
    let ok = status_payload.get("html_status").and_then(|s| s.as_str()) == Some("ready");
    let _ = state
        .broadcast_tx
        .send(LiveEvent::new(status_payload.clone()));

    if query.download && ok {
        let path = status_payload
            .get("html_path")
            .and_then(|value| value.as_str())
            .map(PathBuf::from);
        let session_id = status_payload
            .pointer("/session/id")
            .and_then(|value| value.as_str())
            .unwrap_or("session");
        // Stream the published file instead of reading it into memory: a
        // large session's report can be hundreds of megabytes.
        let served = match path {
            Some(path) if path.is_file() => tower_http::services::ServeFile::new(path)
                .try_call(axum::http::Request::new(axum::body::Body::empty()))
                .await
                .ok()
                .filter(|response| response.status() == StatusCode::OK),
            _ => None,
        };
        match served {
            Some(response) => {
                let mut response = response.into_response();
                let headers = response.headers_mut();
                headers.insert(
                    header::CONTENT_TYPE,
                    header::HeaderValue::from_static("text/html; charset=utf-8"),
                );
                if let Ok(value) = header::HeaderValue::from_str(&format!(
                    "attachment; filename=\"embed-log-{session_id}.html\""
                )) {
                    headers.insert(header::CONTENT_DISPOSITION, value);
                }
                if let Ok(value) = header::HeaderValue::from_str(session_id) {
                    headers.insert("x-embed-log-session", value);
                }
                return response;
            }
            None => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({
                        "ok": false,
                        "html_status": "error",
                        "html_error": "published session HTML could not be read",
                    })),
                )
                    .into_response();
            }
        }
    }

    let body = serde_json::json!({
        "ok": ok,
        "session": current_session_value(&state),
        "html_status": status_payload.get("html_status").cloned().unwrap_or(serde_json::Value::Null),
        "html_path": status_payload.get("html_path").cloned().unwrap_or(serde_json::Value::Null),
        "download_url": status_payload.get("download_url").cloned().unwrap_or(serde_json::Value::Null),
        "html_error": status_payload.get("html_error").cloned().unwrap_or(serde_json::Value::Null),
    });
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    (status, axum::Json(body)).into_response()
}

async fn api_stats_handler(State(state): State<ServerState>) -> impl IntoResponse {
    let (session_id, session_records) = state
        .session_manager
        .as_ref()
        .and_then(|manager| {
            manager
                .lock()
                .ok()
                .map(|mgr| (Some(mgr.session_id().to_string()), mgr.record_count()))
        })
        .unwrap_or((None, 0));

    let replay_depth = state
        .replay
        .lock()
        .map(|replay| replay.len())
        .unwrap_or_default();

    axum::Json(serde_json::json!({
        "session_id": session_id,
        "scopes": {
            "process_lifetime": {"sources": state.stats.snapshot(), "records": null},
            "current_session": {"sources": null, "records": session_records},
        },
        "ws_clients": state.ws_client_count.load(Ordering::Relaxed),
        "replay_depth": replay_depth,
        "sources": state.stats.snapshot(),
        "totals": {
            "sources": state.stats.sources.len(),
        },
    }))
}

#[derive(serde::Deserialize)]
struct MarkerRequest {
    action: String,
    label: Option<String>,
}

async fn api_marker_handler(
    State(state): State<ServerState>,
    axum::Json(request): axum::Json<MarkerRequest>,
) -> impl IntoResponse {
    if request.action.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"ok": false, "error": "action must not be empty"})),
        )
            .into_response();
    }
    let Some(manager) = state.session_manager.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"ok": false, "error": "session unavailable"})),
        )
            .into_response();
    };
    let broadcast_tx = state.broadcast_tx.clone();
    let update = update_markers(
        manager.clone(),
        move |markers, record_count| {
            let marker = serde_json::json!({
                "type": "timeline",
                "action": request.action.trim(),
                "label": request.label,
                "sequence": record_count,
                "created_at_ms": unix_millis(),
            });
            markers.push(marker.clone());
            marker
        },
        move |_, _, marker| {
            let _ = broadcast_tx.send(LiveEvent::new(
                serde_json::json!({"type": "timeline_marker", "marker": marker}),
            ));
        },
    )
    .await;
    match update {
        Ok(update) => axum::Json(serde_json::json!({
            "ok": true,
            "session_id": update.session_id,
            "marker": update.edited,
        }))
        .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({"ok": false, "error": error})),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
struct RotateRequest {
    title: Option<String>,
}

async fn api_rotate_handler(
    State(state): State<ServerState>,
    request: Option<axum::Json<RotateRequest>>,
) -> impl IntoResponse {
    let Some(rotate_fn) = &state.on_rotate else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({
                "ok": false,
                "error": "rotation not available",
                "old_session": current_session_value(&state),
                "session": current_session_value(&state),
            })),
        );
    };

    let title = request.and_then(|axum::Json(request)| request.title);
    match rotate_fn(title).await {
        Ok((old_session, session)) => (
            StatusCode::OK,
            axum::Json(serde_json::json!({
                "ok": true,
                "old_session": old_session,
                "session": session,
            })),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({
                "ok": false,
                "error": error,
                "old_session": current_session_value(&state),
                "session": current_session_value(&state),
            })),
        ),
    }
}

async fn api_sessions_handler(State(state): State<ServerState>) -> impl IntoResponse {
    let current_id = state
        .session_manager
        .as_ref()
        .and_then(|manager| manager.lock().ok().map(|mgr| mgr.session_id().to_string()));

    let mut sessions = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&state.logs_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let manifest_path = path.join("manifest.json");
            let manifest = std::fs::read_to_string(&manifest_path)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            let id = manifest
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .or_else(|| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .unwrap_or_default();
            sessions.push(serde_json::json!({
                "id": id,
                "dir": path.display().to_string(),
                "manifest": format!("/sessions/{}/manifest.json", id),
                "current": current_id.as_deref() == Some(path.file_name().and_then(|n| n.to_str()).unwrap_or(""))
                    || current_id.as_deref() == manifest.get("session_id").and_then(|v| v.as_str()),
                "html_ready": manifest.get("html_status").and_then(|v| v.as_str()) == Some("ready"),
                "html": format!("/sessions/{}/session.html", id),
                "html_status": manifest.get("html_status").and_then(|v| v.as_str()).unwrap_or("pending"),
                "started_at": manifest.get("started_at").and_then(|v| v.as_str()).unwrap_or(""),
            }));
        }
    }
    let current = state
        .session_manager
        .as_ref()
        .and_then(|mgr| mgr.lock().ok().map(|mgr| mgr.session_id().to_string()));

    sessions.sort_by(|a, b| {
        b.get("id")
            .and_then(|v| v.as_str())
            .cmp(&a.get("id").and_then(|v| v.as_str()))
    });
    axum::Json(serde_json::json!({
        "sessions": sessions,
        "current": current,
    }))
}

/// GET /sessions/{session_id}/{filename} — serve session artifacts.
///
/// This is what the frontend uses to download exported HTML and raw log files.
/// Path traversal is prevented by checking the resolved path stays within `logs_root`.
async fn session_file_handler(
    AxumPath((session_id, filename)): AxumPath<(String, String)>,
    State(state): State<ServerState>,
) -> impl IntoResponse {
    // Sanitize: no slashes or dots in components.
    if session_id.contains("..")
        || session_id.contains('/')
        || filename.contains("..")
        || filename.contains('/')
    {
        return (StatusCode::FORBIDDEN, "forbidden".to_string()).into_response();
    }

    let file_path = state.logs_root.join(&session_id).join(&filename);

    // Verify the resolved path is under logs_root.
    let canonical_root = match std::fs::canonicalize(&state.logs_root) {
        Ok(p) => p,
        Err(_) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "bad root".to_string()).into_response()
        }
    };
    let canonical_file = match std::fs::canonicalize(&file_path) {
        Ok(p) => p,
        Err(_) => return (StatusCode::NOT_FOUND, "not found".to_string()).into_response(),
    };
    if !canonical_file.starts_with(&canonical_root) {
        return (StatusCode::FORBIDDEN, "forbidden".to_string()).into_response();
    }

    if !canonical_file.is_file() {
        return (StatusCode::NOT_FOUND, "not found".to_string()).into_response();
    }

    // Determine content type from extension.
    let content_type = if filename.ends_with(".html") || filename.ends_with(".htm") {
        "text/html; charset=utf-8"
    } else if filename.ends_with(".json") {
        "application/json"
    } else if filename.ends_with(".log") || filename.ends_with(".txt") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    };

    // Stream the original bytes, including ANSI and non-UTF-8 data, without
    // loading a potentially large live log into server memory.
    let request = axum::http::Request::new(axum::body::Body::empty());
    match tower_http::services::ServeFile::new(&canonical_file)
        .try_call(request)
        .await
    {
        Ok(response) => {
            let mut response = response.into_response();
            response.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static(content_type),
            );
            if filename.ends_with(".log") || filename.ends_with(".txt") {
                response.headers_mut().insert(
                    axum::http::header::CONTENT_DISPOSITION,
                    axum::http::HeaderValue::from_static("attachment"),
                );
            }
            response
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "read error".to_string()).into_response(),
    }
}

/// Append a log record to the replay buffer and broadcast it, as one step
/// under the replay lock. A client that connects at any moment therefore gets
/// every record exactly once: in its snapshot or on its live subscription.
pub fn publish_replayable(
    replay: &Mutex<VecDeque<LiveMessage>>,
    broadcast_tx: &broadcast::Sender<LiveMessage>,
    capacity: usize,
    message: LiveMessage,
) {
    let mut buf = replay.lock().unwrap();
    if buf.len() >= capacity {
        buf.pop_front();
    }
    buf.push_back(message.clone());
    // Ignore the error when no receivers are connected.
    let _ = broadcast_tx.send(message);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use axum::response::IntoResponse;
    use chrono::Local;
    use serde_json::json;

    #[tokio::test]
    async fn embedded_fallback_serves_font_with_font_mime_type_not_html() {
        let uri: axum::http::Uri = "/fonts/JetBrainsMono-Regular.woff2".parse().unwrap();
        let response = embedded_fallback(uri).await.into_response();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(content_type, "font/woff2");
    }

    #[tokio::test]
    async fn embedded_fallback_keeps_css_and_js_content_types() {
        let uri: axum::http::Uri = "/viewer.css".parse().unwrap();
        let response = embedded_fallback(uri).await.into_response();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(content_type, "text/css; charset=utf-8");
    }

    fn temp_session_dir(name: &str) -> PathBuf {
        let nanos = Local::now().timestamp_nanos_opt().unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "embed-log-ws-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_manager(dir: PathBuf) -> Arc<Mutex<SessionManager>> {
        let mut source_files = HashMap::new();
        source_files.insert("dut".to_string(), dir.join("dut.log").display().to_string());

        let mut pane_labels = HashMap::new();
        pane_labels.insert("dut".to_string(), "DUT".to_string());

        let mut pane_kinds = HashMap::new();
        pane_kinds.insert("dut".to_string(), "udp".to_string());

        Arc::new(Mutex::new(SessionManager::new(
            "session-1",
            dir.clone(),
            &[json!({ "label": "Main", "panes": ["dut"] })],
            source_files,
            dir.join("combined.jsonl").display().to_string(),
            pane_labels,
            pane_kinds,
            json!({}),
            json!({}),
            json!({}),
            json!({}),
            "2026-06-13T00:00:00+00:00",
            "embed-log",
            None,
            None,
            "absolute",
            None,
            json!([]),
        )))
    }

    fn test_state(dir: PathBuf) -> (ServerState, broadcast::Receiver<LiveMessage>) {
        let (broadcast_tx, rx) = broadcast::channel::<LiveMessage>(16);
        let trace_hub = Arc::new(TraceHub::new(broadcast_tx.clone()));
        let manager = test_manager(dir.clone());
        let state = ServerState {
            config_msg: Arc::new(Mutex::new(json!({ "type": "config" }).to_string())),
            broadcast_tx,
            trace_hub,
            trace_manager: None,
            replay: Arc::new(Mutex::new(VecDeque::new())),
            on_export: Some(Arc::new(|| Ok("/tmp/session.html".to_string()))),
            on_rotate: None,
            session_manager: Some(manager),
            logs_root: dir,
            ws_client_count: Arc::new(AtomicUsize::new(0)),
            stats: Arc::new(RuntimeStats::empty()),
            source_txs: Arc::new(HashMap::new()),
            source_tx_senders: Arc::new(HashMap::new()),
            dictionaries: Arc::new(HashMap::new()),
            instruments: Arc::new(HashMap::new()),
            source_metadata: Arc::new(HashMap::new()),
            line_counters: Arc::new(HashMap::new()),
            virtual_sources: Arc::new(HashMap::new()),
            watches: Arc::new(std::sync::RwLock::new(HashMap::new())),
            watch_counter: Arc::new(AtomicU64::new(1)),
            control_api: true,
            tunnels: Default::default(),
            serial: Default::default(),
        };
        (state, rx)
    }

    // The trace hub in the server state needs a runtime.
    #[tokio::test]
    async fn connecting_clients_receive_every_record_exactly_once() {
        const RECORDS: u64 = 5_000;
        const REPLAY_CAPACITY: usize = 64;
        let dir = temp_session_dir("replay-subscribe");
        let (mut state, _rx) = test_state(dir.clone());
        state.broadcast_tx = broadcast::channel(RECORDS as usize + 1).0;

        let publisher = {
            let replay = state.replay.clone();
            let tx = state.broadcast_tx.clone();
            std::thread::spawn(move || {
                for seq in 1..=RECORDS {
                    publish_replayable(&replay, &tx, REPLAY_CAPACITY, LiveEvent::new(seq.into()));
                }
            })
        };
        // Connect clients while records are being published.
        let mut clients = Vec::new();
        while !publisher.is_finished() && clients.len() < 200 {
            let snapshot = stream_snapshot(&state, None).unwrap();
            clients.push((snapshot.replay, snapshot.rx));
        }
        publisher.join().unwrap();

        for (replay, mut rx) in clients {
            let mut seen: Vec<u64> = replay.iter().map(|m| m.value().as_u64().unwrap()).collect();
            while let Ok(msg) = rx.try_recv() {
                seen.push(msg.value().as_u64().unwrap());
            }
            let first = seen.first().copied().unwrap_or(RECORDS + 1);
            let expected: Vec<u64> = (first..=RECORDS).collect();
            assert_eq!(seen, expected, "client saw a gap or a duplicate");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn websocket_handoff_orders_writes_and_rotation_during_connect() {
        use tokio_tungstenite::connect_async;

        let dir = temp_session_dir("stream-handoff");
        let (state, _rx) = test_state(dir.clone());
        let app = Router::new()
            .route("/ws", axum::routing::get(ws_handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let publish = |replay: &mut VecDeque<LiveMessage>, session, sequence| {
            let record = json!({"type": "rx", "session_id": session, "sequence": sequence});
            let message = LiveEvent::new(record.clone());
            replay.push_back(message.clone());
            state.broadcast_tx.send(message).unwrap();
            record
        };
        for lag in [false, true] {
            *state.config_msg.lock().unwrap() = json!({
                "type": "config", "session": {"id": "old"},
                // Keep the config write pending until the client starts reading frames.
                "padding": "x".repeat(8 * 1024 * 1024),
            })
            .to_string();
            state.replay.lock().unwrap().clear();
            let before_connect = publish(&mut state.replay.lock().unwrap(), "old", 1);
            let receivers = state.broadcast_tx.receiver_count();
            let (mut socket, _) = connect_async(format!("ws://{address}/ws")).await.unwrap();

            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while state.broadcast_tx.receiver_count() == receivers {
                    tokio::task::yield_now().await;
                }
                let (during_connect, rotation, new_config, new_records) = {
                    let mut replay = state.replay.lock().unwrap();
                    let during_connect = publish(&mut replay, "old", 2);
                    let new_config = json!({"type": "config", "session": {"id": "new"}});
                    *state.config_msg.lock().unwrap() = new_config.to_string();
                    replay.clear();
                    let rotation = json!({"type": "session_rotated", "session": {"id": "new"}});
                    state
                        .broadcast_tx
                        .send(LiveEvent::new(rotation.clone()))
                        .unwrap();
                    let new_records = (1..=if lag { 20 } else { 1 })
                        .map(|sequence| publish(&mut replay, "new", sequence))
                        .collect::<Vec<_>>();
                    (during_connect, rotation, new_config, new_records)
                };

                let mut next = async || -> serde_json::Value {
                    let frame = socket.next().await.unwrap().unwrap();
                    serde_json::from_str(frame.to_text().unwrap()).unwrap()
                };
                assert_eq!(next().await["session"]["id"], "old");
                assert_eq!(next().await, before_connect);
                if lag {
                    assert_eq!(next().await, new_config);
                } else {
                    assert_eq!(next().await, during_connect);
                    assert_eq!(next().await, rotation);
                }
                for record in new_records {
                    assert_eq!(next().await, record);
                }
                if lag {
                    let notice = next().await;
                    assert_eq!(notice["type"], "stream_gap");
                    assert_eq!(notice["session_id"], "new");
                }
                let final_record = publish(&mut state.replay.lock().unwrap(), "new", 21);
                assert_eq!(next().await, final_record);
                socket.close(None).await.unwrap();
                while state.broadcast_tx.receiver_count() != receivers {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("WebSocket handoff timed out");
        }
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn export_download_streams_the_published_html() {
        let dir = temp_session_dir("export-download");
        let html = dir.join("published.html");
        let page = format!("<!doctype html>{}", "x".repeat(300_000));
        std::fs::write(&html, &page).unwrap();
        let (mut state, _) = test_state(dir.clone());
        let published = html.display().to_string();
        state.on_export = Some(Arc::new(move || Ok(published.clone())));
        let response =
            api_export_handler(State(state.clone()), Query(ExportQuery { download: true }))
                .await
                .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "text/html; charset=utf-8"
        );
        assert_eq!(
            response.headers()["content-disposition"],
            "attachment; filename=\"embed-log-session-1.html\""
        );
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(body.len(), page.len());
        assert_eq!(&body[..], page.as_bytes());

        // A missing published file is an error, not an empty download.
        std::fs::remove_file(&html).unwrap();
        let response = api_export_handler(State(state), Query(ExportQuery { download: true }))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn session_log_download_preserves_bytes_and_rejects_escape() {
        let dir = temp_session_dir("raw-download");
        let session = dir.join("session-1");
        std::fs::create_dir_all(&session).unwrap();
        let bytes = b"old history\r\n\x1b[31mred\x1b[0m  \xff\n";
        std::fs::write(session.join("dut.log"), bytes).unwrap();
        let (state, _) = test_state(dir.clone());
        let response = session_file_handler(
            AxumPath(("session-1".into(), "dut.log".into())),
            State(state.clone()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-disposition"], "attachment");
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], bytes);
        let response = session_file_handler(
            AxumPath(("..".into(), "dut.log".into())),
            State(state.clone()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                std::env::current_exe().unwrap(),
                session.join("escape.log"),
            )
            .unwrap();
            let response = session_file_handler(
                AxumPath(("session-1".into(), "escape.log".into())),
                State(state),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn save_markers_accepts_cmd_shape_persists_and_broadcasts_update() {
        let dir = temp_session_dir("markers");
        let (state, mut rx) = test_state(dir.clone());

        let response = handle_client_command(
            r#"{"cmd":"save_markers","markers":[{"pane":"dut","line":7}]}"#,
            &state,
        )
        .await
        .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["type"], "markers_update");
        assert_eq!(response["markers"][0]["line"], 7);

        let broadcast: serde_json::Value = rx.recv().await.unwrap().value().clone();
        assert_eq!(broadcast["type"], "markers_update");

        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("markers.json")).unwrap())
                .unwrap();
        assert_eq!(raw["session_id"], "session-1");
        assert_eq!(raw["markers"][0]["line"], 7);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn marker_update_does_not_hold_the_session_manager_lock() {
        let dir = temp_session_dir("markers-lock");
        let (state, _rx) = test_state(dir.clone());
        let manager = state.session_manager.clone().unwrap();

        // Stands in for a save on a slow disk: another update owns the store.
        let store = manager.lock().unwrap().markers().clone();
        let saving = store.lock();
        let probe = manager.clone();
        let update = tokio::spawn(update_markers(
            manager.clone(),
            move |markers, _| {
                markers.push(serde_json::json!({"paneId": "dut", "lineIdx": 1}));
                probe.try_lock().is_ok()
            },
            |_, markers, _| markers.len(),
        ));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!update.is_finished(), "updates are serialized");
        assert!(manager.try_lock().is_ok(), "capture must not wait for it");
        drop(saving);

        let update = update.await.unwrap().unwrap();
        assert!(update.edited, "manager lock must be free during the save");
        assert_eq!(update.published, Some(1));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn markers_saved_during_rotation_are_not_published_to_the_new_session() {
        let old_dir = temp_session_dir("markers-rotate-old");
        let new_dir = temp_session_dir("markers-rotate-new");
        let (state, _rx) = test_state(old_dir.clone());
        let manager = state.session_manager.clone().unwrap();
        let old_store = manager.lock().unwrap().markers().clone();

        let rotating = manager.clone();
        let next = SessionManager::new(
            "session-2",
            new_dir.clone(),
            &[],
            HashMap::new(),
            new_dir.join("combined.jsonl").display().to_string(),
            HashMap::new(),
            HashMap::new(),
            serde_json::json!({}),
            serde_json::json!({}),
            serde_json::json!({}),
            serde_json::json!({}),
            "2026-01-01T00:00:00Z",
            "embed-log",
            None,
            None,
            "absolute",
            None,
            serde_json::json!([]),
        );
        let update = update_markers(
            manager,
            move |markers, _| {
                markers.push(serde_json::json!({"paneId": "dut", "lineIdx": 1}));
                *rotating.lock().unwrap() = next;
            },
            |_, _, _| (),
        )
        .await
        .unwrap();

        assert_eq!(update.session_id, "session-1");
        assert!(update.published.is_none());
        assert_eq!(old_store.load().len(), 1);
        assert!(!new_dir.join("markers.json").exists());
        std::fs::remove_dir_all(old_dir).unwrap();
        std::fs::remove_dir_all(new_dir).unwrap();
    }

    #[tokio::test]
    async fn export_command_accepts_legacy_type_and_broadcasts_status() {
        let dir = temp_session_dir("export");
        let (state, mut rx) = test_state(dir.clone());

        let response = handle_client_command(r#"{"type":"export_session_html"}"#, &state)
            .await
            .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["type"], "session_html_status");
        assert_eq!(response["html_status"], "ready");
        assert_eq!(response["download_url"], "/sessions/session-1/session.html");

        let broadcast: serde_json::Value = rx.recv().await.unwrap().value().clone();
        assert_eq!(broadcast["type"], "session_html_status");
        assert_eq!(broadcast["html_status"], "ready");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn clear_logs_accepts_cmd_shape_and_broadcasts_scope() {
        let dir = temp_session_dir("clear");
        let (state, mut rx) = test_state(dir.clone());

        let response = handle_client_command(r#"{"cmd":"clear_logs","pane":"dut"}"#, &state)
            .await
            .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["type"], "clear_logs");
        assert_eq!(response["scope"], "dut");

        let broadcast: serde_json::Value = rx.recv().await.unwrap().value().clone();
        assert_eq!(broadcast["type"], "clear_logs");
        assert_eq!(broadcast["scope"], "dut");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn send_raw_to_writable_source_sends_tx_command() {
        let dir = temp_session_dir("send-raw-tx");
        let (mut state, _rx) = test_state(dir.clone());
        // Set up a TX sender channel for a writable source.
        let (tx_sender, mut tx_rx) = mpsc::channel::<super::TxCommand>(2);
        let mut source_tx_senders = HashMap::new();
        source_tx_senders.insert("dut".to_string(), tx_sender);
        state.source_tx_senders = Arc::new(source_tx_senders);

        let response = handle_client_command(
            r#"{"cmd":"send_raw","source_id":"dut","data":"help"}"#,
            &state,
        )
        .await
        .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["type"], "send_raw_result");
        assert_eq!(response["ok"], true);
        assert_eq!(response["source_id"], "dut");
        assert_eq!(response["bytes"], 4);

        // Verify the TxCommand was sent.
        let cmd = tx_rx.recv().await.unwrap();
        assert_eq!(cmd.data, b"help");
        assert_eq!(cmd.origin, "ui");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn send_raw_to_non_writable_source_returns_error() {
        let dir = temp_session_dir("send-raw-non-writable");
        let (mut state, _rx) = test_state(dir.clone());
        // Source exists in source_txs but not in source_tx_senders => non-writable.
        let (tx, _rx) = mpsc::channel::<crate::models::LogEntry>(2);
        let mut source_txs = HashMap::new();
        source_txs.insert("udp_source".to_string(), tx);
        state.source_txs = Arc::new(source_txs);

        let response = handle_client_command(
            r#"{"cmd":"send_raw","source_id":"udp_source","data":"help"}"#,
            &state,
        )
        .await
        .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["type"], "send_raw_result");
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], "source is not writable");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn send_raw_to_unknown_source_returns_error() {
        let dir = temp_session_dir("send-raw-unknown");
        let (state, _rx) = test_state(dir.clone());

        let response = handle_client_command(
            r#"{"cmd":"send_raw","source_id":"nonexistent","data":"help"}"#,
            &state,
        )
        .await
        .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["type"], "send_raw_result");
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], "unknown source");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn send_raw_empty_data_returns_error() {
        let dir = temp_session_dir("send-raw-empty");
        let (state, _rx) = test_state(dir.clone());

        let response =
            handle_client_command(r#"{"cmd":"send_raw","source_id":"dut","data":""}"#, &state)
                .await
                .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["type"], "send_raw_result");
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], "empty data");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn send_raw_accepts_frontend_id_field() {
        let dir = temp_session_dir("send-raw-frontend");
        let (mut state, _rx) = test_state(dir.clone());
        // The frontend sends { cmd: "send_raw", id: paneId, data: text + "\n" }
        let (tx_sender, mut tx_rx) = mpsc::channel::<crate::sources::TxCommand>(2);
        let mut source_tx_senders = HashMap::new();
        source_tx_senders.insert("DUT_UART".to_string(), tx_sender);
        state.source_tx_senders = Arc::new(source_tx_senders);

        let response = handle_client_command(
            r#"{"cmd":"send_raw","id":"DUT_UART","data":"version\n"}"#,
            &state,
        )
        .await
        .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["type"], "send_raw_result");
        assert_eq!(response["ok"], true);
        assert_eq!(response["source_id"], "DUT_UART");
        assert_eq!(response["bytes"], 8);

        let cmd = tx_rx.recv().await.unwrap();
        assert_eq!(cmd.data, b"version\n");
        assert_eq!(cmd.origin, "ui");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn send_raw_closed_channel_returns_error() {
        let dir = temp_session_dir("send-raw-closed");
        let (mut state, _rx) = test_state(dir.clone());
        // Create a channel and drop the receiver immediately to simulate a closed
        // write channel (e.g., UART source task crashed / port disconnected).
        let (tx_sender, _tx_rx) = mpsc::channel::<crate::sources::TxCommand>(2);
        // Drop the receiver so send fails.
        drop(_tx_rx);
        let mut source_tx_senders = HashMap::new();
        source_tx_senders.insert("dut".to_string(), tx_sender);
        state.source_tx_senders = Arc::new(source_tx_senders);

        let response = handle_client_command(
            r#"{"cmd":"send_raw","source_id":"dut","data":"help"}"#,
            &state,
        )
        .await
        .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["type"], "send_raw_result");
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], "source write channel closed");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn runtime_stats_snapshot_reports_per_source_counters() {
        let stats = RuntimeStats::new(["dut".to_string()], 32);
        let dut = stats.source("dut").unwrap();
        dut.record_dequeued(12);
        dut.record_dequeued(30);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot["dut"]["maxsize"], 32);
        assert_eq!(snapshot["dut"]["dequeued"], 2);
        assert_eq!(snapshot["dut"]["bytes"], 42);
    }

    #[test]
    fn final_client_disconnect_only_updates_client_count() {
        let count = Arc::new(AtomicUsize::new(1));
        {
            let _guard = WsClientCountGuard {
                count: count.clone(),
            };
        }
        assert_eq!(count.load(Ordering::Relaxed), 0);
    }
}
