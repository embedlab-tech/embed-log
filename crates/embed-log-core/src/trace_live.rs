//! Live Zephyr trace capture: frames to `<source>.ctf`, gaps/clocks and console text.
//!
//! Trace event bytes bypass `LogEntry`: only console text, gap warnings and metadata
//! hints are returned to the source as normal log lines.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tracing::error;

use crate::parsers::{StreamParser, TextParser};
use crate::session::manager::atomic_write_file;
use crate::trace_api::{ProgressState, TraceHub};
use crate::trace_lib::{FrameDecoder, Gap, GapReason, Info, Item, Metadata, SwoFilter};

const PENDING_LIMIT_BYTES: usize = 4 * 1024 * 1024;
const PENDING_SPAN_NS: u64 = 2_000_000_000;
const GAP_LINES_PER_SECOND: u32 = 10;

type TraceWarning = (String, String);

#[derive(Debug, Clone, Serialize)]
struct ClockRecord {
    offset: u64,
    boot_id: u32,
    trace_ns: u64,
    uptime_ticks: u64,
    ticks_per_sec: u32,
}

#[derive(Debug, Clone, Serialize)]
struct GapRecord {
    offset: u64,
    reason: &'static str,
    events: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
struct HostRecord {
    trace_ns: u64,
    host_ms: f64,
}

#[derive(Debug, Default, Serialize)]
struct TraceInfo {
    version: u32,
    gaps: Vec<GapRecord>,
    clocks: Vec<ClockRecord>,
    host: Vec<HostRecord>,
}

static INFO_TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

enum InfoJob {
    Init {
        base_name: String,
        path: PathBuf,
        info: TraceInfo,
        ack: Option<mpsc::Sender<()>>,
    },
    Gap {
        path: PathBuf,
        record: GapRecord,
    },
    Clock {
        path: PathBuf,
        record: ClockRecord,
    },
    Host {
        path: PathBuf,
        record: HostRecord,
    },
    Clear {
        path: PathBuf,
    },
    Save {
        base_name: String,
        path: PathBuf,
    },
    SaveSync {
        base_name: String,
        path: PathBuf,
        ack: mpsc::Sender<()>,
    },
    /// Everything sent before is on disk.
    Flush {
        ack: mpsc::Sender<()>,
    },
    /// The trace is finished: forget its info.
    Close {
        path: PathBuf,
    },
}

/// Stream trace info to a temp file and rename it into place; the info can be
/// large, so it is never built into one big string.
fn write_trace_info(info_path: &Path, info: &TraceInfo) -> Result<()> {
    let parent = info_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = info_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("trace.json");
    let nonce = INFO_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));
    let result = (|| -> Result<()> {
        let temp = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp_path)?;
        let mut buf = BufWriter::new(temp);
        serde_json::to_writer_pretty(&mut buf, info)?;
        let mut temp = buf.into_inner().map_err(|error| error.into_error())?;
        temp.flush()?;
        temp.sync_all()?;
        drop(temp);
        fs::rename(&temp_path, info_path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// Serializes and writes trace info away from the capture lock, so growing gap
/// lists never stall the UART reader that keeps the link drained. Capture only
/// sends small edits; the writer thread owns the full snapshot.
#[derive(Clone)]
struct InfoWriter {
    sender: mpsc::Sender<InfoJob>,
}

impl InfoWriter {
    fn spawn() -> Result<Self> {
        let (sender, receiver) = mpsc::channel::<InfoJob>();
        std::thread::Builder::new()
            .name("trace-info-writer".to_string())
            .spawn(move || {
                let mut mirrors: HashMap<PathBuf, TraceInfo> = HashMap::new();
                let write = |base_name: &str, path: &Path, info: &TraceInfo| {
                    if let Err(error) = write_trace_info(path, info) {
                        error!("[{base_name}] failed to write {}: {error}", path.display());
                    }
                };
                while let Ok(job) = receiver.recv() {
                    match job {
                        InfoJob::Init {
                            base_name,
                            path,
                            info,
                            ack,
                        } => {
                            write(&base_name, &path, &info);
                            mirrors.insert(path, info);
                            if let Some(ack) = ack {
                                let _ = ack.send(());
                            }
                        }
                        InfoJob::Gap { path, record } => {
                            if let Some(info) = mirrors.get_mut(&path) {
                                info.gaps.push(record);
                            }
                        }
                        InfoJob::Clock { path, record } => {
                            if let Some(info) = mirrors.get_mut(&path) {
                                info.clocks.push(record);
                            }
                        }
                        InfoJob::Host { path, record } => {
                            if let Some(info) = mirrors.get_mut(&path) {
                                info.host.push(record);
                            }
                        }
                        InfoJob::Clear { path } => {
                            if let Some(info) = mirrors.get_mut(&path) {
                                info.gaps.clear();
                                info.clocks.clear();
                                info.host.clear();
                            }
                        }
                        InfoJob::Save { base_name, path } => {
                            if let Some(info) = mirrors.get(&path) {
                                write(&base_name, &path, info);
                            }
                        }
                        InfoJob::SaveSync {
                            base_name,
                            path,
                            ack,
                        } => {
                            if let Some(info) = mirrors.get(&path) {
                                write(&base_name, &path, info);
                            }
                            let _ = ack.send(());
                        }
                        InfoJob::Flush { ack } => {
                            let _ = ack.send(());
                        }
                        InfoJob::Close { path } => {
                            mirrors.remove(&path);
                        }
                    }
                }
            })
            .context("spawn trace info writer")?;
        Ok(Self { sender })
    }

    fn init_sync(&self, base_name: &str, info_path: &Path, info: TraceInfo) {
        let (ack, wait) = mpsc::channel();
        let job = InfoJob::Init {
            base_name: base_name.to_string(),
            path: info_path.to_path_buf(),
            info,
            ack: Some(ack),
        };
        if self.sender.send(job).is_err() {
            error!("[{base_name}] trace info writer stopped");
            return;
        }
        let _ = wait.recv();
    }

    fn gap(&self, info_path: &Path, record: GapRecord) {
        let _ = self.sender.send(InfoJob::Gap {
            path: info_path.to_path_buf(),
            record,
        });
    }

    fn clock(&self, info_path: &Path, record: ClockRecord) {
        let _ = self.sender.send(InfoJob::Clock {
            path: info_path.to_path_buf(),
            record,
        });
    }

    fn host(&self, info_path: &Path, record: HostRecord) {
        let _ = self.sender.send(InfoJob::Host {
            path: info_path.to_path_buf(),
            record,
        });
    }

    fn clear(&self, info_path: &Path) {
        let _ = self.sender.send(InfoJob::Clear {
            path: info_path.to_path_buf(),
        });
    }

    fn save_sync(&self, base_name: &str, info_path: &Path) {
        let (ack, wait) = mpsc::channel();
        let job = InfoJob::SaveSync {
            base_name: base_name.to_string(),
            path: info_path.to_path_buf(),
            ack,
        };
        if self.sender.send(job).is_err() {
            error!("[{base_name}] trace info writer stopped");
            return;
        }
        let _ = wait.recv();
    }

    fn flush_sync(&self) {
        let (ack, wait) = mpsc::channel();
        if self.sender.send(InfoJob::Flush { ack }).is_ok() {
            let _ = wait.recv();
        }
    }

    fn close(&self, info_path: &Path) {
        let _ = self.sender.send(InfoJob::Close {
            path: info_path.to_path_buf(),
        });
    }

    fn save_async(&self, base_name: &str, info_path: &Path) -> bool {
        let job = InfoJob::Save {
            base_name: base_name.to_string(),
            path: info_path.to_path_buf(),
        };
        self.sender.send(job).is_ok()
    }
}

/// One log line returned by the trace pipeline. Console text carries its trace moment in `meta`.
#[derive(Debug, Clone)]
pub struct TraceLine {
    pub message: String,
    pub meta: Option<Value>,
}

impl TraceLine {
    pub(crate) fn plain(message: String) -> Self {
        Self {
            message,
            meta: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetaStatus {
    Waiting,
    Verified,
    Unchecked,
    Wrong,
}

enum FileWriteJob {
    Write {
        base_name: String,
        path: PathBuf,
        bytes: Vec<u8>,
    },
    Reset {
        base_name: String,
        path: PathBuf,
        ack: Option<mpsc::Sender<()>>,
    },
    Flush {
        ack: mpsc::Sender<()>,
    },
    /// Nothing more is written to this file for now: release its handle.
    Close {
        path: PathBuf,
    },
}

/// Writes trace bytes away from the capture lock, so disk stalls on the saturated
/// capture path cannot stall the UART reader that keeps the link drained.
#[derive(Clone)]
struct FileWriter {
    sender: mpsc::Sender<FileWriteJob>,
}

impl FileWriter {
    fn spawn() -> Result<Self> {
        let (sender, receiver) = mpsc::channel::<FileWriteJob>();
        std::thread::Builder::new()
            .name("trace-file-writer".to_string())
            .spawn(move || {
                let mut files: HashMap<PathBuf, File> = HashMap::new();
                while let Ok(job) = receiver.recv() {
                    match job {
                        FileWriteJob::Flush { ack } => {
                            let _ = ack.send(());
                        }
                        FileWriteJob::Close { path } => {
                            files.remove(&path);
                        }
                        FileWriteJob::Reset {
                            base_name,
                            path,
                            ack,
                        } => {
                            let result = (|| -> Result<()> {
                                let file = OpenOptions::new()
                                    .create(true)
                                    .write(true)
                                    .truncate(true)
                                    .open(&path)
                                    .with_context(|| format!("reset {}", path.display()))?;
                                files.insert(path.clone(), file);
                                Ok(())
                            })();
                            if let Err(error) = result {
                                error!("[{base_name}] reset file {}: {error}", path.display());
                            }
                            if let Some(ack) = ack {
                                let _ = ack.send(());
                            }
                        }
                        FileWriteJob::Write {
                            base_name,
                            path,
                            bytes,
                        } => {
                            if bytes.is_empty() {
                                continue;
                            }
                            let result = (|| -> Result<()> {
                                if !files.contains_key(&path) {
                                    let file = OpenOptions::new()
                                        .create(true)
                                        .append(true)
                                        .open(&path)
                                        .with_context(|| format!("open {}", path.display()))?;
                                    files.insert(path.clone(), file);
                                }
                                let file = files.get_mut(&path).expect("file just opened");
                                file.write_all(&bytes)?;
                                Ok(())
                            })();
                            if let Err(error) = result {
                                error!("[{base_name}] write {}: {error}", path.display());
                            }
                        }
                    }
                }
            })
            .context("spawn trace file writer")?;
        Ok(Self { sender })
    }

    fn write(&self, base_name: &str, path: &Path, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let job = FileWriteJob::Write {
            base_name: base_name.to_string(),
            path: path.to_path_buf(),
            bytes,
        };
        if self.sender.send(job).is_err() {
            error!("[{base_name}] file writer stopped");
        }
    }

    fn reset_sync(&self, base_name: &str, path: &Path) {
        let (ack, wait) = mpsc::channel();
        let job = FileWriteJob::Reset {
            base_name: base_name.to_string(),
            path: path.to_path_buf(),
            ack: Some(ack),
        };
        if self.sender.send(job).is_err() {
            error!("[{base_name}] file writer stopped");
            return;
        }
        let _ = wait.recv();
    }

    fn flush_sync(&self) {
        let (ack, wait) = mpsc::channel();
        if self.sender.send(FileWriteJob::Flush { ack }).is_ok() {
            let _ = wait.recv();
        }
    }

    fn close(&self, path: &Path) {
        let _ = self.sender.send(FileWriteJob::Close {
            path: path.to_path_buf(),
        });
    }
}

struct RawCapture {
    raw_path: PathBuf,
    spool_path: PathBuf,
    writer: FileWriter,
    active: bool,
    finished: bool,
}

impl RawCapture {
    fn new(session_dir: &Path, base_name: &str, writer: FileWriter) -> Self {
        Self {
            raw_path: session_dir.join(format!("{base_name}.raw")),
            spool_path: session_dir.join(format!(".{base_name}.raw.spool")),
            writer,
            active: false,
            finished: false,
        }
    }

    fn spool(&mut self, base_name: &str, bytes: &[u8]) {
        if bytes.is_empty() || self.finished {
            return;
        }
        self.writer
            .write(base_name, &self.spool_path, bytes.to_vec());
    }

    fn materialize(&mut self, base_name: &str) {
        self.active = true;
        self.writer.close(&self.spool_path);
        self.writer.flush_sync();
        if !self.spool_path.exists() {
            let _ = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.raw_path);
            return;
        }
        if let Err(error) = fs::rename(&self.spool_path, &self.raw_path) {
            if let Err(copy_error) = fs::copy(&self.spool_path, &self.raw_path) {
                error!(
                    "[{base_name}] materialize raw {}: {error}; copy: {copy_error}",
                    self.raw_path.display()
                );
            }
            let _ = fs::remove_file(&self.spool_path);
        }
    }

    fn write_raw(&mut self, base_name: &str, bytes: &[u8], sync: bool) {
        if bytes.is_empty() || self.finished {
            return;
        }
        if sync {
            match OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.raw_path)
            {
                Ok(mut file) => {
                    if let Err(error) = file.write_all(bytes) {
                        error!(
                            "[{base_name}] write raw {}: {error}",
                            self.raw_path.display()
                        );
                    }
                }
                Err(error) => error!(
                    "[{base_name}] open raw {}: {error}",
                    self.raw_path.display()
                ),
            }
        } else {
            self.writer.write(base_name, &self.raw_path, bytes.to_vec());
        }
    }

    fn finish(&mut self) {
        self.finished = true;
        self.writer.close(&self.spool_path);
        self.writer.close(&self.raw_path);
        self.writer.flush_sync();
        let _ = fs::remove_file(&self.spool_path);
    }
}

#[derive(Debug, Default)]
struct GapLimit {
    window: Option<Instant>,
    lines: u32,
    omitted: u32,
}

impl GapLimit {
    /// Report gaps left out once the one-second window has passed, even without a new gap.
    fn flush_expired(&mut self, lines: &mut Vec<String>) {
        if let Some(start) = self.window {
            if start.elapsed() >= std::time::Duration::from_secs(1) {
                self.report_omitted(lines);
                self.window = None;
                self.lines = 0;
            }
        }
    }

    fn report_omitted(&mut self, lines: &mut Vec<String>) {
        if self.omitted > 0 {
            lines.push(format!(
                "{} gaps not logged in the previous second",
                self.omitted
            ));
            self.omitted = 0;
        }
    }

    fn record(&mut self, now: Instant, lines: &mut Vec<String>) -> bool {
        if let Some(start) = self.window {
            if now.duration_since(start) < std::time::Duration::from_secs(1) {
                if self.lines < GAP_LINES_PER_SECOND {
                    self.lines += 1;
                    return true;
                }
                self.omitted += 1;
                return false;
            }
            self.report_omitted(lines);
            self.window = Some(now);
            self.lines = 1;
            return true;
        }
        self.window = Some(now);
        self.lines = 1;
        true
    }

    fn take_omitted(&mut self, lines: &mut Vec<String>) {
        self.report_omitted(lines);
        self.window = None;
        self.lines = 0;
    }
}

/// One opened trace segment (`dut`, `dut@2`, ...).
struct OpenTrace {
    name: String,
    base_name: String,
    ctf: File,
    ctf_path: PathBuf,
    metadata_path: PathBuf,
    info_path: PathBuf,
    gap_count: u64,
    last_clock: Option<ClockRecord>,
    last_host: Option<HostRecord>,
    event_bytes: u64,
    expected_hash: [u8; 8],
    status: MetaStatus,
    pending_events: Vec<u8>,
    pending_first_ts: Option<u64>,
    pending_last_ts: Option<u64>,
    pending_count: u64,
    event_count: u64,
    last_event_ns: Option<u64>,
    boot_id: Option<u32>,
    keep_early_gaps: bool,
    info_dirty: bool,
    last_info_save: Instant,
    info_writer: InfoWriter,
    file_writer: FileWriter,
}

impl OpenTrace {
    #[allow(clippy::too_many_arguments)]
    fn create(
        session_dir: &Path,
        base_name: &str,
        name: &str,
        metadata_bytes: &[u8],
        expected_hash: [u8; 8],
        inherited_clocks: Vec<ClockRecord>,
        inherited_host: Vec<HostRecord>,
        info_writer: InfoWriter,
        file_writer: FileWriter,
    ) -> Result<Self> {
        let ctf_path = session_dir.join(format!("{name}.ctf"));
        let metadata_path = session_dir.join(format!("{name}.metadata"));
        let info_path = session_dir.join(format!("{name}.trace.json"));

        let ctf = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&ctf_path)
            .with_context(|| format!("create trace {}", ctf_path.display()))?;
        fs::write(&metadata_path, metadata_bytes)
            .with_context(|| format!("write metadata snapshot {}", metadata_path.display()))?;

        let clocks: Vec<ClockRecord> = inherited_clocks
            .into_iter()
            .map(|mut clock| {
                clock.offset = 0;
                clock
            })
            .collect();
        let last_clock = clocks.last().cloned();
        let last_host = inherited_host.last().cloned();
        let info = TraceInfo {
            version: 1,
            gaps: Vec::new(),
            clocks,
            host: inherited_host,
        };
        info_writer.init_sync(base_name, &info_path, info);
        Ok(Self {
            name: name.to_string(),
            base_name: base_name.to_string(),
            ctf,
            ctf_path,
            metadata_path,
            info_path,
            gap_count: 0,
            last_clock,
            last_host,
            event_bytes: 0,
            expected_hash,
            status: MetaStatus::Waiting,
            pending_events: Vec::new(),
            pending_first_ts: None,
            pending_last_ts: None,
            pending_count: 0,
            event_count: 0,
            last_event_ns: None,
            boot_id: None,
            keep_early_gaps: false,
            info_dirty: false,
            last_info_save: Instant::now(),
            info_writer,
            file_writer,
        })
    }

    fn entry(&self) -> Value {
        let file = |path: &Path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        json!({
            "source": self.name,
            "ctf": file(&self.ctf_path),
            "metadata": file(&self.metadata_path),
            "info": file(&self.info_path),
        })
    }

    /// After the last save: the writers let go of the files.
    fn close(&self) {
        self.file_writer.close(&self.ctf_path);
        self.info_writer.close(&self.info_path);
    }

    fn save_info(&mut self) {
        self.info_writer.save_sync(&self.base_name, &self.info_path);
        self.info_dirty = false;
        self.last_info_save = Instant::now();
    }

    fn save_info_async(&mut self) -> bool {
        let ok = self
            .info_writer
            .save_async(&self.base_name, &self.info_path);
        if ok {
            self.info_dirty = false;
            self.last_info_save = Instant::now();
        }
        ok
    }

    fn mark_info_dirty(&mut self) {
        self.info_dirty = true;
    }

    fn flush_info_if_due(&mut self) {
        if self.info_dirty && self.last_info_save.elapsed() >= Duration::from_millis(900) {
            if self
                .info_writer
                .save_async(&self.base_name, &self.info_path)
            {
                self.info_dirty = false;
            }
            self.last_info_save = Instant::now();
        }
    }

    /// Persist dirty trace info before returning; only called while input is quiet.
    fn flush_info_if_due_sync(&mut self) {
        if self.info_dirty && self.last_info_save.elapsed() >= Duration::from_millis(900) {
            self.save_info();
        }
    }

    fn write_events(&mut self, bytes: &[u8], sync: bool) {
        if bytes.is_empty() {
            return;
        }
        if sync {
            if let Err(error) = self.ctf.write_all(bytes) {
                error!(
                    "[{}] write trace {}: {error}",
                    self.base_name,
                    self.ctf_path.display()
                );
            }
        } else {
            self.file_writer
                .write(&self.base_name, &self.ctf_path, bytes.to_vec());
        }
        self.event_bytes += bytes.len() as u64;
    }

    fn add_clock(&mut self, info: &Info) {
        let record = ClockRecord {
            offset: self.event_bytes,
            boot_id: info.boot_id,
            trace_ns: info.trace_ns,
            uptime_ticks: info.uptime_ticks,
            ticks_per_sec: info.ticks_per_sec,
        };
        self.info_writer.clock(&self.info_path, record.clone());
        self.last_clock = Some(record);
        self.mark_info_dirty();
    }

    fn add_host(&mut self, trace_ns: u64, host_ms: f64) {
        let record = HostRecord { trace_ns, host_ms };
        self.info_writer.host(&self.info_path, record.clone());
        self.last_host = Some(record);
        self.mark_info_dirty();
    }

    fn record_gap(&mut self, gap: Gap, limit: &mut GapLimit, lines: &mut Vec<String>) {
        let record = GapRecord {
            offset: gap.offset,
            reason: match gap.reason {
                GapReason::Link => "link",
                GapReason::Device => "device",
            },
            events: gap.events,
        };
        self.info_writer.gap(&self.info_path, record);
        self.gap_count += 1;
        self.mark_info_dirty();

        if limit.record(Instant::now(), lines) {
            let what = match gap.reason {
                GapReason::Link => "link".to_string(),
                GapReason::Device => format!(
                    "device, {} events",
                    gap.events.map(|n| n.to_string()).unwrap_or_default()
                ),
            };
            lines.push(format!("trace gap at byte {} ({what})", gap.offset));
        }
    }

    fn progress(&self) -> ProgressState {
        ProgressState {
            end: self.last_event_ns.unwrap_or(0),
            events: self.event_count,
            gaps: self.gap_count,
        }
    }

    fn flush_pending_events(&mut self, sync: bool) -> Vec<u8> {
        let pending = if self.pending_events.is_empty() {
            Vec::new()
        } else {
            std::mem::take(&mut self.pending_events)
        };
        if !pending.is_empty() {
            self.write_events(&pending, sync);
            self.event_count += self.pending_count;
            if let Some(last) = self.pending_last_ts {
                self.last_event_ns = Some(last);
            }
        }
        self.pending_first_ts = None;
        self.pending_last_ts = None;
        self.pending_count = 0;
        pending
    }

    fn decode_unchecked(
        &mut self,
        sync: bool,
        lines: &mut Vec<String>,
        hub: Option<&TraceHub>,
        session_id: &str,
    ) {
        self.status = MetaStatus::Unchecked;
        let pending = self.flush_pending_events(sync);
        if let Some(hub) = hub {
            let progress = self.progress();
            let bytes = hub.has_viewer(session_id, &self.name).then_some(pending);
            hub.push_events(session_id, &self.name, bytes, progress);
        }
        lines.push(format!(
            "metadata was not checked: no INFO arrived for {}",
            self.name
        ));
    }

    fn reset_ctf(&mut self) {
        self.file_writer.reset_sync(&self.base_name, &self.ctf_path);
        match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.ctf_path)
        {
            Ok(file) => self.ctf = file,
            Err(error) => error!(
                "[{}] truncate trace {}: {error}",
                self.base_name,
                self.ctf_path.display()
            ),
        }
    }

    fn metadata_mismatch(
        &mut self,
        raw: &mut RawCapture,
        lines: &mut Vec<String>,
        hub: Option<&TraceHub>,
        session_id: &str,
        metadata_bytes: &[u8],
    ) {
        self.status = MetaStatus::Wrong;
        self.pending_events.clear();
        self.pending_first_ts = None;
        self.pending_last_ts = None;
        self.pending_count = 0;
        self.event_count = 0;
        self.last_event_ns = None;
        self.event_bytes = 0;
        self.gap_count = 0;
        self.last_clock = None;
        self.last_host = None;
        self.reset_ctf();
        self.info_writer.clear(&self.info_path);
        self.save_info();
        if let Some(hub) = hub {
            hub.reset_trace(session_id, &self.name, metadata_bytes);
        }
        raw.materialize(&self.base_name);
        lines.push(format!(
            "metadata mismatch for {}: device hash does not match {}",
            self.name,
            self.metadata_path.display()
        ));
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_info(
        &mut self,
        info: Info,
        host_ms: f64,
        raw: &mut RawCapture,
        sync: bool,
        lines: &mut Vec<String>,
        hub: Option<&TraceHub>,
        session_id: &str,
        metadata_bytes: &[u8],
    ) {
        match self.status {
            MetaStatus::Waiting => {
                if info.metadata == self.expected_hash {
                    self.status = MetaStatus::Verified;
                    let pending = self.flush_pending_events(sync);
                    if let Some(hub) = hub {
                        if !pending.is_empty() {
                            let progress = self.progress();
                            let bytes = hub.has_viewer(session_id, &self.name).then_some(pending);
                            hub.push_events(session_id, &self.name, bytes, progress);
                        }
                        if hub.has_viewer(session_id, &self.name) {
                            hub.set_ticks(session_id, &self.name, info.ticks_per_sec);
                        }
                    }
                    self.add_clock(&info);
                    self.add_host(info.trace_ns, host_ms);
                    if let Some(hub) = hub {
                        if hub.has_viewer(session_id, &self.name) {
                            hub.clock(session_id, &self.name, info.trace_ns, host_ms);
                        }
                    }
                } else {
                    self.metadata_mismatch(raw, lines, hub, session_id, metadata_bytes);
                }
            }
            MetaStatus::Verified | MetaStatus::Unchecked => {
                if info.metadata == self.expected_hash {
                    self.status = MetaStatus::Verified;
                    if let Some(hub) = hub {
                        if hub.has_viewer(session_id, &self.name) {
                            hub.set_ticks(session_id, &self.name, info.ticks_per_sec);
                        }
                    }
                    self.add_clock(&info);
                    self.add_host(info.trace_ns, host_ms);
                    if let Some(hub) = hub {
                        if hub.has_viewer(session_id, &self.name) {
                            hub.clock(session_id, &self.name, info.trace_ns, host_ms);
                        }
                    }
                } else {
                    self.metadata_mismatch(raw, lines, hub, session_id, metadata_bytes);
                }
            }
            MetaStatus::Wrong => {}
        }
    }

    fn handle_events(
        &mut self,
        payload: &[u8],
        metadata: &Metadata,
        sync: bool,
        lines: &mut Vec<String>,
        hub: Option<&TraceHub>,
        session_id: &str,
    ) -> Option<u64> {
        let mut last = None;
        match self.status {
            MetaStatus::Wrong => {}
            MetaStatus::Waiting => {
                self.pending_events.extend_from_slice(payload);
                for event in metadata.events(payload) {
                    match event {
                        Ok(event) => {
                            self.pending_count += 1;
                            if self.pending_first_ts.is_none() {
                                self.pending_first_ts = Some(event.timestamp_ns);
                            }
                            self.pending_last_ts = Some(event.timestamp_ns);
                            last = Some(event.timestamp_ns);
                        }
                        Err(_) => break,
                    }
                }
                let span = match (self.pending_first_ts, self.pending_last_ts) {
                    (Some(first), Some(last)) => last.saturating_sub(first),
                    _ => 0,
                };
                if self.pending_events.len() >= PENDING_LIMIT_BYTES || span >= PENDING_SPAN_NS {
                    self.decode_unchecked(sync, lines, hub, session_id);
                }
            }
            MetaStatus::Verified | MetaStatus::Unchecked => {
                self.write_events(payload, sync);
                for event in metadata.events(payload) {
                    match event {
                        Ok(event) => {
                            self.event_count += 1;
                            last = Some(event.timestamp_ns);
                        }
                        Err(_) => break,
                    }
                }
                if let Some(time_ns) = last {
                    self.last_event_ns = Some(time_ns);
                }
                if let Some(hub) = hub {
                    let progress = self.progress();
                    let bytes = hub
                        .has_viewer(session_id, &self.name)
                        .then_some(payload.to_vec());
                    hub.push_events(session_id, &self.name, bytes, progress);
                }
            }
        }
        last
    }

    fn handle_gap(
        &mut self,
        mut gap: Gap,
        limit: &mut GapLimit,
        lines: &mut Vec<String>,
        hub: Option<&TraceHub>,
        session_id: &str,
    ) {
        match self.status {
            MetaStatus::Wrong => {}
            MetaStatus::Waiting => {
                if self.keep_early_gaps {
                    // A restarted boot's gaps precede its INFO: record them in the new segment.
                    gap.offset = self.event_bytes;
                    self.record_gap(gap, limit, lines);
                    if let Some(hub) = hub {
                        let progress = self.progress();
                        let gap = hub.has_viewer(session_id, &self.name).then_some(gap);
                        hub.push_gap(session_id, &self.name, gap, progress);
                    }
                } else {
                    // A gap before the first INFO is old bytes from before a reset:
                    // everything before it is dropped and the trace begins there.
                    self.pending_events.clear();
                    self.pending_first_ts = None;
                    self.pending_last_ts = None;
                    self.pending_count = 0;
                }
            }
            MetaStatus::Verified | MetaStatus::Unchecked => {
                gap.offset = self.event_bytes;
                self.record_gap(gap, limit, lines);
                if let Some(hub) = hub {
                    let progress = self.progress();
                    let gap = hub.has_viewer(session_id, &self.name).then_some(gap);
                    hub.push_gap(session_id, &self.name, gap, progress);
                }
            }
        }
    }
}

/// Metadata snapshot for one live trace source.
pub struct TraceSpec {
    pub source: String,
    pub metadata_bytes: Vec<u8>,
    pub link: String,
}

struct SourceState {
    base: String,
    metadata_bytes: Vec<u8>,
    metadata: Metadata,
    expected_hash: [u8; 8],
    decoder: FrameDecoder,
    swo: Option<SwoFilter>,
    seen_boot: bool,
    next_segment: u32,
    open: OpenTrace,
    raw: RawCapture,
    gap_limit: GapLimit,
    text: TextParser,
    last_event: Option<(String, u64)>,
}

impl SourceState {
    #[allow(clippy::too_many_arguments)]
    fn feed(
        &mut self,
        session_dir: &Path,
        bytes: &[u8],
        host_ms: f64,
        sync: bool,
        lines: &mut Vec<TraceLine>,
        hub: Option<&TraceHub>,
        session_id: &str,
    ) -> Vec<Value> {
        let mut warnings = Vec::new();
        self.gap_limit.flush_expired(&mut warnings);
        lines.extend(warnings.into_iter().map(TraceLine::plain));
        if self.raw.active {
            self.raw.write_raw(&self.base, bytes, sync);
        } else {
            self.raw.spool(&self.base, bytes);
        }
        let mut items = Vec::new();
        if let Some(swo) = &mut self.swo {
            let mut filtered = Vec::with_capacity(bytes.len());
            swo.push(bytes, &mut filtered);
            self.decoder.push(&filtered, &mut items);
        } else {
            self.decoder.push(bytes, &mut items);
        }
        let new_entries =
            self.apply_items(session_dir, items, host_ms, sync, lines, hub, session_id);
        self.open.flush_info_if_due();
        new_entries
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_items(
        &mut self,
        session_dir: &Path,
        items: Vec<Item>,
        host_ms: f64,
        sync: bool,
        lines: &mut Vec<TraceLine>,
        hub: Option<&TraceHub>,
        session_id: &str,
    ) -> Vec<Value> {
        let mut new_entries = Vec::new();
        for item in items {
            let mut warnings: Vec<String> = Vec::new();
            match item {
                Item::Boot { boot_id, .. } => {
                    if !self.seen_boot {
                        self.seen_boot = true;
                        self.open.boot_id = Some(boot_id);
                    } else {
                        self.last_event = None;
                        if sync {
                            self.open.file_writer.flush_sync();
                            self.open.save_info();
                        } else {
                            self.open.save_info_async();
                        }
                        let name = format!("{}@{}", self.base, self.next_segment);
                        self.next_segment += 1;
                        let info_writer = self.open.info_writer.clone();
                        let file_writer = self.open.file_writer.clone();
                        match OpenTrace::create(
                            session_dir,
                            &self.base,
                            &name,
                            &self.metadata_bytes,
                            self.expected_hash,
                            Vec::new(),
                            Vec::new(),
                            info_writer,
                            file_writer,
                        ) {
                            Ok(mut open) => {
                                open.boot_id = Some(boot_id);
                                open.keep_early_gaps = true;
                                let entry = open.entry();
                                let ended = std::mem::replace(&mut self.open, open);
                                ended.close();
                                if let Some(hub) = hub {
                                    hub.end_trace(session_id, &ended.name);
                                    hub.start_trace(session_id, &name, &self.metadata_bytes);
                                }
                                new_entries.push(entry);
                            }
                            Err(error) => {
                                error!("[{}] create trace segment {name}: {error}", self.base);
                            }
                        }
                    }
                }
                Item::Info(info) => {
                    self.open.handle_info(
                        info,
                        host_ms,
                        &mut self.raw,
                        sync,
                        &mut warnings,
                        hub,
                        session_id,
                        &self.metadata_bytes,
                    );
                    if self.open.status == MetaStatus::Wrong {
                        self.last_event = None;
                    }
                }
                Item::Events(payload) => {
                    let status = self.open.status;
                    let last = self.open.handle_events(
                        &payload,
                        &self.metadata,
                        sync,
                        &mut warnings,
                        hub,
                        session_id,
                    );
                    if status != MetaStatus::Wrong {
                        if let Some(time_ns) = last {
                            self.last_event = Some((self.open.name.clone(), time_ns));
                        }
                    }
                }
                Item::Text(payload) => {
                    for message in self.text.feed(&payload) {
                        let meta = self.last_event.as_ref().map(|(source, time_ns)| {
                            json!({"trace": {"source": source, "time_ns": time_ns}})
                        });
                        lines.push(TraceLine { message, meta });
                    }
                }
                Item::Gap(gap) => {
                    self.last_event = None;
                    self.open
                        .handle_gap(gap, &mut self.gap_limit, &mut warnings, hub, session_id);
                }
            }
            lines.extend(warnings.into_iter().map(TraceLine::plain));
        }
        new_entries
    }

    /// The link closed: finish any partial frame so the next connection starts at a frame boundary.
    fn disconnect(
        &mut self,
        session_dir: &Path,
        host_ms: f64,
        sync: bool,
        hub: Option<&TraceHub>,
        session_id: &str,
    ) -> (Vec<Value>, Vec<TraceLine>) {
        let mut lines = Vec::new();
        let mut items = Vec::new();
        self.decoder.push(&[0], &mut items);
        if self.swo.is_some() {
            self.swo = Some(SwoFilter::new(1));
        }
        let new_entries = self.apply_items(
            session_dir,
            items,
            host_ms,
            sync,
            &mut lines,
            hub,
            session_id,
        );
        self.open.file_writer.flush_sync();
        self.open.flush_info_if_due_sync();
        (new_entries, lines)
    }
}

pub fn host_ms_now() -> f64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    now.as_secs() as f64 * 1000.0 + now.subsec_nanos() as f64 / 1_000_000.0
}

fn session_id_from_dir(session_dir: &Path) -> String {
    session_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Live trace state for all `zephyr-trace` sources in the current session.
pub struct TraceManager {
    session_dir: PathBuf,
    session_id: String,
    hub: Option<Arc<TraceHub>>,
    sources: HashMap<String, SourceState>,
    session_traces: Vec<Value>,
    file_writer: FileWriter,
    closed: bool,
}

impl TraceManager {
    pub fn new(session_dir: &Path, specs: Vec<TraceSpec>) -> Result<Self> {
        let info_writer = InfoWriter::spawn()?;
        let file_writer = FileWriter::spawn()?;
        let mut sources = HashMap::new();
        let mut session_traces = Vec::new();
        for spec in specs {
            let text = std::str::from_utf8(&spec.metadata_bytes)
                .with_context(|| format!("metadata for {} is not UTF-8", spec.source))?;
            let metadata = Metadata::parse(text)
                .map_err(|error| anyhow::anyhow!("metadata for {}: {error}", spec.source))?;
            let digest = Sha256::digest(&spec.metadata_bytes);
            let mut expected_hash = [0u8; 8];
            expected_hash.copy_from_slice(&digest[..8]);
            let open = OpenTrace::create(
                session_dir,
                &spec.source,
                &spec.source,
                &spec.metadata_bytes,
                expected_hash,
                Vec::new(),
                Vec::new(),
                info_writer.clone(),
                file_writer.clone(),
            )?;
            session_traces.push(open.entry());
            let raw = RawCapture::new(session_dir, &spec.source, file_writer.clone());
            sources.insert(
                spec.source.clone(),
                SourceState {
                    base: spec.source,
                    metadata_bytes: spec.metadata_bytes,
                    metadata,
                    expected_hash,
                    decoder: FrameDecoder::new(),
                    swo: (spec.link == "swo").then(|| SwoFilter::new(1)),
                    seen_boot: false,
                    next_segment: 2,
                    open,
                    raw,
                    gap_limit: GapLimit::default(),
                    text: TextParser::new(),
                    last_event: None,
                },
            );
        }
        Ok(Self {
            session_dir: session_dir.to_path_buf(),
            session_id: session_id_from_dir(session_dir),
            hub: None,
            sources,
            session_traces,
            file_writer,
            closed: false,
        })
    }

    pub fn attach_hub(&mut self, hub: Arc<TraceHub>) {
        let session_id = self.session_id.clone();
        let mut names: Vec<String> = self.sources.keys().cloned().collect();
        names.sort();
        for name in names {
            if let Some(state) = self.sources.get(&name) {
                hub.start_trace(&session_id, &state.open.name, &state.metadata_bytes);
            }
        }
        self.hub = Some(hub);
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Whether this trace is the one a source is recording now; `dut` is finished once `dut@2` began.
    pub fn is_recording(&self, trace: &str) -> bool {
        self.sources.values().any(|state| state.open.name == trace)
    }

    /// Bring everything sent to the hub so far to disk, also what is still on its way to the writers, and also
    /// for traces that a restart of the device has just ended.
    pub fn persist_trace_info(&mut self) {
        self.file_writer.flush_sync();
        for state in self.sources.values_mut() {
            if state.open.info_dirty {
                state.open.save_info();
            }
        }
        // All sources share one info writer.
        if let Some(state) = self.sources.values().next() {
            state.open.info_writer.flush_sync();
        }
    }

    pub fn has_source(&self, source: &str) -> bool {
        self.sources.contains_key(source)
    }

    pub fn manifest_entries(&self) -> Vec<Value> {
        self.session_traces.clone()
    }

    pub fn feed(&mut self, source: &str, bytes: &[u8]) -> Vec<String> {
        self.feed_lines_inner(source, bytes, host_ms_now(), true)
            .into_iter()
            .map(|line| line.message)
            .collect()
    }

    /// Feed from a live source without blocking on disk writes.
    pub fn feed_lines(&mut self, source: &str, bytes: &[u8]) -> Vec<TraceLine> {
        self.feed_lines_at(source, bytes, host_ms_now())
    }

    /// Like `feed_lines`, with the host time at which the last byte was read.
    pub fn feed_lines_at(&mut self, source: &str, bytes: &[u8], host_ms: f64) -> Vec<TraceLine> {
        self.feed_lines_inner(source, bytes, host_ms, false)
    }

    fn feed_lines_inner(
        &mut self,
        source: &str,
        bytes: &[u8],
        host_ms: f64,
        sync: bool,
    ) -> Vec<TraceLine> {
        if self.closed {
            return Vec::new();
        }
        let mut lines = Vec::new();
        let session_dir = self.session_dir.clone();
        let hub = self.hub.clone();
        let session_id = self.session_id.clone();
        let new_entries = match self.sources.get_mut(source) {
            Some(state) => state.feed(
                &session_dir,
                bytes,
                host_ms,
                sync,
                &mut lines,
                hub.as_deref(),
                &session_id,
            ),
            None => Vec::new(),
        };
        if !new_entries.is_empty() {
            self.session_traces.extend(new_entries);
            self.sync_manifest();
        }
        lines
    }

    /// A tcp link closed: discard any partial frame at the connection boundary.
    pub fn disconnect(&mut self, source: &str) -> Vec<String> {
        self.disconnect_lines_inner(source, true)
            .into_iter()
            .map(|line| line.message)
            .collect()
    }

    pub fn disconnect_lines(&mut self, source: &str) -> Vec<TraceLine> {
        self.disconnect_lines_inner(source, false)
    }

    fn disconnect_lines_inner(&mut self, source: &str, sync: bool) -> Vec<TraceLine> {
        if self.closed {
            return Vec::new();
        }
        let session_dir = self.session_dir.clone();
        let hub = self.hub.clone();
        let session_id = self.session_id.clone();
        let (new_entries, lines) = match self.sources.get_mut(source) {
            Some(state) => state.disconnect(
                &session_dir,
                host_ms_now(),
                sync,
                hub.as_deref(),
                &session_id,
            ),
            None => (Vec::new(), Vec::new()),
        };
        if !new_entries.is_empty() {
            self.session_traces.extend(new_entries);
            self.sync_manifest();
        }
        lines
    }

    /// Periodic work for a source with no input: persist dirty trace info and report
    /// omitted gap warnings once their one-second window has passed.
    pub fn tick(&mut self, source: &str) -> Vec<String> {
        self.tick_inner(source, true)
    }

    /// Periodic work on the capture path; only queues info writes instead of waiting for disk.
    pub fn tick_async(&mut self, source: &str) -> Vec<String> {
        self.tick_inner(source, false)
    }

    fn tick_inner(&mut self, source: &str, sync: bool) -> Vec<String> {
        if self.closed {
            return Vec::new();
        }
        let mut lines = Vec::new();
        if let Some(state) = self.sources.get_mut(source) {
            state.gap_limit.flush_expired(&mut lines);
            if sync {
                state.open.file_writer.flush_sync();
                state.open.flush_info_if_due_sync();
            } else {
                state.open.flush_info_if_due();
            }
        }
        lines
    }

    /// Persist dirty trace info immediately and report omitted gap warnings.
    /// Used by a source that is blocked waiting for its link to return.
    pub fn flush_source(&mut self, source: &str) -> Vec<String> {
        if self.closed {
            return Vec::new();
        }
        let mut lines = Vec::new();
        if let Some(state) = self.sources.get_mut(source) {
            state.gap_limit.flush_expired(&mut lines);
            state.open.file_writer.flush_sync();
            if state.open.info_dirty {
                state.open.save_info();
            }
        }
        lines
    }

    /// Close the current session's traces and open fresh ones in `new_session_dir`.
    /// Each new `trace.json` starts with the last clock pair of the old one at offset 0.
    pub fn rotate(
        &mut self,
        new_session_dir: &Path,
    ) -> Result<(Vec<Value>, Vec<TraceWarning>, Vec<TraceWarning>)> {
        self.closed = false;
        let hub = self.hub.clone();
        let old_session_id = self.session_id.clone();
        let new_session_id = session_id_from_dir(new_session_dir);
        if let Some(hub) = &hub {
            hub.rotate_session(&new_session_id);
        }
        self.session_id = new_session_id.clone();
        let mut names: Vec<String> = self.sources.keys().cloned().collect();
        names.sort();
        let mut entries = Vec::new();
        let mut warnings = Vec::new();
        let mut new_warnings = Vec::new();
        for name in names {
            let state = self.sources.get_mut(&name).expect("source exists");
            let mut lines = Vec::new();
            if state.open.status == MetaStatus::Waiting && !state.open.pending_events.is_empty() {
                state
                    .open
                    .decode_unchecked(true, &mut lines, hub.as_deref(), &old_session_id);
            }
            state.gap_limit.take_omitted(&mut lines);
            let old_status = state.open.status;
            state.open.file_writer.flush_sync();
            state.open.save_info();
            state.open.close();
            let inherited = state.open.last_clock.clone().into_iter().collect();
            let inherited_host: Vec<HostRecord> =
                state.open.last_host.clone().into_iter().collect();
            state.raw.finish();
            let info_writer = state.open.info_writer.clone();
            let file_writer = state.open.file_writer.clone();
            let mut open = OpenTrace::create(
                new_session_dir,
                &state.base,
                &state.base,
                &state.metadata_bytes,
                state.expected_hash,
                inherited,
                inherited_host.clone(),
                info_writer,
                file_writer,
            )?;
            open.status = old_status;
            if let Some(hub) = &hub {
                let clocks = inherited_host
                    .iter()
                    .map(|host| (host.trace_ns, host.host_ms))
                    .collect();
                hub.start_trace_with_clocks(
                    &new_session_id,
                    &open.name,
                    &state.metadata_bytes,
                    clocks,
                );
            }
            for line in lines {
                warnings.push((name.clone(), line));
            }
            if old_status == MetaStatus::Wrong {
                new_warnings.push((
                    name.clone(),
                    format!(
                        "metadata mismatch for {}: device hash does not match {}",
                        open.name,
                        open.metadata_path.display()
                    ),
                ));
            }
            entries.push(open.entry());
            state.open = open;
            state.raw = RawCapture::new(new_session_dir, &state.base, self.file_writer.clone());
            state.raw.active = old_status == MetaStatus::Wrong;
            state.next_segment = 2;
            state.last_event = None;
        }
        self.session_dir = new_session_dir.to_path_buf();
        self.session_traces = entries.clone();
        Ok((entries, warnings, new_warnings))
    }

    /// Flush pending events at session end; returns warning lines to log.
    pub fn flush_all(&mut self) -> Vec<TraceWarning> {
        let mut out = Vec::new();
        let hub = self.hub.clone();
        let session_id = self.session_id.clone();
        let mut names: Vec<String> = self.sources.keys().cloned().collect();
        names.sort();
        for name in names {
            let state = self.sources.get_mut(&name).expect("source exists");
            let mut lines = Vec::new();
            if state.open.status == MetaStatus::Waiting && !state.open.pending_events.is_empty() {
                state
                    .open
                    .decode_unchecked(true, &mut lines, hub.as_deref(), &session_id);
            }
            state.gap_limit.take_omitted(&mut lines);
            state.open.file_writer.flush_sync();
            state.open.save_info();
            state.open.close();
            for line in lines {
                out.push((name.clone(), line));
            }
            state.raw.finish();
        }
        self.closed = true;
        out
    }

    fn sync_manifest(&self) {
        let path = self.session_dir.join("manifest.json");
        let Ok(text) = fs::read_to_string(&path) else {
            return;
        };
        let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        if let Some(object) = value.as_object_mut() {
            object.insert("traces".to_string(), json!(self.session_traces));
        }
        if let Ok(text) = serde_json::to_string_pretty(&value) {
            let _ = atomic_write_file(&path, text.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata_and_hash() -> (Vec<u8>, [u8; 8]) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/acceptance/trace/data/metadata-v4.5.0");
        let bytes = fs::read(path).unwrap();
        let digest = Sha256::digest(&bytes);
        let mut hash = [0u8; 8];
        hash.copy_from_slice(&digest[..8]);
        (bytes, hash)
    }

    fn cobs_encode(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut block: Vec<u8> = Vec::new();
        for &b in data {
            if b == 0 {
                out.push(block.len() as u8 + 1);
                out.extend_from_slice(&block);
                block.clear();
            } else {
                block.push(b);
                if block.len() == 254 {
                    out.push(0xFF);
                    out.extend_from_slice(&block);
                    block.clear();
                }
            }
        }
        out.push(block.len() as u8 + 1);
        out.extend_from_slice(&block);
        out
    }

    fn crc16(data: &[u8]) -> u16 {
        let mut crc: u16 = 0xFFFF;
        for &b in data {
            crc ^= u16::from(b) << 8;
            for _ in 0..8 {
                crc = if crc & 0x8000 != 0 {
                    (crc << 1) ^ 0x1021
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    fn frame(kind: u8, seq: u16, dropped: u32, payload: &[u8]) -> Vec<u8> {
        let mut raw = vec![kind];
        raw.extend_from_slice(&seq.to_le_bytes());
        raw.extend_from_slice(&dropped.to_le_bytes());
        raw.extend_from_slice(payload);
        let crc = crc16(&raw);
        raw.extend_from_slice(&crc.to_le_bytes());
        let mut enc = cobs_encode(&raw);
        enc.push(0);
        enc
    }

    fn info(boot: u32, hash: [u8; 8], seq: u16) -> Vec<u8> {
        info_dropped(boot, hash, seq, 0)
    }

    fn info_dropped(boot: u32, hash: [u8; 8], seq: u16, dropped: u32) -> Vec<u8> {
        let mut payload = vec![1, 0];
        payload.extend_from_slice(&boot.to_le_bytes());
        payload.extend_from_slice(&0u64.to_le_bytes());
        payload.extend_from_slice(&0u64.to_le_bytes());
        payload.extend_from_slice(&10_000u32.to_le_bytes());
        payload.extend_from_slice(&hash);
        frame(3, seq, dropped, &payload)
    }

    fn trace(seq: u16, payload: &[u8]) -> Vec<u8> {
        frame(1, seq, 0, payload)
    }

    fn temp_session(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "embed-log-trace-live-{tag}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manager(dir: &Path, metadata_bytes: Vec<u8>) -> TraceManager {
        TraceManager::new(
            dir,
            vec![TraceSpec {
                source: "dut".to_string(),
                metadata_bytes,
                link: "stream".to_string(),
            }],
        )
        .unwrap()
    }

    #[test]
    fn gap_offsets_are_per_file_after_restart_and_rotation() {
        let (metadata_bytes, hash) = metadata_and_hash();
        let dir = temp_session("gap-offsets");
        let next = temp_session("gap-offsets-next");
        let mut manager = manager(&dir, metadata_bytes);
        manager.feed("dut", &info(1, hash, 0));
        manager.feed("dut", &trace(1, b"AAAA"));
        let lines = manager.feed("dut", &trace(3, b"BBBB"));
        assert!(lines
            .iter()
            .any(|line| line.contains("trace gap at byte 4")));
        manager.feed("dut", &info(2, hash, 0));
        manager.feed("dut", &trace(1, b"CCCC"));
        let lines = manager.feed("dut", &trace(3, b"DDDD"));
        assert!(lines
            .iter()
            .any(|line| line.contains("trace gap at byte 4")));
        manager.flush_all();
        let info: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("dut@2.trace.json")).unwrap())
                .unwrap();
        assert_eq!(info["gaps"][0]["offset"], 4);
        let (_entries, warnings, _new_warnings) = manager.rotate(&next).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let lines = manager.feed("dut", &trace(5, b"EEEE"));
        assert!(lines
            .iter()
            .any(|line| line.contains("trace gap at byte 0")));
        manager.flush_all();
        let info: Value =
            serde_json::from_str(&fs::read_to_string(next.join("dut.trace.json")).unwrap())
                .unwrap();
        assert_eq!(info["gaps"][0]["offset"], 0);
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(next);
    }

    #[test]
    fn gap_before_first_info_drops_earlier_events_and_keeps_following_ones() {
        let (metadata_bytes, _) = metadata_and_hash();
        let dir = temp_session("gap-before-info");
        let mut manager = manager(&dir, metadata_bytes);
        manager.feed("dut", &trace(1, b"AAAA"));
        manager.feed("dut", &trace(3, b"BBBB"));
        manager.feed("dut", &trace(4, b"CCCC"));
        let warnings = manager.flush_all();
        assert!(warnings.iter().any(|(_, line)| line.contains("metadata")));
        assert_eq!(fs::read(dir.join("dut.ctf")).unwrap(), b"BBBBCCCC");
        let info: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("dut.trace.json")).unwrap()).unwrap();
        assert!(info["gaps"].as_array().unwrap().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn wrong_metadata_in_a_later_segment_keeps_raw_from_session_start() {
        let (metadata_bytes, hash) = metadata_and_hash();
        let dir = temp_session("wrong-later-segment");
        let mut manager = manager(&dir, metadata_bytes);
        let first = [info(1, hash, 0), trace(1, b"AAAA")].concat();
        let second = [b"\0".to_vec(), info(2, [0x11; 8], 0), trace(1, b"BBBB")].concat();
        manager.feed("dut", &first);
        let lines = manager.feed("dut", &second);
        assert!(lines.iter().any(|line| line.contains("metadata")));
        assert_eq!(
            fs::read(dir.join("dut.raw")).unwrap(),
            [first.as_slice(), second.as_slice()].concat()
        );
        assert_eq!(fs::read(dir.join("dut@2.ctf")).unwrap(), b"");
        assert_eq!(fs::read(dir.join("dut.ctf")).unwrap(), b"AAAA");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rotation_reports_unchecked_and_checks_info_hash_while_unchecked() {
        let (metadata_bytes, _) = metadata_and_hash();
        let dir = temp_session("rotate-unchecked");
        let next = temp_session("rotate-unchecked-next");
        let third = temp_session("rotate-wrong");
        let mut manager = manager(&dir, metadata_bytes);
        manager.feed("dut", &trace(1, b"AAAA"));
        let (_entries, warnings, _new_warnings) = manager.rotate(&next).unwrap();
        assert!(warnings
            .iter()
            .any(|(source, line)| source == "dut" && line.contains("metadata")));
        assert_eq!(fs::read(dir.join("dut.ctf")).unwrap(), b"AAAA");
        let bad = info(1, [0x22; 8], 2);
        let lines = manager.feed("dut", &bad);
        assert!(lines.iter().any(|line| line.contains("metadata")));
        assert_eq!(fs::read(next.join("dut.ctf")).unwrap(), b"");
        assert_eq!(fs::read(next.join("dut.raw")).unwrap(), bad);
        let info: Value =
            serde_json::from_str(&fs::read_to_string(next.join("dut.trace.json")).unwrap())
                .unwrap();
        assert!(info["clocks"].as_array().unwrap().is_empty());
        let (_entries, warnings, new_warnings) = manager.rotate(&third).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(new_warnings
            .iter()
            .any(|(source, line)| source == "dut" && line.contains("metadata")));
        let bytes = trace(3, b"CCCC");
        manager.feed("dut", &bytes);
        assert_eq!(fs::read(third.join("dut.raw")).unwrap(), bytes);
        assert_eq!(fs::read(third.join("dut.ctf")).unwrap(), b"");
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(next);
        let _ = fs::remove_dir_all(third);
    }

    #[test]
    fn rotation_reports_omitted_gap_lines() {
        let (metadata_bytes, hash) = metadata_and_hash();
        let dir = temp_session("rotate-gaps");
        let next = temp_session("rotate-gaps-next");
        let mut manager = manager(&dir, metadata_bytes);
        manager.feed("dut", &info(1, hash, 0));
        manager.feed("dut", &trace(1, b"A"));
        for index in 0..12u16 {
            manager.feed("dut", &trace(3 + 2 * index, b"B"));
        }
        let (_entries, warnings, _new_warnings) = manager.rotate(&next).unwrap();
        assert!(warnings
            .iter()
            .any(|(_, line)| line == "2 gaps not logged in the previous second"));
        let info: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("dut.trace.json")).unwrap()).unwrap();
        assert_eq!(info["gaps"].as_array().unwrap().len(), 12);
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(next);
    }

    #[test]
    fn wrong_metadata_keeps_text_and_new_boot_checks_its_own_hash() {
        let (metadata_bytes, hash) = metadata_and_hash();
        let dir = temp_session("wrong-text-new-boot");
        let mut manager = manager(&dir, metadata_bytes);
        let bad = [info(1, [0x11; 8], 0), trace(1, b"AAAA")].concat();
        let lines = manager.feed("dut", &bad);
        assert!(lines.iter().any(|line| line.contains("metadata")));
        let text = frame(2, 2, 0, b"hello\n");
        let lines = manager.feed("dut", &text);
        assert_eq!(lines, vec!["hello".to_string()]);
        assert_eq!(fs::read(dir.join("dut.ctf")).unwrap(), b"");
        let second = [info(2, hash, 0), trace(1, b"BBBB")].concat();
        let lines = manager.feed("dut", &second);
        assert!(lines.is_empty(), "{lines:?}");
        assert_eq!(fs::read(dir.join("dut.ctf")).unwrap(), b"");
        assert_eq!(fs::read(dir.join("dut@2.ctf")).unwrap(), b"BBBB");
        assert_eq!(
            fs::read(dir.join("dut.raw")).unwrap(),
            [bad, text, second].concat()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gap_limit_survives_a_device_restart() {
        let (metadata_bytes, hash) = metadata_and_hash();
        let dir = temp_session("gap-restart");
        let mut manager = manager(&dir, metadata_bytes);
        manager.feed("dut", &info(1, hash, 0));
        manager.feed("dut", &trace(1, b"A"));
        for index in 0..12u16 {
            manager.feed("dut", &trace(3 + 2 * index, b"B"));
        }
        manager.feed("dut", &info(2, hash, 0));
        manager.feed("dut", &trace(1, b"C"));
        let lines = manager.feed("dut", &trace(3, b"D"));
        assert!(
            !lines.iter().any(|line| line.contains("trace gap")),
            "{lines:?}"
        );
        let warnings = manager.flush_all();
        assert!(warnings
            .iter()
            .any(|(_, line)| line == "3 gaps not logged in the previous second"));
        let info: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("dut@2.trace.json")).unwrap())
                .unwrap();
        assert_eq!(info["gaps"].as_array().unwrap().len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gap_omitted_count_is_reported_after_the_window_without_a_new_gap() {
        let (metadata_bytes, hash) = metadata_and_hash();
        let dir = temp_session("gap-expired");
        let mut manager = manager(&dir, metadata_bytes);
        manager.feed("dut", &info(1, hash, 0));
        manager.feed("dut", &trace(1, b"A"));
        for index in 0..12u16 {
            manager.feed("dut", &trace(3 + 2 * index, b"B"));
        }
        std::thread::sleep(std::time::Duration::from_millis(1050));
        let lines = manager.feed("dut", &trace(26, b"C"));
        assert!(lines
            .iter()
            .any(|line| line == "2 gaps not logged in the previous second"));
        let lines = manager.feed("dut", &trace(28, b"D"));
        assert!(lines.iter().any(|line| line.contains("trace gap")));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gaps_reported_with_a_restarted_boots_info_are_kept() {
        let (metadata_bytes, hash) = metadata_and_hash();
        let dir = temp_session("restart-info-gaps");
        let mut manager = manager(&dir, metadata_bytes);
        manager.feed("dut", &info(1, hash, 0));
        manager.feed("dut", &trace(1, b"AAAA"));
        let lines = manager.feed("dut", &info_dropped(2, hash, 0, 5));
        assert!(
            lines
                .iter()
                .any(|line| line == "trace gap at byte 0 (device, 5 events)"),
            "{lines:?}"
        );
        manager.flush_all();
        let info: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("dut@2.trace.json")).unwrap())
                .unwrap();
        let gaps = info["gaps"].as_array().unwrap();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0]["offset"], 0);
        assert_eq!(gaps[0]["reason"], "device");
        assert_eq!(gaps[0]["events"], 5);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn many_device_gaps_are_batched_and_all_reach_trace_json() {
        let (metadata_bytes, hash) = metadata_and_hash();
        let dir = temp_session("many-gaps");
        let mut manager = manager(&dir, metadata_bytes);
        manager.feed("dut", &info(1, hash, 0));
        let payload = b"payload";
        let frames: Vec<Vec<u8>> = (0..4000u32)
            .map(|index| frame(1, (index + 1) as u16, index + 1, payload))
            .collect();
        let total_bytes: usize = frames.iter().map(Vec::len).sum();
        let start = Instant::now();
        let target = Duration::from_secs_f64(total_bytes as f64 / 300_000.0);
        let mut sent = 0usize;
        for frame in &frames {
            manager.feed("dut", frame);
            sent += frame.len();
            let deadline = start + Duration::from_secs_f64(sent as f64 / 300_000.0);
            let now = Instant::now();
            if deadline > now {
                std::thread::sleep(deadline - now);
            }
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < target + Duration::from_secs(1),
            "feeding 4000 device gaps at 300 kB/s took {elapsed:?}, expected about {target:?}"
        );
        assert_eq!(
            fs::read(dir.join("dut.ctf")).unwrap(),
            payload.repeat(frames.len())
        );
        manager.flush_all();
        let info: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("dut.trace.json")).unwrap()).unwrap();
        let gaps = info["gaps"].as_array().unwrap();
        assert_eq!(gaps.len(), frames.len());
        assert_eq!(gaps[0]["reason"], "device");
        assert_eq!(gaps[0]["events"], 1);
        assert_eq!(gaps[gaps.len() - 1]["events"], 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn flush_all_ignores_later_trace_input_so_files_agree() {
        let (metadata_bytes, hash) = metadata_and_hash();
        let dir = temp_session("flush-closed");
        let mut manager = manager(&dir, metadata_bytes);
        manager.feed("dut", &info(1, hash, 0));
        manager.feed("dut", &trace(1, b"AAAA"));
        manager.feed("dut", &trace(3, b"BBBB"));
        manager.flush_all();
        let ctf = fs::read(dir.join("dut.ctf")).unwrap();
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("dut.trace.json")).unwrap()).unwrap();
        assert_eq!(saved["gaps"].as_array().unwrap().len(), 1);
        assert_eq!(saved["clocks"].as_array().unwrap().len(), 1);
        assert!(manager.tick("dut").is_empty());
        assert!(manager.flush_source("dut").is_empty());
        assert!(manager
            .feed("dut", &[info(2, hash, 0), trace(1, b"CCCC")].concat())
            .is_empty());
        assert_eq!(fs::read(dir.join("dut.ctf")).unwrap(), ctf);
        let after: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("dut.trace.json")).unwrap()).unwrap();
        assert_eq!(after, saved);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn tick_persists_dirty_trace_info_when_input_is_quiet() {
        let (metadata_bytes, hash) = metadata_and_hash();
        let dir = temp_session("tick-quiet");
        let mut manager = manager(&dir, metadata_bytes);
        manager.feed("dut", &info(1, hash, 0));
        manager.feed("dut", &trace(1, b"AAAA"));
        manager.feed("dut", &trace(3, b"BBBB"));
        std::thread::sleep(Duration::from_millis(950));
        assert!(manager.tick("dut").is_empty());
        let info: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("dut.trace.json")).unwrap()).unwrap();
        assert_eq!(info["gaps"].as_array().unwrap().len(), 1);
        assert_eq!(info["clocks"].as_array().unwrap().len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_snapshot_waits_for_info_that_is_still_being_written() {
        let dir = temp_session("snapshot-barrier");
        let (metadata, _) = metadata_and_hash();
        let mut manager = manager(&dir, metadata);
        {
            let state = manager.sources.values_mut().next().unwrap();
            for offset in 0..200_000 {
                state.open.info_writer.gap(
                    &state.open.info_path,
                    GapRecord {
                        offset,
                        reason: "device",
                        events: Some(1),
                    },
                );
            }
            state.open.mark_info_dirty();
            state.open.save_info_async();
        }
        manager.persist_trace_info();
        let path = manager
            .sources
            .values()
            .next()
            .unwrap()
            .open
            .info_path
            .clone();
        let info: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(info["gaps"].as_array().unwrap().len(), 200_000);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restart_gaps_are_cleared_by_metadata_mismatch() {
        let (metadata_bytes, hash) = metadata_and_hash();
        let dir = temp_session("restart-info-gaps-wrong");
        let mut manager = manager(&dir, metadata_bytes);
        manager.feed("dut", &info(1, hash, 0));
        let lines = manager.feed("dut", &info_dropped(2, [0x33; 8], 0, 5));
        assert!(
            lines.iter().any(|line| line.contains("trace gap")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("metadata")),
            "{lines:?}"
        );
        let info: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("dut@2.trace.json")).unwrap())
                .unwrap();
        assert!(info["gaps"].as_array().unwrap().is_empty());
        let _ = fs::remove_dir_all(dir);
    }
}
