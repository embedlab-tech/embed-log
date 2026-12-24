use anyhow::Result;
use chrono::Local;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;
use tracing::{info, warn};

use super::traits::LogSource;
use crate::config::models::ParserConfig;
use crate::models::LogEntry;
use crate::parsers::create_parser;
use crate::trace_live::TraceLine;

/// Most bytes read from the file at once. A backlog of any size is read in
/// pieces, so memory stays bounded when the file grows faster than it is logged.
const MAX_READ_BYTES: u64 = 1024 * 1024;

/// Watches a file for new content and emits lines as [`LogEntry`].
///
/// Uses `notify` for filesystem events and reads new bytes on each change.
pub struct FileSource {
    name: String,
    file_path: String,
    parser: ParserConfig,
    trace: Option<std::sync::Arc<std::sync::Mutex<crate::trace_live::TraceManager>>>,
}

impl FileSource {
    pub fn new(name: impl Into<String>, file_path: impl Into<String>) -> Self {
        Self::new_with_parser(name, file_path, "text")
    }

    pub fn new_with_parser(
        name: impl Into<String>,
        file_path: impl Into<String>,
        parser_type: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            file_path: file_path.into(),
            parser: ParserConfig {
                parser_type: parser_type.into(),
                ..ParserConfig::default()
            },
            trace: None,
        }
    }

    pub fn with_parser(mut self, parser: ParserConfig) -> Self {
        self.parser = parser;
        self
    }

    /// Attach the `parser.database` path (used by e.g. `zephyr-dict`).
    pub fn with_parser_database(mut self, database: Option<String>) -> Self {
        self.parser.database = database.map(Into::into);
        self
    }
}

/// Directory to watch for changes to `path`.
///
/// `Path::parent` returns `Some("")` (not `None`) for a bare file name such as
/// `dut.log`, and watching `""` fails with "No path was found", so fall back to
/// the current directory in that case.
fn watch_dir(path: &std::path::Path) -> &std::path::Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => std::path::Path::new("."),
    }
}

/// Send the lines that are not empty. False once nobody receives them.
async fn emit(
    tx: &mpsc::Sender<LogEntry>,
    name: &str,
    lines: impl IntoIterator<Item = TraceLine>,
) -> bool {
    for line in lines {
        let trimmed = line.message.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        let mut entry = LogEntry::new(Local::now(), name.to_string(), trimmed.to_string());
        if let Some(meta) = line.meta {
            entry = entry.with_meta(meta);
        }
        if tx.send(entry).await.is_err() {
            return false;
        }
    }
    true
}

#[async_trait::async_trait]
impl LogSource for FileSource {
    async fn run(self: Box<Self>, tx: mpsc::Sender<LogEntry>) -> Result<()> {
        let path = std::path::PathBuf::from(&self.file_path);
        if !path.exists() {
            // Create the file if it doesn't exist so we can watch it.
            std::fs::File::create(&path)?;
        }

        info!("[{}] watching file: {}", self.name, path.display());

        let (notify_tx, mut notify_rx) = mpsc::channel::<()>(64);
        let _watch_path = path.clone();

        // Set up filesystem watcher in a blocking thread.
        let mut watcher: RecommendedWatcher = Watcher::new(
            move |result: Result<Event, notify::Error>| match result {
                Ok(event) => {
                    if matches!(event.kind, EventKind::Modify(_)) {
                        let _ = notify_tx.blocking_send(());
                    }
                }
                Err(e) => {
                    warn!("fs watch error: {e}");
                }
            },
            notify::Config::default(),
        )?;

        watcher.watch(watch_dir(&path), RecursiveMode::NonRecursive)?;

        // Read from current end of file.
        let mut offset = std::fs::metadata(&path)?.len();
        let mut parser = create_parser(&self.parser);
        let mut buf = Vec::new();
        let mut poll = tokio::time::interval(std::time::Duration::from_millis(250));

        loop {
            tokio::select! {
                event = notify_rx.recv() => {
                    if event.is_none() {
                        break;
                    }
                }
                _ = poll.tick() => {}
            }

            if let Some(trace) = &self.trace {
                let lines = trace.lock().unwrap().tick_async(&self.name);
                if !emit(&tx, &self.name, lines.into_iter().map(TraceLine::plain)).await {
                    return Ok(());
                }
            }
            // Read new bytes.
            let Ok(metadata) = std::fs::metadata(&path) else {
                continue;
            };
            let new_len = metadata.len();
            if new_len < offset {
                // File was truncated — reset.
                offset = 0;
                parser = create_parser(&self.parser);
            }
            if new_len <= offset {
                continue;
            }

            let mut file = std::fs::File::open(&path)?;
            use std::io::{Read, Seek, SeekFrom};
            file.seek(SeekFrom::Start(offset))?;

            while offset < new_len {
                buf.clear();
                let n = (&mut file)
                    .take((new_len - offset).min(MAX_READ_BYTES))
                    .read_to_end(&mut buf)?;
                if n == 0 {
                    // Truncated since the length check; the next pass resets.
                    break;
                }
                offset += n as u64;

                let lines: Vec<TraceLine> = if let Some(trace) = &self.trace {
                    trace.lock().unwrap().feed_lines(&self.name, &buf)
                } else {
                    parser
                        .feed(&buf)
                        .into_iter()
                        .map(TraceLine::plain)
                        .collect()
                };
                if !emit(&tx, &self.name, lines).await {
                    return Ok(());
                }
            }
        }

        Ok(())
    }

    fn source_name(&self) -> &str {
        &self.name
    }

    fn source_type(&self) -> &str {
        "file"
    }

    fn set_trace_manager(
        &mut self,
        runtime: std::sync::Arc<std::sync::Mutex<crate::trace_live::TraceManager>>,
    ) {
        self.trace = Some(runtime);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::traits::LogSource;
    use std::io::Write;
    use tokio::time::{timeout, Duration};

    #[test]
    fn watch_dir_falls_back_to_cwd_for_bare_file_names() {
        use std::path::Path;
        assert_eq!(watch_dir(Path::new("dut.log")), Path::new("."));
        assert_eq!(watch_dir(Path::new("logs/dut.log")), Path::new("logs"));
        assert_eq!(watch_dir(Path::new("/tmp/dut.log")), Path::new("/tmp"));
    }

    #[tokio::test]
    async fn backlog_larger_than_one_read_is_emitted_completely_in_order() {
        let root =
            std::env::temp_dir().join(format!("embed-log-file-backlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("watched.log");
        std::fs::write(&path, "").unwrap();

        let (tx, mut rx) = mpsc::channel(2);
        let source = FileSource::new("file", path.display().to_string());
        let handle = tokio::spawn(async move {
            let _ = Box::new(source).run(tx).await;
        });
        tokio::time::sleep(Duration::from_millis(200)).await;

        // The line length does not divide the read size, so lines span reads.
        let count = 2 * MAX_READ_BYTES as usize / 1000 + 10;
        let line = |index: usize| format!("{index:06} {}", "x".repeat(1000));
        let backlog: String = (0..count).map(|index| line(index) + "\n").collect();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(backlog.as_bytes()).unwrap();

        for index in 0..count {
            let entry = timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(entry.message, line(index));
        }

        handle.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn file_source_emits_appended_lines() {
        let root =
            std::env::temp_dir().join(format!("embed-log-file-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("watched.log");
        std::fs::write(&path, "existing\n").unwrap();

        let (tx, mut rx) = mpsc::channel(2);
        let source = FileSource::new("file", path.display().to_string());
        let handle = tokio::spawn(async move {
            let _ = Box::new(source).run(tx).await;
        });

        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "appended").unwrap();
        file.flush().unwrap();

        let entry = timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(entry.source, "file");
        assert_eq!(entry.message, "appended");

        handle.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}
