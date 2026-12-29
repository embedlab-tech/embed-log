use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use fs2::FileExt;
use regex::Regex;
use serde_json::json;
use tracing::info;

use super::log_parse::{enrich_timestamps, parse_log_file, LogEntry};
use super::trace_export::TraceExport;
use crate::frontend_assets::FrontendAssets;

static EXPORT_TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Generates a self-contained HTML file from session log files.
///
/// The exported HTML embeds all frontend assets (CSS + JS with ES module syntax
/// stripped) and log data inline, matching the output of the original Python
/// `merge_logs.py` tool.
pub struct SessionExporter {
    html_path: PathBuf,
    source_files: HashMap<String, String>,
    tabs: Vec<serde_json::Value>,
    source_labels: HashMap<String, String>,
    frontend_dir: PathBuf,
    timestamp_mode: String,
    first_log_at: Option<String>,
    pane_plugins: serde_json::Value,
    frontend_plugins: serde_json::Value,
    plugin_scripts: serde_json::Value,
    markers: Vec<serde_json::Value>,
    merges: Vec<crate::config::MergeConfig>,
    combined_file: Option<PathBuf>,
    /// `{source: level profile summary | null}`; omitted for older callers,
    /// in which case the offline viewer falls back to the built-in Zephyr levels.
    source_levels: Option<serde_json::Value>,
    /// Session directory whose manifest lists traces to embed.
    trace_dir: Option<PathBuf>,
    /// Limit for all embedded trace parts, in report characters (MB = 1,000,000).
    max_trace_mb: f64,
    /// Inclusive epoch-millisecond ranges to keep; empty keeps every record.
    windows: Vec<(i64, i64)>,
}

impl SessionExporter {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        html_path: PathBuf,
        source_files: HashMap<String, String>,
        tabs: Vec<serde_json::Value>,
        source_labels: HashMap<String, String>,
        frontend_dir: PathBuf,
        timestamp_mode: String,
        first_log_at: Option<String>,
    ) -> Self {
        Self {
            html_path,
            source_files,
            tabs,
            source_labels,
            frontend_dir,
            timestamp_mode,
            first_log_at,
            pane_plugins: json!({}),
            frontend_plugins: json!({}),
            plugin_scripts: json!({}),
            markers: vec![],
            merges: vec![],
            combined_file: None,
            source_levels: None,
            trace_dir: None,
            max_trace_mb: 50.0,
            windows: vec![],
        }
    }

    /// Export a snippet: only records inside one of these inclusive ranges
    /// (epoch milliseconds). A snippet leaves out traces and bundled fonts,
    /// and says in the page how many records it holds. An export that would
    /// hold no record fails.
    pub fn with_windows(mut self, windows: Vec<(i64, i64)>) -> Self {
        self.windows = windows;
        self
    }

    /// Embed the traces listed in the session manifest at `trace_dir`.
    pub fn with_trace_dir(mut self, trace_dir: PathBuf) -> Self {
        self.trace_dir = Some(trace_dir);
        self
    }

    /// Limit the embedded trace parts to `mb` million report characters.
    pub fn with_max_trace_mb(mut self, mb: f64) -> Self {
        self.max_trace_mb = mb;
        self
    }

    /// Use the canonical combined stream so exported virtual panes preserve
    /// original source ids and global sequence values.
    pub fn with_combined_file(mut self, path: PathBuf) -> Self {
        self.combined_file = Some(path);
        self
    }

    /// Level profile summaries per source (see `levels::source_levels_json`).
    pub fn with_source_levels(mut self, source_levels: serde_json::Value) -> Self {
        self.source_levels = Some(source_levels);
        self
    }

    /// Set virtual merge definitions used to construct presentation-only panes.
    pub fn with_merges(mut self, merges: serde_json::Value) -> Self {
        self.merges = serde_json::from_value(merges).unwrap_or_default();
        self
    }

    /// Set plugin data from the server's loaded plugins.
    pub fn with_plugins(
        mut self,
        frontend_plugins: serde_json::Value,
        pane_plugins: serde_json::Value,
        plugin_scripts: serde_json::Value,
    ) -> Self {
        self.frontend_plugins = frontend_plugins;
        self.pane_plugins = pane_plugins;
        self.plugin_scripts = plugin_scripts;
        self
    }

    /// Set markers for the exported session.
    pub fn with_markers(mut self, markers: Vec<serde_json::Value>) -> Self {
        self.markers = markers;
        self
    }

    /// Generate and atomically publish the self-contained session HTML file.
    /// All producers use the same per-directory advisory lock, so daemon and
    /// recorded-session CLI exports cannot overwrite one another concurrently.
    pub fn export(&self) -> Result<PathBuf> {
        if let Some(parent) = self.html_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let lock_path = self
            .html_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(".session-html.lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("open export lock {}", lock_path.display()))?;
        lock.lock_exclusive()
            .with_context(|| format!("lock export {}", lock_path.display()))?;
        let result = self.export_locked();
        let unlock_result = FileExt::unlock(&lock)
            .with_context(|| format!("unlock export {}", lock_path.display()));
        result.and(unlock_result.map(|()| self.html_path.clone()))
    }

    fn export_locked(&self) -> Result<()> {
        let css = self.read_frontend_asset("viewer.css").unwrap_or_default();
        let is_snippet = !self.windows.is_empty();
        let css = if is_snippet {
            // The stylesheet names system monospace fonts as fallback.
            font_face_re().replace_all(&css, "").into_owned()
        } else {
            self.inline_font_urls(&css)
        };

        let mut log_data: HashMap<String, Vec<LogEntry>> = HashMap::new();

        // New sessions use combined.jsonl as the single canonical export input
        // whether or not virtual merges are configured. Physical .log files are
        // retained only as a compatibility fallback for older sessions.
        if let Some(combined_file) = self.combined_file.as_ref().filter(|path| path.exists()) {
            let mut combined_data: HashMap<String, Vec<LogEntry>> = HashMap::new();
            let file = File::open(combined_file)
                .with_context(|| format!("read combined JSONL {}", combined_file.display()))?;
            // Bound the snapshot so parsing cannot chase a continuously growing live log.
            let len = file
                .metadata()
                .with_context(|| format!("stat combined JSONL {}", combined_file.display()))?
                .len();
            let mut reader = BufReader::new(file.take(len));
            let mut buffer = Vec::new();
            let mut line_idx = 0;
            loop {
                buffer.clear();
                reader
                    .read_until(b'\n', &mut buffer)
                    .with_context(|| format!("read combined JSONL {}", combined_file.display()))?;
                // A live writer may not have finished its final record yet.
                if !buffer.ends_with(b"\n") {
                    break;
                }
                let line = std::str::from_utf8(&buffer).context("combined JSONL is not UTF-8")?;
                line_idx += 1;
                let record =
                    serde_json::from_str::<serde_json::Value>(line).with_context(|| {
                        format!(
                            "parse combined JSONL {} line {}",
                            combined_file.display(),
                            line_idx
                        )
                    })?;
                if record.get("source_kind").and_then(|value| value.as_str()) == Some("merge") {
                    continue;
                }
                let Some(source_id) = record
                    .get("source_id")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
                else {
                    continue;
                };
                let number = |name: &str| {
                    record
                        .get(name)
                        .and_then(|value| value.as_f64())
                        .map(|value| value as i64)
                };
                let trace = record.get("trace").and_then(|value| value.as_object());
                let trace_source = trace
                    .and_then(|trace| trace.get("source"))
                    .and_then(|value| value.as_str())
                    .map(str::to_string);
                let trace_ns = trace
                    .and_then(|trace| trace.get("time_ns"))
                    .and_then(|value| value.as_u64());
                combined_data
                    .entry(source_id.clone())
                    .or_default()
                    .push(LogEntry {
                        source_id: Some(source_id),
                        sequence: record.get("sequence").and_then(|value| value.as_u64()),
                        session_id: record
                            .get("session_id")
                            .and_then(|value| value.as_str())
                            .map(str::to_string),
                        record_ordinal: None,
                        original_bytes: None,
                        ts: record
                            .get("timestamp")
                            .or_else(|| record.get("absTs"))
                            .and_then(|value| value.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        text: record
                            .get("message")
                            .and_then(|value| value.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        is_tx: record.get("type").and_then(|value| value.as_str()) == Some("tx")
                            || record.get("is_tx").and_then(|value| value.as_bool()) == Some(true),
                        abs_ts: record
                            .get("absTs")
                            .and_then(|value| value.as_str())
                            .map(str::to_string),
                        abs_num: number("absNum"),
                        rel_ts: record
                            .get("relTs")
                            .and_then(|value| value.as_str())
                            .map(str::to_string),
                        rel_num: number("relNum"),
                        line_idx: record.get("line_idx").and_then(|value| value.as_u64()),
                        time_domain: record
                            .get("timestamp_domain")
                            .and_then(|value| value.as_str())
                            .map(str::to_string),
                        level: record
                            .get("level")
                            .and_then(|value| value.as_str())
                            .map(str::to_string),
                        trace_source,
                        trace_ns,
                    });
            }
            log_data = combined_data;
        } else {
            for (source_name, log_path_str) in &self.source_files {
                let log_path = Path::new(log_path_str);
                if !log_path.exists() {
                    continue;
                }
                let content = std::fs::read_to_string(log_path)
                    .with_context(|| format!("read source log {}", log_path.display()))?;
                let entries = parse_log_file(
                    &content,
                    Some(source_name.as_str()),
                    self.source_labels.get(source_name).map(|s| s.as_str()),
                );
                log_data.insert(source_name.clone(), entries);
            }
        }

        // Assign local identities before cloning records from legacy logs.
        let mut sources = log_data.iter_mut().collect::<Vec<_>>();
        sources.sort_unstable_by_key(|(name, _)| *name);
        for (ordinal, entry) in sources
            .into_iter()
            .flat_map(|(_, entries)| entries)
            .enumerate()
        {
            if entry.sequence.is_none() {
                entry.record_ordinal = Some(ordinal);
            }
        }

        // Build presentation-only merge panes from original source entries.
        // These clones exist only in the exported HTML and retain source_id.
        for merge in &self.merges {
            let mut entries = Vec::new();
            for member in &merge.of {
                let label = self
                    .source_labels
                    .get(member)
                    .map(String::as_str)
                    .unwrap_or(member);
                if let Some(member_entries) = log_data.get(member) {
                    entries.extend(member_entries.iter().cloned().map(|mut entry| {
                        entry.original_bytes.get_or_insert(entry.text.len());
                        // Capture records stay unlabelled so the viewer can hide them.
                        if !entry.text.starts_with(crate::parsers::CAPTURE_LINE_PREFIX) {
                            entry.text = format!("{label}: {}", entry.text);
                        }
                        entry
                    }));
                }
            }
            entries.sort_by(|left, right| {
                left.sequence
                    .cmp(&right.sequence)
                    .then(left.abs_num.cmp(&right.abs_num))
                    .then(left.rel_num.cmp(&right.rel_num))
            });
            log_data.insert(merge.name.clone(), entries);
        }

        // Enrich timestamp variants (compute rel from abs or vice versa).
        let effective_first_log_at =
            enrich_timestamps(&mut log_data, &self.timestamp_mode, &self.first_log_at);

        let mut markers = self.markers.clone();
        let snippet_note = if is_snippet {
            let note = self.keep_windows(&mut log_data, &mut markers)?;
            Some(note)
        } else {
            None
        };

        // Timeline views from the session manifest, embedded in the report config.
        let timelines_json = match &self.trace_dir {
            Some(_) if is_snippet => json!([]),
            Some(dir) => std::fs::read_to_string(dir.join("manifest.json"))
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .and_then(|manifest| manifest.get("timelines").cloned())
                .unwrap_or_else(|| json!([])),
            None => json!([]),
        };
        let timeline_ids: std::collections::HashSet<String> = timelines_json
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|timeline| timeline.get("id").and_then(|id| id.as_str()))
            .map(str::to_string)
            .collect();

        // A snippet has no timelines, so its tabs must not name them either.
        let snippet_tabs = if is_snippet {
            self.tabs_without_timelines()
        } else {
            Vec::new()
        };
        let tabs = if is_snippet {
            &snippet_tabs
        } else {
            &self.tabs
        };

        // Build pane list and labels.
        let mut all_pane_ids: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut pane_labels_map: HashMap<String, String> = HashMap::new();
        for tab in tabs {
            if let Some(panes) = tab.get("panes").and_then(|p| p.as_array()) {
                for pane_id_val in panes {
                    if let Some(pane_id) = pane_id_val.as_str() {
                        if timeline_ids.contains(pane_id) {
                            continue;
                        }
                        if seen.insert(pane_id.to_string()) {
                            all_pane_ids.push(pane_id.to_string());
                        }
                        if let Some(label) = self.source_labels.get(pane_id) {
                            pane_labels_map.insert(pane_id.to_string(), label.clone());
                        } else if let Some(tab_labels) =
                            tab.get("pane_labels").and_then(|l| l.as_object())
                        {
                            if let Some(label) = tab_labels.get(pane_id).and_then(|v| v.as_str()) {
                                pane_labels_map.insert(pane_id.to_string(), label.to_string());
                            }
                        }
                    }
                }
            }
        }

        // Build JSON serializations.
        let tabs_json = serde_json::to_string(tabs)?;
        let panes_json = serde_json::to_string(&all_pane_ids)?;
        let pane_labels_json = serde_json::to_string(&pane_labels_map)?;
        let frontend_plugins_json = serde_json::to_string(&self.frontend_plugins)?;
        let pane_plugins_json = serde_json::to_string(&self.pane_plugins)?;
        let plugin_scripts_json = serde_json::to_string(&self.plugin_scripts)?;
        let markers_json = serde_json::to_string(&markers)?;
        let merges_json = serde_json::to_string(&self.merges)?;
        let source_levels_js = match &self.source_levels {
            Some(levels) => format!(
                "window.__embedLogSourceLevels = {};\n",
                serde_json::to_string(levels)?
            ),
            None => String::new(),
        };
        let timelines_js = format!(
            "window.__embedLogTimelines = {};\n",
            serde_json::to_string(&timelines_json)?
        );

        // Build static profile.
        let static_profile = json!({
            "kind": "static",
            "capabilities": {
                "downloadRaw": true,
                "exportHtml": false,
                "fontSize": true,
                "paneSwap": true,
                "persistCache": false,
                "selectionExportHtml": true,
                "themeToggle": true,
                "tx": false,
                "unwrap": true,
                "wsStatus": false,
                "dynamicTabs": false,
                "markers": false,
            },
        });
        let profile_json = serde_json::to_string(&static_profile)?;

        // Build config script.
        let config_js = esc_script_text(&format!(
            "window.__embedLogProfile = {profile_json};\n\
             window.TABS = {tabs_json};\n\
             window.PANES = {panes_json};\n\
             window.PANE_LABELS = {pane_labels_json};\n\
             window.__embedLogFrontendPlugins = {frontend_plugins_json};\n\
             window.__embedLogPanePlugins = {pane_plugins_json};\n\
             window.__embedLogPluginScripts = {plugin_scripts_json};\n\
             window.__embedLogMerges = {merges_json};\n\
             {timelines_js}\
             {source_levels_js}\
             window.__embedLogInitialPanePluginUiState = {{}};\n\
             window.__embedLogInitialThemeState = {{\"mode\":\"light\",\"lightKey\":\"whitesand\",\"darkKey\":\"one-dark\"}};\n\
             window.__embedLogInitialTimestampMode = {tm};\n\
             window.__embedLogFirstLogAt = {fla};\n\
             window.__embedLogInitialFontSize = 14;",
            tm = json!(self.timestamp_mode),
            fla = json!(effective_first_log_at),
        ));

        // Build pane data tags (lazy mode).
        let mut pane_data_tags = String::new();
        for pane_id in &all_pane_ids {
            pane_data_tags.push_str(&format!(
                "<script type=\"application/json\" data-pane=\"{}\">[",
                html_escape(pane_id)
            ));
            let compact = log_data.get(pane_id).into_iter().flatten().map(|e| {
                let mut meta = json!({});
                if let Some(ref abs_ts) = e.abs_ts {
                    meta["absTs"] = json!(abs_ts);
                }
                if let Some(abs_num) = e.abs_num {
                    meta["absNum"] = json!(abs_num);
                }
                if let Some(ref rel_ts) = e.rel_ts {
                    meta["relTs"] = json!(rel_ts);
                }
                if let Some(rel_num) = e.rel_num {
                    meta["relNum"] = json!(rel_num);
                }
                if let Some(time_domain) = &e.time_domain {
                    meta["timeDomain"] = json!(time_domain);
                }
                if let Some(source_id) = &e.source_id {
                    meta["sourceId"] = json!(source_id);
                }
                if let Some(sequence) = e.sequence {
                    meta["sequence"] = json!(sequence);
                }
                if let Some(session_id) = &e.session_id {
                    meta["sessionId"] = json!(session_id);
                }
                if let Some(ordinal) = e.record_ordinal {
                    meta["recordOrdinal"] = json!(ordinal);
                }
                if let Some(bytes) = e.original_bytes {
                    meta["originalBytes"] = json!(bytes);
                }
                // Markers name line indexes. In a full export they equal the row position.
                if let (true, Some(line_idx)) = (is_snippet, e.line_idx) {
                    meta["lineIdx"] = json!(line_idx);
                }
                if let Some(level) = &e.level {
                    meta["level"] = json!(level);
                }
                if let Some(trace_source) = &e.trace_source {
                    meta["traceSource"] = json!(trace_source);
                }
                if let Some(trace_ns) = e.trace_ns {
                    meta["traceNs"] = json!(trace_ns);
                }
                let meta_val = if meta.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
                    meta
                } else {
                    json!(null)
                };
                json!([e.ts, e.text, e.is_tx, meta_val])
            });
            for (index, entry) in compact.enumerate() {
                if index > 0 {
                    pane_data_tags.push(',');
                }
                pane_data_tags.push_str(&serde_json::to_string(&entry)?.replace("</", "<\\/"));
            }
            pane_data_tags.push_str("]</script>\n");
        }

        // Build bootstrap script.
        let bootstrap_js = esc_script_text(&format!(
            "(function () {{\n\
             \"use strict\";\n\
             window.wsSend = function () {{}};\n\
             if (typeof rebuildLayout === \"function\") {{\n\
                 rebuildLayout();\n\
             }}\n\
             if (typeof hydratePanesFromJson === \"function\") {{\n\
                 hydratePanesFromJson();\n\
             }}\n\
             if (typeof window.__embedLogUpdateTimestampModeUi === \"function\") {{\n\
                 window.__embedLogUpdateTimestampModeUi();\n\
             }}\n\
             var _markers = {markers_json};\n\
             if (_markers.length) {{\n\
                 state.markers = {{}};\n\
                 _markers.forEach(function (m) {{\n\
                     if (!m.paneId) return;\n\
                     state.markers[m.paneId] = state.markers[m.paneId] || [];\n\
                     state.markers[m.paneId].push(m);\n\
                 }});\n\
                 if (typeof applyMarkers === \"function\") applyMarkers();\n\
                 if (typeof window.__embedLogOnMarkers === \"function\") window.__embedLogOnMarkers();\n\
             }}\n\
             }})();"
        ));

        // Read and strip frontend JS files.
        let js_files = [
            "profile.js",
            "keyboard.js",
            "renderPane.js",
            "renderToolbar.js",
            "pluginRuntime.js",
            "state.js",
            "windowSpace.js",
            "themes.js",
            "settings.js",
            "fontsize.js",
            "ansi.js",
            "levels.js",
            "search.js",
            "timeSync.js",
            "lines.js",
            "tabs.js",
            "tabcreate.js",
            "ui.js",
            "export.js",
            "postprocess.js",
            "selection.js",
            "tsparse.js",
            "import.js",
            "traceData.js",
            "traceConfig.js",
            "timeline.js",
            "measure.js",
            "tracePanels.js",
            "trace.js",
        ];
        let mut js_blocks = String::new();
        for &filename in &js_files {
            if filename == "state.js" {
                js_blocks.push_str(&plugin_script_tags(&self.plugin_scripts));
            }
            if let Some(src) = self.read_frontend_asset(filename) {
                let stripped = strip_module_syntax(&src);
                let escaped = esc_script_text(&stripped);
                js_blocks.push_str("<script>");
                js_blocks.push_str(&escaped);
                js_blocks.push_str("</script>\n");
            }
        }

        // Build pane HTML.
        let mut tab_contents = String::new();
        for (tab_idx, tab) in tabs.iter().enumerate() {
            let panes = tab.get("panes").and_then(|p| p.as_array());
            tab_contents.push_str(&format!(
                "    <div class=\"tab-content\" id=\"tab-content-{tab_idx}\">\n"
            ));
            if let Some(panes) = panes {
                for (i, pane_id_val) in panes.iter().enumerate() {
                    if let Some(pane_id) = pane_id_val.as_str() {
                        if i > 0 {
                            tab_contents.push_str("        <div class=\"splitter\"></div>\n");
                        }
                        let label = pane_labels_map
                            .get(pane_id)
                            .map(|s| s.as_str())
                            .unwrap_or(pane_id);
                        tab_contents.push_str(&pane_html(pane_id, label));
                        tab_contents.push('\n');
                    }
                }
            }
            tab_contents.push_str("    </div>\n");
        }

        let title = tabs
            .iter()
            .filter_map(|t| t.get("label").and_then(|l| l.as_str()))
            .collect::<Vec<_>>()
            .join(" + ");
        let safe_title = html_escape(&title);

        // Prepare trace tags before the report is written.
        if !self.max_trace_mb.is_finite() || self.max_trace_mb < 0.0 {
            anyhow::bail!("max-trace-mb must be a non-negative number");
        }
        let temp_dir = self
            .html_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        std::fs::create_dir_all(&temp_dir)?;
        let trace_export = match &self.trace_dir {
            Some(dir) if !is_snippet => TraceExport::prepare(dir, &temp_dir, self.max_trace_mb)?,
            _ => TraceExport::empty(),
        };

        // Assemble HTML directly into the temporary report so trace data streams without
        // holding its compressed size in memory.
        atomic_write_stream(&self.html_path, |out| {
            out.write_all(b"<!DOCTYPE html>\n")?;
            out.write_all(b"<html lang=\"en\" data-theme=\"whitesand\">\n")?;
            out.write_all(b"<head>\n")?;
            out.write_all(b"<meta charset=\"UTF-8\">\n")?;
            writeln!(out, "<title>embed-log — {safe_title}</title>")?;
            out.write_all(b"<style>")?;
            out.write_all(css.as_bytes())?;
            out.write_all(b"</style>\n")?;
            out.write_all(b"</head>\n")?;
            out.write_all(b"<body>\n\n")?;

            out.write_all(render_toolbar().as_bytes())?;
            out.write_all(b"\n\n")?;
            if let Some(note) = &snippet_note {
                writeln!(
                    out,
                    "<div id=\"snippet-note\" style=\"padding:4px 10px;font-size:12px\">{}</div>\n",
                    html_escape(note)
                )?;
            }

            out.write_all(b"<div id=\"download-raw-menu\">\n")?;
            out.write_all(b"    <div class=\"download-raw-head\">Download raw logs</div>\n")?;
            out.write_all(b"    <div class=\"download-raw-body\">\n")?;
            out.write_all("        <button id=\"btn-download-merged\" class=\"download-raw-opt\">Merged (.log) — all panes interleaved</button>\n".as_bytes())?;
            out.write_all("        <button id=\"btn-download-split\" class=\"download-raw-opt\">Per pane (.log files) — one file per source</button>\n".as_bytes())?;
            out.write_all(b"    </div>\n")?;
            out.write_all(b"</div>\n\n")?;

            out.write_all(b"<div id=\"tab-bar\"></div>\n\n")?;
            out.write_all(b"<div id=\"container\">\n")?;
            out.write_all(tab_contents.as_bytes())?;
            out.write_all(b"</div>\n\n")?;

            out.write_all(b"<script>")?;
            out.write_all(config_js.as_bytes())?;
            out.write_all(b"</script>\n")?;
            out.write_all(pane_data_tags.as_bytes())?;
            trace_export.write_tags(out)?;
            out.write_all(js_blocks.as_bytes())?;
            out.write_all(b"<script>")?;
            out.write_all(bootstrap_js.as_bytes())?;
            out.write_all(b"</script>\n")?;

            out.write_all(b"</body>\n")?;
            out.write_all(b"</html>\n")?;
            Ok(())
        })
        .with_context(|| format!("write session HTML {}", self.html_path.display()))?;
        info!("session HTML exported: {}", self.html_path.display());
        Ok(())
    }

    /// Drop records and markers outside the windows. Returns the note shown in the page.
    fn keep_windows(
        &self,
        log_data: &mut HashMap<String, Vec<LogEntry>>,
        markers: &mut Vec<serde_json::Value>,
    ) -> Result<String> {
        // Merge panes repeat records of their members, so they do not count.
        let is_merge = |name: &str| self.merges.iter().any(|merge| merge.name == name);
        let count = |data: &HashMap<String, Vec<LogEntry>>| -> usize {
            data.iter()
                .filter(|(name, _)| !is_merge(name))
                .map(|(_, entries)| entries.len())
                .sum()
        };
        let inside = |ms: i64| {
            self.windows
                .iter()
                .any(|(from, to)| (*from..=*to).contains(&ms))
        };
        let total = count(log_data);
        for entries in log_data.values_mut() {
            entries.retain(|entry| entry.abs_num.is_some_and(inside));
        }
        let kept = count(log_data);
        if kept == 0 {
            anyhow::bail!(
                "no records inside the requested windows ({total} records in the session)"
            );
        }
        markers.retain(|marker| {
            let pane = marker.get("paneId").and_then(|value| value.as_str());
            let line = marker.get("lineIdx").and_then(|value| value.as_u64());
            match pane.and_then(|pane| log_data.get(pane).filter(|_| !is_merge(pane))) {
                Some(entries) => {
                    line.is_some() && entries.iter().any(|entry| entry.line_idx == line)
                }
                // Rows of a merge pane have no line index of their own.
                None => marker
                    .get("numTs")
                    .and_then(|value| value.as_f64())
                    .is_some_and(|ms| inside(ms as i64)),
            }
        });
        Ok(format!(
            "Snippet: {kept} of {total} records, {} time window{}. Other records are left out.",
            self.windows.len(),
            if self.windows.len() == 1 { "" } else { "s" }
        ))
    }

    /// The tabs without timeline panes; a tab that held only timelines is dropped.
    fn tabs_without_timelines(&self) -> Vec<serde_json::Value> {
        let timelines: Vec<String> = self
            .trace_dir
            .as_ref()
            .and_then(|dir| std::fs::read_to_string(dir.join("manifest.json")).ok())
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|manifest| manifest.get("timelines")?.as_array().cloned())
            .into_iter()
            .flatten()
            .filter_map(|timeline| timeline.get("id")?.as_str().map(str::to_string))
            .collect();
        self.tabs
            .iter()
            .filter_map(|tab| {
                let mut tab = tab.clone();
                if let Some(panes) = tab.get_mut("panes").and_then(|panes| panes.as_array_mut()) {
                    panes.retain(|pane| {
                        !timelines
                            .iter()
                            .any(|id| Some(id.as_str()) == pane.as_str())
                    });
                    if panes.is_empty() {
                        return None;
                    }
                }
                Some(tab)
            })
            .collect()
    }

    /// Read a frontend asset from embedded assets or filesystem.
    fn read_frontend_asset(&self, filename: &str) -> Option<String> {
        // Try embedded assets first.
        if let Some(file) = FrontendAssets::get(filename) {
            return String::from_utf8(file.data.to_vec()).ok();
        }
        // Fall back to filesystem.
        let path = self.frontend_dir.join(filename);
        std::fs::read_to_string(&path).ok()
    }

    /// Read a binary frontend asset (e.g. a font file) from embedded assets or filesystem.
    fn read_frontend_asset_bytes(&self, filename: &str) -> Option<Vec<u8>> {
        if let Some(file) = FrontendAssets::get(filename) {
            return Some(file.data.to_vec());
        }
        let path = self.frontend_dir.join(filename);
        std::fs::read(&path).ok()
    }

    /// Replace `url('fonts/...')` references in the CSS with base64 data URIs.
    /// The exported HTML is a standalone file (often opened via `file://`), so
    /// relative font URLs and the CDN `@font-face` fallback both 404 — embedding
    /// the bytes directly is the only way the bundled font renders offline.
    fn inline_font_urls(&self, css: &str) -> String {
        use base64::Engine;
        font_url_re()
            .replace_all(css, |caps: &regex::Captures| {
                let rel_path = &caps[1];
                match self.read_frontend_asset_bytes(rel_path) {
                    Some(bytes) => {
                        let mime = mime_guess::from_path(rel_path).first_or_octet_stream();
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        format!("url(data:{mime};base64,{b64})")
                    }
                    None => caps[0].to_string(),
                }
            })
            .into_owned()
    }
}

fn font_url_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"url\('(fonts/[^']+)'\)"#).unwrap())
}

fn font_face_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"@font-face\s*\{[^}]*\}").unwrap())
}
fn import_single_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?m)^import\s+.*?['"].*?['"]\s*;?\r?\n?"#).unwrap())
}

fn import_multi_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?m)^import\s*\{[^}]*\}\s*from\s*['"].*?['"]\s*;?\s*"#).unwrap())
}

fn export_decl_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?m)^export\s+(async\s+)?(function|class|const|let|var)\b").unwrap()
    })
}

fn export_stmt_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?m)^export\s*\{[^}]*\}\s*(?:from\s*['"].*?['"])?\s*;?\r?\n?"#).unwrap()
    })
}

fn script_close_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)</script").unwrap())
}

// ── Helpers ──

fn strip_module_syntax(src: &str) -> String {
    let src = import_single_re().replace_all(src, "");
    let src = import_multi_re().replace_all(&src, "");
    let src = export_decl_re().replace_all(&src, "$1$2");
    let src = export_stmt_re().replace_all(&src, "");
    src.to_string()
}

fn esc_script_text(src: &str) -> String {
    script_close_re().replace_all(src, "<\\/script").to_string()
}

fn plugin_script_tags(plugin_scripts: &serde_json::Value) -> String {
    let mut tags = String::new();
    if let Some(scripts) = plugin_scripts.as_object() {
        for script in scripts.values() {
            if let Some(script_str) = script.as_str() {
                tags.push_str("<script>");
                tags.push_str(&esc_script_text(script_str));
                tags.push_str("</script>\n");
            }
        }
    }
    tags
}

fn pane_html(pane_id: &str, label: &str) -> String {
    let safe_label = html_escape(label);
    format!(
        "        <div class=\"pane\" id=\"pane-{pane_id}\">\n\
         \x20           <div class=\"pane-header\">\n\
         \x20               <span class=\"pane-name\">{safe_label}</span>\n\
         \x20               <span class=\"pane-stats\" data-pane-stats=\"{pane_id}\"></span>\n\n\
         \x20               <button class=\"pane-wrap-btn\" title=\"Toggle word wrap in this pane\">Wrap</button>\n\
         \x20               <button class=\"pane-download-btn\" title=\"Download raw .log for this pane\">Download</button>\n\
         \x20           </div>\n\
         \x20           <div class=\"filter-bar\">\n\
         \x20               <input class=\"filter-input\" data-pane=\"{pane_id}\" placeholder=\"Filter (regex)…\">\n\
         \x20           </div>\n\
         \x20           <div class=\"pane-body\">\n\
         \x20               <div class=\"log-area\" id=\"log-{pane_id}\"><div class=\"log-spacer\"><div class=\"log-window\"></div></div></div>\n\
         \x20               <button class=\"jump-btn\" id=\"jump-{pane_id}\">jump to bottom</button>\n\
         \x20           </div>\n\
         \x20           <div class=\"input-row\" style=\"display:none\">\n\
         \x20               <input class=\"serial-input\" id=\"input-{pane_id}\" autocomplete=\"off\">\n\
         \x20               <button class=\"send-btn\" data-pane=\"{pane_id}\">Send</button>\n\
         \x20           </div>\n\
         \x20       </div>"
    )
}

fn render_toolbar() -> String {
    [
        "<div id=\"toolbar\">",
        "    <div class=\"toolbar-group toolbar-left\">",
        "        <span class=\"app-name\">embed-log</span>",
        "        <button id=\"btn-unwrap\" title=\"Show every pane of multi-pane tabs as a separate tab\" aria-pressed=\"false\">Split tabs</button>",
        "        <button id=\"btn-timestamp-mode\" title=\"Switch timestamps\">Absolute</button>",
        "        <div class=\"sep\"></div>",
        "        <button id=\"btn-theme\" title=\"Toggle light / dark theme\">&#x1F319;</button>",
        "    </div>",
        "    <div class=\"toolbar-group toolbar-right\">",
        "        <button id=\"btn-jump-all\" class=\"btn-live\" title=\"Jump every pane to its latest line and keep tab switches live (Shift+L)\">Live</button>",
        "        <div id=\"toolbar-stats\" class=\"toolbar-stats\"></div>",
        "        <div id=\"marker-nav\" class=\"marker-nav\" style=\"display:none\">",
        "            <button id=\"marker-nav-prev\" title=\"Previous marker\">&#x25C0;</button>",
        "            <span id=\"marker-nav-idx\">1</span>/<span id=\"marker-nav-total\">0</span>",
        "            <button id=\"marker-nav-next\" title=\"Next marker\">&#x25B6;</button>",
        "        </div>",
        "    </div>",
        "</div>",
    ]
    .join("\n")
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn atomic_write_stream<F>(path: &Path, write: F) -> Result<()>
where
    F: FnOnce(&mut BufWriter<File>) -> Result<()>,
{
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("session.html");
    let nonce = EXPORT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));

    let result = (|| -> Result<()> {
        let temp = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp_path)
            .with_context(|| format!("create temporary export {}", temp_path.display()))?;
        let mut writer = BufWriter::new(temp);
        write(&mut writer)?;
        writer.flush()?;
        let temp = writer.into_inner().map_err(|error| error.into_error())?;
        temp.sync_all()?;
        drop(temp);
        std::fs::rename(&temp_path, path).with_context(|| {
            format!(
                "publish temporary export {} as {}",
                temp_path.display(),
                path.display()
            )
        })?;
        if let Ok(parent_file) = File::open(parent) {
            let _ = parent_file.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_module_removes_imports() {
        let src = "import { foo } from './foo.js';\nexport function bar() {}\nconst x = 1;";
        let stripped = strip_module_syntax(src);
        assert!(!stripped.contains("import"));
        assert!(stripped.contains("function bar"));
        assert!(!stripped.contains("export"));
    }

    #[test]
    fn esc_script_replaces_close_tag() {
        let src = "var x = '</script>';";
        let escaped = esc_script_text(src);
        assert!(escaped.contains("<\\/script"));
        assert!(!escaped.contains("</script>"));
    }

    #[test]
    fn incomplete_trailing_jsonl_record_is_not_published() {
        let dir = std::env::temp_dir().join(format!(
            "embed-log-export-tail-{}-{}",
            std::process::id(),
            EXPORT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let combined = dir.join("combined.jsonl");
        std::fs::write(
            &combined,
            "{\"sequence\":1,\"source_id\":\"DUT\",\"message\":\"COMMITTED_LINE_7a1\"}\n{\"sequence\":2,\"source_id\":\"DUT\",\"message\":\"UNCOMMITTED_TAIL_9f2",
        )
        .unwrap();
        OpenOptions::new()
            .append(true)
            .open(&combined)
            .unwrap()
            .write_all(&[0xff])
            .unwrap();
        let html_path = dir.join("session.html");
        SessionExporter::new(
            html_path.clone(),
            HashMap::new(),
            vec![json!({"label":"Main","panes":["DUT"]})],
            HashMap::new(),
            PathBuf::from("frontend"),
            "absolute".to_string(),
            None,
        )
        .with_combined_file(combined)
        .export()
        .unwrap();
        let html = std::fs::read_to_string(html_path).unwrap();
        assert!(html.contains("COMMITTED_LINE_7a1"));
        assert!(!html.contains("UNCOMMITTED_TAIL_9f2"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn export_keeps_record_levels_and_embeds_level_definitions() {
        let dir = std::env::temp_dir().join(format!(
            "embed-log-export-levels-{}-{}",
            std::process::id(),
            EXPORT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let combined = dir.join("combined.jsonl");
        std::fs::write(
            &combined,
            format!(
                "{}\n{}\n",
                json!({"sequence":1,"source_id":"DUT","message":"<dbg> a","level":"dbg"}),
                json!({"sequence":2,"source_id":"DUT","message":"shell"})
            ),
        )
        .unwrap();
        let html_path = dir.join("session.html");
        let levels = json!({"DUT": crate::levels::profile_summary(&crate::levels::builtin_zephyr_profile())});
        SessionExporter::new(
            html_path.clone(),
            HashMap::new(),
            vec![json!({"label":"Main","panes":["DUT","ALL"]})],
            HashMap::new(),
            PathBuf::from("frontend"),
            "absolute".to_string(),
            None,
        )
        .with_combined_file(combined)
        .with_merges(json!([{"name":"ALL","of":["DUT"]}]))
        .with_source_levels(levels.clone())
        .export()
        .unwrap();
        let html = std::fs::read_to_string(html_path).unwrap();
        assert!(html.contains(&format!("window.__embedLogSourceLevels = {levels};")));
        let data =
            Regex::new(r#"<script type="application/json" data-pane="(DUT|ALL)">(.*?)</script>"#)
                .unwrap();
        for capture in data.captures_iter(&html) {
            let rows: serde_json::Value = serde_json::from_str(&capture[2]).unwrap();
            assert_eq!(rows[0][3]["level"], "dbg", "{}", &capture[1]);
            assert!(rows[1][3].get("level").is_none());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn canonical_export_skips_source_logs_and_preserves_compact_merge_data() {
        let dir = std::env::temp_dir().join(format!(
            "embed-log-export-canonical-{}-{}",
            std::process::id(),
            EXPORT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("DUT.log");
        std::fs::write(&source, [0xff]).unwrap();
        let combined = dir.join("combined.jsonl");
        let message = "CANONICAL_ONLY </script><img src=x>\nnext line";
        std::fs::write(
            &combined,
            format!(
                "{}\n",
                json!({"sequence":1,"source_id":"DUT","message":message})
            ),
        )
        .unwrap();
        let html_path = dir.join("session.html");
        SessionExporter::new(
            html_path.clone(),
            HashMap::from([("DUT".to_string(), source.display().to_string())]),
            vec![json!({"label":"Main","panes":["DUT","ALL","EMPTY"]})],
            HashMap::from([("DUT".to_string(), "Device".to_string())]),
            PathBuf::from("frontend"),
            "absolute".to_string(),
            None,
        )
        .with_combined_file(combined)
        .with_merges(json!([{"name":"ALL","of":["DUT"]}]))
        .export()
        .unwrap();
        let html = std::fs::read_to_string(html_path).unwrap();
        let data = Regex::new(
            r#"<script type="application/json" data-pane="(DUT|ALL|EMPTY)">(.*?)</script>"#,
        )
        .unwrap();
        let panes: HashMap<_, serde_json::Value> = data
            .captures_iter(&html)
            .map(|capture| {
                (
                    capture[1].to_string(),
                    serde_json::from_str(&capture[2]).unwrap(),
                )
            })
            .collect();
        assert_eq!(panes["DUT"][0][1], message);
        assert_eq!(panes["ALL"][0][1], format!("Device: {message}"));
        assert_eq!(panes["ALL"][0][3]["sourceId"], "DUT");
        assert_eq!(panes["ALL"][0][3]["sequence"], 1);
        assert_eq!(panes["EMPTY"], json!([]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn malformed_complete_jsonl_keeps_previous_html() {
        let dir = std::env::temp_dir().join(format!(
            "embed-log-export-invalid-{}-{}",
            std::process::id(),
            EXPORT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let combined = dir.join("combined.jsonl");
        std::fs::write(&combined, "{not-json}\n").unwrap();
        let html_path = dir.join("session.html");
        std::fs::write(&html_path, "previous complete report").unwrap();
        let result = SessionExporter::new(
            html_path.clone(),
            HashMap::new(),
            vec![],
            HashMap::new(),
            PathBuf::from("frontend"),
            "absolute".to_string(),
            None,
        )
        .with_combined_file(combined)
        .export();
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(html_path).unwrap(),
            "previous complete report"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inline_font_urls_embeds_bundled_font_as_data_uri() {
        let exporter = SessionExporter::new(
            PathBuf::from("/tmp/unused.html"),
            HashMap::new(),
            vec![],
            HashMap::new(),
            PathBuf::from("frontend"), // relative to crates/embed-log-core, matches rust-embed folder
            "absolute".to_string(),
            None,
        );
        let css = "@font-face { src: url('fonts/JetBrainsMono-Regular.woff2'); }";
        let out = exporter.inline_font_urls(css);
        assert!(!out.contains("fonts/JetBrainsMono-Regular.woff2"));
        assert!(out.contains("url(data:font/"));
        assert!(out.contains(";base64,"));
    }
}
