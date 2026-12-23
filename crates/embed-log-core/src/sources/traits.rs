use tokio::sync::mpsc;

use crate::models::LogEntry;

/// A command to write data to a writable source (e.g., UART TX).
#[derive(Debug)]
pub struct TxCommand {
    pub data: Vec<u8>,
    pub origin: String,
    /// Normalize the payload to one trailing carriage return before writing.
    pub line_ending: bool,
    /// Optional oneshot channel to acknowledge the write result.
    /// When set, the source sends the number of bytes written after success
    /// or `Err(reason)` on failure.
    pub ack: Option<tokio::sync::oneshot::Sender<Result<usize, String>>>,
}

/// A source of log entries (UART, UDP, file, etc.).
///
/// Implementors spawn their own I/O task and send [`LogEntry`] values
/// through the provided channel.  When the channel is closed the source
/// should exit cleanly.
#[async_trait::async_trait]
#[allow(clippy::double_must_use)] // async_trait boxes the future; newer clippy flags it
pub trait LogSource: Send + 'static {
    /// Read from the source and send log entries through `tx`.
    ///
    /// Returns `Ok(())` when the source is exhausted or the channel is closed.
    async fn run(self: Box<Self>, tx: mpsc::Sender<LogEntry>) -> anyhow::Result<()>;

    /// Config-level name of this source (e.g. "DUT_UART").
    fn source_name(&self) -> &str;

    /// Transport type (e.g. "uart", "udp", "file").
    fn source_type(&self) -> &str;

    /// Whether this source can accept TX writes (e.g., UART).
    fn writable(&self) -> bool {
        false
    }

    fn parser_config(&self) -> Option<&crate::config::models::ParserConfig> {
        None
    }

    fn set_dictionary_runtime(&mut self, _runtime: super::dictionary::DictionaryRuntime) {}

    fn set_trace_manager(
        &mut self,
        _runtime: std::sync::Arc<std::sync::Mutex<crate::trace_live::TraceManager>>,
    ) {
    }

    /// Attach a TX command receiver so this source can accept writes.
    /// Default implementation is a no-op for non-writable sources.
    fn set_tx_receiver(&mut self, _rx: mpsc::Receiver<TxCommand>) {}
}
