//! Trace tags of the exported report (`docs/trace-viewer.md`, "Trace in the exported report").

use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};
use base64::Engine;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::trace_lib::Metadata;

const TRACE_WASM: &[u8] = include_bytes!("../../../embed-log-trace-wasm/dist/trace.wasm");
const TRACE_PART_CHARS: usize = 4_000_000;
static TRACE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Removes a temporary trace file when dropped.
pub(super) struct TempCleanup(PathBuf);

impl Drop for TempCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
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

#[derive(Debug, Clone, Deserialize)]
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

#[derive(Debug, Clone, Deserialize)]
struct HostInfo {
    trace_ns: u64,
    host_ms: f64,
}

struct TraceSnapshot {
    source: String,
    metadata_text: String,
    metadata: Metadata,
    ticks: Option<u32>,
    gaps: Vec<GapInfo>,
    host: Vec<HostInfo>,
    ctf_path: PathBuf,
    ctf_file: String,
    ctf_len: u64,
}

struct FullTrace {
    snapshot: TraceSnapshot,
    total_bytes: u64,
    total_events: u64,
    full_chars: u64,
    temp_gzip: PathBuf,
}

enum TraceWork {
    Error { source: String, error: String },
    Ready(Box<FullTrace>),
}

enum PartsSource {
    FullTemp(PathBuf),
    Cut {
        ctf_path: PathBuf,
        start: u64,
        end: u64,
    },
    None,
}

struct ReadyPlan {
    metadata_text: String,
    ticks: Option<u32>,
    gaps: Vec<Value>,
    host: Vec<Value>,
    events: u64,
    total_events: u64,
    complete: bool,
    parts: PartsSource,
}

enum TracePlanKind {
    Error(String),
    Ready(ReadyPlan),
}

struct TracePlan {
    source: String,
    kind: TracePlanKind,
}

/// Prepared trace tags, together with the temporary files they refer to.
pub(super) struct TraceExport {
    plans: Vec<TracePlan>,
    cleanups: Vec<TempCleanup>,
}

impl Drop for TraceExport {
    fn drop(&mut self) {
        self.cleanups.clear();
    }
}

impl TraceExport {
    pub(super) fn empty() -> Self {
        Self {
            plans: Vec::new(),
            cleanups: Vec::new(),
        }
    }

    /// Snapshot and compress every trace of the session. Unreadable traces become error tags.
    pub(super) fn prepare(trace_dir: &Path, temp_dir: &Path, max_mb: f64) -> Result<Self> {
        if !max_mb.is_finite() || max_mb < 0.0 {
            bail!("max-trace-mb must be a non-negative number");
        }
        let max_chars = (max_mb * 1_000_000.0).floor() as u64;

        let manifest_path = trace_dir.join("manifest.json");
        let text = fs::read_to_string(&manifest_path)
            .with_context(|| format!("read manifest {}", manifest_path.display()))?;
        let manifest: Value = serde_json::from_str(&text)
            .with_context(|| format!("parse manifest {}", manifest_path.display()))?;
        let entries = manifest
            .get("traces")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut cleanups = Vec::new();
        if entries.is_empty() {
            return Ok(Self::empty());
        }

        let mut work = Vec::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            let source = entry
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            match snapshot_entry(trace_dir, entry) {
                Ok(snapshot) => {
                    let gz_path = temp_path(temp_dir, &format!("trace-{index}.gz"));
                    cleanups.push(TempCleanup(gz_path.clone()));
                    match compress_full(&snapshot, &gz_path) {
                        Ok((total_bytes, total_events, compressed_bytes)) => {
                            let full_chars = base64_char_count(compressed_bytes);
                            work.push(TraceWork::Ready(Box::new(FullTrace {
                                snapshot,
                                total_bytes,
                                total_events,
                                full_chars,
                                temp_gzip: gz_path,
                            })));
                        }
                        Err(error) => work.push(TraceWork::Error {
                            source: snapshot.source,
                            error,
                        }),
                    }
                }
                Err(error) => work.push(TraceWork::Error { source, error }),
            }
        }

        let mut full_chars = vec![0u64; work.len()];
        let mut ready_indices = Vec::new();
        for (index, item) in work.iter().enumerate() {
            if let TraceWork::Ready(full) = item {
                full_chars[index] = full.full_chars;
                ready_indices.push(index);
            }
        }
        let budgets = allocate_budgets(&ready_indices, &full_chars, max_chars);

        let mut plans = Vec::with_capacity(work.len());
        for (index, item) in work.into_iter().enumerate() {
            match item {
                TraceWork::Error { source, error } => plans.push(TracePlan {
                    source,
                    kind: TracePlanKind::Error(error),
                }),
                TraceWork::Ready(full) => {
                    let full = *full;
                    let budget = budgets[index];
                    if budget >= full.full_chars {
                        let gaps = full.snapshot.gaps.iter().map(gap_json).collect();
                        let host = full.snapshot.host.iter().map(host_json).collect();
                        plans.push(TracePlan {
                            source: full.snapshot.source.clone(),
                            kind: TracePlanKind::Ready(ReadyPlan {
                                metadata_text: full.snapshot.metadata_text,
                                ticks: full.snapshot.ticks,
                                gaps,
                                host,
                                events: full.total_events,
                                total_events: full.total_events,
                                complete: true,
                                parts: PartsSource::FullTemp(full.temp_gzip),
                            }),
                        });
                    } else {
                        let bounds_path = temp_path(temp_dir, &format!("trace-bounds-{index}.bin"));
                        cleanups.push(TempCleanup(bounds_path.clone()));
                        let cut = (|| -> std::result::Result<(u64, u64), String> {
                            let entries = build_boundaries(
                                &full.snapshot,
                                full.total_bytes,
                                full.total_events,
                                &bounds_path,
                            )?;
                            let mut bounds = BoundaryIndex::open(&bounds_path, entries)?;
                            choose_cut(&full, budget, &mut bounds, &full.snapshot)
                        })();
                        match cut {
                            Ok((cut_offset, cut_cum)) => {
                                let kept_events = full.total_events.saturating_sub(cut_cum);
                                let gaps = full
                                    .snapshot
                                    .gaps
                                    .iter()
                                    .filter(|gap| gap.offset >= cut_offset)
                                    .map(|gap| {
                                        json!({
                                            "offset": gap.offset - cut_offset,
                                            "reason": gap.reason,
                                            "events": gap.events,
                                        })
                                    })
                                    .collect();
                                let host = full.snapshot.host.iter().map(host_json).collect();
                                plans.push(TracePlan {
                                    source: full.snapshot.source.clone(),
                                    kind: TracePlanKind::Ready(ReadyPlan {
                                        metadata_text: full.snapshot.metadata_text,
                                        ticks: full.snapshot.ticks,
                                        gaps,
                                        host,
                                        events: kept_events,
                                        total_events: full.total_events,
                                        complete: false,
                                        parts: if budget < 28 {
                                            PartsSource::None
                                        } else {
                                            PartsSource::Cut {
                                                ctf_path: full.snapshot.ctf_path.clone(),
                                                start: cut_offset,
                                                end: full.total_bytes,
                                            }
                                        },
                                    }),
                                });
                            }
                            Err(error) => plans.push(TracePlan {
                                source: full.snapshot.source.clone(),
                                kind: TracePlanKind::Error(error),
                            }),
                        }
                    }
                }
            }
        }
        Ok(Self { plans, cleanups })
    }

    /// Write all trace tags in order, streaming compressed data straight into the report.
    pub(super) fn write_tags<W: Write>(&self, out: &mut W) -> Result<()> {
        if self.plans.is_empty() {
            return Ok(());
        }
        writeln!(
            out,
            "<script type=\"text/plain\" id=\"trace-wasm\">{}</script>",
            wasm_base64()
        )?;
        for plan in &self.plans {
            let attr = escape_attr(&plan.source);
            match &plan.kind {
                TracePlanKind::Error(error) => {
                    let value = json!({"source": &plan.source, "error": error});
                    writeln!(
                        out,
                        "<script type=\"application/json\" data-trace=\"{}\">{}</script>",
                        attr,
                        safe_json(&value)?
                    )?;
                }
                TracePlanKind::Ready(ready) => {
                    let value = json!({
                        "source": &plan.source,
                        "metadata": &ready.metadata_text,
                        "ticks_per_sec": ready.ticks,
                        "gaps": &ready.gaps,
                        "host": &ready.host,
                        "events": ready.events,
                        "total_events": ready.total_events,
                        "complete": ready.complete,
                    });
                    writeln!(
                        out,
                        "<script type=\"application/json\" data-trace=\"{}\">{}</script>",
                        attr,
                        safe_json(&value)?
                    )?;
                    match &ready.parts {
                        PartsSource::FullTemp(path) => {
                            let file = File::open(path)?;
                            let mut sink = Base64Sink::new(out, attr.clone());
                            let mut reader = BufReader::new(file);
                            std::io::copy(&mut reader, &mut sink)?;
                            sink.finish()?;
                        }
                        PartsSource::Cut {
                            ctf_path,
                            start,
                            end,
                        } => {
                            let mut file = File::open(ctf_path)?;
                            file.seek(SeekFrom::Start(*start))?;
                            let mut reader = BufReader::new(file.take(end.saturating_sub(*start)));
                            let sink = Base64Sink::new(out, attr.clone());
                            let mut encoder = GzEncoder::new(sink, Compression::default());
                            std::io::copy(&mut reader, &mut encoder)?;
                            let mut sink = encoder.finish()?;
                            sink.finish()?;
                        }
                        PartsSource::None => {}
                    }
                }
            }
        }
        Ok(())
    }
}

fn temp_path(dir: &Path, suffix: &str) -> PathBuf {
    let nonce = TRACE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(
        ".embed-log-trace-{}-{}-{}",
        std::process::id(),
        nonce,
        suffix
    ))
}

fn trace_file_name(name: &str, key: &str) -> std::result::Result<String, String> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || name.contains('\\')
    {
        return Err(format!("trace entry {key} is not a file name"));
    }
    Ok(name.to_string())
}

fn trace_entry_file(entry: &Value, key: &str) -> std::result::Result<String, String> {
    let name = entry
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("trace entry missing {key}"))?;
    trace_file_name(name, key)
}

fn snapshot_entry(trace_dir: &Path, entry: &Value) -> std::result::Result<TraceSnapshot, String> {
    let source = entry
        .get("source")
        .and_then(Value::as_str)
        .ok_or_else(|| "trace entry missing source".to_string())?
        .to_string();
    let metadata_file = trace_entry_file(entry, "metadata")?;
    let ctf_file = trace_entry_file(entry, "ctf")?;
    let info_file = match entry.get("info").and_then(Value::as_str) {
        Some(name) => trace_file_name(name, "info")?,
        None => Path::new(&ctf_file)
            .with_extension("trace.json")
            .to_string_lossy()
            .into_owned(),
    };

    let metadata_bytes = fs::read(trace_dir.join(&metadata_file))
        .map_err(|error| format!("read trace metadata {metadata_file}: {error}"))?;
    let metadata_text = String::from_utf8(metadata_bytes)
        .map_err(|error| format!("metadata {metadata_file} is not UTF-8: {error}"))?;
    let metadata = Metadata::parse(&metadata_text)
        .map_err(|error| format!("metadata {metadata_file}: {error}"))?;

    let info_path = trace_dir.join(&info_file);
    let info: TraceInfoFile = if info_path.is_file() {
        let text = fs::read_to_string(&info_path)
            .map_err(|error| format!("read trace info {info_file}: {error}"))?;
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

    for gap in &info.gaps {
        match gap.reason.as_str() {
            "link" | "device" => {}
            other => {
                return Err(format!(
                    "trace info {info_file}: unknown gap reason {other:?}"
                ))
            }
        }
    }
    let ticks = info
        .clocks
        .last()
        .map(|clock| clock.ticks_per_sec)
        .filter(|ticks| *ticks > 0);

    let ctf_path = trace_dir.join(&ctf_file);
    let ctf_len = fs::metadata(&ctf_path)
        .map_err(|error| format!("read trace {ctf_file}: {error}"))?
        .len();

    Ok(TraceSnapshot {
        source,
        metadata_text,
        metadata,
        ticks,
        gaps: info.gaps,
        host: info.host,
        ctf_path,
        ctf_file,
        ctf_len,
    })
}

fn gap_json(gap: &GapInfo) -> Value {
    json!({
        "offset": gap.offset,
        "reason": gap.reason,
        "events": gap.events,
    })
}

fn host_json(host: &HostInfo) -> Value {
    json!({
        "trace_ns": host.trace_ns,
        "host_ms": host.host_ms,
    })
}

struct CountingWriter<W: Write> {
    inner: W,
    count: u64,
}

impl<W: Write> CountingWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, count: 0 }
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.count += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn base64_char_count(bytes: u64) -> u64 {
    ((bytes.saturating_add(2)) / 3).saturating_mul(4)
}

fn check_pending(
    metadata: &Metadata,
    pending: &[u8],
    base: u64,
    file_name: &str,
) -> std::result::Result<(), String> {
    if pending.is_empty() {
        return Ok(());
    }
    match metadata.events(pending).next() {
        None => Ok(()),
        Some(Err(error)) => {
            if error.reason.starts_with("truncated") {
                Ok(())
            } else {
                Err(format!(
                    "decode trace {}: byte {}: {}",
                    file_name,
                    base + error.offset as u64,
                    error.reason
                ))
            }
        }
        Some(Ok(_)) => Err(format!(
            "decode trace {}: byte {}: bytes after whole events",
            file_name, base
        )),
    }
}

fn compress_full(
    snapshot: &TraceSnapshot,
    temp_path: &Path,
) -> std::result::Result<(u64, u64, u64), String> {
    let temp = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(temp_path)
        .map_err(|error| format!("create trace export temp {}: {error}", temp_path.display()))?;
    let mut encoder = GzEncoder::new(
        CountingWriter::new(BufWriter::new(temp)),
        Compression::default(),
    );
    let file = File::open(&snapshot.ctf_path)
        .map_err(|error| format!("read trace {}: {error}", snapshot.ctf_file))?;
    let mut reader = BufReader::new(file.take(snapshot.ctf_len));
    let mut pending = Vec::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut base = 0u64;
    let mut events = 0u64;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| format!("read trace {}: {error}", snapshot.ctf_file))?;
        if read == 0 {
            break;
        }
        pending.extend_from_slice(&buffer[..read]);
        let pos = snapshot.metadata.whole_events(&pending);
        if pos > 0 {
            for event in snapshot.metadata.events(&pending[..pos]) {
                match event {
                    Ok(_) => events += 1,
                    Err(error) => {
                        return Err(format!(
                            "decode trace {}: byte {}: {}",
                            snapshot.ctf_file,
                            base + error.offset as u64,
                            error.reason
                        ))
                    }
                }
            }
            encoder
                .write_all(&pending[..pos])
                .map_err(|error| format!("compress trace {}: {error}", snapshot.ctf_file))?;
            base += pos as u64;
            pending.drain(..pos);
        }
        check_pending(&snapshot.metadata, &pending, base, &snapshot.ctf_file)?;
    }
    check_pending(&snapshot.metadata, &pending, base, &snapshot.ctf_file)?;
    let mut counter = encoder
        .finish()
        .map_err(|error| format!("finish compressed trace {}: {error}", snapshot.ctf_file))?;
    counter
        .flush()
        .map_err(|error| format!("write compressed trace {}: {error}", snapshot.ctf_file))?;
    Ok((base, events, counter.count))
}

fn compressed_suffix_chars(
    ctf_path: &Path,
    start: u64,
    end: u64,
) -> std::result::Result<u64, String> {
    let mut file = File::open(ctf_path)
        .map_err(|error| format!("read trace {}: {error}", ctf_path.display()))?;
    file.seek(SeekFrom::Start(start))
        .map_err(|error| format!("seek trace {}: {error}", ctf_path.display()))?;
    let mut reader = BufReader::new(file.take(end.saturating_sub(start)));
    let mut encoder = GzEncoder::new(CountingWriter::new(std::io::sink()), Compression::default());
    std::io::copy(&mut reader, &mut encoder)
        .map_err(|error| format!("compress trace {}: {error}", ctf_path.display()))?;
    let counter = encoder
        .finish()
        .map_err(|error| format!("finish compressed trace {}: {error}", ctf_path.display()))?;
    Ok(base64_char_count(counter.count))
}

fn write_boundary<W: Write>(writer: &mut W, offset: u64, cum_events: u64) -> std::io::Result<()> {
    writer.write_all(&offset.to_le_bytes())?;
    writer.write_all(&cum_events.to_le_bytes())
}

fn build_boundaries(
    snapshot: &TraceSnapshot,
    total_bytes: u64,
    total_events: u64,
    temp_path: &Path,
) -> std::result::Result<u64, String> {
    let temp = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(temp_path)
        .map_err(|error| {
            format!(
                "create trace boundary temp {}: {error}",
                temp_path.display()
            )
        })?;
    let mut writer = BufWriter::new(temp);
    let entries = if let Some(header_size) = packet_header_size(&snapshot.metadata_text) {
        scan_framed_boundaries(
            &mut writer,
            snapshot,
            header_size,
            total_bytes,
            total_events,
        )?
    } else {
        scan_unframed_boundaries(&mut writer, snapshot, total_bytes, total_events)?
    };
    writer
        .flush()
        .map_err(|error| format!("write trace boundaries {}: {error}", temp_path.display()))?;
    Ok(entries)
}

fn scan_unframed_boundaries<W: Write>(
    writer: &mut W,
    snapshot: &TraceSnapshot,
    expected_bytes: u64,
    expected_events: u64,
) -> std::result::Result<u64, String> {
    let file = File::open(&snapshot.ctf_path)
        .map_err(|error| format!("read trace {}: {error}", snapshot.ctf_file))?;
    let mut reader = BufReader::new(file.take(snapshot.ctf_len));
    let mut pending = Vec::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut base = 0u64;
    let mut events = 0u64;
    let mut entries = 0u64;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| format!("read trace {}: {error}", snapshot.ctf_file))?;
        if read == 0 {
            break;
        }
        pending.extend_from_slice(&buffer[..read]);
        let pos = snapshot.metadata.whole_events(&pending);
        if pos > 0 {
            for event in snapshot.metadata.events(&pending[..pos]) {
                match event {
                    Ok(event) => {
                        write_boundary(writer, base + event.offset as u64, events)
                            .map_err(|error| format!("write trace boundaries: {error}"))?;
                        entries += 1;
                        events += 1;
                    }
                    Err(error) => {
                        return Err(format!(
                            "decode trace {}: byte {}: {}",
                            snapshot.ctf_file,
                            base + error.offset as u64,
                            error.reason
                        ))
                    }
                }
            }
            base += pos as u64;
            pending.drain(..pos);
        }
    }
    write_boundary(writer, base, events)
        .map_err(|error| format!("write trace boundaries: {error}"))?;
    entries += 1;
    if base != expected_bytes || events != expected_events {
        return Err(format!(
            "trace {} changed while exporting",
            snapshot.ctf_file
        ));
    }
    Ok(entries)
}

fn scan_framed_boundaries<W: Write>(
    writer: &mut W,
    snapshot: &TraceSnapshot,
    header_size: usize,
    expected_bytes: u64,
    expected_events: u64,
) -> std::result::Result<u64, String> {
    let file = File::open(&snapshot.ctf_path)
        .map_err(|error| format!("read trace {}: {error}", snapshot.ctf_file))?;
    let mut reader = BufReader::new(file.take(expected_bytes));
    let mut pos = 0u64;
    let mut cum_events = 0u64;
    let mut entries = 0u64;
    while pos < expected_bytes {
        let remaining = expected_bytes - pos;
        if remaining < 4 {
            return Err(format!(
                "decode trace {}: byte {}: truncated packet header",
                snapshot.ctf_file, pos
            ));
        }
        let mut header = [0u8; 4];
        reader
            .read_exact(&mut header)
            .map_err(|error| format!("read trace {}: {error}", snapshot.ctf_file))?;
        let bits = u16::from_le_bytes([header[2], header[3]]);
        if bits % 8 != 0 {
            return Err(format!(
                "decode trace {}: byte {}: packet size is not a whole number of bytes",
                snapshot.ctf_file, pos
            ));
        }
        let size = usize::from(bits) / 8;
        if size < header_size || pos + size as u64 > expected_bytes {
            return Err(format!(
                "decode trace {}: byte {}: truncated packet",
                snapshot.ctf_file, pos
            ));
        }
        let mut packet = Vec::with_capacity(size);
        packet.extend_from_slice(&header);
        if size > header.len() {
            let mut rest = vec![0u8; size - header.len()];
            reader
                .read_exact(&mut rest)
                .map_err(|error| format!("read trace {}: {error}", snapshot.ctf_file))?;
            packet.extend_from_slice(&rest);
        }
        write_boundary(writer, pos, cum_events)
            .map_err(|error| format!("write trace boundaries: {error}"))?;
        entries += 1;
        let mut packet_events = 0u64;
        for event in snapshot.metadata.events(&packet) {
            match event {
                Ok(_) => packet_events += 1,
                Err(error) => {
                    return Err(format!(
                        "decode trace {}: byte {}: {}",
                        snapshot.ctf_file,
                        pos + error.offset as u64,
                        error.reason
                    ))
                }
            }
        }
        cum_events += packet_events;
        pos += size as u64;
    }
    write_boundary(writer, pos, cum_events)
        .map_err(|error| format!("write trace boundaries: {error}"))?;
    entries += 1;
    if cum_events != expected_events {
        return Err(format!(
            "trace {} changed while exporting",
            snapshot.ctf_file
        ));
    }
    Ok(entries)
}

struct BoundaryIndex {
    file: File,
    entries: u64,
}

impl BoundaryIndex {
    fn open(path: &Path, entries: u64) -> std::result::Result<Self, String> {
        let file = File::open(path)
            .map_err(|error| format!("open trace boundaries {}: {error}", path.display()))?;
        Ok(Self { file, entries })
    }

    fn get(&mut self, index: u64) -> std::result::Result<(u64, u64), String> {
        let offset = index
            .checked_mul(16)
            .ok_or_else(|| "trace boundary index overflow".to_string())?;
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|error| format!("seek trace boundaries: {error}"))?;
        let mut buf = [0u8; 16];
        self.file
            .read_exact(&mut buf)
            .map_err(|error| format!("read trace boundaries: {error}"))?;
        let offset = u64::from_le_bytes(buf[..8].try_into().unwrap());
        let cum = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        Ok((offset, cum))
    }
}

fn choose_cut(
    full: &FullTrace,
    budget: u64,
    bounds: &mut BoundaryIndex,
    snapshot: &TraceSnapshot,
) -> std::result::Result<(u64, u64), String> {
    let entries = bounds.entries;
    if entries == 0 {
        return Err(format!("trace {} has no boundaries", snapshot.source));
    }
    let mut lo = 0u64;
    let mut hi = entries;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (offset, _) = bounds.get(mid)?;
        let chars = compressed_suffix_chars(&snapshot.ctf_path, offset, full.total_bytes)?;
        if chars <= budget {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let index = if lo < entries { lo } else { entries - 1 };
    bounds.get(index)
}

fn allocate_budgets(ready_indices: &[usize], full_chars: &[u64], max_chars: u64) -> Vec<u64> {
    let mut budgets = vec![0u64; full_chars.len()];
    let mut active = ready_indices.to_vec();
    let mut remaining = max_chars;
    loop {
        if active.is_empty() {
            break;
        }
        let count = active.len() as u64;
        let share = remaining / count;
        let fitting: Vec<usize> = active
            .iter()
            .copied()
            .filter(|&index| full_chars[index] <= share)
            .collect();
        if fitting.is_empty() {
            let base = remaining / count;
            let extra = remaining % count;
            for (position, &index) in active.iter().enumerate() {
                budgets[index] = base + u64::from((position as u64) < extra);
            }
            break;
        }
        for &index in &fitting {
            budgets[index] = full_chars[index];
            remaining = remaining.saturating_sub(full_chars[index]);
        }
        active.retain(|index| !fitting.contains(index));
    }
    budgets
}

fn escape_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn safe_json(value: &Value) -> Result<String> {
    let text = serde_json::to_string(value)?;
    Ok(text.replace("</", "<\\/").replace("<!--", "<\\u0021--"))
}

fn wasm_base64() -> &'static str {
    static B64: OnceLock<String> = OnceLock::new();
    B64.get_or_init(|| base64::engine::general_purpose::STANDARD.encode(TRACE_WASM))
}

struct TracePartWriter<'a, W: Write> {
    out: &'a mut W,
    source: String,
    current: usize,
    open: bool,
    wrote_any: bool,
}

impl<'a, W: Write> TracePartWriter<'a, W> {
    fn new(out: &'a mut W, source: String) -> Self {
        Self {
            out,
            source,
            current: 0,
            open: false,
            wrote_any: false,
        }
    }

    fn write_bytes(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.wrote_any = true;
        while !bytes.is_empty() {
            if !self.open {
                write!(
                    self.out,
                    "<script type=\"text/plain\" data-trace-part=\"{}\">",
                    self.source
                )?;
                self.open = true;
                self.current = 0;
            }
            let room = TRACE_PART_CHARS - self.current;
            let take = room.min(bytes.len());
            self.out.write_all(&bytes[..take])?;
            bytes = &bytes[take..];
            self.current += take;
            if self.current == TRACE_PART_CHARS {
                self.out.write_all(b"</script>\n")?;
                self.open = false;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> std::io::Result<()> {
        if self.open {
            self.out.write_all(b"</script>\n")?;
            self.open = false;
        } else if !self.wrote_any {
            writeln!(
                self.out,
                "<script type=\"text/plain\" data-trace-part=\"{}\"></script>",
                self.source
            )?;
        }
        Ok(())
    }
}

struct Base64Sink<'a, W: Write> {
    parts: TracePartWriter<'a, W>,
    leftover: [u8; 2],
    leftover_len: usize,
    buffer: Vec<u8>,
}

impl<'a, W: Write> Base64Sink<'a, W> {
    fn new(out: &'a mut W, source: String) -> Self {
        Self {
            parts: TracePartWriter::new(out, source),
            leftover: [0u8; 2],
            leftover_len: 0,
            buffer: vec![0u8; 4096],
        }
    }

    fn encode_complete(&mut self, mut input: &[u8]) -> std::io::Result<()> {
        let max_in = (self.buffer.len() / 4) * 3;
        while !input.is_empty() {
            let take = (input.len() / 3 * 3).min(max_in);
            let encoded = base64::engine::general_purpose::STANDARD
                .encode_slice(&input[..take], &mut self.buffer)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            self.parts.write_bytes(&self.buffer[..encoded])?;
            input = &input[take..];
        }
        Ok(())
    }

    fn finish(&mut self) -> std::io::Result<()> {
        if self.leftover_len > 0 {
            let encoded = base64::engine::general_purpose::STANDARD
                .encode_slice(&self.leftover[..self.leftover_len], &mut self.buffer)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            self.parts.write_bytes(&self.buffer[..encoded])?;
            self.leftover_len = 0;
        }
        self.parts.finish()
    }
}

impl<W: Write> Write for Base64Sink<'_, W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let original_len = data.len();
        if data.is_empty() {
            return Ok(0);
        }
        let mut remaining = data;
        if self.leftover_len > 0 {
            let need = 3 - self.leftover_len;
            if remaining.len() >= need {
                let mut triple = [0u8; 3];
                triple[..self.leftover_len].copy_from_slice(&self.leftover[..self.leftover_len]);
                triple[self.leftover_len..3].copy_from_slice(&remaining[..need]);
                let encoded = base64::engine::general_purpose::STANDARD
                    .encode_slice(triple, &mut self.buffer)
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                self.parts.write_bytes(&self.buffer[..encoded])?;
                self.leftover_len = 0;
                remaining = &remaining[need..];
            } else {
                let start = self.leftover_len;
                self.leftover[start..start + remaining.len()].copy_from_slice(remaining);
                self.leftover_len += remaining.len();
                return Ok(original_len);
            }
        }
        let complete = remaining.len() / 3 * 3;
        if complete > 0 {
            self.encode_complete(&remaining[..complete])?;
        }
        let tail = &remaining[complete..];
        self.leftover_len = tail.len();
        if !tail.is_empty() {
            self.leftover[..tail.len()].copy_from_slice(tail);
        }
        Ok(original_len)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while b.get(i).is_some_and(|&c| c.is_ascii_whitespace()) {
        i += 1;
    }
    i
}

fn scan_ident(b: &[u8], i: usize) -> Option<usize> {
    let mut k = i;
    while b
        .get(k)
        .is_some_and(|&c| c == b'_' || c.is_ascii_alphanumeric())
    {
        k += 1;
    }
    (k > i).then_some(k)
}

fn find_from(b: &[u8], from: usize, sub: &[u8]) -> Option<usize> {
    if sub.is_empty() || from > b.len() {
        return None;
    }
    b[from..]
        .windows(sub.len())
        .position(|window| window == sub)
        .map(|position| from + position)
}

fn find_packet_struct_at(b: &[u8], mut i: usize) -> Option<(&[u8], usize)> {
    let infix = b":=struct";
    for &expected in infix {
        while b.get(i).is_some_and(|&c| c.is_ascii_whitespace()) {
            i += 1;
        }
        if b.get(i) != Some(&expected) {
            return None;
        }
        i += 1;
    }
    i = skip_ws(b, i);
    if b.get(i) != Some(&b'{') {
        return None;
    }
    let open = i + 1;
    let mut p = open;
    while let Some(q) = find_from(b, p, b"}") {
        if b.get(skip_ws(b, q + 1)) == Some(&b';') {
            let after = skip_ws(b, q + 1) + 1;
            return Some((&b[open..q], after));
        }
        p = q + 1;
    }
    None
}

fn parse_packet_field(decl: &[u8]) -> Option<(String, u64)> {
    let mut i = skip_ws(decl, 0);
    let ty_end = scan_ident(decl, i)?;
    let ty = &decl[i..ty_end];
    i = skip_ws(decl, ty_end);
    let name_end = scan_ident(decl, i)?;
    let name = &decl[i..name_end];
    i = skip_ws(decl, name_end);
    if decl.get(i) == Some(&b'[') {
        let start = i + 1;
        let mut end = start;
        while decl.get(end).is_some_and(|&c| c.is_ascii_digit()) {
            end += 1;
        }
        if end == start || decl.get(end) != Some(&b']') {
            return None;
        }
        i = skip_ws(decl, end + 1);
    }
    if i != decl.len() {
        return None;
    }
    let size = match ty {
        b"uint8_t" | b"int8_t" => 1,
        b"uint16_t" => 2,
        b"uint32_t" | b"int32_t" => 4,
        b"uint64_t" => 8,
        _ => return None,
    };
    let name = std::str::from_utf8(name).ok()?.to_owned();
    Some((name, size))
}

fn packet_header_size(text: &str) -> Option<usize> {
    let b = text.as_bytes();
    let mut total = 0u64;
    let mut framed = false;
    for keyword in [b"packet.header".as_slice(), b"packet.context".as_slice()] {
        let mut search = 0usize;
        while let Some(p) = find_from(b, search, keyword) {
            if let Some((inner, after)) = find_packet_struct_at(b, p + keyword.len()) {
                for decl in inner.split(|&c| c == b';') {
                    if let Some((name, size)) = parse_packet_field(decl) {
                        total = total.saturating_add(size);
                        if size == 2 && name == "packet_size" {
                            framed = true;
                        }
                    }
                }
                search = after;
            } else {
                search = p + keyword.len();
            }
        }
    }
    if framed {
        usize::try_from(total).ok()
    } else {
        None
    }
}
