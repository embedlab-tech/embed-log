use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use chrono::Local;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::traits::LogSource;
use crate::config::models::ParserConfig;
use crate::models::LogEntry;
use crate::parsers::create_parser;
use crate::trace_live::TraceLine;

const MIN_RECONNECT: Duration = Duration::from_millis(200);
const MAX_RECONNECT: Duration = Duration::from_secs(2);
const TRACE_TICK: Duration = Duration::from_millis(250);

/// A TCP client source. It reconnects forever and reports connection changes as log lines.
pub struct TcpSource {
    name: String,
    host: String,
    port: u16,
    parser: ParserConfig,
    trace: Option<Arc<std::sync::Mutex<crate::trace_live::TraceManager>>>,
}

impl TcpSource {
    pub fn new(name: impl Into<String>, host: impl Into<String>, port: u16) -> Self {
        Self::new_with_parser(name, host, port, "text")
    }

    pub fn new_with_parser(
        name: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        parser_type: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            host: host.into(),
            port,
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
}

async fn emit_lines(tx: &mpsc::Sender<LogEntry>, name: &str, lines: Vec<TraceLine>) -> bool {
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

async fn emit_message(tx: &mpsc::Sender<LogEntry>, name: &str, message: String) -> bool {
    let entry = LogEntry::new(Local::now(), name.to_string(), message);
    tx.send(entry).await.is_ok()
}

#[async_trait::async_trait]
impl LogSource for TcpSource {
    async fn run(self: Box<Self>, tx: mpsc::Sender<LogEntry>) -> Result<()> {
        let TcpSource {
            name,
            host,
            port,
            parser: parser_cfg,
            trace,
        } = *self;
        let mut parser = trace.is_none().then(|| create_parser(&parser_cfg));
        let addr = format!("{host}:{port}");
        let mut delay = MIN_RECONNECT;

        loop {
            let mut stream = match TcpStream::connect((host.as_str(), port)).await {
                Ok(stream) => stream,
                Err(error) => {
                    debug!("[{name}] tcp connect to {addr} failed: {error}");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(MAX_RECONNECT);
                    continue;
                }
            };
            delay = MIN_RECONNECT;

            if !emit_message(&tx, &name, format!("tcp connected to {addr}")).await {
                return Ok(());
            }

            let mut buf = [0u8; 4096];
            let mut tick = tokio::time::interval(TRACE_TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    read = stream.read(&mut buf) => match read {
                        Ok(0) => {
                            debug!("[{name}] tcp {addr} closed");
                            break;
                        }
                        Ok(n) => {
                            let lines = if let Some(trace) = &trace {
                                trace.lock().unwrap().feed_lines(&name, &buf[..n])
                            } else {
                                parser
                                    .as_mut()
                                    .expect("parser")
                                    .feed(&buf[..n])
                                    .into_iter()
                                    .map(TraceLine::plain)
                                    .collect()
                            };
                            if !emit_lines(&tx, &name, lines).await {
                                return Ok(());
                            }
                        }
                        Err(error) => {
                            warn!("[{name}] tcp read from {addr} failed: {error}");
                            break;
                        }
                    },
                    _ = tick.tick() => {
                        if let Some(trace) = &trace {
                            let lines = trace
                                .lock()
                                .unwrap()
                                .tick_async(&name)
                                .into_iter()
                                .map(TraceLine::plain)
                                .collect();
                            if !emit_lines(&tx, &name, lines).await {
                                return Ok(());
                            }
                        }
                    }
                }
            }

            if let Some(trace) = &trace {
                let lines = trace.lock().unwrap().disconnect_lines(&name);
                if !emit_lines(&tx, &name, lines).await {
                    return Ok(());
                }
                let lines = trace
                    .lock()
                    .unwrap()
                    .flush_source(&name)
                    .into_iter()
                    .map(TraceLine::plain)
                    .collect();
                if !emit_lines(&tx, &name, lines).await {
                    return Ok(());
                }
            }
            if !emit_message(&tx, &name, format!("tcp disconnected from {addr}")).await {
                return Ok(());
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(MAX_RECONNECT);
        }
    }

    fn source_name(&self) -> &str {
        &self.name
    }

    fn source_type(&self) -> &str {
        "tcp"
    }

    fn set_trace_manager(
        &mut self,
        runtime: std::sync::Arc<std::sync::Mutex<crate::trace_live::TraceManager>>,
    ) {
        self.trace = Some(runtime);
    }
}
