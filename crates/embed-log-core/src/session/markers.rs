use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};
use serde_json::json;

use super::manager::atomic_write_file;

/// One session's `markers.json`.
///
/// Saving syncs the file to disk, which can take many milliseconds. The store
/// has its own lock so that a save never holds the [`SessionManager`] lock,
/// which every captured record needs.
///
/// Lock order: the store lock comes first. Never call [`lock`](Self::lock)
/// while holding the session manager lock.
///
/// [`SessionManager`]: super::SessionManager
#[derive(Clone)]
pub struct MarkerStore {
    session_id: String,
    path: PathBuf,
    write_lock: Arc<Mutex<()>>,
}

impl MarkerStore {
    pub(super) fn new(session_id: String, path: PathBuf) -> Self {
        Self {
            session_id,
            path,
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Serialize a load-edit-save cycle with other writers. The lock guards no
    /// in-memory data, so a poisoned one is still usable.
    pub fn lock(&self) -> MutexGuard<'_, ()> {
        self.write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Load the saved markers. Needs no lock: saves replace the file atomically.
    pub fn load(&self) -> Vec<serde_json::Value> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(serde_json::Value::Array(markers)) => markers,
            Ok(serde_json::Value::Object(mut obj)) => obj
                .remove("markers")
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// Save markers using the original-compatible wrapper shape.
    pub fn save(&self, markers: &[serde_json::Value]) -> Result<()> {
        let body = json!({
            "session_id": self.session_id,
            "markers": markers,
        });
        atomic_write_file(&self.path, serde_json::to_string_pretty(&body)?.as_bytes())
            .with_context(|| format!("save markers {}", self.path.display()))
    }
}

/// Insert `new_marker`, replacing any existing marker at the same
/// `(paneId, lineIdx)`.
pub fn replace_marker(
    markers: &mut Vec<serde_json::Value>,
    pane_id: &str,
    line_idx: u64,
    new_marker: serde_json::Value,
) {
    markers.retain(|m| {
        let same_pane = m.get("paneId").and_then(|v| v.as_str()) == Some(pane_id);
        let same_idx = m.get("lineIdx").and_then(|v| v.as_u64()) == Some(line_idx);
        !(same_pane && same_idx)
    });
    markers.push(new_marker);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_marker_overwrites_existing_marker_at_line() {
        let mut markers = vec![
            json!({ "paneId": "dut", "lineIdx": 5, "kind": "user", "description": "old" }),
            json!({ "paneId": "host", "lineIdx": 5, "description": "other pane" }),
        ];
        let replacement =
            json!({ "paneId": "dut", "lineIdx": 5, "kind": "user", "description": "new" });
        replace_marker(&mut markers, "dut", 5, replacement);

        assert_eq!(markers.len(), 2);
        assert_eq!(markers[0]["description"], "other pane");
        assert_eq!(markers[1]["description"], "new");
    }
}
