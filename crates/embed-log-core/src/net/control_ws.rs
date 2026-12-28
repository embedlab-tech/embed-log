use std::collections::HashSet;

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::response::IntoResponse;
use futures::StreamExt;
use serde::Serialize;
use tokio::sync::broadcast;
use tracing::warn;

use crate::models::LogEntry;
use crate::net::live::{LiveEvent, LiveMessage};
use crate::session::markers::replace_marker;
use crate::sources::TxCommand;

/// Source metadata reported in the `hello.result` response.
#[derive(Debug, Clone, Serialize)]
pub struct SourceInfo {
    #[serde(rename = "type")]
    pub source_type: String,
    pub label: String,
    pub writable: bool,
}

/// Handler for `GET /api/v1/control`.
pub async fn control_ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<super::ServerState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_control_client(socket, state))
}

/// Per-client source subscription state. An empty set means no log entries
/// are forwarded.
#[derive(Clone, Default)]
pub struct ControlSubscription {
    pub sources: HashSet<String>,
}

/// Determine whether a broadcast message should be forwarded to a control client.
pub fn should_forward_to_control_client(
    parsed: &serde_json::Value,
    sub: &ControlSubscription,
) -> bool {
    let msg_type = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match msg_type {
        // Always forward these.
        "markers_update" | "session_info" => true,
        // Forward rx/tx as log.entry only if source is subscribed.
        "rx" | "tx" => {
            let source_id = match parsed.get("source_id").and_then(|v| v.as_str()) {
                Some(s) => s,
                None => return false,
            };
            sub.sources.contains(source_id)
        }
        _ => false,
    }
}

impl ControlSubscription {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn contains(&self, source: &str) -> bool {
        self.sources.contains(source)
    }

    pub fn insert(&mut self, source: String) {
        self.sources.insert(source);
    }

    pub fn remove(&mut self, source: &str) {
        self.sources.remove(source);
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    pub fn len(&self) -> usize {
        self.sources.len()
    }
}

impl<const N: usize> From<[String; N]> for ControlSubscription {
    fn from(arr: [String; N]) -> Self {
        Self {
            sources: HashSet::from(arr),
        }
    }
}

/// Outcome of handling one control command.
enum ControlReply {
    /// The answer is ready immediately.
    Immediate(Option<String>),
    /// A capture was reserved; its completion answer arrives asynchronously.
    CaptureStarted {
        runtime: std::sync::Arc<crate::instrument::InstrumentRuntime>,
        msg_id: Option<String>,
    },
}

/// Run the control protocol for one connected client.
async fn handle_control_client(mut socket: WebSocket, state: super::ServerState) {
    let mut rx = state.broadcast_tx.subscribe();
    let mut subscribed_sources: ControlSubscription = ControlSubscription::new();
    let (resp_tx, mut resp_rx) = tokio::sync::mpsc::channel::<String>(64);

    loop {
        tokio::select! {
            // Incoming messages from the client
            msg = socket.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let parsed_type = serde_json::from_str::<serde_json::Value>(&text)
                            .ok()
                            .and_then(|cmd| {
                                cmd.get("type")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_owned)
                            });
                        if parsed_type.as_deref() == Some("instrument.capture") {
                            let cmd = serde_json::from_str::<serde_json::Value>(&text).unwrap();
                            let msg_id = cmd.get("id").and_then(|v| v.as_str()).map(str::to_owned);
                            match handle_instrument_capture(&cmd, &state, msg_id.as_deref()) {
                                ControlReply::Immediate(response) => {
                                    if let Some(resp) = response {
                                        if let Err(e) =
                                            socket.send(Message::Text(resp.into())).await
                                        {
                                            warn!("control WS send error: {e}");
                                            break;
                                        }
                                    }
                                }
                                ControlReply::CaptureStarted { runtime, msg_id } => {
                                    let resp_tx = resp_tx.clone();
                                    tokio::spawn(async move {
                                        let response = match runtime.wait_capture_json().await {
                                            Ok(data) => make_response(
                                                "instrument.capture.result",
                                                msg_id.as_deref(),
                                                data,
                                            ),
                                            Err(failure) => instrument_error(
                                                "instrument.capture",
                                                msg_id.as_deref(),
                                                &failure,
                                            ),
                                        };
                                        let _ = resp_tx.send(response).await;
                                    });
                                }
                            }
                        } else {
                            let response = handle_control_command(
                                &text,
                                &state,
                                &mut subscribed_sources,
                            )
                            .await;
                            if let Some(resp) = response {
                                if let Err(e) = socket.send(Message::Text(resp.into())).await {
                                    warn!("control WS send error: {e}");
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }

            // Completion answers from asynchronous commands
            response = resp_rx.recv() => {
                let Some(resp) = response else { break };
                if let Err(e) = socket.send(Message::Text(resp.into())).await {
                    warn!("control WS send error: {e}");
                    break;
                }
            }

            // Incoming log entries from the broadcast channel
            result = rx.recv() => {
                match result {
                    Ok(live) => {
                        let parsed = live.value();

                        // Use the shared forward decision function.
                        if !should_forward_to_control_client(parsed, &subscribed_sources) {
                            continue;
                        }

                        let msg_type = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("");

                        // markers_update and session_info are forwarded as-is.
                        if msg_type == "markers_update" || msg_type == "session_info" {
                            if let Err(e) = socket.send(live.ws_message()).await {
                                warn!("control WS send error: {e}");
                                break;
                            }
                            continue;
                        }

                        // RX/TX records are forwarded as structured log.entry messages.
                        let source_id = match parsed.get("source_id").and_then(|v| v.as_str()) {
                            Some(s) => s.to_string(),
                            None => continue,
                        };
                        let entry = build_log_entry(parsed, &source_id);
                        let entry_str = match serde_json::to_string(&entry) {
                            Ok(s) => s,
                            Err(_) => continue,
                        };

                        if let Err(e) = socket.send(Message::Text(entry_str.into())).await {
                            warn!("control WS send error: {e}");
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        // Notify the control client in-band so the gap isn't silent.
                        // ponytail: broadcast capacity is the tuning knob if lag is common.
                        warn!("control WS client lagged, skipped {n} messages");
                        let notice = format!("{{\"type\":\"stream_gap\",\"skipped\":{n}}}");
                        if let Err(e) = socket.send(Message::Text(notice.into())).await {
                            warn!("control WS send error: {e}");
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Build a `log.entry` message from a broadcast payload.
///
/// The broadcast now carries these structured fields added by the writer:
/// - `origin` (String): the origin string ("SERIAL", "TX::<origin>", or injected origin)
/// - `color` (Option<String>): the color name or null
/// - `message` (String): the raw logical message (no ANSI wrapping)
/// - `line_idx` (u64): stable per-source line counter
fn build_log_entry(parsed: &serde_json::Value, source_id: &str) -> serde_json::Value {
    let msg_type = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("rx");
    let is_tx = msg_type == "tx";

    // Use structured fields from the broadcast if available.
    let origin = parsed
        .get("origin")
        .and_then(|v| v.as_str())
        .unwrap_or(if is_tx { "ui" } else { "SERIAL" })
        .to_string();

    let message = parsed
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let timestamp_iso = parsed
        .get("timestamp_iso")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let line_idx = parsed.get("line_idx").and_then(|v| v.as_u64()).unwrap_or(0);
    let sequence = parsed
        .get("sequence")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let session_id = parsed
        .get("session_id")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    let color = parsed
        .get("color")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    serde_json::json!({
        "type": "log.entry",
        "source_id": source_id,
        "origin": origin,
        "message": message,
        "timestamp_iso": timestamp_iso,
        "line_idx": line_idx,
        "sequence": sequence,
        "session_id": session_id,
        "color": color,
        "is_tx": is_tx,
    })
}

/// Handle a single command from a control client.
async fn handle_control_command(
    text: &str,
    state: &super::ServerState,
    subscribed_sources: &mut ControlSubscription,
) -> Option<String> {
    let cmd: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            return Some(
                serde_json::json!({
                    "type": "error",
                    "error": format!("invalid JSON: {e}"),
                })
                .to_string(),
            );
        }
    };

    let cmd_type = match cmd.get("type").and_then(|v| v.as_str()) {
        Some(t) => t,
        None => {
            return Some(
                serde_json::json!({
                    "type": "error",
                    "error": "missing 'type' field",
                })
                .to_string(),
            );
        }
    };

    let msg_id = cmd.get("id").and_then(|v| v.as_str());

    match cmd_type {
        "hello" => Some(handle_hello(state, msg_id)),
        "subscribe" => Some(handle_subscribe(&cmd, state, subscribed_sources, msg_id)),
        "unsubscribe" => Some(handle_unsubscribe(&cmd, state, subscribed_sources, msg_id)),
        "log.inject" => Some(handle_log_inject(&cmd, state, msg_id).await),
        "tx.write" => Some(handle_tx_write(&cmd, state, msg_id).await),
        "instrument.list" => Some(handle_instrument_list(state, msg_id)),
        "instrument.describe" => Some(handle_instrument_describe(&cmd, state, msg_id)),
        "instrument.set" => Some(handle_instrument_set(&cmd, state, msg_id).await),
        "instrument.capture" => match handle_instrument_capture(&cmd, state, msg_id) {
            ControlReply::Immediate(response) => response,
            ControlReply::CaptureStarted { runtime, msg_id } => {
                match runtime.wait_capture_json().await {
                    Ok(data) => Some(make_response(
                        "instrument.capture.result",
                        msg_id.as_deref(),
                        data,
                    )),
                    Err(failure) => Some(instrument_error(
                        "instrument.capture",
                        msg_id.as_deref(),
                        &failure,
                    )),
                }
            }
        },
        "instrument.save" => Some(handle_instrument_save(&cmd, state, msg_id)),
        "dictionary.stage"
        | "dictionary.activate"
        | "dictionary.auto"
        | "dictionary.reload"
        | "dictionary.status" => Some(handle_dictionary(&cmd, state, cmd_type, msg_id).await),
        "marker.create" => Some(handle_marker_create(&cmd, state, msg_id).await),
        "watch.create" => Some(handle_watch_create(&cmd, state, msg_id)),
        "watch.get" => Some(handle_watch_get(&cmd, state, msg_id)),
        "watch.delete" => Some(handle_watch_delete(&cmd, state, msg_id)),
        "tunnel.status" => Some(handle_tunnel_status(&cmd, state, msg_id)),
        "tunnel.set" => Some(handle_tunnel_set(&cmd, state, msg_id).await),
        _ => {
            let mut resp = serde_json::json!({
                "type": "error",
                "error": format!("unknown command: {cmd_type}"),
            });
            if let Some(id) = msg_id {
                resp["id"] = serde_json::Value::String(id.to_string());
            }
            Some(resp.to_string())
        }
    }
}

/// Handle `tunnel.status` — one tunnel (`tunnel`) or all of them.
fn handle_tunnel_status(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    msg_id: Option<&str>,
) -> String {
    match cmd.get("tunnel").and_then(|v| v.as_str()) {
        Some(name) => match state.tunnels.status(name) {
            Ok(status) => make_response(
                "tunnel.result",
                msg_id,
                serde_json::json!({"ok": true, "tunnels": [status]}),
            ),
            Err(e) => make_tunnel_error(msg_id, &e),
        },
        None => make_response(
            "tunnel.result",
            msg_id,
            serde_json::json!({"ok": true, "tunnels": state.tunnels.status_all()}),
        ),
    }
}

/// Handle `tunnel.set` — switch a tunnel on (`enabled: true`) or off and/or
/// change its `direction` (`both`, `a-to-b`, `b-to-a`). The direction is applied
/// before switching on, so the first forwarded byte already follows it.
async fn handle_tunnel_set(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    msg_id: Option<&str>,
) -> String {
    let Some(name) = cmd.get("tunnel").and_then(|v| v.as_str()) else {
        return make_tunnel_error(msg_id, "missing 'tunnel'");
    };
    let enabled = match cmd.get("enabled") {
        None => None,
        Some(value) => match value.as_bool() {
            Some(enabled) => Some(enabled),
            None => return make_tunnel_error(msg_id, "'enabled' must be a boolean"),
        },
    };
    let direction = match cmd.get("direction") {
        None => None,
        Some(value) => match value
            .as_str()
            .ok_or_else(|| "'direction' must be a string".to_string())
            .and_then(str::parse::<crate::config::models::TunnelDirection>)
        {
            Ok(direction) => Some(direction),
            Err(e) => return make_tunnel_error(msg_id, &e),
        },
    };
    if enabled.is_none() && direction.is_none() {
        return make_tunnel_error(msg_id, "give 'enabled' and/or 'direction'");
    }
    let manager = state.tunnels.clone();
    let name = name.to_string();
    // Opening ports and joining the forwarding threads block.
    let result = tokio::task::spawn_blocking(move || {
        let mut status = match direction {
            Some(direction) => manager.set_direction(&name, direction),
            None => manager.status(&name),
        };
        if status.is_ok() {
            status = match enabled {
                Some(true) => manager.enable(&name),
                Some(false) => manager.disable(&name),
                None => status,
            };
        }
        status
    })
    .await
    .unwrap_or_else(|e| Err(format!("tunnel task failed: {e}")));
    match result {
        Ok(status) => make_response(
            "tunnel.result",
            msg_id,
            serde_json::json!({"ok": true, "tunnels": [status]}),
        ),
        Err(e) => make_tunnel_error(msg_id, &e),
    }
}

fn make_tunnel_error(msg_id: Option<&str>, error: &str) -> String {
    make_response(
        "tunnel.result",
        msg_id,
        serde_json::json!({"ok": false, "error": error}),
    )
}

async fn handle_dictionary(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    command: &str,
    msg_id: Option<&str>,
) -> String {
    let source = cmd.get("source_id").and_then(|v| v.as_str()).unwrap_or("");
    let error = |message: &str| make_result_error(command, msg_id, source, message);
    let Some(control) = state.dictionaries.get(source) else {
        return error("unknown or unsupported physical UART source_id");
    };
    let result = match command {
        "dictionary.status" => Ok(serde_json::json!({"status": control.status()})),
        "dictionary.stage" => match cmd.get("dictionary_json").and_then(|v| v.as_str()) {
            Some(json) => {
                let regex = match cmd.get("activate_on_regex") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(pattern)) => Some(pattern.as_str()),
                    _ => return error("activate_on_regex must be a string or null"),
                };
                let identity = match cmd.get("identity") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(identity)) => Some(identity.as_str()),
                    _ => return error("identity must be a string or null"),
                };
                if regex.is_some() && identity.is_some() {
                    return error("use either identity or activate_on_regex, not both");
                }
                match regex {
                    Some(_) => control.stage_with_regex(json, regex).await.map(|info| {
                        serde_json::json!({"dictionary": info, "armed": control.status().armed.is_some(),
                            "warning": "activate_on_regex is deprecated: configure parser.identity and stage the dictionary instead"})
                    }),
                    None => control.stage_catalog(json, identity).map(|info| {
                        serde_json::json!({"dictionary": info, "armed": control.status().armed.is_some()})
                    }),
                }
            }
            None => Err("missing dictionary_json UTF-8 string".into()),
        },
        "dictionary.activate" => {
            let Some(id) = cmd.get("dictionary_id").and_then(|v| v.as_str()) else {
                return error("missing dictionary_id");
            };
            let Some(generation) = cmd.get("expected_generation").and_then(|v| v.as_u64()) else {
                return error("missing expected_generation (query dictionary.status first)");
            };
            let parser = cmd
                .get("parser_type")
                .and_then(|v| v.as_str())
                .unwrap_or("zephyr-dict");
            // Optional: which configured entry this is. Files with identical bytes share
            // a dictionary_id, so the UI names the entry it picked.
            let configured_index = match cmd.get("configured_index") {
                None | Some(serde_json::Value::Null) => None,
                Some(value) => match value.as_u64() {
                    Some(index) => Some(index as usize),
                    None => return error("configured_index must be a non-negative integer"),
                },
            };
            control
                .activate_configured(id, parser, generation, configured_index)
                .await
                .map(|status| serde_json::json!({"status": status}))
        }
        "dictionary.auto" => {
            let Some(generation) = cmd.get("expected_generation").and_then(|v| v.as_u64()) else {
                return error("missing expected_generation (query dictionary.status first)");
            };
            control
                .auto(generation)
                .await
                .map(|status| serde_json::json!({"status": status}))
        }
        "dictionary.reload" => {
            let Some(generation) = cmd.get("expected_generation").and_then(|v| v.as_u64()) else {
                return error("missing expected_generation (query dictionary.status first)");
            };
            control.reload(generation).await.map(|outcome| {
                serde_json::json!({
                    "reloaded": outcome.reloaded,
                    "path": outcome.path,
                    "dictionary": outcome.dictionary,
                    "status": outcome.status,
                })
            })
        }
        _ => unreachable!(),
    };
    match result {
        Ok(mut data) => {
            data["ok"] = serde_json::json!(true);
            data["source_id"] = serde_json::json!(source);
            make_response(&format!("{command}.result"), msg_id, data)
        }
        Err(message) => error(&message),
    }
}

/// Build a success response with the given type and optional id/data.
fn make_response(resp_type: &str, msg_id: Option<&str>, data: serde_json::Value) -> String {
    let mut resp = serde_json::json!({});
    if let Some(id) = msg_id {
        resp["id"] = serde_json::Value::String(id.to_string());
    }
    resp["type"] = serde_json::Value::String(resp_type.to_string());
    if let Some(obj) = data.as_object() {
        for (k, v) in obj {
            resp[k] = v.clone();
        }
    }
    resp.to_string()
}

/// Build a `type.result` error response for application-level failures.
/// These use the command's result type (e.g. `tx.result`) with `ok: false`
/// so SDK callers get a uniform response shape.
fn make_result_error(
    resp_type: &str,
    msg_id: Option<&str>,
    source_id: &str,
    error: &str,
) -> String {
    let mut resp = serde_json::json!({});
    if let Some(id) = msg_id {
        resp["id"] = serde_json::Value::String(id.to_string());
    }
    resp["type"] = serde_json::Value::String(format!("{}.result", resp_type));
    resp["ok"] = serde_json::Value::Bool(false);
    resp["source_id"] = serde_json::Value::String(source_id.to_string());
    resp["error"] = serde_json::Value::String(error.to_string());
    resp.to_string()
}

/// Handle `hello` — return source metadata and session info.
fn handle_hello(state: &super::ServerState, msg_id: Option<&str>) -> String {
    let sources: serde_json::Value = state
        .source_metadata
        .iter()
        .map(|(name, info)| {
            (
                name.clone(),
                serde_json::json!({
                    "type": info.source_type,
                    "label": info.label,
                    "writable": info.writable,
                    "virtual": state.virtual_sources.contains_key(name),
                    "members": state.virtual_sources.get(name),
                }),
            )
        })
        .collect();

    let session_id = state
        .session_manager
        .as_ref()
        .and_then(|mgr| mgr.lock().ok())
        .map(|mgr| mgr.session_id().to_string())
        .unwrap_or_default();

    let data = serde_json::json!({
        "sources": sources,
        "session": {
            "id": session_id,
        },
    });

    make_response("hello.result", msg_id, data)
}

/// Handle `subscribe` — add sources to the subscription filter.
fn handle_subscribe(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    subscribed_sources: &mut ControlSubscription,
    msg_id: Option<&str>,
) -> String {
    let source_names: Vec<String> = cmd
        .get("sources")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    if source_names.is_empty() {
        return serde_json::json!({
            "type": "error",
            "error": "missing or empty 'sources' array",
        })
        .to_string();
    }

    // Validate that all sources exist
    for name in &source_names {
        if !state.source_metadata.contains_key(name) {
            return serde_json::json!({
                "type": "error",
                "error": format!("unknown source: {name}"),
            })
            .to_string();
        }
    }

    for name in source_names {
        if let Some(members) = state.virtual_sources.get(&name) {
            subscribed_sources.sources.extend(members.iter().cloned());
        } else {
            subscribed_sources.insert(name);
        }
    }

    make_response("subscribe.result", msg_id, serde_json::json!({}))
}

/// Handle `unsubscribe` — remove sources from the subscription filter.
fn handle_unsubscribe(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    subscribed_sources: &mut ControlSubscription,
    msg_id: Option<&str>,
) -> String {
    let sources = match cmd.get("sources").and_then(|v| v.as_array()) {
        Some(arr) => arr,
        None => {
            return serde_json::json!({
                "type": "error",
                "error": "missing or invalid 'sources' array",
            })
            .to_string();
        }
    };

    let source_names: Vec<String> = sources
        .iter()
        .filter_map(|v| v.as_str())
        .map(|s| s.to_string())
        .collect();

    for name in &source_names {
        if let Some(members) = state.virtual_sources.get(name) {
            for member in members {
                subscribed_sources.remove(member);
            }
        } else {
            subscribed_sources.remove(name);
        }
    }

    make_response("unsubscribe.result", msg_id, serde_json::json!({}))
}

/// Handle `log.inject` — inject a log entry into the pipeline.
async fn handle_log_inject(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    msg_id: Option<&str>,
) -> String {
    let source_id = match cmd.get("source_id").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return serde_json::json!({
                "type": "error",
                "error": "missing 'source_id'",
            })
            .to_string();
        }
    };

    let message = match cmd.get("message").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return serde_json::json!({
                "type": "error",
                "error": "missing 'message'",
            })
            .to_string();
        }
    };

    let origin = cmd.get("origin").and_then(|v| v.as_str()).unwrap_or("sdk");

    let color = cmd.get("color").and_then(|v| v.as_str());

    // Verify source exists
    if !state.source_metadata.contains_key(source_id) {
        return make_result_error(
            "log.inject",
            msg_id,
            source_id,
            &format!("unknown source: {source_id}"),
        );
    }

    // Find the entry_tx for this source
    if let Some(tx) = state.source_txs.get(source_id) {
        let entry = LogEntry::new(
            chrono::Local::now(),
            origin.to_string(),
            message.to_string(),
        );
        let entry = if let Some(c) = color {
            entry.with_color(c)
        } else {
            entry
        };

        match tx.send(entry).await {
            Ok(()) => make_response("log.inject.result", msg_id, serde_json::json!({})),
            Err(_) => make_result_error("log.inject", msg_id, source_id, "source queue closed"),
        }
    } else {
        make_result_error(
            "log.inject",
            msg_id,
            source_id,
            &format!("unknown source: {source_id}"),
        )
    }
}

/// Handle `tx.write` — write bytes to a writable source (UART).
///
/// Uses a oneshot acknowledgement channel so the response reports
/// actual write success/failure, not just "queued".
///
/// All application-level failures return `tx.result` with `ok: false`
/// so SDK callers get a uniform response shape.
async fn handle_tx_write(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    msg_id: Option<&str>,
) -> String {
    let source_id = match cmd.get("source_id").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return serde_json::json!({
                "type": "error",
                "error": "missing 'source_id'",
            })
            .to_string();
        }
    };

    let text_data = cmd.get("data").and_then(|value| value.as_str());
    let byte_data = cmd.get("data_bytes").and_then(|value| value.as_array());
    let data = match (text_data, byte_data) {
        (Some(data), None) => data.as_bytes().to_vec(),
        (None, Some(bytes)) => {
            let mut data = Vec::with_capacity(bytes.len());
            for value in bytes {
                let Some(byte) = value.as_u64().filter(|byte| *byte <= u8::MAX as u64) else {
                    return serde_json::json!({
                        "type": "error",
                        "error": "'data_bytes' must contain only integers from 0 through 255",
                    })
                    .to_string();
                };
                data.push(byte as u8);
            }
            data
        }
        (Some(_), Some(_)) => {
            return serde_json::json!({
                "type": "error",
                "error": "provide exactly one of 'data' or 'data_bytes'",
            })
            .to_string();
        }
        (None, None) => {
            return serde_json::json!({
                "type": "error",
                "error": "missing 'data' or 'data_bytes'",
            })
            .to_string();
        }
    };

    let origin = cmd.get("origin").and_then(|v| v.as_str()).unwrap_or("sdk");
    let line_ending = cmd
        .get("line_ending")
        .and_then(|value| value.as_bool())
        .unwrap_or(true);

    if data.is_empty() {
        return make_result_error("tx", msg_id, source_id, "empty data");
    }

    // Try TX sender (writable sources like UART).
    if let Some(tx_sender) = state.source_tx_senders.get(source_id) {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<Result<usize, String>>();

        let cmd = TxCommand {
            data,
            origin: origin.to_string(),
            line_ending,
            ack: Some(ack_tx),
        };

        match tx_sender.send(cmd).await {
            Ok(()) => {
                // Wait for the UART source to acknowledge the write.
                match ack_rx.await {
                    Ok(Ok(bytes_written)) => {
                        let data = serde_json::json!({
                            "ok": true,
                            "source_id": source_id,
                            "bytes": bytes_written,
                        });
                        make_response("tx.result", msg_id, data)
                    }
                    Ok(Err(e)) => make_result_error("tx", msg_id, source_id, &e),
                    Err(_) => make_result_error(
                        "tx",
                        msg_id,
                        source_id,
                        "source writer dropped without response",
                    ),
                }
            }
            Err(_) => make_result_error("tx", msg_id, source_id, "source write channel closed"),
        }
    } else if state.source_metadata.contains_key(source_id) {
        make_result_error("tx", msg_id, source_id, "source is not writable")
    } else {
        make_result_error(
            "tx",
            msg_id,
            source_id,
            &format!("unknown source: {source_id}"),
        )
    }
}

fn unknown_instrument(
    state: &super::ServerState,
    source_id: &str,
) -> crate::instrument::InstrumentFailure {
    let mut known: Vec<&str> = state.instruments.keys().map(String::as_str).collect();
    known.sort_unstable();
    let message = if known.is_empty() {
        format!("unknown instrument {source_id:?}; no instrument sources are configured")
    } else {
        format!(
            "unknown instrument {source_id:?}; configured instruments: {}",
            known.join(", ")
        )
    };
    crate::instrument::InstrumentFailure {
        code: "UNKNOWN_INSTRUMENT",
        message,
        details: serde_json::json!({"source": source_id, "known": known}),
    }
}

fn instrument_error(
    resp_type: &str,
    msg_id: Option<&str>,
    failure: &crate::instrument::InstrumentFailure,
) -> String {
    let mut resp = serde_json::json!({
        "ok": false,
        "error": failure.to_json(),
    });
    if let Some(id) = msg_id {
        resp["id"] = serde_json::Value::String(id.to_string());
    }
    resp["type"] = serde_json::Value::String(format!("{resp_type}.result"));
    resp.to_string()
}

fn handle_instrument_list(state: &super::ServerState, msg_id: Option<&str>) -> String {
    let mut names: Vec<&String> = state.instruments.keys().collect();
    names.sort();
    let instruments: Vec<serde_json::Value> = names
        .into_iter()
        .map(|name| state.instruments[name].list_json())
        .collect();
    make_response(
        "instrument.list.result",
        msg_id,
        serde_json::json!({"ok": true, "instruments": instruments}),
    )
}

fn handle_instrument_describe(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    msg_id: Option<&str>,
) -> String {
    let source_id = cmd.get("source_id").and_then(|value| value.as_str());
    let Some(source_id) = source_id else {
        let failure = crate::instrument::InstrumentFailure {
            code: "INVALID_VALUE",
            message: "missing 'source_id'".to_string(),
            details: serde_json::json!({}),
        };
        return instrument_error("instrument.describe", msg_id, &failure);
    };
    let Some(runtime) = state.instruments.get(source_id) else {
        return instrument_error(
            "instrument.describe",
            msg_id,
            &unknown_instrument(state, source_id),
        );
    };
    let mut data = runtime.describe_json();
    if let Some(object) = data.as_object_mut() {
        object.insert("ok".to_string(), serde_json::json!(true));
    }
    make_response("instrument.describe.result", msg_id, data)
}

async fn handle_instrument_set(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    msg_id: Option<&str>,
) -> String {
    let Some(source_id) = cmd.get("source_id").and_then(|value| value.as_str()) else {
        let failure = crate::instrument::InstrumentFailure {
            code: "INVALID_VALUE",
            message: "missing 'source_id'".to_string(),
            details: serde_json::json!({}),
        };
        return instrument_error("instrument.set", msg_id, &failure);
    };
    let Some(runtime) = state.instruments.get(source_id) else {
        return instrument_error(
            "instrument.set",
            msg_id,
            &unknown_instrument(state, source_id),
        );
    };
    let Some(control) = cmd.get("control").and_then(|value| value.as_str()) else {
        let failure = crate::instrument::InstrumentFailure {
            code: "INVALID_VALUE",
            message: "missing 'control'".to_string(),
            details: serde_json::json!({}),
        };
        return instrument_error("instrument.set", msg_id, &failure);
    };
    let Some(value) = cmd.get("value") else {
        let failure = crate::instrument::InstrumentFailure {
            code: "INVALID_VALUE",
            message: "missing 'value'".to_string(),
            details: serde_json::json!({"control": control}),
        };
        return instrument_error("instrument.set", msg_id, &failure);
    };
    let origin = cmd
        .get("origin")
        .and_then(|value| value.as_str())
        .filter(|origin| !origin.trim().is_empty())
        .unwrap_or("api");
    match runtime.submit_json(control, value, origin) {
        Ok(outcome) => {
            if outcome.changed {
                runtime.write_log_line(&outcome.message).await;
            }
            make_response(
                "instrument.set.result",
                msg_id,
                serde_json::json!({
                    "ok": true,
                    "source": outcome.source,
                    "control": outcome.control,
                    "value": outcome.value,
                    "applied": outcome.applied.as_str(),
                    "state": outcome.state,
                }),
            )
        }
        Err(failure) => instrument_error("instrument.set", msg_id, &failure),
    }
}

fn handle_instrument_capture(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    msg_id: Option<&str>,
) -> ControlReply {
    let Some(source_id) = cmd.get("source_id").and_then(|value| value.as_str()) else {
        let failure = crate::instrument::InstrumentFailure {
            code: "INVALID_VALUE",
            message: "missing 'source_id'".to_string(),
            details: serde_json::json!({}),
        };
        return ControlReply::Immediate(Some(instrument_error(
            "instrument.capture",
            msg_id,
            &failure,
        )));
    };
    let Some(runtime) = state.instruments.get(source_id) else {
        return ControlReply::Immediate(Some(instrument_error(
            "instrument.capture",
            msg_id,
            &unknown_instrument(state, source_id),
        )));
    };
    let Some(duration_ms) = cmd.get("duration_ms").and_then(|value| value.as_u64()) else {
        let failure = crate::instrument::InstrumentFailure {
            code: "INVALID_VALUE",
            message: "missing or invalid 'duration_ms'".to_string(),
            details: serde_json::json!({"source": source_id}),
        };
        return ControlReply::Immediate(Some(instrument_error(
            "instrument.capture",
            msg_id,
            &failure,
        )));
    };
    match runtime.begin_capture_json(duration_ms) {
        Ok(()) => ControlReply::CaptureStarted {
            runtime: runtime.clone(),
            msg_id: msg_id.map(str::to_owned),
        },
        Err(failure) => ControlReply::Immediate(Some(instrument_error(
            "instrument.capture",
            msg_id,
            &failure,
        ))),
    }
}

fn handle_instrument_save(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    msg_id: Option<&str>,
) -> String {
    let Some(source_id) = cmd.get("source_id").and_then(|value| value.as_str()) else {
        let failure = crate::instrument::InstrumentFailure {
            code: "INVALID_VALUE",
            message: "missing 'source_id'".to_string(),
            details: serde_json::json!({}),
        };
        return instrument_error("instrument.save", msg_id, &failure);
    };
    let Some(runtime) = state.instruments.get(source_id) else {
        return instrument_error(
            "instrument.save",
            msg_id,
            &unknown_instrument(state, source_id),
        );
    };
    let Some(last_ms) = cmd.get("last_ms").and_then(|value| value.as_u64()) else {
        let failure = crate::instrument::InstrumentFailure {
            code: "INVALID_VALUE",
            message: "missing or invalid 'last_ms'".to_string(),
            details: serde_json::json!({"source": source_id}),
        };
        return instrument_error("instrument.save", msg_id, &failure);
    };
    match runtime.save_json(last_ms) {
        Ok(data) => make_response("instrument.save.result", msg_id, data),
        Err(failure) => instrument_error("instrument.save", msg_id, &failure),
    }
}

/// Create a temporary one-shot watch matched directly against committed logs.
pub(crate) fn handle_watch_create(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    msg_id: Option<&str>,
) -> String {
    let source_id = match cmd
        .get("source_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
    {
        Some(value) if state.source_metadata.contains_key(value) => value,
        Some(value) => return make_result_error("watch", msg_id, value, "unknown source"),
        None => return make_result_error("watch", msg_id, "", "missing 'source_id'"),
    };
    let contains = cmd
        .get("contains")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty());
    let regex_pattern = cmd
        .get("regex")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty());
    let (kind, pattern, compiled) = match (contains, regex_pattern) {
        (Some(pattern), None) => (
            "contains",
            pattern,
            regex::Regex::new(&regex::escape(pattern)).expect("escaped regex is valid"),
        ),
        (None, Some(pattern)) => match regex::Regex::new(pattern) {
            Ok(regex) => ("regex", pattern, regex),
            Err(error) => {
                return make_result_error(
                    "watch",
                    msg_id,
                    source_id,
                    &format!("invalid regex: {error}"),
                )
            }
        },
        (Some(_), Some(_)) => {
            return make_result_error(
                "watch",
                msg_id,
                source_id,
                "provide exactly one of 'contains' or 'regex'",
            )
        }
        (None, None) => {
            return make_result_error("watch", msg_id, source_id, "missing 'contains' or 'regex'")
        }
    };
    let ttl_ms = cmd
        .get("ttl_ms")
        .and_then(|value| value.as_u64())
        .unwrap_or(30_000);
    if ttl_ms == 0 || ttl_ms > crate::net::watch::MAX_WATCH_TTL_MS {
        return make_result_error(
            "watch",
            msg_id,
            source_id,
            "ttl_ms must be between 1 and 86400000",
        );
    }
    let mut watches = match state.watches.write() {
        Ok(watches) => watches,
        Err(_) => {
            return make_result_error("watch", msg_id, source_id, "watch registry is unavailable")
        }
    };
    if watches.len() >= crate::net::watch::MAX_WATCHES {
        return make_result_error(
            "watch",
            msg_id,
            source_id,
            "watch registry is full; remove completed or expired watches",
        );
    }
    let number = state
        .watch_counter
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let watch_id = format!("watch-{number}");
    let created_at = chrono::Utc::now();
    let expires_at = created_at + chrono::Duration::milliseconds(ttl_ms as i64);
    let watch = crate::net::watch::TemporaryWatch {
        id: watch_id.clone(),
        source_id: source_id.to_string(),
        kind: kind.to_string(),
        pattern: pattern.to_string(),
        regex: compiled,
        created_at,
        expires_at,
        once: true,
        status: crate::net::watch::WatchStatus::Active,
        matched: None,
    };
    watches.insert(watch_id.clone(), watch.clone());
    drop(watches);

    let watches = state.watches.clone();
    let expiring_id = watch_id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(ttl_ms)).await;
        crate::net::watch::expire_watch(&watches, &expiring_id);
    });

    make_response(
        "watch.create.result",
        msg_id,
        serde_json::json!({"ok":true,"watch":watch.to_json()}),
    )
}

pub(crate) fn handle_watch_get(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    msg_id: Option<&str>,
) -> String {
    let watch_id = match cmd
        .get("watch_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
    {
        Some(value) => value,
        None => return make_result_error("watch", msg_id, "", "missing 'watch_id'"),
    };
    let should_expire = state
        .watches
        .read()
        .ok()
        .and_then(|watches| watches.get(watch_id).cloned())
        .is_some_and(|watch| {
            watch.status == crate::net::watch::WatchStatus::Active
                && chrono::Utc::now() >= watch.expires_at
        });
    if should_expire {
        crate::net::watch::expire_watch(&state.watches, watch_id);
    }
    let watches = match state.watches.read() {
        Ok(watches) => watches,
        Err(_) => return make_result_error("watch", msg_id, "", "watch registry is unavailable"),
    };
    match watches.get(watch_id) {
        Some(watch) => make_response(
            "watch.get.result",
            msg_id,
            serde_json::json!({"ok":true,"watch":watch.to_json()}),
        ),
        None => make_result_error("watch", msg_id, "", "watch not found"),
    }
}

pub(crate) fn handle_watch_delete(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    msg_id: Option<&str>,
) -> String {
    let watch_id = match cmd
        .get("watch_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
    {
        Some(value) => value,
        None => return make_result_error("watch", msg_id, "", "missing 'watch_id'"),
    };
    let watch = match state.watches.write() {
        Ok(mut watches) => watches.remove(watch_id),
        Err(_) => return make_result_error("watch", msg_id, "", "watch registry is unavailable"),
    };
    let Some(watch) = watch else {
        return make_result_error("watch", msg_id, "", "watch not found");
    };
    make_response(
        "watch.delete.result",
        msg_id,
        serde_json::json!({"ok":true,"watch_id":watch_id,"source_id":watch.source_id}),
    )
}

/// Handle `marker.create` — create a marker on the current session.
async fn handle_marker_create(
    cmd: &serde_json::Value,
    state: &super::ServerState,
    msg_id: Option<&str>,
) -> String {
    let source_id = match cmd.get("source_id").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return serde_json::json!({
                "type": "error",
                "error": "missing 'source_id'",
            })
            .to_string();
        }
    };

    let description = match cmd.get("description").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return serde_json::json!({
                "type": "error",
                "error": "missing 'description'",
            })
            .to_string();
        }
    };

    let line_idx = match cmd.get("line_idx").and_then(|v| v.as_i64()) {
        Some(n) if n >= 0 => n as u64,
        Some(_) => {
            return serde_json::json!({
                "type": "error",
                "error": "'line_idx' must be non-negative",
            })
            .to_string();
        }
        None => {
            return serde_json::json!({
                "type": "error",
                "error": "missing or invalid 'line_idx'",
            })
            .to_string();
        }
    };

    let origin = cmd
        .get("origin")
        .and_then(|v| v.as_str())
        .unwrap_or("watcher");

    // Validate source exists
    if !state.source_metadata.contains_key(source_id) {
        return make_result_error(
            "marker",
            msg_id,
            source_id,
            &format!("unknown source: {source_id}"),
        );
    }

    // Validate line_idx is within the known range for this source
    if let Some(counter) = state.line_counters.get(source_id) {
        let count = counter.load(std::sync::atomic::Ordering::Relaxed);
        if line_idx >= count {
            return make_result_error(
                "marker",
                msg_id,
                source_id,
                &format!(
                    "line_idx {line_idx} out of range (source '{source_id}' has {count} lines)"
                ),
            );
        }
    }

    // Resolve numTs (millisecond timestamp) for the marked line
    // Priority: 1) explicit timestamp_num in request, 2) lookup in replay buffer
    let num_ts = if let Some(ts) = cmd.get("timestamp_num").and_then(|v| v.as_f64()) {
        ts
    } else {
        match lookup_timestamp_in_replay(&state.replay, source_id, line_idx) {
            Some(ts) => ts,
            None => {
                return make_result_error(
                    "marker", msg_id, source_id,
                    "cannot resolve timestamp for this line; provide 'timestamp_num' or ensure the line is in the replay buffer",
                );
            }
        }
    };

    // Get session manager to persist markers
    let session_manager = match &state.session_manager {
        Some(mgr) => mgr,
        None => {
            return make_result_error("marker", msg_id, source_id, "session manager unavailable");
        }
    };

    // Create new marker in frontend-compatible format.
    let now = chrono::Local::now();
    let mut new_marker = serde_json::json!({
        "paneId": source_id,
        "lineIdx": line_idx,
        "endIdx": line_idx,
        "numTs": num_ts,
        "description": description,
        "createdAt": now.to_rfc3339(),
        "origin": origin,
    });
    // The session sequence of the marked record, when known: the one identity that
    // is unique across sources, which a merged pane needs (line_idx is per source).
    let sequence = cmd
        .get("sequence")
        .and_then(|v| v.as_u64())
        .or_else(|| lookup_sequence_in_replay(&state.replay, source_id, line_idx));
    if let Some(sequence) = sequence {
        new_marker["sequence"] = serde_json::json!(sequence);
    }

    // Replace any existing marker at this (paneId, lineIdx) and persist.
    let pane_id = source_id.to_string();
    let broadcast_tx = state.broadcast_tx.clone();
    let update = super::ws_server::update_markers(
        session_manager.clone(),
        move |markers, _| replace_marker(markers, &pane_id, line_idx, new_marker),
        move |manager, markers, _| {
            let payload = serde_json::json!({
                "type": "markers_update",
                "markers": markers,
                "session": manager.build_session_info(),
            });
            let _ = broadcast_tx.send(LiveEvent::new(payload));
        },
    )
    .await;
    match update {
        Ok(_) => make_response(
            "marker.result",
            msg_id,
            serde_json::json!({
                "ok": true,
                "source_id": source_id,
            }),
        ),
        Err(e) => make_result_error(
            "marker",
            msg_id,
            source_id,
            &format!("failed to save markers: {e}"),
        ),
    }
}

/// Search the replay buffer for a broadcast payload matching `source_id` and `line_idx`.
/// Returns the `timestamp_num` value if found, or `None`.
fn lookup_sequence_in_replay(
    replay: &std::sync::Mutex<std::collections::VecDeque<LiveMessage>>,
    source_id: &str,
    line_idx: u64,
) -> Option<u64> {
    let buf = replay.lock().ok()?;
    buf.iter().find_map(|entry| {
        let parsed = entry.value();
        let same = parsed.get("source_id").and_then(|v| v.as_str()) == Some(source_id)
            && parsed.get("line_idx").and_then(|v| v.as_u64()) == Some(line_idx);
        if same {
            parsed.get("sequence").and_then(|v| v.as_u64())
        } else {
            None
        }
    })
}

fn lookup_timestamp_in_replay(
    replay: &std::sync::Mutex<std::collections::VecDeque<LiveMessage>>,
    source_id: &str,
    line_idx: u64,
) -> Option<f64> {
    let buf = replay.lock().ok()?;
    for entry in buf.iter() {
        let parsed = entry.value();
        let same_source = parsed.get("source_id").and_then(|v| v.as_str()) == Some(source_id);
        let same_idx = parsed.get("line_idx").and_then(|v| v.as_u64()) == Some(line_idx);
        if same_source && same_idx {
            return parsed
                .get("absNum")
                .or_else(|| parsed.get("timestamp_num"))
                .and_then(|v| v.as_f64());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::ws_server::ServerState;
    use crate::session::SessionManager;
    use crate::sources::{LogSource, TxCommand};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::sync::{Arc, Mutex};
    use tokio::sync::{broadcast, mpsc};

    fn temp_session_dir(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos();
        let dir = std::env::temp_dir().join(format!(
            "embed-log-control-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_control_state() -> ServerState {
        let (broadcast_tx, _) = broadcast::channel(64);
        let mut source_metadata = HashMap::new();
        source_metadata.insert(
            "DUT_UART".to_string(),
            SourceInfo {
                source_type: "uart".to_string(),
                label: "DUT".to_string(),
                writable: true,
            },
        );
        source_metadata.insert(
            "PYTEST".to_string(),
            SourceInfo {
                source_type: "udp".to_string(),
                label: "Pytest".to_string(),
                writable: false,
            },
        );
        let (entry_tx, _entry_rx) = mpsc::channel(8);
        let mut source_txs = HashMap::new();
        source_txs.insert("DUT_UART".to_string(), entry_tx);
        let trace_hub = Arc::new(crate::trace_api::TraceHub::new(broadcast_tx.clone()));

        ServerState {
            config_msg: Arc::new(Mutex::new("{}".to_string())),
            broadcast_tx,
            trace_hub,
            trace_manager: None,
            replay: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            on_export: None,
            on_rotate: None,
            session_manager: None,
            logs_root: std::path::PathBuf::from("/tmp"),
            ws_client_count: Arc::new(AtomicUsize::new(0)),
            stats: Arc::new(crate::net::ws_server::RuntimeStats::empty()),
            source_txs: Arc::new(source_txs),
            source_tx_senders: Arc::new(HashMap::new()),
            dictionaries: Arc::new(HashMap::new()),
            instruments: Arc::new(HashMap::new()),
            source_metadata: Arc::new(source_metadata),
            line_counters: Arc::new(HashMap::new()),
            virtual_sources: Arc::new(HashMap::new()),
            watches: Arc::new(std::sync::RwLock::new(HashMap::new())),
            watch_counter: Arc::new(AtomicU64::new(1)),
            control_api: true,
            tunnels: Default::default(),
        }
    }

    #[tokio::test]
    async fn temporary_watch_create_get_expire_and_delete() {
        let state = test_control_state();
        let mut subscribed = ControlSubscription::new();
        let create = handle_control_command(
            r#"{"id":"w1","type":"watch.create","source_id":"DUT_UART","contains":"ready.*literal","ttl_ms":50}"#,
            &state,
            &mut subscribed,
        )
        .await
        .unwrap();
        let create: serde_json::Value = serde_json::from_str(&create).unwrap();
        assert_eq!(create["type"], "watch.create.result");
        assert_eq!(create["watch"]["id"], "watch-1");
        assert_eq!(create["watch"]["status"], "active");
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let get = handle_control_command(
            r#"{"id":"w2","type":"watch.get","watch_id":"watch-1"}"#,
            &state,
            &mut subscribed,
        )
        .await
        .unwrap();
        let get: serde_json::Value = serde_json::from_str(&get).unwrap();
        assert_eq!(get["watch"]["status"], "expired");

        let delete = handle_control_command(
            r#"{"id":"w3","type":"watch.delete","watch_id":"watch-1"}"#,
            &state,
            &mut subscribed,
        )
        .await
        .unwrap();
        let delete: serde_json::Value = serde_json::from_str(&delete).unwrap();
        assert_eq!(delete["ok"], true);
        assert!(state.watches.read().unwrap().is_empty());
    }

    #[tokio::test]
    async fn hello_returns_sources_and_session() {
        let state = test_control_state();
        let mut sub = ControlSubscription::new();

        let response = handle_control_command(r#"{"id":"h1","type":"hello"}"#, &state, &mut sub)
            .await
            .unwrap();

        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["id"], "h1");
        assert_eq!(resp["type"], "hello.result");
        assert!(resp["sources"].is_object());
        assert_eq!(resp["sources"]["DUT_UART"]["type"], "uart");
        assert_eq!(resp["sources"]["DUT_UART"]["label"], "DUT");
        assert_eq!(resp["sources"]["DUT_UART"]["writable"], true);
        assert_eq!(resp["sources"]["PYTEST"]["type"], "udp");
        assert_eq!(resp["sources"]["PYTEST"]["writable"], false);
        assert!(resp["session"]["id"].is_string());
    }

    #[tokio::test]
    async fn instrument_commands_answer_with_result_types() {
        use crate::config::policy::{InstrumentMode, OnExit, PolicyOutput, VoltagePolicy};
        use crate::instrument::{InstrumentRuntime, RuntimeConfig, SimDriver};

        let dir = temp_session_dir("instrument-ws");
        let scenario = dir.join("sim.json");
        std::fs::write(
            &scenario,
            r#"{"rate":1000,"load_ohm":1000,"settle_ms":0,"confirms":false}"#,
        )
        .unwrap();
        let driver = SimDriver::from_file(&scenario, InstrumentMode::Source, 3000).unwrap();
        let config = RuntimeConfig {
            driver: "sim".to_string(),
            mode: InstrumentMode::Source,
            voltage_mv: 3000,
            on_exit: OnExit::Off,
            interval_ns: 1_000_000,
            recent_ns: 60_000_000_000,
            max_session_size_bytes: 500_000_000,
            policy: Some(crate::config::policy::InstrumentPolicy {
                output: Some(PolicyOutput::Allow),
                voltage_mv: Some(VoltagePolicy {
                    min: 1800,
                    max: 5000,
                }),
                capture: None,
            }),
        };
        let runtime = Arc::new(InstrumentRuntime::new(
            "power".to_string(),
            Box::new(driver),
            config,
        ));

        let (tx, _rx) = mpsc::channel(8);
        let source = crate::instrument::InstrumentSource::new("power".to_string(), runtime.clone());
        let handle = tokio::spawn(async move {
            let _ = Box::new(source).run(tx).await;
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !runtime.state().connected && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(runtime.state().connected, "instrument connects");

        let mut instruments = HashMap::new();
        instruments.insert("power".to_string(), runtime.clone());
        let mut state = test_control_state();
        state.instruments = Arc::new(instruments);
        let mut sub = ControlSubscription::new();

        let response =
            handle_control_command(r#"{"id":"i1","type":"instrument.list"}"#, &state, &mut sub)
                .await
                .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "instrument.list.result", "got: {:?}", resp);
        assert_eq!(resp["ok"], true);

        let response = handle_control_command(
            r#"{"id":"i2","type":"instrument.describe","source_id":"power"}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(
            resp["type"], "instrument.describe.result",
            "got: {:?}",
            resp
        );
        assert_eq!(resp["ok"], true);

        let response = handle_control_command(
            r#"{"id":"i3","type":"instrument.set","source_id":"power","control":"voltage","value":4000,"origin":"test"}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "instrument.set.result", "got: {:?}", resp);
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["value"], 4000);

        runtime.shutdown().await;
        handle.abort();
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn overlapping_captures_get_capture_busy() {
        use crate::config::policy::{
            CapturePolicy, InstrumentMode, OnExit, PolicyOutput, VoltagePolicy,
        };
        use crate::instrument::{InstrumentRuntime, RuntimeConfig, SimDriver};

        let dir = temp_session_dir("capture-busy");
        let scenario = dir.join("sim.json");
        std::fs::write(
            &scenario,
            r#"{"rate":1000,"load_ohm":1000,"settle_ms":0,"confirms":false}"#,
        )
        .unwrap();
        let driver = SimDriver::from_file(&scenario, InstrumentMode::Source, 3000).unwrap();
        let config = RuntimeConfig {
            driver: "sim".to_string(),
            mode: InstrumentMode::Source,
            voltage_mv: 3000,
            on_exit: OnExit::Off,
            interval_ns: 1_000_000,
            recent_ns: 60_000_000_000,
            max_session_size_bytes: 500_000_000,
            policy: Some(crate::config::policy::InstrumentPolicy {
                output: Some(PolicyOutput::Allow),
                voltage_mv: Some(VoltagePolicy {
                    min: 1800,
                    max: 5000,
                }),
                capture: Some(CapturePolicy {
                    max_duration_ns: 1_000_000_000,
                }),
            }),
        };
        let runtime = Arc::new(InstrumentRuntime::new(
            "power".to_string(),
            Box::new(driver),
            config,
        ));
        runtime.set_session_dir(dir.clone());

        let (tx, _rx) = mpsc::channel(8);
        let source = crate::instrument::InstrumentSource::new("power".to_string(), runtime.clone());
        let handle = tokio::spawn(async move {
            let _ = Box::new(source).run(tx).await;
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !runtime.state().connected && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(runtime.state().connected, "instrument connects");

        let mut instruments = HashMap::new();
        instruments.insert("power".to_string(), runtime.clone());
        let mut state = test_control_state();
        state.instruments = Arc::new(instruments);
        let cmd: serde_json::Value = serde_json::json!({"source_id":"power","duration_ms":100});

        let first = handle_instrument_capture(&cmd, &state, Some("c1"));
        match first {
            ControlReply::CaptureStarted { .. } => {}
            ControlReply::Immediate(other) => panic!("first capture not started: {:?}", other),
        }

        let second = handle_instrument_capture(&cmd, &state, Some("c2"));
        let ControlReply::Immediate(Some(response)) = second else {
            panic!("second capture should be refused immediately");
        };
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["id"], "c2");
        assert_eq!(resp["error"]["code"], "CAPTURE_BUSY", "got: {:?}", resp);

        runtime.shutdown().await;
        handle.abort();
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn client_receives_nothing_before_subscribe() {
        let sub = ControlSubscription::new();
        assert!(sub.is_empty());
    }

    #[tokio::test]
    async fn subscribe_to_one_source() {
        let state = test_control_state();
        let mut sub = ControlSubscription::new();

        let response = handle_control_command(
            r#"{"id":"s1","type":"subscribe","sources":["DUT_UART"]}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "subscribe.result");
        assert_eq!(sub.len(), 1);
        assert!(sub.contains("DUT_UART"));
    }

    #[tokio::test]
    async fn subscribe_to_multiple_sources() {
        let state = test_control_state();
        let mut sub = ControlSubscription::new();

        let response = handle_control_command(
            r#"{"id":"s1","type":"subscribe","sources":["DUT_UART","PYTEST"]}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "subscribe.result");
        assert_eq!(sub.len(), 2);
    }

    #[tokio::test]
    async fn subscribing_to_virtual_merge_expands_to_original_sources() {
        let mut state = test_control_state();
        let mut metadata = (*state.source_metadata).clone();
        metadata.insert(
            "ALL".to_string(),
            SourceInfo {
                source_type: "merge".to_string(),
                label: "All".to_string(),
                writable: false,
            },
        );
        state.source_metadata = Arc::new(metadata);
        state.virtual_sources = Arc::new(HashMap::from([(
            "ALL".to_string(),
            vec!["DUT_UART".to_string(), "PYTEST".to_string()],
        )]));
        let mut sub = ControlSubscription::new();

        let response = handle_control_command(
            r#"{"id":"s1","type":"subscribe","sources":["ALL"]}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "subscribe.result");
        assert_eq!(sub.len(), 2);
        assert!(sub.contains("DUT_UART"));
        assert!(sub.contains("PYTEST"));
        assert!(!sub.contains("ALL"));
    }

    #[tokio::test]
    async fn subscribe_unknown_source_returns_error() {
        let state = test_control_state();
        let mut sub = ControlSubscription::new();

        let response = handle_control_command(
            r#"{"id":"s1","type":"subscribe","sources":["NONEXISTENT"]}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "error");
        assert!(resp["error"].as_str().unwrap().contains("unknown source"));
    }

    #[tokio::test]
    async fn unsubscribe_stops_delivery() {
        let state = test_control_state();
        let mut sub = ControlSubscription::from(["DUT_UART".to_string(), "PYTEST".to_string()]);

        // Unsubscribe from PYTEST
        let response = handle_control_command(
            r#"{"id":"u1","type":"unsubscribe","sources":["PYTEST"]}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "unsubscribe.result");
        assert_eq!(sub.len(), 1);
        assert!(sub.contains("DUT_UART"));
    }

    #[tokio::test]
    async fn unsubscribe_last_source_empties_set() {
        let state = test_control_state();
        let mut sub = ControlSubscription::from(["DUT_UART".to_string()]);

        let response = handle_control_command(
            r#"{"id":"u1","type":"unsubscribe","sources":["DUT_UART"]}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "unsubscribe.result");
        assert!(
            sub.is_empty(),
            "after removing last source, set should be empty"
        );
    }

    #[tokio::test]
    async fn unknown_command_returns_error() {
        let state = test_control_state();
        let mut sub = ControlSubscription::new();

        let response =
            handle_control_command(r#"{"id":"x1","type":"unknown_cmd"}"#, &state, &mut sub)
                .await
                .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "error");
        assert!(resp["error"].as_str().unwrap().contains("unknown command"));
    }

    #[tokio::test]
    async fn invalid_json_returns_error() {
        let state = test_control_state();
        let mut sub = ControlSubscription::new();

        let response = handle_control_command(r#"{invalid json}"#, &state, &mut sub)
            .await
            .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "error");
        assert!(resp["error"].as_str().unwrap().contains("invalid JSON"));
    }

    #[tokio::test]
    async fn log_inject_appends_to_source_pipeline() {
        let (entry_tx, _entry_rx) = mpsc::channel::<LogEntry>(8);
        let mut state = test_control_state();
        let mut source_txs = HashMap::new();
        source_txs.insert("DUT_UART".to_string(), entry_tx);
        state.source_txs = Arc::new(source_txs);

        let mut sub = ControlSubscription::new();

        let response = handle_control_command(
            r#"{"id":"li1","type":"log.inject","source_id":"DUT_UART","origin":"pytest","message":"test message","color":"cyan"}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(
            resp["type"],
            "log.inject.result",
            "got error: {:?}",
            resp.get("error")
        );
    }

    #[tokio::test]
    async fn log_inject_unknown_source_returns_error() {
        let state = test_control_state();
        let mut sub = ControlSubscription::new();

        let response = handle_control_command(
            r#"{"id":"li1","type":"log.inject","source_id":"NONEXISTENT","message":"test"}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "log.inject.result", "got: {:?}", resp);
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["source_id"], "NONEXISTENT");
        assert!(resp["error"].as_str().unwrap().contains("unknown source"));
    }

    #[tokio::test]
    async fn tx_write_to_non_writable_source_returns_error() {
        let state = test_control_state();
        let mut sub = ControlSubscription::new();

        let response = handle_control_command(
            r#"{"id":"tx1","type":"tx.write","source_id":"PYTEST","data":"version\r\n","origin":"pytest"}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "tx.result", "got: {:?}", resp);
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["source_id"], "PYTEST");
        assert_eq!(resp["error"], "source is not writable");
    }

    #[tokio::test]
    async fn tx_write_sends_command_with_ack() {
        let mut sub = ControlSubscription::new();

        let (tx_sender, mut tx_rx) = mpsc::channel::<TxCommand>(4);
        let mut source_tx_senders = HashMap::new();
        source_tx_senders.insert("DUT_UART".to_string(), tx_sender);

        let mut state_with_tx = test_control_state();
        state_with_tx.source_tx_senders = Arc::new(source_tx_senders);

        // Spawn a task that receives the TxCommand and sends ack.
        let ack_handle = tokio::spawn(async move {
            let mut cmd = tx_rx.recv().await.unwrap();
            assert_eq!(cmd.data, b"version\r\n");
            assert_eq!(cmd.origin, "pytest");
            assert!(cmd.line_ending);
            // Send ack success
            if let Some(ack) = cmd.ack.take() {
                let _ = ack.send(Ok(cmd.data.len()));
            }
        });

        let response = handle_control_command(
            r#"{"id":"tx1","type":"tx.write","source_id":"DUT_UART","data":"version\r\n","origin":"pytest"}"#,
            &state_with_tx,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "tx.result");
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["source_id"], "DUT_UART");
        assert_eq!(resp["bytes"], 9);

        ack_handle.await.unwrap();
    }

    #[tokio::test]
    async fn tx_write_closed_channel_returns_error() {
        let mut state = test_control_state();
        let mut sub = ControlSubscription::new();

        let (tx_sender, _tx_rx) = mpsc::channel::<TxCommand>(4);
        drop(_tx_rx);
        let mut source_tx_senders = HashMap::new();
        source_tx_senders.insert("DUT_UART".to_string(), tx_sender);
        state.source_tx_senders = Arc::new(source_tx_senders);

        let response = handle_control_command(
            r#"{"id":"tx1","type":"tx.write","source_id":"DUT_UART","data":"hello"}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "tx.result", "got: {:?}", resp);
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["source_id"], "DUT_UART");
        assert_eq!(resp["error"], "source write channel closed");
    }

    #[test]
    fn build_log_entry_uses_structured_fields() {
        let payload = serde_json::json!({
            "type": "rx",
            "data": "\u{001b}[32mboot complete\u{001b}[0m",
            "message": "boot complete",
            "origin": "SERIAL",
            "color": "green",
            "timestamp": "06-14 12:00:00.123",
            "timestamp_iso": "2026-06-14T12:00:00.123Z",
            "source_id": "DUT_UART",
            "line_idx": 42,
            "sequence": 719,
            "session_id": "session-a",
        });

        let entry = build_log_entry(&payload, "DUT_UART");
        assert_eq!(entry["type"], "log.entry");
        assert_eq!(entry["source_id"], "DUT_UART");
        assert_eq!(entry["origin"], "SERIAL");
        assert_eq!(entry["message"], "boot complete");
        assert_eq!(entry["timestamp_iso"], "2026-06-14T12:00:00.123Z");
        assert_eq!(entry["line_idx"], 42);
        assert_eq!(entry["sequence"], 719);
        assert_eq!(entry["session_id"], "session-a");
        assert_eq!(entry["color"], "green");
        assert_eq!(entry["is_tx"], false);

        // TX entry with custom origin
        let tx_payload = serde_json::json!({
            "type": "tx",
            "data": "help\r\n",
            "message": "help\r\n",
            "origin": "pytest",
            "color": "yellow",
            "source_id": "DUT_UART",
            "line_idx": 43,
        });
        let tx_entry = build_log_entry(&tx_payload, "DUT_UART");
        assert_eq!(tx_entry["type"], "log.entry");
        assert_eq!(tx_entry["origin"], "pytest");
        assert_eq!(tx_entry["is_tx"], true);
        assert_eq!(tx_entry["color"], "yellow");
    }

    #[tokio::test]
    async fn tx_write_failure_ack_returns_error() {
        let mut sub = ControlSubscription::new();

        let (tx_sender, mut tx_rx) = mpsc::channel::<TxCommand>(4);
        let mut source_tx_senders = HashMap::new();
        source_tx_senders.insert("DUT_UART".to_string(), tx_sender);

        let mut state_with_tx = test_control_state();
        state_with_tx.source_tx_senders = Arc::new(source_tx_senders);

        // Simulate write failure by sending Err ack.
        let ack_handle = tokio::spawn(async move {
            let mut cmd = tx_rx.recv().await.unwrap();
            if let Some(ack) = cmd.ack.take() {
                let _ = ack.send(Err("serial port disconnected".to_string()));
            }
        });

        let response = handle_control_command(
            r#"{"id":"tx1","type":"tx.write","source_id":"DUT_UART","data":"version\r\n","origin":"pytest"}"#,
            &state_with_tx,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "tx.result", "got: {:?}", resp);
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["source_id"], "DUT_UART");
        assert!(
            resp["error"]
                .as_str()
                .unwrap()
                .contains("serial port disconnected"),
            "got error: {:?}",
            resp["error"]
        );

        ack_handle.await.unwrap();
    }

    #[tokio::test]
    async fn build_log_entry_from_writer_payload_preserves_origin() {
        // Simulate a writer broadcast for a normal RX entry with origin SERIAL.
        let rx_payload = serde_json::json!({
            "type": "rx",
            "source_id": "DUT_UART",
            "origin": "SERIAL",
            "message": "boot complete",
            "color": serde_json::Value::Null,
            "timestamp_iso": "2026-06-14T12:00:00.123Z",
            "line_idx": 1,
        });
        let entry = build_log_entry(&rx_payload, "DUT_UART");
        assert_eq!(entry["origin"], "SERIAL");
        assert_eq!(entry["is_tx"], false);

        // Simulate a writer broadcast for an injected entry with custom origin.
        let inject_payload = serde_json::json!({
            "type": "rx",
            "source_id": "DUT_UART",
            "origin": "pytest",
            "message": "test: assertion passed",
            "color": "cyan",
            "timestamp_iso": "2026-06-14T12:00:00.456Z",
            "line_idx": 2,
        });
        let entry = build_log_entry(&inject_payload, "DUT_UART");
        assert_eq!(entry["origin"], "pytest");
        assert_eq!(entry["is_tx"], false);
        assert_eq!(entry["color"], "cyan");

        // Simulate a TX entry with custom origin.
        let tx_payload = serde_json::json!({
            "type": "tx",
            "source_id": "DUT_UART",
            "origin": "pytest",
            "message": "help\r\n",
            "color": "yellow",
            "timestamp_iso": "2026-06-14T12:00:00.789Z",
            "line_idx": 3,
        });
        let entry = build_log_entry(&tx_payload, "DUT_UART");
        assert_eq!(entry["origin"], "pytest");
        assert_eq!(entry["is_tx"], true);
        assert_eq!(entry["color"], "yellow");
    }

    /// Build a ServerState with a real session manager and temp directory.
    fn test_state_with_session(name: &str) -> (ServerState, std::path::PathBuf) {
        let dir = temp_session_dir(name);
        let mut source_files = HashMap::new();
        source_files.insert(
            "DUT_UART".to_string(),
            dir.join("dut.log").display().to_string(),
        );

        let mut pane_labels = HashMap::new();
        pane_labels.insert("DUT_UART".to_string(), "DUT".to_string());

        let mut pane_kinds = HashMap::new();
        pane_kinds.insert("DUT_UART".to_string(), "uart".to_string());

        let mgr = SessionManager::new(
            "session-1",
            dir.clone(),
            &[serde_json::json!({"label": "Main", "panes": ["DUT_UART"]})],
            source_files,
            dir.join("combined.jsonl").display().to_string(),
            pane_labels,
            pane_kinds,
            serde_json::json!({}),
            serde_json::json!({}),
            serde_json::json!({}),
            serde_json::json!({}),
            "2026-06-14T12:00:00+00:00",
            "embed-log",
            None,
            None,
            "absolute",
            None,
            serde_json::json!([]),
        );
        mgr.write_manifest().unwrap();

        let (broadcast_tx, _rx) = broadcast::channel(64);

        // Populate the replay buffer with a fake log entry at line_idx 42
        let replay = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        {
            let mut buf = replay.lock().unwrap();
            buf.push_back(LiveEvent::new(serde_json::json!({
                "source_id": "DUT_UART",
                "line_idx": 42,
                "timestamp_num": 1234567890.789,
            })));
        }

        let mut source_metadata = HashMap::new();
        source_metadata.insert(
            "DUT_UART".to_string(),
            SourceInfo {
                source_type: "uart".to_string(),
                label: "DUT".to_string(),
                writable: true,
            },
        );

        // Populate line_counters so line_idx validation works
        use std::sync::atomic::AtomicU64;
        let dut_counter = Arc::new(AtomicU64::new(100));
        let mut line_counters = HashMap::new();
        line_counters.insert("DUT_UART".to_string(), dut_counter);

        let (entry_tx, _entry_rx) = mpsc::channel::<LogEntry>(8);
        let mut source_txs = HashMap::new();
        source_txs.insert("DUT_UART".to_string(), entry_tx);
        let trace_hub = Arc::new(crate::trace_api::TraceHub::new(broadcast_tx.clone()));

        let state = ServerState {
            config_msg: Arc::new(Mutex::new("{}".to_string())),
            broadcast_tx,
            trace_hub,
            trace_manager: None,
            replay,
            on_export: None,
            on_rotate: None,
            session_manager: Some(Arc::new(Mutex::new(mgr))),
            logs_root: dir.clone(),
            ws_client_count: Arc::new(AtomicUsize::new(0)),
            stats: Arc::new(crate::net::ws_server::RuntimeStats::empty()),
            source_txs: Arc::new(source_txs),
            source_tx_senders: Arc::new(HashMap::new()),
            dictionaries: Arc::new(HashMap::new()),
            instruments: Arc::new(HashMap::new()),
            source_metadata: Arc::new(source_metadata),
            line_counters: Arc::new(line_counters),
            virtual_sources: Arc::new(HashMap::new()),
            watches: Arc::new(std::sync::RwLock::new(HashMap::new())),
            watch_counter: Arc::new(AtomicU64::new(1)),
            control_api: true,
            tunnels: Default::default(),
        };
        (state, dir)
    }

    #[tokio::test]
    async fn marker_create_writes_markers_json() {
        let (state, dir) = test_state_with_session("write-json");
        let mut sub = ControlSubscription::new();

        let response = handle_control_command(
            r#"{"id":"m1","type":"marker.create","source_id":"DUT_UART","line_idx":42,"description":"fatal-error: ZEPHYR FATAL ERROR","origin":"watcher"}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "marker.result", "got: {:?}", resp);
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["source_id"], "DUT_UART");

        // Verify markers.json was written
        let markers_path = dir.join("markers.json");
        assert!(markers_path.exists());
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&markers_path).unwrap()).unwrap();
        assert_eq!(raw["session_id"], "session-1");
        assert_eq!(raw["markers"].as_array().unwrap().len(), 1);
        assert_eq!(raw["markers"][0]["paneId"], "DUT_UART");
        assert_eq!(raw["markers"][0]["lineIdx"], 42);
        assert_eq!(
            raw["markers"][0]["description"],
            "fatal-error: ZEPHYR FATAL ERROR"
        );
        assert!(raw["markers"][0]["createdAt"].is_string());

        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn marker_create_rejects_unknown_source() {
        let (state, dir) = test_state_with_session("unknown");
        let mut sub = ControlSubscription::new();

        let response = handle_control_command(
            r#"{"id":"m1","type":"marker.create","source_id":"NONEXISTENT","line_idx":1,"description":"test"}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "marker.result", "got: {:?}", resp);
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["source_id"], "NONEXISTENT");
        assert!(resp["error"].as_str().unwrap().contains("unknown source"));

        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn marker_create_rejects_negative_line_idx() {
        let (state, dir) = test_state_with_session("neg-idx");
        let mut sub = ControlSubscription::new();

        let response = handle_control_command(
            r#"{"id":"m1","type":"marker.create","source_id":"DUT_UART","line_idx":-1,"description":"test"}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "error");
        assert!(resp["error"].as_str().unwrap().contains("non-negative"));

        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn marker_records_the_sequence_of_the_marked_record() {
        let (state, dir) = test_state_with_session("marker-sequence");
        let mut sub = ControlSubscription::new();
        // Found in the replay by (source, line_idx): the session sequence is the identity.
        state
            .replay
            .lock()
            .unwrap()
            .push_back(LiveEvent::new(serde_json::json!({
                "type": "rx", "source_id": "DUT_UART", "line_idx": 3,
                "sequence": 41, "timestamp_num": 5000.0,
            })));
        let _ = handle_control_command(
            r#"{"id":"m1","type":"marker.create","source_id":"DUT_UART","line_idx":3,"description":"from replay"}"#,
            &state,
            &mut sub,
        )
        .await;
        // Or given by the caller, e.g. for a merged pane whose line_idx is ambiguous.
        let _ = handle_control_command(
            r#"{"id":"m2","type":"marker.create","source_id":"DUT_UART","line_idx":9,"description":"explicit","timestamp_num":9000.0,"sequence":77}"#,
            &state,
            &mut sub,
        )
        .await;
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("markers.json")).unwrap())
                .unwrap();
        let markers = raw["markers"].as_array().unwrap();
        assert_eq!(markers[0]["sequence"], 41);
        assert_eq!(markers[1]["sequence"], 77);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn marker_create_multiple_markers_preserved() {
        let (state, dir) = test_state_with_session("multi-marker");
        let mut sub = ControlSubscription::new();

        // Create first marker with explicit timestamp_num
        let _ = handle_control_command(
            r#"{"id":"m1","type":"marker.create","source_id":"DUT_UART","line_idx":10,"description":"first","timestamp_num":1000.0}"#,
            &state,
            &mut sub,
        )
        .await;

        // Create second marker at a different line
        let _ = handle_control_command(
            r#"{"id":"m2","type":"marker.create","source_id":"DUT_UART","line_idx":20,"description":"second","timestamp_num":2000.0}"#,
            &state,
            &mut sub,
        )
        .await;

        // Verify both markers exist
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("markers.json")).unwrap())
                .unwrap();
        let markers = raw["markers"].as_array().unwrap();
        assert_eq!(markers.len(), 2);
        assert_eq!(markers[0]["description"], "first");
        assert_eq!(markers[1]["description"], "second");
        assert!((markers[0]["numTs"].as_f64().unwrap() - 1000.0).abs() < 0.001);
        assert!((markers[1]["numTs"].as_f64().unwrap() - 2000.0).abs() < 0.001);

        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn marker_create_replaces_existing_marker_at_same_line() {
        let (state, dir) = test_state_with_session("replacement");
        let mut sub = ControlSubscription::new();

        // Create first marker
        let _ = handle_control_command(
            r#"{"id":"m1","type":"marker.create","source_id":"DUT_UART","line_idx":42,"description":"original","timestamp_num":5000.0}"#,
            &state,
            &mut sub,
        )
        .await;

        // Create second marker at the same line → should replace
        let _ = handle_control_command(
            r#"{"id":"m2","type":"marker.create","source_id":"DUT_UART","line_idx":42,"description":"replacement","timestamp_num":5000.0}"#,
            &state,
            &mut sub,
        )
        .await;

        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("markers.json")).unwrap())
                .unwrap();
        let markers = raw["markers"].as_array().unwrap();
        assert_eq!(markers.len(), 1, "should replace, not duplicate");
        assert_eq!(markers[0]["description"], "replacement");

        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn marker_create_rejects_line_idx_out_of_range() {
        let (state, dir) = test_state_with_session("out-of-range");
        let mut sub = ControlSubscription::new();

        // line_counters has DUT_UART = 100, so line_idx 100 is out of range
        let response = handle_control_command(
            r#"{"id":"m1","type":"marker.create","source_id":"DUT_UART","line_idx":100,"description":"bad","timestamp_num":6000.0}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "marker.result", "got: {:?}", resp);
        assert_eq!(resp["ok"], false);
        assert!(resp["error"].as_str().unwrap().contains("out of range"));

        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn marker_create_broadcasts_markers_update() {
        let dir = temp_session_dir("marker-broadcast");
        let (broadcast_tx, mut rx) = broadcast::channel::<LiveMessage>(8);

        // Build a minimal state with broadcast and session
        let replay = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        {
            let mut buf = replay.lock().unwrap();
            buf.push_back(LiveEvent::new(serde_json::json!({
                "source_id": "DUT_UART",
                "line_idx": 42,
                "timestamp_num": 7000.0,
            })));
        }

        let session_mgr = {
            let mut source_files = HashMap::new();
            source_files.insert(
                "DUT_UART".to_string(),
                dir.join("dut.log").display().to_string(),
            );
            let mut pane_labels = HashMap::new();
            pane_labels.insert("DUT_UART".to_string(), "DUT".to_string());
            let mut pane_kinds = HashMap::new();
            pane_kinds.insert("DUT_UART".to_string(), "uart".to_string());
            let mgr = SessionManager::new(
                "session-bc",
                dir.clone(),
                &[serde_json::json!({"label": "Main", "panes": ["DUT_UART"]})],
                source_files,
                dir.join("combined.jsonl").display().to_string(),
                pane_labels,
                pane_kinds,
                serde_json::json!({}),
                serde_json::json!({}),
                serde_json::json!({}),
                serde_json::json!({}),
                "2026-06-14T12:00:00+00:00",
                "embed-log",
                None,
                None,
                "absolute",
                None,
                serde_json::json!([]),
            );
            mgr.write_manifest().unwrap();
            Arc::new(Mutex::new(mgr))
        };

        let mut source_metadata = HashMap::new();
        source_metadata.insert(
            "DUT_UART".to_string(),
            SourceInfo {
                source_type: "uart".to_string(),
                label: "DUT".to_string(),
                writable: true,
            },
        );

        use std::sync::atomic::AtomicU64;
        let mut line_counters = HashMap::new();
        line_counters.insert("DUT_UART".to_string(), Arc::new(AtomicU64::new(100)));

        let (entry_tx, _entry_rx) = mpsc::channel::<LogEntry>(8);
        let mut source_txs = HashMap::new();
        source_txs.insert("DUT_UART".to_string(), entry_tx);
        let trace_hub = Arc::new(crate::trace_api::TraceHub::new(broadcast_tx.clone()));

        let state = ServerState {
            config_msg: Arc::new(Mutex::new("{}".to_string())),
            broadcast_tx,
            trace_hub,
            trace_manager: None,
            replay,
            on_export: None,
            on_rotate: None,
            session_manager: Some(session_mgr),
            logs_root: dir.clone(),
            ws_client_count: Arc::new(AtomicUsize::new(0)),
            stats: Arc::new(crate::net::ws_server::RuntimeStats::empty()),
            source_txs: Arc::new(source_txs),
            source_tx_senders: Arc::new(HashMap::new()),
            dictionaries: Arc::new(HashMap::new()),
            instruments: Arc::new(HashMap::new()),
            source_metadata: Arc::new(source_metadata),
            line_counters: Arc::new(line_counters),
            virtual_sources: Arc::new(HashMap::new()),
            watches: Arc::new(std::sync::RwLock::new(HashMap::new())),
            watch_counter: Arc::new(AtomicU64::new(1)),
            control_api: true,
            tunnels: Default::default(),
        };

        let mut sub = ControlSubscription::new();
        let response = handle_control_command(
            r#"{"id":"m1","type":"marker.create","source_id":"DUT_UART","line_idx":42,"description":"broadcast-test"}"#,
            &state,
            &mut sub,
        )
        .await
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "marker.result");
        assert_eq!(resp["ok"], true);

        // Verify broadcast was emitted
        let broadcast_msg = rx.try_recv().ok();
        assert!(broadcast_msg.is_some(), "expected markers_update broadcast");
        if let Some(msg) = broadcast_msg {
            let parsed = msg.value();
            assert_eq!(parsed["type"], "markers_update");
            assert_eq!(parsed["markers"].as_array().unwrap().len(), 1);
        }

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn should_forward_log_entry_when_source_subscribed() {
        let sub = ControlSubscription::from(["DUT_UART".to_string()]);
        let parsed = serde_json::json!({"type": "rx", "source_id": "DUT_UART"});
        assert!(should_forward_to_control_client(&parsed, &sub));
    }

    #[test]
    fn should_not_forward_log_entry_when_source_not_subscribed() {
        let sub = ControlSubscription::new();
        let parsed = serde_json::json!({"type": "rx", "source_id": "DUT_UART"});
        assert!(!should_forward_to_control_client(&parsed, &sub));
    }

    #[test]
    fn should_forward_markers_update_always() {
        let sub = ControlSubscription::new();
        let parsed = serde_json::json!({"type": "markers_update"});
        assert!(should_forward_to_control_client(&parsed, &sub));
    }

    #[test]
    fn should_forward_session_info_always() {
        let sub = ControlSubscription::new();
        let parsed = serde_json::json!({"type": "session_info"});
        assert!(should_forward_to_control_client(&parsed, &sub));
    }

    #[test]
    fn should_not_forward_unknown_type() {
        let sub = ControlSubscription::new();
        let parsed = serde_json::json!({"type": "unknown"});
        assert!(!should_forward_to_control_client(&parsed, &sub));
    }

    #[tokio::test]
    async fn subscribe_missing_sources_returns_error() {
        let state = test_control_state();
        let mut sub = ControlSubscription::new();

        let response =
            handle_control_command(r#"{"id":"s1","type":"subscribe"}"#, &state, &mut sub)
                .await
                .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(resp["type"], "error");
    }
}
