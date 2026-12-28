use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, AtomicUsize},
    Arc, Mutex, RwLock,
};

use anyhow::{Context, Result};
use chrono::Local;
use serde_json::json;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::config::AppConfig;
use crate::instrument::{InstrumentRuntime, RuntimeConfig};
use crate::models::LogEntry;
use crate::naming::slugify;
use crate::net::control_ws::SourceInfo;
use crate::net::live::{LiveEvent, LiveMessage};
use crate::net::ws_server::{
    start_server, ExportCallback, RotateCallback, RuntimeStats, SerialHandle, ServerState,
};
use crate::session::manager::atomic_write_file;
use crate::session::{SessionExporter, SessionManager};
use crate::sources::{FileSource, LogSource, TcpSource, TxCommand, UartSource, UdpSource};
use crate::trace_api::TraceHub;
use crate::trace_live::{TraceManager, TraceSpec};

use super::writer::{SourceSpec, Writer, WriterShared, REPLAY_BUFFER_SIZE};

/// Resolves on Ctrl-C, or on SIGTERM where the platform has it (`kill`, systemd, containers).
async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

/// The main server orchestrator.
pub struct LogServer {
    config: AppConfig,
    frontend_dir: PathBuf,
    logs_root: PathBuf,
    config_path: Option<PathBuf>,
    export_on_shutdown: bool,
}

/// Resolved source information for the runtime.
struct ResolvedSource {
    name: String,
    source: Box<dyn LogSource>,
    label: String,
    source_type: String,
    shutdown: Option<Arc<InstrumentRuntime>>,
}

/// The tabs and the virtual merges of one run: what the config file lists, plus the one tab and
/// the one merge each sniffed port of the switch brings along (design 3.4).
///
/// Kept as one pair because everything reads them together: a tab that names a merge no one
/// defines shows an empty pane, and a merge no tab names is never shown at all.
struct UiLayout {
    tabs: Vec<crate::config::TabConfig>,
    merges: Vec<crate::config::MergeConfig>,
}

impl UiLayout {
    /// The layout of `config` with `sniff`'s per-port tabs and merges appended.
    ///
    /// A config that lays its own tabs out keeps exactly that layout: the generated tab is there
    /// for the config that asked for a switch and left the layout to embed-log, so a recorded port
    /// is never a recording nobody can open.
    fn for_run(config: &AppConfig, sniff: &crate::serial::sniff::SniffPlan) -> Self {
        Self {
            tabs: config
                .tabs
                .iter()
                .chain(sniff.tabs.iter())
                .cloned()
                .collect(),
            merges: config
                .merges
                .iter()
                .chain(sniff.merges.iter())
                .cloned()
                .collect(),
        }
    }
}

/// Loaded plugin data for the config message.
#[derive(Clone)]
struct LoadedPlugins {
    /// Optional custom plugin definitions sent to legacy config-v1 clients.
    definitions: serde_json::Value,
    /// Pane-plugin mappings: `{ "DUT_UART": [{ "name": "custom-line" }] }`
    pane_plugins: serde_json::Value,
    /// Custom plugin JS source code: `{ "custom-line": "..." }`
    scripts: serde_json::Value,
}

/// Stop the switch of the run: the reader threads leave the ports, every endpoint closes and the
/// symlinks of the virtual ports go with them (design 3.2), so no station is left holding a path
/// that leads to a dead pty. Closing a port joins its opener thread, so it goes to a blocking one.
#[cfg(unix)]
async fn stop_serial(serial: &SerialHandle) {
    let Some(switch) = serial.as_ref() else {
        return;
    };
    let switch = Arc::clone(switch);
    if tokio::task::spawn_blocking(move || switch.stop())
        .await
        .is_err()
    {
        warn!("[serial] the switch did not finish stopping");
    }
    info!("[serial] switch stopped");
}

/// There was no switch to own the ports, so there is nothing to hand back.
#[cfg(not(unix))]
async fn stop_serial(_serial: &SerialHandle) {}

/// Start the sniffer that records the traffic of the ports the run owns (design 3.4).
///
/// One subscription for the whole run and one thread: the switch hands every subscriber its own
/// bounded queue, and each record goes to the writer task of its own `<PORT>.rx` / `<PORT>.tx`, so
/// a port that floods costs its own records (`sniff_dropped`) and not the route beside it. The
/// clone of each writer queue is taken here, while the writers exist and before the map of queues
/// moves into [`ServerState`].
///
/// A run that owns no switch, or owns ports nobody asked to record, gets no thread at all.
#[cfg(unix)]
fn start_sniffer(
    serial: &SerialHandle,
    sniff: &crate::serial::sniff::SniffPlan,
    source_txs: &HashMap<String, mpsc::Sender<LogEntry>>,
) -> Option<crate::serial::sniff::Sniffer> {
    let switch = serial.as_ref()?;
    if sniff.is_empty() {
        return None;
    }
    let sinks: HashMap<String, mpsc::Sender<LogEntry>> = sniff
        .sources
        .iter()
        .filter_map(|src| {
            source_txs
                .get(&src.name)
                .map(|tx| (src.name.clone(), tx.clone()))
        })
        .collect();
    match crate::serial::sniff::Sniffer::start(switch, sniff, sinks) {
        Ok(sniffer) => Some(sniffer),
        // The bench keeps working without its recording; the reason is in the log, and the
        // sources are still there, empty, so the session says what was not captured.
        Err(e) => {
            error!("[serial] cannot sniff the ports: {e}; the routes still forward");
            None
        }
    }
}

/// No switch, no taps, nothing to sniff.
#[cfg(not(unix))]
fn start_sniffer(
    _serial: &SerialHandle,
    _sniff: &crate::serial::sniff::SniffPlan,
    _source_txs: &HashMap<String, mpsc::Sender<LogEntry>>,
) -> Option<()> {
    None
}

/// Stop the sniffer and wait for its thread, so the queues of the run lose their last sniff
/// sender before the session is closed. It joins, so it goes to the blocking pool.
#[cfg(unix)]
async fn stop_sniffer(sniffer: Option<crate::serial::sniff::Sniffer>) {
    let Some(sniffer) = sniffer else { return };
    if tokio::task::spawn_blocking(move || sniffer.stop())
        .await
        .is_err()
    {
        warn!("[serial] the sniffer did not finish stopping");
    }
}

/// There was no sniffer.
#[cfg(not(unix))]
async fn stop_sniffer(_sniffer: Option<()>) {}

/// Hand the bench back at the end of a run: the tunnels off first, then the switch that owns the
/// ports.
///
/// Both close calls join threads, so both go to the blocking pool. Neither is left to the `Drop`
/// of the last handle: a run that ends in an error would otherwise drop the switch whenever the
/// HTTP task happens to release its state, and the station links of the virtual ports would be
/// removed by whoever held the last clone.
async fn hand_back_bench(tunnels: &Arc<crate::tunnel::TunnelManager>, serial: &SerialHandle) {
    let manager = Arc::clone(tunnels);
    if tokio::task::spawn_blocking(move || manager.disable_all())
        .await
        .is_err()
    {
        warn!("[tunnel] the tunnels did not finish switching off");
    }
    stop_serial(serial).await;
}

impl LogServer {
    pub fn new(config: AppConfig, frontend_dir: PathBuf, logs_root: PathBuf) -> Self {
        Self {
            config,
            frontend_dir,
            logs_root,
            config_path: None,
            export_on_shutdown: true,
        }
    }

    /// Set the config file path — enables resolving relative plugin paths.
    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        self.config_path = Some(path);
        self
    }

    /// Control whether a clean process shutdown automatically exports HTML.
    pub fn with_shutdown_export(mut self, enabled: bool) -> Self {
        self.export_on_shutdown = enabled;
        self
    }

    /// Run the server until the process is interrupted.
    pub async fn run(&self) -> Result<()> {
        // ── 0. Own the serial ports for the whole run ──
        // First, before a session directory exists and a log source reads anything: a config whose
        // virtual port cannot be published is refused here and leaves nothing half-made behind.
        let (serial, tunnels) = self.start_serial()?;

        // ── 1. Create session directory ──
        let session_id =
            make_session_id_for_root(&self.logs_root, self.config.server.job_id.as_deref())?;
        let session_dir = self.logs_root.join(&session_id);
        std::fs::create_dir_all(&session_dir)
            .with_context(|| format!("create session dir {}", session_dir.display()))?;
        info!("session: {session_id}  dir: {}", session_dir.display());

        // ── 2. Resolve sources ──
        let sources = self.resolve_sources()?;
        let instrument_runtimes: Vec<Arc<InstrumentRuntime>> = sources
            .iter()
            .filter_map(|source| source.shutdown.clone())
            .collect();
        let instruments: Arc<HashMap<String, Arc<InstrumentRuntime>>> = Arc::new(
            sources
                .iter()
                .filter_map(|source| {
                    source
                        .shutdown
                        .clone()
                        .map(|runtime| (source.name.clone(), runtime))
                })
                .collect(),
        );
        for runtime in &instrument_runtimes {
            runtime.set_session_dir(session_dir.clone());
        }
        let recordings: Vec<serde_json::Value> = instrument_runtimes
            .iter()
            .map(|runtime| runtime.manifest_entry())
            .collect();

        let mut trace_specs = Vec::new();
        for src_cfg in &self.config.sources {
            if src_cfg.parser.parser_type == "zephyr-trace" {
                let path = src_cfg.parser.metadata.as_ref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "sources.{}.parser.metadata is required for zephyr-trace",
                        src_cfg.name
                    )
                })?;
                let metadata_bytes = std::fs::read(path)
                    .with_context(|| format!("read metadata snapshot {path}"))?;
                trace_specs.push(TraceSpec {
                    source: src_cfg.name.clone(),
                    metadata_bytes,
                    link: src_cfg
                        .parser
                        .link
                        .clone()
                        .unwrap_or_else(|| "stream".to_string()),
                });
            }
        }
        let trace_manager = if trace_specs.is_empty() {
            None
        } else {
            Some(TraceManager::new(&session_dir, trace_specs)?)
        };
        let trace_entries = trace_manager
            .as_ref()
            .map(TraceManager::manifest_entries)
            .unwrap_or_default();

        // ── 2b. The sniff sources of the ports this run owns ──
        // A physical port of `serial:` whose `sniff.parser` is not `off` is recorded as `<PORT>.rx`
        // and `<PORT>.tx`, plus the merge `<PORT>` of the two (design 3.4). They are registered
        // below exactly like a source and a merge of the config file — labels, kinds, writability,
        // line counters, log files, writer tasks, manifest, tabs, export — so nothing downstream
        // has to know that the bytes come off the switch instead of a device of their own.
        let sniff = crate::serial::sniff::sniff_plan(&self.config);
        let layout = UiLayout::for_run(&self.config, &sniff);
        let tabs = &layout.tabs;
        let merges = &layout.merges;

        // ── 3. Build labels, kinds, and source_files ──
        let mut pane_labels: HashMap<String, String> = HashMap::new();
        let mut pane_kinds: HashMap<String, String> = HashMap::new();
        let mut source_files: HashMap<String, String> = HashMap::new();

        for src in &sources {
            pane_labels.insert(src.name.clone(), src.label.clone());
            pane_kinds.insert(src.name.clone(), src.source_type.clone());
        }
        for src in &sniff.sources {
            pane_labels.insert(src.name.clone(), src.label.clone());
            pane_kinds.insert(
                src.name.clone(),
                crate::serial::sniff::SNIFF_KIND.to_string(),
            );
        }
        for merge in merges {
            pane_labels.insert(merge.name.clone(), merge_label(merge));
            pane_kinds.insert(merge.name.clone(), "merge".to_string());
        }

        // ── 3b. Load command suggestions from companion YAML ──
        let mut source_writability: HashMap<String, bool> = sources
            .iter()
            .map(|src| (src.name.clone(), src.source.writable()))
            .collect();
        for src in &sniff.sources {
            // Recorded bytes: nothing can be written into the record of what a device said.
            source_writability.insert(src.name.clone(), false);
        }
        for merge in merges {
            source_writability.insert(merge.name.clone(), false);
        }
        let pane_commands = crate::config::load_command_suggestions(
            self.config_path.as_deref(),
            &source_writability,
        );

        // Temporary watches are process-local and independent of persisted sessions.
        let watches = Arc::new(RwLock::new(HashMap::new()));
        let watch_counter = Arc::new(AtomicU64::new(1));

        // Build source metadata for the control API.
        let mut source_metadata: HashMap<String, SourceInfo> = sources
            .iter()
            .map(|src| {
                let info = SourceInfo {
                    source_type: src.source_type.clone(),
                    label: src.label.clone(),
                    writable: src.source.writable(),
                };
                (src.name.clone(), info)
            })
            .collect();
        for src in &sniff.sources {
            source_metadata.insert(
                src.name.clone(),
                SourceInfo {
                    source_type: crate::serial::sniff::SNIFF_KIND.to_string(),
                    label: src.label.clone(),
                    writable: false,
                },
            );
        }
        for merge in merges {
            source_metadata.insert(
                merge.name.clone(),
                SourceInfo {
                    source_type: "merge".to_string(),
                    label: merge_label(merge),
                    writable: false,
                },
            );
        }

        // Build per-source line counters for stable line_idx.
        let line_counters: HashMap<String, Arc<AtomicU64>> = sources
            .iter()
            .map(|src| (src.name.clone(), Arc::new(AtomicU64::new(0))))
            .chain(
                sniff
                    .sources
                    .iter()
                    .map(|src| (src.name.clone(), Arc::new(AtomicU64::new(0)))),
            )
            .collect();
        // ── 4. Compute log file paths ──
        let tab_label = tabs.first().map(|t| t.label.as_str()).unwrap_or("session");
        let mut log_paths: HashMap<String, PathBuf> = HashMap::new();
        for src in sources
            .iter()
            .map(|s| s.name.as_str())
            .chain(sniff.sources.iter().map(|s| s.name.as_str()))
        {
            let log_name = format!(
                "{}__{}__{}.log",
                slugify(tab_label),
                slugify(src),
                slugify(&session_id),
            );
            let log_path = session_dir.join(&log_name);
            source_files.insert(src.to_string(), log_path.display().to_string());
            log_paths.insert(src.to_string(), log_path);
        }
        let combined_path = session_dir.join("combined.jsonl");

        // ── 5. Load frontend plugins ──
        let plugins = self.load_plugins();

        // ── 6. Create SessionManager and write manifest ──
        let started_at = Local::now().to_rfc3339();
        let tabs_json: Vec<serde_json::Value> = tabs
            .iter()
            .map(|tab| {
                let panes: Vec<String> = tab
                    .panes
                    .iter()
                    .map(|p| p.source_name().to_string())
                    .collect();
                json!({ "label": tab.label, "panes": panes, "rows": tab_rows_json(tab) })
            })
            .collect();
        let timelines_json =
            serde_json::to_value(&self.config.timelines).unwrap_or_else(|_| json!([]));

        let session_mgr = SessionManager::new(
            &session_id,
            session_dir.clone(),
            &tabs_json,
            source_files.clone(),
            combined_path.display().to_string(),
            pane_labels.clone(),
            pane_kinds.clone(),
            pane_commands.clone(),
            plugins.definitions.clone(),
            plugins.pane_plugins.clone(),
            plugins.scripts.clone(),
            &started_at,
            &self.config.server.app_name,
            None,
            self.config.server.job_id.clone(),
            self.config.server.timestamp_mode.to_string(),
            None,
            serde_json::to_value(merges).unwrap_or_else(|_| json!([])),
        )
        .with_source_levels(crate::levels::source_levels_json(&self.config))
        .with_timelines(timelines_json.clone())
        .with_traces(trace_entries)
        .with_recordings(recordings);
        session_mgr.write_manifest()?;
        let markers = session_mgr.markers().load();
        let session_mgr = Arc::new(Mutex::new(session_mgr));
        let trace_manager = trace_manager.map(|manager| Arc::new(Mutex::new(manager)));

        // ── 8. Create broadcast channel ──
        let (broadcast_tx, _rx) = broadcast::channel::<LiveMessage>(4096);
        let trace_hub = Arc::new(TraceHub::new(broadcast_tx.clone()));
        if let Some(manager) = &trace_manager {
            manager.lock().unwrap().attach_hub(trace_hub.clone());
        }
        crate::instrument::spawn_instrument_updates(
            broadcast_tx.clone(),
            instruments.clone(),
            Some(session_mgr.clone()),
        );
        let replay = Arc::new(Mutex::new(VecDeque::with_capacity(REPLAY_BUFFER_SIZE)));
        let stats = Arc::new(RuntimeStats::new(
            sources
                .iter()
                .map(|src| src.name.clone())
                .chain(sniff.sources.iter().map(|src| src.name.clone())),
            self.config.server.queue_size,
        ));
        let mut source_txs: HashMap<String, mpsc::Sender<LogEntry>> = HashMap::new();
        let mut source_tx_senders: HashMap<String, mpsc::Sender<TxCommand>> = HashMap::new();
        let mut dictionaries = HashMap::new();

        let mut join_handles: Vec<JoinHandle<()>> = Vec::new();

        // ── 9. Start sources and the session writer ──
        let mut writer_sources = Vec::new();
        for mut src in sources {
            let (entry_tx, entry_rx) = mpsc::channel::<LogEntry>(self.config.server.queue_size);
            source_txs.insert(src.name.clone(), entry_tx.clone());

            // If this source is writable (e.g., UART), create a TX command channel
            // so the frontend/SDK can write bytes to it.
            if src.source.writable() {
                let (tx_sender, tx_receiver) = mpsc::channel::<TxCommand>(32);
                source_tx_senders.insert(src.name.clone(), tx_sender);
                src.source.set_tx_receiver(tx_receiver);
            }

            if !self.config.server.control_api
                && src
                    .source
                    .parser_config()
                    .is_some_and(|config| config.watch)
            {
                warn!(
                    "[{}] parser.watch needs server.control_api; the dictionary will not reload automatically",
                    src.name
                );
            }
            // Following the firmware (parser.identity) is local: the receive path matches the identity
            // line whether or not the control API is on. The API only adds remote control.
            let control_api = self.config.server.control_api;
            if control_api
                || src
                    .source
                    .parser_config()
                    .is_some_and(|c| c.identity.is_some())
            {
                if let Some(config) = src.source.parser_config().cloned() {
                    let config = &config;
                    match crate::sources::dictionary::DictionaryControl::new(
                        &src.name,
                        config,
                        session_mgr.clone(),
                    ) {
                        Ok((control, runtime)) => {
                            src.source.set_dictionary_runtime(runtime);
                            // Runtime control is UART-only: other sources drop the runtime,
                            // and must not offer Reload or a selector that cannot work.
                            if !control.is_closed() {
                                if control_api && config.watch {
                                    tokio::spawn(control.clone().watch_active_file());
                                }
                                if config.database_folder.is_some() {
                                    tokio::spawn(control.clone().rescan_folder_loop());
                                }
                                if control_api {
                                    dictionaries.insert(src.name.clone(), control);
                                } else {
                                    info!(
                                        "[{}] parser.identity is active without server.control_api: the dictionary follows the firmware, but cannot be selected or inspected remotely",
                                        src.name
                                    );
                                }
                            }
                        }
                        Err(e) => warn!(
                            "[{}] runtime dictionary control unavailable (database {:?}): {e}; continuing with configured parser",
                            src.name, config.database
                        ),
                    }
                }
            }

            if let Some(manager) = &trace_manager {
                if manager.lock().unwrap().has_source(&src.name) {
                    src.source.set_trace_manager(Arc::clone(manager));
                }
            }

            // Spawn the physical source reader directly into its sole writer.
            let reader_name = src.name.clone();
            let reader_entry_tx = entry_tx.clone();
            let reader_handle = tokio::spawn(async move {
                if let Err(e) = src.source.run(reader_entry_tx).await {
                    error!("[{reader_name}] source error: {e}");
                }
            });
            join_handles.push(reader_handle);

            writer_sources.push(SourceSpec {
                log_path: log_paths[&src.name].clone(),
                entries: entry_rx,
                stats: stats.source(&src.name),
                line_counter: line_counters[&src.name].clone(),
                level_detector: self.level_detector_for(&src.name),
                name: src.name,
            });
        }

        // ── 9b. The sniff sources ──
        // A sniffed port has no `LogSource` of its own: what it records is the traffic the switch
        // already saw (design 3.3). It feeds the session writer through a queue like every other
        // source, so the record path, `subscribe` and `log.inject` are the ones config sources use.
        for src in &sniff.sources {
            let (entry_tx, entry_rx) = mpsc::channel::<LogEntry>(self.config.server.queue_size);
            source_txs.insert(src.name.clone(), entry_tx);
            writer_sources.push(SourceSpec {
                name: src.name.clone(),
                log_path: log_paths[&src.name].clone(),
                entries: entry_rx,
                stats: stats.source(&src.name),
                line_counter: line_counters[&src.name].clone(),
                // Levels are a property of a device's console text; a wire frame has none, and a
                // guessed one would colour a CoAP line by accident.
                level_detector: None,
            });
        }

        let writer = Writer::new(
            WriterShared {
                broadcast_tx: broadcast_tx.clone(),
                replay: replay.clone(),
                session_manager: session_mgr.clone(),
                watches: watches.clone(),
                ts_mode: self.config.server.timestamp_mode,
            },
            writer_sources,
        );
        let (writer, writer_task) = writer.spawn();
        join_handles.push(writer_task);

        // ── 9c. The sniffer of the switch's taps ──
        // The writer above owns the record path; what it lacks is the bytes, and the switch has
        // them: every chunk it reads from or writes to a physical port is tapped for this thread.
        let sniffer = start_sniffer(&serial, &sniff, &source_txs);

        // ── 10. Build config message ──
        let session_info = session_mgr.lock().unwrap().build_session_info();
        let config_msg = self.build_config_message(
            &pane_labels,
            &pane_kinds,
            &plugins,
            session_info,
            markers,
            &layout,
        );
        let shared_config_msg = Arc::new(Mutex::new(config_msg.to_string()));

        // ── 11. Create export callback ──
        let export_ctx = ExportContext {
            tabs: tabs_json.clone(),
            labels: pane_labels.clone(),
            frontend: self.frontend_dir.clone(),
            ts_mode: self.config.server.timestamp_mode.to_string(),
            plugins: plugins.clone(),
            session_mgr: session_mgr.clone(),
            merges: serde_json::to_value(merges).unwrap_or_else(|_| json!([])),
            source_levels: crate::levels::source_levels_json(&self.config),
        };
        let on_export: ExportCallback = Arc::new(move || export_session(&export_ctx));

        // ── 11b. Create rotation callback ──
        let rotation_ctx = RotationContext {
            logs_root: self.logs_root.clone(),
            tab_label: tab_label.to_string(),
            session_mgr: session_mgr.clone(),
            replay: replay.clone(),
            broadcast_tx: broadcast_tx.clone(),
            frontend: self.frontend_dir.clone(),
            tabs: tabs_json.clone(),
            pane_labels: pane_labels.clone(),
            pane_kinds: pane_kinds.clone(),
            pane_commands: pane_commands.clone(),
            plugins: plugins.clone(),
            app_name: self.config.server.app_name.clone(),
            job_id: self.config.server.job_id.clone(),
            timestamp_mode: self.config.server.timestamp_mode.to_string(),
            config_msg: shared_config_msg.clone(),
            runtime_config: runtime_config_summary(&self.config, &self.logs_root),
            source_levels: crate::levels::source_levels_json(&self.config),
            default_light_theme: self.config.server.default_light_theme.clone(),
            default_dark_theme: self.config.server.default_dark_theme.clone(),
            export_on_rotate: self.export_on_shutdown,
            merges: serde_json::to_value(merges).unwrap_or_else(|_| json!([])),
            timelines: timelines_json,
            trace_manager: trace_manager.clone(),
            instrument_runtimes: instrument_runtimes.clone(),
        };
        let rotation_ctx = Arc::new(rotation_ctx);
        let on_rotate: RotateCallback = Arc::new(move |title| {
            let ctx = rotation_ctx.clone();
            let writer = writer.clone();
            Box::pin(async move {
                writer
                    .exec(move |writer| rotate_session(&ctx, title, writer))
                    .await?
            })
        });
        let shutdown_export = on_export.clone();
        let shutdown_txs = source_txs.clone();

        // ── 11b. Switch on the tunnels the config asks for (their routes are on the run switch) ──
        for name in tunnels.enabled_at_start() {
            let manager = tunnels.clone();
            let result =
                tokio::task::spawn_blocking(move || manager.enable(&name).map(|s| (name, s)))
                    .await?;
            match result {
                Ok((name, status)) => info!("tunnel {name} on: {} <-> {}", status.a, status.b),
                // Keep serving: `embed-log tunnel status` shows the error, `tunnel on` retries.
                Err(e) => warn!("tunnel could not be switched on at start: {e}"),
            }
        }

        // ── 12. Start HTTP + WS server ──
        let state = ServerState {
            config_msg: shared_config_msg,
            broadcast_tx: broadcast_tx.clone(),
            trace_hub: trace_hub.clone(),
            trace_manager: trace_manager.clone(),
            replay: replay.clone(),
            on_export: Some(on_export.clone()),
            on_rotate: Some(on_rotate),
            session_manager: Some(session_mgr.clone()),
            logs_root: self.logs_root.clone(),
            ws_client_count: Arc::new(AtomicUsize::new(0)),
            stats: stats.clone(),
            source_txs: Arc::new(source_txs),
            source_tx_senders: Arc::new(source_tx_senders),
            dictionaries: Arc::new(dictionaries),
            instruments: instruments.clone(),
            source_metadata: Arc::new(source_metadata),
            line_counters: Arc::new(line_counters),
            watches,
            watch_counter,
            virtual_sources: Arc::new(
                merges
                    .iter()
                    .map(|merge| (merge.name.clone(), merge.of.clone()))
                    .collect(),
            ),
            control_api: self.config.server.control_api,
            tunnels: tunnels.clone(),
            serial: serial.clone(),
        };

        let host = self.config.server.host.clone();
        let port = self.config.server.ws_port;
        let frontend_dir = self.frontend_dir.clone();

        let mut server_handle =
            tokio::spawn(async move { start_server(&host, port, Some(frontend_dir), state).await });

        // ── 13. Wait for shutdown or propagate an HTTP bind/server failure. ──
        let failure = tokio::select! {
            signal = shutdown_signal() => signal.context("wait for the shutdown signal").err(),
            result = &mut server_handle => Some(match result {
                Ok(Ok(())) => anyhow::anyhow!("HTTP/WebSocket server stopped unexpectedly"),
                Ok(Err(error)) => error.context("HTTP/WebSocket server failed"),
                Err(error) => anyhow::anyhow!("HTTP/WebSocket server task failed: {error}"),
            }),
        };
        if failure.is_none() {
            for runtime in &instrument_runtimes {
                runtime.shutdown().await;
            }
            if !instrument_runtimes.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            if let Some(manager) = &trace_manager {
                let warnings = manager
                    .lock()
                    .map(|mut manager| manager.flush_all())
                    .unwrap_or_default();
                for (source, message) in warnings {
                    if let Some(tx) = shutdown_txs.get(&source) {
                        let _ = tx.send(LogEntry::new(Local::now(), source, message)).await;
                    }
                }
                if !shutdown_txs.is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            }
        }
        server_handle.abort();
        info!("shutting down…");
        // The sniffer first: it holds a clone of every sniff queue, and the ports are of no use to
        // a station once this run is over.
        stop_sniffer(sniffer).await;
        // The ports go back before anything else, so a station sees no stale symlink after this
        // run (design 3.2) — and on the failure path too, where nothing else stops the switch.
        hand_back_bench(&tunnels, &serial).await;

        if let Some(error) = failure {
            // A run that never served has no session to export.
            return Err(error);
        }

        if self.export_on_shutdown {
            info!("exporting session HTML before exit…");
            match shutdown_export() {
                Ok(path) => info!("session HTML exported: {path}"),
                Err(e) => error!("session HTML export failed: {e}"),
            }
        } else {
            info!("skipping automatic HTML export for daemon shutdown");
        }

        Ok(())
    }

    /// Own the bench's serial ports for this run: one switch from `serial:` plus the `tunnels:`
    /// desugared onto it, so the tunnel commands and `serial.status` answer from the same routes
    /// (design section 5).
    ///
    /// A virtual port that cannot be published fails the run, with the path in the message: a
    /// station handed a link that carries nothing is worse than a run that says why it did not
    /// start. A physical port that is not there does not fail anything — its endpoint reports
    /// `reconnecting` and is back within about a second of the device returning (design 3.1), which
    /// is what a bench with a board unplugged looks like.
    ///
    /// A config with nothing to switch starts no switch at all, so `serial.status` can tell an empty
    /// bench apart from a run that was never asked to own a port.
    #[cfg(unix)]
    fn start_serial(&self) -> Result<(SerialHandle, Arc<crate::tunnel::TunnelManager>)> {
        let model = self.config.serial_model();
        let switch = if model == crate::config::SerialConfig::default() {
            None
        } else {
            let switch = crate::serial::SerialSwitch::start(&model, self.config.baudrate)
                .context("cannot start the serial switch")?;
            info!(
                "[serial] switch up: {} port(s), {} virtual port(s), {} route(s)",
                model.ports.len(),
                model.virtual_ports.len(),
                model.routes.len()
            );
            Some(Arc::new(switch))
        };
        // One switch for both faces of the same thing: the tunnel manager is the old face of this
        // one, so `tunnel.status` and `serial.status` cannot disagree about a tunnel route.
        let tunnels = Arc::new(match switch.as_ref() {
            Some(switch) => crate::tunnel::TunnelManager::with_switch(
                &self.config.tunnels,
                self.config.baudrate,
                Arc::clone(switch),
            ),
            None => crate::tunnel::TunnelManager::new(&self.config.tunnels, self.config.baudrate),
        });
        Ok((switch, tunnels))
    }

    /// No pseudo-terminal, no serial switch (design section 8): a config that asks for one is
    /// refused with the reason. The `tunnels:` of an old config are not refused — they answer the
    /// same Unix-only error per command that [`crate::tunnel`] gives since the switch replaced the
    /// direct forwarding, so a Windows run of a config that always worked still runs.
    #[cfg(not(unix))]
    fn start_serial(&self) -> Result<(SerialHandle, Arc<crate::tunnel::TunnelManager>)> {
        if self.config.serial != crate::config::SerialConfig::default() {
            return Err(anyhow::anyhow!(
                "the serial switch is Unix only: a pseudo-terminal has no Windows equivalent, so \
                 the serial: section cannot be served here"
            ));
        }
        Ok((
            (),
            Arc::new(crate::tunnel::TunnelManager::new(
                &self.config.tunnels,
                self.config.baudrate,
            )),
        ))
    }

    /// Load frontend plugins from the config and frontend directory.
    fn load_plugins(&self) -> LoadedPlugins {
        let mut definitions = serde_json::Map::new();
        let mut scripts = serde_json::Map::new();
        let mut pane_plugins: HashMap<String, Vec<serde_json::Value>> = HashMap::new();

        // Load plugin definitions from config.
        for (name, plugin_def) in &self.config.frontend_plugins {
            let mut meta = serde_json::Map::new();

            if let Some(ref builtin) = plugin_def.builtin {
                meta.insert("builtin".to_string(), json!(builtin));
                // Read the builtin plugin JS from frontend/plugin-<name>.js on disk,
                // falling back to the compiled-in copy (same as embedded_fallback in
                // net::ws_server) when no on-disk frontend dir is present.
                let asset_name = format!("plugin-{builtin}.js");
                let js_path = self.frontend_dir.join(&asset_name);
                match std::fs::read_to_string(&js_path) {
                    Ok(js) => {
                        scripts.insert(name.clone(), json!(js));
                        info!("loaded builtin plugin: {name} from {}", js_path.display());
                    }
                    Err(e) => match crate::frontend_assets::FrontendAssets::get(&asset_name) {
                        Some(file) => {
                            let js = String::from_utf8_lossy(&file.data).into_owned();
                            scripts.insert(name.clone(), json!(js));
                            info!("loaded builtin plugin: {name} from embedded assets");
                        }
                        None => {
                            warn!("failed to load builtin plugin {name}: {e}");
                        }
                    },
                }
            } else if let Some(ref rel_path) = plugin_def.path {
                meta.insert("path".to_string(), json!(rel_path));
                // Resolve relative plugin paths against the config file directory.
                let resolved = if std::path::Path::new(rel_path).is_absolute() {
                    std::path::PathBuf::from(rel_path)
                } else if let Some(ref cfg_path) = self.config_path {
                    cfg_path
                        .parent()
                        .map(|p| p.join(rel_path))
                        .unwrap_or_else(|| std::path::PathBuf::from(rel_path))
                } else {
                    std::path::PathBuf::from(rel_path)
                };
                match std::fs::read_to_string(&resolved) {
                    Ok(js) => {
                        scripts.insert(name.clone(), json!(js));
                        info!("loaded custom plugin: {name} from {}", resolved.display());
                    }
                    Err(e) => {
                        warn!(
                            "failed to load custom plugin {name} from {}: {e}",
                            resolved.display()
                        );
                    }
                }
            }

            definitions.insert(name.clone(), serde_json::Value::Object(meta));
        }

        // Build pane_plugins from tab config.
        for tab in &self.config.tabs {
            for pane in &tab.panes {
                let pane_source = pane.source_name().to_string();
                if let crate::config::PaneConfig::Detailed { plugins, .. } = pane {
                    let refs: Vec<serde_json::Value> = plugins
                        .iter()
                        .map(|p| match p {
                            crate::config::PanePluginEntry::Name(name) => {
                                json!({ "name": name })
                            }
                            crate::config::PanePluginEntry::Detailed(cfg) => {
                                json!({ "name": cfg.name, "options": cfg.options })
                            }
                        })
                        .collect();
                    if !refs.is_empty() {
                        pane_plugins.insert(pane_source, refs);
                    }
                }
            }
        }

        LoadedPlugins {
            definitions: serde_json::Value::Object(definitions),
            pane_plugins: json!(pane_plugins),
            scripts: serde_json::Value::Object(scripts),
        }
    }

    /// Resolve config source definitions into runtime sources.
    fn resolve_sources(&self) -> Result<Vec<ResolvedSource>> {
        let mut sources = Vec::new();

        for src_cfg in &self.config.sources {
            let stype = src_cfg.source_type.to_lowercase();
            let label = src_cfg
                .label
                .clone()
                .unwrap_or_else(|| src_cfg.name.clone());

            let parser = src_cfg.parser.clone();
            let mut shutdown: Option<Arc<InstrumentRuntime>> = None;

            let source: Box<dyn LogSource> = match stype.as_str() {
                "uart" => {
                    let port_path = match &src_cfg.port {
                        serde_yaml::Value::String(s) => s.clone(),
                        _ => {
                            error!(
                                "source {}: uart port must be a string, skipping",
                                src_cfg.name
                            );
                            continue;
                        }
                    };
                    let baudrate = src_cfg.baudrate.unwrap_or(self.config.baudrate);
                    Box::new(
                        UartSource::new_with_parser(
                            &src_cfg.name,
                            port_path,
                            baudrate,
                            &parser.parser_type,
                        )
                        .with_parser(parser),
                    )
                }
                "udp" => {
                    let port = match &src_cfg.port {
                        serde_yaml::Value::Number(n) => n.as_u64().unwrap_or(0) as u16,
                        _ => {
                            error!(
                                "source {}: udp port must be an integer, skipping",
                                src_cfg.name
                            );
                            continue;
                        }
                    };
                    Box::new(
                        UdpSource::new_with_parser(&src_cfg.name, port, &parser.parser_type)
                            .with_parser(parser),
                    )
                }
                "file" => {
                    let file_path = match &src_cfg.port {
                        serde_yaml::Value::String(s) => s.clone(),
                        _ => {
                            error!(
                                "source {}: file port must be a string, skipping",
                                src_cfg.name
                            );
                            continue;
                        }
                    };
                    Box::new(
                        FileSource::new_with_parser(&src_cfg.name, file_path, &parser.parser_type)
                            .with_parser(parser),
                    )
                }
                "tcp" => {
                    let Some((host, port)) = src_cfg.tcp_endpoint() else {
                        error!(
                            "source {}: tcp host and port must be configured, skipping",
                            src_cfg.name
                        );
                        continue;
                    };
                    Box::new(
                        TcpSource::new_with_parser(&src_cfg.name, host, port, &parser.parser_type)
                            .with_parser(parser),
                    )
                }
                "instrument" => {
                    let path = match &src_cfg.port {
                        serde_yaml::Value::String(path) => path.clone(),
                        _ => {
                            error!(
                                "source {}: instrument path must be a string, skipping",
                                src_cfg.name
                            );
                            continue;
                        }
                    };
                    let Some(driver_name) = src_cfg.driver.as_deref() else {
                        error!(
                            "source {}: instrument driver is required, skipping",
                            src_cfg.name
                        );
                        continue;
                    };
                    let mode = src_cfg.mode.unwrap_or_default();
                    let voltage_mv = src_cfg.voltage_mv.unwrap_or(3000);
                    let on_exit = src_cfg.on_exit.unwrap_or_default();
                    let record = src_cfg.record.clone().unwrap_or_default();
                    let interval_ns = record.interval_ns;
                    let resolved_path = if driver_name == "sim" {
                        let candidate = PathBuf::from(&path);
                        if candidate.is_absolute() {
                            candidate
                        } else if let Some(config_path) = &self.config_path {
                            crate::config::paths::resolve_relative_to_config(config_path, &path)
                        } else {
                            candidate
                        }
                    } else {
                        PathBuf::from(&path)
                    };
                    let driver = match crate::instrument::create_driver(
                        driver_name,
                        mode,
                        voltage_mv,
                        &resolved_path.display().to_string(),
                    ) {
                        Ok(driver) => driver,
                        Err(error) => {
                            error!("source {}: {error}, skipping", src_cfg.name);
                            continue;
                        }
                    };
                    let runtime = Arc::new(InstrumentRuntime::new(
                        src_cfg.name.clone(),
                        driver,
                        RuntimeConfig {
                            driver: driver_name.to_string(),
                            mode,
                            voltage_mv,
                            on_exit,
                            interval_ns,
                            recent_ns: record.recent_ns,
                            max_session_size_bytes: record.max_session_size_bytes,
                            policy: src_cfg.policy.clone(),
                        },
                    ));
                    shutdown = Some(runtime.clone());
                    Box::new(crate::instrument::InstrumentSource::new(
                        src_cfg.name.clone(),
                        runtime,
                    ))
                }
                other => {
                    error!(
                        "source {}: type {other:?} not yet implemented, skipping",
                        src_cfg.name
                    );
                    continue;
                }
            };

            sources.push(ResolvedSource {
                name: src_cfg.name.clone(),
                source,
                label,
                source_type: stype,
                shutdown,
            });
        }

        Ok(sources)
    }

    /// Per-source level classifier. Sources not present in the config (should
    /// not happen) and `levels: off` get none.
    fn level_detector_for(&self, source_name: &str) -> Option<crate::levels::LevelDetector> {
        let source = self.config.sources.iter().find(|s| s.name == source_name)?;
        let profile = crate::levels::resolve_source_profile(&self.config, source)?;
        match crate::levels::LevelDetector::new(&profile, &format!("sources.{source_name}.levels"))
        {
            Ok(detector) => Some(detector),
            Err(error) => {
                warn!("[{source_name}] log level detection disabled: {error}");
                None
            }
        }
    }

    fn build_config_message(
        &self,
        pane_labels: &HashMap<String, String>,
        pane_kinds: &HashMap<String, String>,
        plugins: &LoadedPlugins,
        session_info: serde_json::Value,
        markers: Vec<serde_json::Value>,
        layout: &UiLayout,
    ) -> serde_json::Value {
        let tabs_json: Vec<serde_json::Value> = layout
            .tabs
            .iter()
            .map(|tab| {
                let panes: Vec<String> = tab
                    .panes
                    .iter()
                    .map(|p| p.source_name().to_string())
                    .collect();
                json!({
                    "label": tab.label,
                    "panes": panes,
                    "rows": tab_rows_json(tab),
                })
            })
            .collect();
        let timelines_json =
            serde_json::to_value(&self.config.timelines).unwrap_or_else(|_| json!([]));

        let pane_commands = session_info
            .get("pane_commands")
            .cloned()
            .unwrap_or_else(|| json!({}));

        build_ws_config_message(WsConfigParts {
            app_name: &self.config.server.app_name,
            default_light_theme: &self.config.server.default_light_theme,
            default_dark_theme: &self.config.server.default_dark_theme,
            session_info,
            runtime_config: runtime_config_summary(&self.config, &self.logs_root),
            source_levels: crate::levels::source_levels_json(&self.config),
            pane_labels,
            pane_kinds,
            pane_commands,
            tabs: &tabs_json,
            timelines: timelines_json,
            frontend_plugins: plugins.definitions.clone(),
            pane_plugins: plugins.pane_plugins.clone(),
            plugin_scripts: plugins.scripts.clone(),
            markers,
            merges: serde_json::to_value(&layout.merges).unwrap_or_else(|_| json!([])),
        })
    }
}

// Deliberate allowlist: do not publish the YAML, plugin options, scripts or environment.
fn runtime_config_summary(config: &AppConfig, logs_root: &std::path::Path) -> serde_json::Value {
    let cwd = std::env::current_dir().ok();
    let absolute_path = |path: &Path| {
        path.canonicalize().unwrap_or_else(|_| {
            cwd.as_ref()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|| path.to_path_buf())
        })
    };
    json!({
        "server": { "host": config.server.host, "port": config.server.ws_port,
            "timestamp_mode": config.server.timestamp_mode.to_string() },
        "logs_dir": absolute_path(logs_root),
        "sources": config.sources.iter().map(|source| json!({
            "name": source.name, "label": source.label, "type": source.source_type,
            "port": match (source.source_type.as_str(), source.port.as_str()) {
                ("file", Some(path)) => json!(absolute_path(Path::new(path))),
                _ => json!(source.port),
            },
            "baudrate": if source.source_type == "uart" { Some(source.baudrate.unwrap_or(config.baudrate)) } else { None },
            "parser": { "type": source.parser.parser_type,
                "database": source.parser.database.as_deref().map(|path| absolute_path(Path::new(path))) },
        })).collect::<Vec<_>>(),
    })
}

struct WsConfigParts<'a> {
    app_name: &'a str,
    default_light_theme: &'a Option<String>,
    default_dark_theme: &'a Option<String>,
    session_info: serde_json::Value,
    runtime_config: serde_json::Value,
    source_levels: serde_json::Value,
    pane_labels: &'a HashMap<String, String>,
    pane_kinds: &'a HashMap<String, String>,
    pane_commands: serde_json::Value,
    tabs: &'a [serde_json::Value],
    timelines: serde_json::Value,
    frontend_plugins: serde_json::Value,
    pane_plugins: serde_json::Value,
    plugin_scripts: serde_json::Value,
    markers: Vec<serde_json::Value>,
    merges: serde_json::Value,
}

fn build_ws_config_message(parts: WsConfigParts<'_>) -> serde_json::Value {
    let tabs_json: Vec<serde_json::Value> = parts
        .tabs
        .iter()
        .map(|tab| {
            let panes: Vec<String> = tab
                .get("panes")
                .and_then(|panes| panes.as_array())
                .map(|panes| {
                    panes
                        .iter()
                        .filter_map(|pane| pane.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let mut tab_pane_labels = HashMap::new();
            for pane_name in &panes {
                if let Some(label) = parts.pane_labels.get(pane_name) {
                    tab_pane_labels.insert(pane_name.clone(), label.clone());
                }
            }
            let rows = tab
                .get("rows")
                .cloned()
                .unwrap_or_else(|| rows_from_panes(&panes));
            json!({
                "label": tab.get("label").and_then(|label| label.as_str()).unwrap_or("Tab"),
                "panes": panes,
                "rows": rows,
                "pane_labels": tab_pane_labels,
            })
        })
        .collect();

    json!({
        "type": "config",
        "app_name": parts.app_name,
        "theme_defaults": {
            "light": parts.default_light_theme,
            "dark": parts.default_dark_theme,
        },
        "session": parts.session_info,
        "runtime_config": parts.runtime_config,
        "source_levels": parts.source_levels,
        "pane_labels": parts.pane_labels,
        "pane_kinds": parts.pane_kinds,
        "pane_commands": parts.pane_commands,
        "tabs": tabs_json,
        "timelines": parts.timelines,
        "frontend_plugins": parts.frontend_plugins,
        "pane_plugins": parts.pane_plugins,
        "plugin_scripts": parts.plugin_scripts,
        "markers": parts.markers,
        "merges": parts.merges,
    })
}

/// Everything the export callback needs, captured once when the server starts.
struct ExportContext {
    tabs: Vec<serde_json::Value>,
    labels: HashMap<String, String>,
    frontend: PathBuf,
    ts_mode: String,
    plugins: LoadedPlugins,
    session_mgr: Arc<Mutex<SessionManager>>,
    merges: serde_json::Value,
    source_levels: serde_json::Value,
}

/// Export the current session to HTML from the latest complete canonical
/// combined stream. SessionExporter serializes producers and publishes atomically.
fn export_session(ctx: &ExportContext) -> Result<String, String> {
    let (fla, export_html, export_sources, export_markers, combined_file, trace_dir) = {
        let mgr = ctx
            .session_mgr
            .lock()
            .map_err(|_| "session manager lock failed".to_string())?;
        (
            mgr.first_log_at().map(str::to_string),
            mgr.html_path(),
            mgr.source_files().clone(),
            mgr.markers().load(),
            mgr.combined_file(),
            mgr.session_dir().to_path_buf(),
        )
    };

    let exporter = SessionExporter::new(
        export_html.clone(),
        export_sources,
        ctx.tabs.clone(),
        ctx.labels.clone(),
        ctx.frontend.clone(),
        ctx.ts_mode.clone(),
        fla,
    )
    .with_combined_file(combined_file)
    .with_merges(ctx.merges.clone())
    .with_source_levels(ctx.source_levels.clone())
    .with_plugins(
        ctx.plugins.definitions.clone(),
        ctx.plugins.pane_plugins.clone(),
        ctx.plugins.scripts.clone(),
    )
    .with_markers(export_markers)
    .with_trace_dir(trace_dir);

    match exporter.export() {
        Ok(path) => {
            if let Ok(mut mgr) = ctx.session_mgr.lock() {
                let _ = mgr.mark_html_exported(&path);
            }
            Ok(path.display().to_string())
        }
        Err(e) => {
            let err_msg = e.to_string();
            if let Ok(mut mgr) = ctx.session_mgr.lock() {
                let _ = mgr.mark_html_error(&err_msg);
            }
            Err(err_msg)
        }
    }
}

/// Everything the rotation callback needs, captured once when the server starts.
struct RotationContext {
    logs_root: PathBuf,
    tab_label: String,
    session_mgr: Arc<Mutex<SessionManager>>,
    replay: Arc<Mutex<VecDeque<LiveMessage>>>,
    broadcast_tx: broadcast::Sender<LiveMessage>,
    frontend: PathBuf,
    tabs: Vec<serde_json::Value>,
    pane_labels: HashMap<String, String>,
    pane_kinds: HashMap<String, String>,
    pane_commands: serde_json::Value,
    plugins: LoadedPlugins,
    app_name: String,
    job_id: Option<String>,
    timestamp_mode: String,
    config_msg: Arc<Mutex<String>>,
    runtime_config: serde_json::Value,
    source_levels: serde_json::Value,
    default_light_theme: Option<String>,
    default_dark_theme: Option<String>,
    export_on_rotate: bool,
    merges: serde_json::Value,
    timelines: serde_json::Value,
    trace_manager: Option<Arc<Mutex<TraceManager>>>,
    instrument_runtimes: Vec<Arc<InstrumentRuntime>>,
}

/// Roll over to a fresh session without restarting source tasks or releasing
/// UART ownership. Runs inside the session writer, between two records.
/// Returns `(old_session_info, new_session_info)`.
fn rotate_session(
    ctx: &RotationContext,
    title: Option<String>,
    writer: &mut Writer,
) -> Result<(serde_json::Value, serde_json::Value), String> {
    let title = normalize_session_title(title)?;
    let (old_session, old_markers, old_source_files, old_html_path) = {
        let manager = ctx
            .session_mgr
            .lock()
            .map_err(|_| "session manager lock failed".to_string())?;
        (
            manager.build_session_info(),
            manager.markers().clone(),
            manager.source_files().clone(),
            manager.html_path(),
        )
    };
    let old_first_log_at = writer.first_log_at().map(|dt| dt.to_rfc3339());

    let new_session_id =
        make_titled_session_id_for_root(&ctx.logs_root, ctx.job_id.as_deref(), title.as_deref())
            .map_err(|err| err.to_string())?;
    let new_session_dir = ctx.logs_root.join(&new_session_id);
    std::fs::create_dir_all(&new_session_dir).map_err(|err| err.to_string())?;
    for runtime in &ctx.instrument_runtimes {
        runtime.reset_session(new_session_dir.clone());
    }
    let recordings: Vec<serde_json::Value> = ctx
        .instrument_runtimes
        .iter()
        .map(|runtime| runtime.manifest_entry())
        .collect();
    let mut trace_guard = ctx
        .trace_manager
        .as_ref()
        .map(|manager| manager.lock().unwrap());
    let (trace_entries, trace_warnings, new_trace_warnings) = match trace_guard.as_deref_mut() {
        Some(manager) => manager
            .rotate(&new_session_dir)
            .map_err(|err| err.to_string())?,
        None => (Vec::new(), Vec::new(), Vec::new()),
    };
    // These belong to the old session: write them before the writer and the session manager switch.
    for (source, message) in trace_warnings {
        writer.note(&source, message);
    }

    let mut new_source_files = HashMap::new();
    let mut new_log_paths = HashMap::new();
    for source_name in writer.source_names() {
        let log_name = format!(
            "{}__{}__{}.log",
            slugify(&ctx.tab_label),
            slugify(source_name),
            slugify(&new_session_id),
        );
        let log_path = new_session_dir.join(log_name);
        new_source_files.insert(source_name.to_string(), log_path.display().to_string());
        new_log_paths.insert(source_name.to_string(), log_path);
    }

    let started_at = Local::now().to_rfc3339();
    let new_manager = SessionManager::new(
        &new_session_id,
        new_session_dir.clone(),
        &ctx.tabs,
        new_source_files.clone(),
        new_session_dir.join("combined.jsonl").display().to_string(),
        ctx.pane_labels.clone(),
        ctx.pane_kinds.clone(),
        ctx.pane_commands.clone(),
        ctx.plugins.definitions.clone(),
        ctx.plugins.pane_plugins.clone(),
        ctx.plugins.scripts.clone(),
        &started_at,
        &ctx.app_name,
        None,
        ctx.job_id.clone(),
        ctx.timestamp_mode.clone(),
        None,
        ctx.merges.clone(),
    )
    .with_title(title)
    .with_source_levels(ctx.source_levels.clone())
    .with_timelines(ctx.timelines.clone())
    .with_traces(trace_entries)
    .with_recordings(recordings);
    new_manager
        .write_manifest()
        .map_err(|err| err.to_string())?;

    writer.start_session(&new_log_paths);

    let new_session = new_manager.build_session_info();
    *ctx.session_mgr
        .lock()
        .map_err(|_| "session manager lock failed".to_string())? = new_manager;
    drop(trace_guard);

    let new_config_msg = build_ws_config_message(WsConfigParts {
        app_name: &ctx.app_name,
        default_light_theme: &ctx.default_light_theme,
        default_dark_theme: &ctx.default_dark_theme,
        session_info: new_session.clone(),
        runtime_config: ctx.runtime_config.clone(),
        source_levels: ctx.source_levels.clone(),
        pane_labels: &ctx.pane_labels,
        pane_kinds: &ctx.pane_kinds,
        pane_commands: ctx.pane_commands.clone(),
        tabs: &ctx.tabs,
        timelines: ctx.timelines.clone(),
        frontend_plugins: ctx.plugins.definitions.clone(),
        pane_plugins: ctx.plugins.pane_plugins.clone(),
        plugin_scripts: ctx.plugins.scripts.clone(),
        markers: Vec::new(),
        merges: ctx.merges.clone(),
    });
    // Replay, config and the rotation event change under the replay lock, so a
    // client that connects now sees either the old session or the new one. The
    // session manager is swapped before, so that rotation never holds both locks
    // and their order cannot matter.
    let mut replay = ctx.replay.lock().unwrap();
    replay.clear();
    *ctx.config_msg
        .lock()
        .map_err(|_| "config message lock failed".to_string())? = new_config_msg.to_string();
    let _ = ctx.broadcast_tx.send(LiveEvent::new(json!({
        "type": "session_rotated",
        "old_session": old_session,
        "session": new_session,
    })));
    drop(replay);
    // After the rotation event, so that browsers keep them with the new session.
    for (source, message) in new_trace_warnings {
        writer.note(&source, message);
    }
    for runtime in &ctx.instrument_runtimes {
        runtime.log_current_state();
    }

    // Export the old foreground session's HTML off the hot path. Daemons keep
    // raw artifacts only unless an explicit export is requested.
    if ctx.export_on_rotate {
        if let Some(old_manifest_path) = old_html_path.parent().map(|dir| dir.join("manifest.json"))
        {
            let _ = update_manifest_file(
                &old_manifest_path,
                &json!({
                    "html_status": "updating",
                    "html_error": serde_json::Value::Null,
                    "last_export_reason": "rotate",
                }),
            );
            let old_export_tabs = ctx.tabs.clone();
            let old_export_labels = ctx.pane_labels.clone();
            let old_export_frontend = ctx.frontend.clone();
            let old_export_ts_mode = ctx.timestamp_mode.clone();
            let old_export_plugins = ctx.plugins.clone();
            let old_export_merges = ctx.merges.clone();
            let old_export_source_levels = ctx.source_levels.clone();
            let old_session_dir = old_html_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf();
            std::thread::spawn(move || {
                // Wait for a marker save that was still running at rotation.
                let old_markers = {
                    let _saving = old_markers.lock();
                    old_markers.load()
                };
                let exporter = SessionExporter::new(
                    old_html_path.clone(),
                    old_source_files,
                    old_export_tabs,
                    old_export_labels,
                    old_export_frontend,
                    old_export_ts_mode,
                    old_first_log_at,
                )
                .with_combined_file(old_html_path.parent().unwrap().join("combined.jsonl"))
                .with_merges(old_export_merges)
                .with_source_levels(old_export_source_levels)
                .with_plugins(
                    old_export_plugins.definitions,
                    old_export_plugins.pane_plugins,
                    old_export_plugins.scripts,
                )
                .with_markers(old_markers)
                .with_trace_dir(old_session_dir);

                match exporter.export() {
                    Ok(path) => {
                        let now = Local::now().to_rfc3339();
                        let _ = update_manifest_file(
                            &old_manifest_path,
                            &json!({
                                "session_html": path.display().to_string(),
                                "html_status": "ready",
                                "html_updated_at": now,
                                "html_error": serde_json::Value::Null,
                                "last_export_reason": "rotate",
                            }),
                        );
                    }
                    Err(error) => {
                        let now = Local::now().to_rfc3339();
                        let _ = update_manifest_file(
                            &old_manifest_path,
                            &json!({
                                "html_status": "error",
                                "html_error": error.to_string(),
                                "html_updated_at": now,
                                "last_export_reason": "rotate",
                            }),
                        );
                    }
                }
            });
        }
    }

    Ok((old_session, new_session))
}

fn update_manifest_file(path: &Path, updates: &serde_json::Value) -> Result<()> {
    let mut manifest = if path.exists() {
        let text = std::fs::read_to_string(path)?;
        serde_json::from_str(&text).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };

    if let (Some(obj), Some(updates_obj)) = (manifest.as_object_mut(), updates.as_object()) {
        for (key, value) in updates_obj {
            obj.insert(key.clone(), value.clone());
        }
    }

    atomic_write_file(path, serde_json::to_string_pretty(&manifest)?.as_bytes())
        .with_context(|| format!("update manifest {}", path.display()))
}

fn normalize_session_title(title: Option<String>) -> Result<Option<String>, String> {
    let Some(title) = title else {
        return Ok(None);
    };
    if title.trim().is_empty() {
        return Err("session title must not be empty".to_string());
    }
    if title.chars().count() > 120 {
        return Err("session title must not exceed 120 characters".to_string());
    }
    if slugify(title.trim()).is_empty() {
        return Err("session title must contain a letter or number".to_string());
    }
    Ok(Some(title))
}

fn make_session_id_for_root(logs_root: &Path, job_id: Option<&str>) -> Result<String> {
    make_titled_session_id_for_root(logs_root, job_id, None)
}

fn make_titled_session_id_for_root(
    logs_root: &Path,
    job_id: Option<&str>,
    title: Option<&str>,
) -> Result<String> {
    let base_time = Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
    let mut base = base_time;
    if let Some(title) = title {
        base.push('_');
        base.push_str(&slugify(title.trim()));
    }
    if let Some(job_id) = job_id {
        base.push_str("__");
        base.push_str(&slugify(job_id));
    }

    for suffix in 0..1000 {
        let candidate = if suffix == 0 {
            base.clone()
        } else {
            format!("{base}_{suffix}")
        };
        if !logs_root.join(&candidate).exists() {
            return Ok(candidate);
        }
    }

    anyhow::bail!(
        "could not allocate unique session id under {}",
        logs_root.display()
    )
}

fn merge_label(merge: &crate::config::MergeConfig) -> String {
    merge.label.clone().unwrap_or_else(|| merge.name.clone())
}

fn equal_widths(count: usize) -> Vec<f64> {
    if count == 0 {
        return Vec::new();
    }
    let mut widths = vec![100.0 / count as f64; count];
    let prior: f64 = widths[..widths.len() - 1].iter().sum();
    if let Some(last) = widths.last_mut() {
        *last = 100.0 - prior;
    }
    widths
}

fn tab_rows_json(tab: &crate::config::TabConfig) -> Vec<serde_json::Value> {
    if !tab.rows.is_empty() {
        return tab
            .rows
            .iter()
            .map(|row| {
                json!({
                    "views": row.views,
                    "height": row.height,
                    "widths": row.widths,
                })
            })
            .collect();
    }
    let views: Vec<String> = tab
        .panes
        .iter()
        .map(|pane| pane.source_name().to_string())
        .collect();
    let widths = equal_widths(views.len());
    vec![json!({ "views": views, "height": 100.0, "widths": widths })]
}

fn rows_from_panes(panes: &[String]) -> serde_json::Value {
    let widths = equal_widths(panes.len());
    json!([{ "views": panes, "height": 100.0, "widths": widths }])
}

#[cfg(test)]
mod tests {
    use super::super::writer::test_support::*;
    use super::*;

    #[test]
    fn runtime_summary_uses_effective_values_without_plugin_contents() {
        let root = std::env::temp_dir().join("embed-log-runtime-summary");
        let database = root.join("database.json");
        let logs = root.join("logs");
        let config: AppConfig = serde_json::from_value(json!({
            "baudrate": 230400,
            "sources": [{"name":"DUT", "type":"uart", "port":"/dev/ttyUSB0",
                "parser":{"type":"zephyr-dict", "database":database}},
                {"name":"HOST", "type":"uart", "port":"/dev/ttyUSB1", "baudrate":9600}],
            "frontend_plugins":{"private":{"path":"/private/not-for-publication.js"}},
            "logs":{"dir":"not-the-effective-directory"}
        }))
        .unwrap();
        let summary = runtime_config_summary(&config, &logs);
        assert_eq!(summary["logs_dir"], json!(logs));
        assert_eq!(summary["sources"][0]["baudrate"], 230400);
        assert_eq!(summary["sources"][1]["baudrate"], 9600);
        assert_eq!(summary["sources"][0]["parser"]["database"], json!(database));
        assert!(!summary.to_string().contains("not-for-publication"));
        assert_eq!(summary.as_object().unwrap().len(), 3);
    }
    #[test]
    fn runtime_summary_resolves_relative_paths_without_rewriting_device_names_or_ports() {
        let config: AppConfig = serde_json::from_value(json!({
            "sources": [
                {"name":"FILE", "type":"file", "port":"missing-input.log",
                    "parser":{"type":"zephyr-dict", "database":"missing-dictionary.json"}},
                {"name":"UART", "type":"uart", "port":"COM4"},
                {"name":"UDP", "type":"udp", "port":9999}
            ]
        }))
        .unwrap();
        let cwd = std::env::current_dir().unwrap();
        let summary = runtime_config_summary(&config, Path::new("missing-log-directory"));
        assert_eq!(
            summary["logs_dir"],
            json!(cwd.join("missing-log-directory"))
        );
        assert_eq!(
            summary["sources"][0]["port"],
            json!(cwd.join("missing-input.log"))
        );
        assert_eq!(
            summary["sources"][0]["parser"]["database"],
            json!(cwd.join("missing-dictionary.json"))
        );
        assert_eq!(summary["sources"][1]["port"], "COM4");
        assert_eq!(summary["sources"][2]["port"], 9999);
    }

    #[test]
    fn collision_safe_session_id_appends_suffix() {
        let root = temp_dir("collision");
        let id = make_session_id_for_root(&root, Some("job")).unwrap();
        std::fs::create_dir_all(root.join(&id)).unwrap();
        let next = make_session_id_for_root(&root, Some("job")).unwrap();
        assert_ne!(id, next);
        assert!(next.starts_with(&id));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn titled_session_id_preserves_job_and_rejects_invalid_titles() {
        let root = temp_dir("titled-id");
        let id = make_titled_session_id_for_root(
            &root,
            Some("nightly job"),
            Some("Reconnect Attempt #3"),
        )
        .unwrap();
        assert!(id.contains("_reconnect-attempt-3__nightly-job"));
        assert!(normalize_session_title(Some("   ".to_string())).is_err());
        assert!(normalize_session_title(Some("***".to_string())).is_err());
        assert!(normalize_session_title(Some("x".repeat(121))).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn empty_plugins() -> LoadedPlugins {
        LoadedPlugins {
            definitions: json!({}),
            pane_plugins: json!({}),
            scripts: json!({}),
        }
    }

    #[tokio::test]
    async fn rotate_session_starts_a_new_session_in_the_writer() {
        let root = temp_dir("rotate-session");
        let first_dir = root.join("session-1");
        std::fs::create_dir_all(&first_dir).unwrap();
        let first_log = first_dir.join("main__dut__session-1.log");
        let mgr = test_manager("session-1", first_dir.clone(), first_log.clone());
        mgr.write_manifest().unwrap();
        let rig = TestWriter::spawn(mgr, &[("dut", first_log.clone())], 16, None);
        rig.send("dut", "before rotation").await;
        rig.send("dut", "before rotation 2").await;
        wait_file_contains(&first_log, "before rotation 2").await;

        let config_msg = Arc::new(Mutex::new("old-config".to_string()));
        let (broadcast_tx, mut rotation_events) = broadcast::channel(4);
        let ctx = Arc::new(RotationContext {
            logs_root: root.clone(),
            tab_label: "main".to_string(),
            session_mgr: rig.manager.clone(),
            replay: rig.replay.clone(),
            broadcast_tx,
            frontend: root.join("frontend"),
            tabs: vec![json!({ "label": "Main", "panes": ["dut"] })],
            pane_labels: HashMap::from([("dut".to_string(), "DUT".to_string())]),
            pane_kinds: HashMap::from([("dut".to_string(), "udp".to_string())]),
            pane_commands: json!({}),
            runtime_config: json!({"sources": [{"name": "dut", "type": "uart"}]}),
            source_levels: json!({"dut": crate::levels::profile_summary(&crate::levels::builtin_zephyr_profile())}),
            plugins: empty_plugins(),
            app_name: "embed-log".to_string(),
            job_id: None,
            timestamp_mode: "absolute".to_string(),
            config_msg: config_msg.clone(),
            default_light_theme: None,
            default_dark_theme: None,
            export_on_rotate: false,
            merges: json!([]),
            timelines: json!([]),
            trace_manager: None,
            instrument_runtimes: Vec::new(),
        });

        let title = "EDHOC reconnect attempt 3".to_string();
        let rotation = ctx.clone();
        let rotation_title = title.clone();
        let (old_session, new_session) = rig
            .writer
            .exec(move |writer| rotate_session(&rotation, Some(rotation_title), writer))
            .await
            .unwrap()
            .unwrap();
        let rotation = rotation_events.try_recv().unwrap().value().clone();
        assert_eq!(rotation["type"], "session_rotated");
        assert_eq!(rotation["old_session"], old_session);
        assert_eq!(rotation["session"], new_session);
        assert_eq!(old_session["id"], "session-1");
        assert_eq!(new_session["title"], title);
        let new_id = new_session["id"].as_str().unwrap().to_string();
        assert!(new_id.contains("_edhoc-reconnect-attempt-3"));
        let new_dir = root.join(&new_id);

        // The session manager, replay and config now describe the new session.
        let new_log = PathBuf::from(&rig.manager.lock().unwrap().source_files()["dut"]);
        assert_eq!(new_log.parent().unwrap(), new_dir);
        assert!(
            rig.replay.lock().unwrap().is_empty(),
            "replay buffer cleared"
        );
        assert_eq!(
            rig.counters["dut"].load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        let rotated_config: serde_json::Value =
            serde_json::from_str(&config_msg.lock().unwrap()).unwrap();
        assert_eq!(rotated_config["session"]["id"], new_id);
        assert_eq!(rotated_config["runtime_config"], ctx.runtime_config);
        assert_eq!(rotated_config["source_levels"], ctx.source_levels);
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(new_dir.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["title"], "EDHOC reconnect attempt 3");
        assert!(!first_dir.join("session.html").exists());

        // The next record starts the new session's files and numbering.
        rig.send("dut", "after rotation").await;
        wait_file_contains(&new_log, "after rotation").await;
        let replayed = rig.replay.lock().unwrap().len();
        rig.finish().await;
        assert!(!std::fs::read_to_string(&first_log)
            .unwrap()
            .contains("after rotation"));
        let records = read_jsonl(&new_dir.join("combined.jsonl"));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["message"], "after rotation");
        assert_eq!(records[0]["sequence"], 1);
        assert_eq!(records[0]["line_idx"], 0);
        assert_eq!(records[0]["session_id"], new_id);
        assert_eq!(read_jsonl(&first_dir.join("combined.jsonl")).len(), 2);
        assert_eq!(replayed, 1);

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn explicit_export_regenerates_and_replaces_existing_html() {
        let dir = temp_dir("export-replace");
        let log = dir.join("dut.log");
        std::fs::write(&log, "[t] hello\n").unwrap();
        let html = dir.join("session.html");
        std::fs::write(&html, "<html>stale</html>").unwrap();

        let mgr = test_manager("session-1", dir.clone(), log.clone());
        mgr.write_manifest().unwrap();

        let ctx = ExportContext {
            tabs: vec![json!({ "label": "Main", "panes": ["dut"] })],
            labels: HashMap::from([("dut".to_string(), "DUT".to_string())]),
            frontend: dir.join("frontend"),
            ts_mode: "absolute".to_string(),
            plugins: empty_plugins(),
            session_mgr: Arc::new(Mutex::new(mgr)),
            merges: json!([]),
            source_levels: json!({}),
        };

        let path = export_session(&ctx).unwrap();
        assert_eq!(path, html.display().to_string());
        let exported = std::fs::read_to_string(&html).unwrap();
        assert!(exported.starts_with("<!DOCTYPE html>"));
        assert!(exported.ends_with("</html>\n"));
        assert!(!exported.contains("<html>stale</html>"));

        std::fs::remove_dir_all(dir).ok();
    }

    // -- the switch of the run (design section 5) ---------------------------------------------

    /// A `LogServer` only as far as the switch: `start_serial` reads the config and nothing else.
    #[cfg(unix)]
    fn server_with(config: AppConfig) -> LogServer {
        LogServer::new(config, PathBuf::from("frontend"), temp_dir("serial"))
    }

    /// The layout of a run is the config's own tabs and merges plus one tab and one merge per
    /// recorded port — and a config that laid its UI out keeps that layout, while its ports stay
    /// recorded (their merge is what its own tab can point at).
    #[test]
    fn the_layout_adds_one_tab_and_one_merge_per_recorded_port() {
        let mut config: AppConfig = serde_json::from_value(json!({
            "sources": [{"name": "LOG", "type": "file", "port": "a.log"}],
            "tabs": [{"label": "Log", "panes": ["LOG"]}],
            "merges": [{"name": "BOTH", "of": ["LOG"]}],
            "serial": { "ports": { "P": { "path": "/dev/ttyP" } } },
        }))
        .unwrap();
        config.ui_lists_tabs = true;

        let laid_out = UiLayout::for_run(&config, &crate::serial::sniff::sniff_plan(&config));
        let labels: Vec<&str> = laid_out.tabs.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["Log"], "its own layout is kept as written");
        let merges: Vec<&str> = laid_out.merges.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(merges, ["BOTH", "P"], "the port is recorded all the same");
        assert_eq!(laid_out.merges[1].of, ["P.rx", "P.tx"]);

        config.ui_lists_tabs = false;
        let generated = UiLayout::for_run(&config, &crate::serial::sniff::sniff_plan(&config));
        let labels: Vec<&str> = generated.tabs.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(
            labels,
            ["Log", "P"],
            "a port the layout ignores still gets a tab"
        );
    }

    /// A virtual port whose link path is taken is a start error naming the path, and the file that
    /// was sitting there survives: the station is not pointed at a pty embed-log did not create.
    #[cfg(unix)]
    #[test]
    fn a_virtual_port_refused_at_start_names_the_path() {
        let dir = temp_dir("serial-refused");
        let taken = dir.join("taken");
        std::fs::write(&taken, b"do not delete").unwrap();
        let config: AppConfig = serde_json::from_value(json!({
            "serial": { "virtual": { "V": { "link": taken.display().to_string() } } }
        }))
        .unwrap();

        let error = match server_with(config).start_serial() {
            Ok(_) => panic!("a link embed-log cannot publish fails the run"),
            Err(error) => error,
        };
        let text = format!("{error:#}");
        assert!(
            text.contains(&*taken.display().to_string()),
            "the error names the path: {text}"
        );
        assert_eq!(std::fs::read(&taken).unwrap(), b"do not delete");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A physical port that is not there is the bench with a board unplugged: the run starts and
    /// the endpoint says what is wrong with it (design 3.1).
    #[cfg(unix)]
    #[test]
    fn a_missing_physical_port_does_not_fail_the_start() {
        let config: AppConfig = serde_json::from_value(json!({
            "serial": { "ports": { "P": { "path": "/definitely/not/a/serial/port" } } }
        }))
        .unwrap();

        let (serial, tunnels) = server_with(config)
            .start_serial()
            .expect("a port that is not there is not a start error");
        let switch = serial.expect("a config with a port gets a switch");
        let status = switch.status();
        let port = status
            .endpoints
            .iter()
            .find(|e| e.name == "P")
            .expect("the port is listed");
        assert_eq!(port.kind, crate::serial::EndpointKind::Physical);
        assert_eq!(port.state, crate::serial::EndpointState::Reconnecting);
        assert!(port.error.is_some(), "and says why: {port:?}");
        assert!(tunnels.is_empty());
    }

    /// `tunnels:` are routes of the one switch the run starts, and their ports are on demand: while
    /// the tunnel is off, both devices are free for another program.
    #[cfg(unix)]
    #[test]
    fn the_tunnels_are_routes_of_the_run_switch() {
        let config: AppConfig = serde_json::from_value(json!({
            "tunnels": { "OLD": { "a": "/definitely/not/a/port/a", "b": "/definitely/not/a/port/b" } }
        }))
        .unwrap();

        let (serial, tunnels) = server_with(config)
            .start_serial()
            .expect("a tunnel config starts the switch it desugars to");
        let switch = serial.expect("a tunnel is a route of the run switch");
        assert_eq!(tunnels.names(), vec!["OLD".to_string()]);

        let status = switch.status();
        let route = status
            .routes
            .iter()
            .find(|r| r.name == "OLD")
            .expect("serial.status shows the tunnel route");
        assert!(!route.enabled, "a tunnel is off until someone asks");
        let ports: Vec<_> = status
            .endpoints
            .iter()
            .filter(|e| e.name.starts_with("OLD."))
            .collect();
        assert_eq!(ports.len(), 2, "both ports of the tunnel are on the switch");
        for port in ports {
            assert_eq!(port.state, crate::serial::EndpointState::Closed, "{port:?}");
        }
    }

    /// The sniffer belongs to the run, not to the switch: without a switch of its own, or without
    /// a single port that asked to be recorded, there is nothing to drain and no thread is started.
    /// Writer queues that are missing are not a start error either — the run serves the bench, the
    /// log says what was not recorded.
    #[cfg(unix)]
    #[test]
    fn a_run_with_nothing_to_sniff_starts_no_sniffer() {
        let sniffed: AppConfig = serde_json::from_value(json!({
            "serial": { "ports": { "P": { "path": "/definitely/not/a/serial/port" } } }
        }))
        .unwrap();
        let plan = crate::serial::sniff::sniff_plan(&sniffed);
        assert_eq!(
            plan.sources
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["P.rx", "P.tx"],
            "the config asks for both directions of the port"
        );

        assert!(
            start_sniffer(&None, &plan, &HashMap::new()).is_none(),
            "no switch, nothing to tap"
        );
        let quiet = crate::serial::sniff::SniffPlan::default();
        let (serial, _tunnels) = server_with(sniffed)
            .start_serial()
            .expect("a port that is not there still starts a switch");
        assert!(
            start_sniffer(&serial, &quiet, &HashMap::new()).is_none(),
            "no recorded port, nothing to run"
        );

        let sniffer = start_sniffer(&serial, &plan, &HashMap::new())
            .expect("queues that are missing do not fail the run");
        assert!(!sniffer.is_running(), "no queue to record into, no thread");
        sniffer.stop();
        sniffer.stop();
    }

    /// A config that asks for no port starts no switch, so `serial.status` can tell the two apart.
    #[cfg(unix)]
    #[test]
    fn a_config_without_serial_or_tunnels_starts_no_switch() {
        let (serial, tunnels) = server_with(AppConfig::default())
            .start_serial()
            .expect("nothing to switch is not an error");
        assert!(serial.is_none());
        assert!(tunnels.is_empty());
    }

    /// A run that never got to serve hands the bench back too: `run` stops the switch on its way
    /// out, so the link of a virtual port does not outlive the process that made it. Ctrl-C is the
    /// path the acceptance test checks; this is the other way a run ends — a config whose port was
    /// already taken — where nothing but `run` itself closes the switch.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_that_cannot_serve_still_stops_the_switch() {
        let dir = temp_dir("serial-bind-failure");
        let held = std::net::TcpListener::bind("127.0.0.1:0").expect("a port to hold");
        let taken = held.local_addr().expect("its address").port();
        let link = dir.join("v-one");
        let config: AppConfig = serde_json::from_value(json!({
            "server": { "host": "127.0.0.1", "ws_port": taken },
            "serial": { "virtual": { "V": { "link": link.display().to_string() } } },
        }))
        .unwrap();

        // The port is held by this test, so the run ends by itself; the timeout is only there so a
        // run that started serving fails the test instead of waiting for a Ctrl-C that never comes.
        let ran = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            LogServer::new(config, PathBuf::from("frontend"), dir.clone()).run(),
        )
        .await
        .expect("the run ends: the port belongs to somebody else");
        let error = ran.expect_err("a port somebody else holds stops the server");
        assert!(
            format!("{error:#}").contains("HTTP/WebSocket server failed"),
            "{error:#}"
        );
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "the station link goes with the run: {}",
            link.display()
        );
        drop(held);
        std::fs::remove_dir_all(&dir).ok();
    }
}
