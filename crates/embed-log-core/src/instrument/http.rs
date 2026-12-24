//! HTTP questions about instrument recordings. Contract, section 6.

use std::collections::HashMap;
use std::path::PathBuf;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use embed_log_instrument::query::{Range, Window};

use super::history::{
    channel_specs, detail_window, find_recording_entry, load_session_recording, read_manifest,
    read_samples_json, recording_files, safe_component, stats_json,
};
use crate::net::ws_server::ServerState;

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn bad_question(message: impl Into<String>) -> Response {
    json_response(StatusCode::BAD_REQUEST, json!({"error": message.into()}))
}

fn current_session_id(state: &ServerState) -> Option<String> {
    state.session_manager.as_ref().and_then(|manager| {
        manager
            .lock()
            .ok()
            .map(|manager| manager.session_id().to_string())
    })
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

fn parse_u64(query: &HashMap<String, String>, name: &str) -> Result<u64, String> {
    let raw = query
        .get(name)
        .ok_or_else(|| format!("{name} is required"))?;
    raw.parse::<u64>()
        .map_err(|_| format!("{name} must be a non-negative integer"))
}

fn channel_arg(query: &HashMap<String, String>) -> String {
    query
        .get("channel")
        .cloned()
        .unwrap_or_else(|| "current".to_string())
}

fn touches(entry: &Value, range: Range) -> bool {
    let from = entry.get("from").and_then(Value::as_u64).unwrap_or(0);
    let to = entry.get("to").and_then(Value::as_u64).unwrap_or(0);
    from < range.to && to > range.from
}

fn settings_touching(metadata: &Value, range: Range) -> Vec<Value> {
    let settings: Vec<Value> = metadata
        .get("settings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    settings
        .iter()
        .enumerate()
        .filter(|(index, setting)| {
            let at = setting.get("at").and_then(Value::as_u64).unwrap_or(0);
            let next = settings
                .get(index + 1)
                .and_then(|next| next.get("at").and_then(Value::as_u64))
                .unwrap_or(u64::MAX);
            at < range.to && next > range.from
        })
        .map(|(_, setting)| setting.clone())
        .collect()
}

fn touching_entries(metadata: &Value, key: &str, range: Range) -> Vec<Value> {
    metadata
        .get(key)
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter(|entry| touches(entry, range))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn window_bytes(
    metadata: &Value,
    window: &Window,
    range: Range,
    detail: bool,
) -> Result<Vec<u8>, String> {
    let header = json!({
        "from": window.from,
        "columns": window.columns.len(),
        "column_ns": window.column_ns,
        "detail": detail,
        "gaps": touching_entries(metadata, "gaps", range),
        "settling": touching_entries(metadata, "settling", range),
        "settings": settings_touching(metadata, range),
    });
    let mut header_bytes =
        serde_json::to_vec(&header).map_err(|error| format!("encode window header: {error}"))?;
    while header_bytes.len() % 4 != 0 {
        header_bytes.push(b' ');
    }
    let mut out = Vec::with_capacity(4 + header_bytes.len() + window.columns.len() * 12);
    out.extend_from_slice(&(header_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&header_bytes);
    for column in &window.columns {
        for value in column {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
    Ok(out)
}

fn handle_info(
    state: &ServerState,
    session_id: &str,
    session_dir: &std::path::Path,
    source: &str,
    entry: &Value,
    live: bool,
) -> Response {
    if live {
        if let Some(runtime) = state.instruments.get(source) {
            if let Some(info) = runtime.info_json() {
                return json_response(StatusCode::OK, info);
            }
        }
    }
    let files = match recording_files(entry) {
        Ok(files) => files,
        Err(error) => return bad_question(error),
    };
    let metadata = match read_samples_json(session_dir, &files.2) {
        Ok(metadata) => metadata,
        Err(error) => return bad_question(error),
    };
    let interval_ns = metadata
        .get("interval_ns")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let specs = match channel_specs(&metadata) {
        Ok(specs) => specs,
        Err(error) => return bad_question(error),
    };
    let analog_count = specs
        .iter()
        .filter(|(_, kind)| *kind == super::ChannelKind::Analog)
        .count()
        .max(1);
    let samples_size = std::fs::metadata(session_dir.join(&files.0))
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let intervals = samples_size / ((analog_count * 12) as u64);
    let mut info = metadata;
    if let Some(object) = info.as_object_mut() {
        object.remove("intervals");
        object.insert(
            "end".to_string(),
            json!(intervals.saturating_mul(interval_ns)),
        );
        object.insert("live".to_string(), json!(false));
        object.insert(
            "policy".to_string(),
            entry.get("policy").cloned().unwrap_or(Value::Null),
        );
        object.insert(
            "controls".to_string(),
            entry.get("controls").cloned().unwrap_or_else(|| json!([])),
        );
        object.insert("state".to_string(), Value::Null);
    }
    let _ = session_id;
    json_response(StatusCode::OK, info)
}

fn handle_stats(
    state: &ServerState,
    session_id: &str,
    source: &str,
    live: bool,
    query: &HashMap<String, String>,
) -> Response {
    let channel = channel_arg(query);
    let from = match parse_u64(query, "from") {
        Ok(value) => value,
        Err(error) => return bad_question(error),
    };
    let to = match parse_u64(query, "to") {
        Ok(value) => value,
        Err(error) => return bad_question(error),
    };
    let range = Range { from, to };
    let stats = if live {
        let Some(runtime) = state.instruments.get(source) else {
            return bad_question(format!("{} has no live recording", source));
        };
        match runtime.stats_for(&channel, range) {
            Ok(Some(stats)) => stats,
            Ok(None) => return bad_question(format!("bad stats question for channel {channel}")),
            Err(error) => return bad_question(error),
        }
    } else {
        let recording = match load_session_recording(&state.logs_root, session_id, source) {
            Ok(recording) => recording,
            Err(error) => {
                let status = if error.starts_with("unknown session")
                    || error.starts_with("unknown instrument source")
                {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::BAD_REQUEST
                };
                return json_response(status, json!({"error": error}));
            }
        };
        match recording.stats(&channel, range) {
            Some(stats) => stats,
            None => return bad_question(format!("bad stats question for channel {channel}")),
        }
    };
    json_response(StatusCode::OK, stats_json(&channel, from, to, &stats))
}

fn handle_window(
    state: &ServerState,
    session_id: &str,
    session_dir: &std::path::Path,
    source: &str,
    live: bool,
    query: &HashMap<String, String>,
) -> Response {
    let channel = channel_arg(query);
    let from = match parse_u64(query, "from") {
        Ok(value) => value,
        Err(error) => return bad_question(error),
    };
    let to = match parse_u64(query, "to") {
        Ok(value) => value,
        Err(error) => return bad_question(error),
    };
    let px_raw = match parse_u64(query, "px") {
        Ok(value) => value,
        Err(error) => return bad_question(error),
    };
    let px = usize::try_from(px_raw).unwrap_or(usize::MAX);
    let range = Range { from, to };
    let (mut window, metadata) = if live {
        let Some(runtime) = state.instruments.get(source) else {
            return bad_question(format!("{} has no live recording", source));
        };
        let window = match runtime.window_for(&channel, range, px) {
            Ok(Some(window)) => window,
            Ok(None) => return bad_question(format!("bad window question for channel {channel}")),
            Err(error) => return bad_question(error),
        };
        let metadata = runtime.recording_json().unwrap_or(Value::Null);
        (window, metadata)
    } else {
        let recording = match load_session_recording(&state.logs_root, session_id, source) {
            Ok(recording) => recording,
            Err(error) => {
                let status = if error.starts_with("unknown session")
                    || error.starts_with("unknown instrument source")
                {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::BAD_REQUEST
                };
                return json_response(status, json!({"error": error}));
            }
        };
        let window = match recording.window(&channel, range, px) {
            Some(window) => window,
            None => return bad_question(format!("bad window question for channel {channel}")),
        };
        (window, recording.metadata().clone())
    };
    let mut detail = false;
    match detail_window(session_dir, &metadata, &channel, range, px) {
        Ok(Some(detail_window)) => {
            window = detail_window;
            detail = true;
        }
        Ok(None) => {}
        Err(error) => return bad_question(error),
    }
    let bytes = match window_bytes(&metadata, &window, range, detail) {
        Ok(bytes) => bytes,
        Err(error) => return bad_question(error),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(axum::body::Body::from(bytes))
        .unwrap()
}

pub async fn api_instrument_question_handler(
    State(state): State<ServerState>,
    AxumPath((session_arg, source, question)): AxumPath<(String, String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (session_id, session_dir) = match resolve_session(&state, &session_arg) {
        Ok(found) => found,
        Err(error) => return json_response(StatusCode::NOT_FOUND, json!({"error": error})),
    };
    let manifest = match read_manifest(&session_dir) {
        Ok(manifest) => manifest,
        Err(error) => return json_response(StatusCode::BAD_REQUEST, json!({"error": error})),
    };
    let Some(entry) = find_recording_entry(&manifest, &source) else {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({"error": format!("unknown instrument source {source}")}),
        );
    };
    let live = current_session_id(&state).is_some_and(|id| id == session_id)
        && state.instruments.contains_key(&source);
    match question.as_str() {
        "info" => handle_info(&state, &session_id, &session_dir, &source, entry, live),
        "stats" => handle_stats(&state, &session_id, &source, live, &query),
        "window" => handle_window(&state, &session_id, &session_dir, &source, live, &query),
        _ => bad_question(format!("unknown question {question}")),
    }
}
