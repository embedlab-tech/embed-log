//! Terminal ownership: enter/leave the alternate screen, and keep everything
//! else in the process from writing over it while the TUI is drawn.
//!
//! Log output goes through [`LogWriter`]. While the TUI owns the screen it is
//! held in memory, and the most recent lines are printed once the terminal is
//! restored, so a server warning is neither drawn over the UI nor lost.

use std::{
    collections::VecDeque,
    io::{self, stdout, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard, Once, PoisonError,
    },
    thread::ThreadId,
};

use anyhow::{Context, Result};
use crossterm::{
    cursor::Show,
    event::{DisableMouseCapture, EnableMouseCapture},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use tracing_subscriber::fmt::MakeWriter;

/// Log writes kept while the TUI is on screen (one write is one log line).
const MAX_HELD_LOGS: usize = 200;

/// Whether the TUI currently owns the terminal.
static ACTIVE: AtomicBool = AtomicBool::new(false);
static HELD_LOGS: Mutex<HeldLogs> = Mutex::new(HeldLogs::new());
static UI_THREAD: Mutex<Option<ThreadId>> = Mutex::new(None);
static PANIC_HOOK: Once = Once::new();

/// Lock without caring about poisoning: this runs while handling panics.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct HeldLogs {
    lines: VecDeque<Vec<u8>>,
    dropped: usize,
}

impl HeldLogs {
    const fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            dropped: 0,
        }
    }

    fn push(&mut self, line: &[u8]) {
        if self.lines.len() == MAX_HELD_LOGS {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back(line.to_vec());
    }

    fn flush_to(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.dropped > 0 {
            writeln!(out, "({} earlier log lines not shown)", self.dropped)?;
        }
        self.dropped = 0;
        for line in self.lines.drain(..) {
            out.write_all(&line)?;
        }
        out.flush()
    }
}

/// Hold a message until the terminal is restored. Returns false, doing nothing,
/// when the TUI is not on screen and the caller can print it itself.
pub fn hold_message(message: &str) -> bool {
    let active = ACTIVE.load(Ordering::SeqCst);
    if active {
        lock(&HELD_LOGS).push(format!("{message}\n").as_bytes());
    }
    active
}

/// `tracing` writer: stdout normally, held in memory while the TUI is drawn.
#[derive(Debug, Clone, Copy, Default)]
pub struct LogWriter;

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if ACTIVE.load(Ordering::SeqCst) {
            lock(&HELD_LOGS).push(buf);
            Ok(buf.len())
        } else {
            stdout().write(buf)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if ACTIVE.load(Ordering::SeqCst) {
            Ok(())
        } else {
            stdout().flush()
        }
    }
}

impl<'a> MakeWriter<'a> for LogWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        *self
    }
}

/// Owns the terminal while the TUI runs; dropping it restores the terminal on
/// every way out, including errors and panics.
pub struct TerminalGuard(());

impl TerminalGuard {
    pub fn enter() -> Result<Self> {
        install_panic_hook();
        *lock(&UI_THREAD) = Some(std::thread::current().id());
        enable_raw_mode().context("enable raw mode")?;
        ACTIVE.store(true, Ordering::SeqCst);
        // From here on a failure drops the guard, which undoes the above.
        let guard = Self(());
        execute!(stdout(), EnterAlternateScreen, EnableMouseCapture)
            .context("enter alternate screen")?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// Give the terminal back and print held logs. Does nothing the second time.
fn restore() {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut out = stdout();
    let _ = execute!(out, DisableMouseCapture, LeaveAlternateScreen, Show);
    let _ = disable_raw_mode();
    let _ = lock(&HELD_LOGS).flush_to(&mut out);
}

/// A panic on the UI thread ends the TUI, so restore the terminal before the
/// message is printed. A panic elsewhere (a server task) leaves the TUI
/// running: hold its message like any other log line.
fn install_panic_hook() {
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let on_ui_thread = *lock(&UI_THREAD) == Some(std::thread::current().id());
            if ACTIVE.load(Ordering::SeqCst) && !on_ui_thread {
                lock(&HELD_LOGS).push(format!("{info}\n").as_bytes());
                return;
            }
            restore();
            previous(info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_logs_keep_the_newest_lines_and_report_what_was_dropped() {
        let mut held = HeldLogs::new();
        for i in 0..MAX_HELD_LOGS + 3 {
            held.push(format!("line {i}\n").as_bytes());
        }
        let mut out = Vec::new();
        held.flush_to(&mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("(3 earlier log lines not shown)\nline 3\n"));
        assert!(text.ends_with(&format!("line {}\n", MAX_HELD_LOGS + 2)));

        let mut again = Vec::new();
        held.flush_to(&mut again).unwrap();
        assert!(again.is_empty(), "held logs are printed once");
    }
}
