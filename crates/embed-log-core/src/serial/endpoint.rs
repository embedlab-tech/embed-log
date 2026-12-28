//! Endpoints of the serial switch: one physical serial port or one virtual port.
//!
//! Design: `docs/design/serial-switch.md` sections 3.1 and 3.2.
//!
//! An endpoint is usable through `&self` from several threads (`Send + Sync`): the read side and a
//! separate write side are each guarded by a mutex, so route forwarding and injected writes never
//! interleave chunks inside a write (design 3.3).
//!
//! * **Physical** ports are opened by a background thread with
//!   [`crate::sources::uart::open_serial_with_fallback`], so building one never fails: a missing or
//!   broken device leaves the endpoint in [`EndpointState::Reconnecting`] with the error in its
//!   status, and the thread reopens it once the device is back (design 3.1). The thread retries
//!   every [`RECONNECT_DELAY`] — the same policy and the same constant as the UART log sources —
//!   and also watches the device node, so a USB disappearance is noticed even while nobody reads.
//! * **On-demand** ports (the ones a `tunnels:` entry desugars to, design section 4) belong to
//!   nobody while their route is off: they start [`EndpointState::Closed`], a route switching on
//!   wants them open (`Endpoint::want_open`) and the route going off puts them away again
//!   (`Endpoint::release`), so another program can own the device meanwhile. Whoever switched the
//!   route on may want the answer to "is the device there?" in the same call:
//!   `Endpoint::open_now` opens in the caller's thread instead of waiting for the background one.
//! * **Virtual** ports are a pseudo-terminal pair created at construction and put in raw mode
//!   (`cfmakeraw`), so a client that opens the link with a plain `open()` gets an echo-free binary
//!   pipe. embed-log keeps the master *and* one slave descriptor: with the last slave descriptor
//!   gone, macOS closes and disassociates the pty, which would hand the master an EOF/EIO the first
//!   time a station closed the port. Holding one slave open ourselves keeps the raw settings and
//!   the association alive for every client, so clients may come and go freely.
//! * The slave is published at a stable `link` path. Parent directories are created, a symlink
//!   already there is replaced, a regular file or a directory is refused and never deleted. The
//!   symlink is removed on close, but only while it still points at this endpoint's pty.
//!
//! Nothing an endpoint does surfaces I/O trouble as an `Err` from [`Endpoint::read_chunk`]: a
//! timeout or a failing device yields an empty chunk and the story goes to [`Endpoint::status`].

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};
use serde::Serialize;
use tracing::{debug, info, warn};

use crate::sources::uart::{open_serial_with_fallback, UART_RECONNECT_DELAY};

/// Reopen interval of a physical port that is not there or has failed: literally the policy of the
/// UART log sources, shared with them through the constant.
const RECONNECT_DELAY: Duration = UART_RECONNECT_DELAY;
/// Longest a wait for a state change blocks before the caller re-checks the world.
const WAKE_INTERVAL: Duration = Duration::from_millis(50);
/// How often the port watcher looks again at the node behind an open port.
const WATCH_INTERVAL: Duration = Duration::from_millis(200);
/// Longest one read or write attempt on a descriptor blocks.
const IO_ATTEMPT: Duration = Duration::from_millis(100);
/// Pause between two attempts to push a chunk into a busy port.
const WRITE_RETRY_DELAY: Duration = Duration::from_millis(20);
/// Longest dropping an endpoint waits for its background opener to come out of `open(2)`.
///
/// A thread inside the kernel's open of a tty keeps that tty busy, and a peer closing the other end
/// of the wire then blocks in `close(2)` until the open finishes - on macOS, opening a pty slave
/// whose master has gone waits for a master to appear, which is a circle when the peer is the one
/// already sitting in `close(2)`. So an endpoint that goes away waits for its open to land instead
/// of leaving it in flight. A device that never answers cannot be waited out forever, hence a bound.
const OPENER_EXIT_WAIT: Duration = Duration::from_secs(2);
/// Longest a whole [`Endpoint::write_all`] may take before it reports an error.
const WRITE_DEADLINE: Duration = Duration::from_secs(5);
/// Bytes one read chunk can carry.
const CHUNK_BYTES: usize = 8 * 1024;
/// Size of the buffer `openpty` writes the slave path into (`TTY_NAME_MAX` is 32).
const PTY_NAME_BYTES: usize = 128;

/// How an endpoint opens its device: `(path, baud, label)` to a port.
///
/// Injectable so a test hands out the slave ends of pty pairs by fake path (the tunnel unit tests)
/// instead of touching a serial port of the machine.
pub(crate) type PortOpener =
    dyn Fn(&str, u32, &str) -> anyhow::Result<Box<dyn serialport::SerialPort>> + Send + Sync;

/// The opener of production: the very function the UART log sources use.
pub(crate) fn default_opener() -> Arc<PortOpener> {
    Arc::new(open_serial_with_fallback)
}

/// What an endpoint is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EndpointKind {
    /// A serial port of the machine (`/dev/cu.usbserial-...`).
    Physical,
    /// A pty published at a stable symlink.
    Virtual,
}

/// Runtime state of an endpoint, as reported by `serial.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EndpointState {
    /// Ready to carry bytes.
    Open,
    /// Not carrying bytes right now; a physical port reopens itself.
    Reconnecting,
    /// Closed by embed-log (`close`, `SerialSwitch::stop`) or never opened.
    Closed,
}

impl EndpointState {
    fn code(self) -> u8 {
        match self {
            Self::Open => 0,
            Self::Reconnecting => 1,
            Self::Closed => 2,
        }
    }

    fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Open,
            1 => Self::Reconnecting,
            _ => Self::Closed,
        }
    }
}

/// Whether something has a virtual port open.
///
/// The design asks for this best effort, "where the OS can tell": neither macOS nor Linux reports
/// who holds a tty without walking the descriptors of every process, which is far too expensive
/// for a status call, so the answer here is [`ClientState::Unknown`]. The field exists so an
/// endpoint whose clients we do observe (the TCP endpoints of a later wave) can fill it in without
/// changing the status shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientState {
    /// A client has the port open right now.
    Open,
    /// No client has it open.
    Closed,
    /// The OS does not tell us.
    Unknown,
}

/// One endpoint as it appears in `serial.status` (design section 5).
#[derive(Debug, Clone, Serialize)]
pub struct EndpointStatus {
    pub name: String,
    pub kind: EndpointKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pty: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientState>,
    pub state: EndpointState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Bytes read from the device (from a client, for a virtual port).
    pub rx_bytes: u64,
    /// Bytes written to the device (to a client, for a virtual port).
    pub tx_bytes: u64,
    /// Bytes read while the endpoint was in no route that is on.
    pub dropped_unrouted: u64,
    /// Bytes read that the route's direction blocked.
    pub dropped_direction: u64,
    /// Chunks a full sniff queue could not take.
    pub sniff_dropped: u64,
    /// Chunks a write could not deliver.
    pub write_errors: u64,
}

/// Counters of one endpoint (design 3.3).
#[derive(Default)]
struct Counters {
    rx: AtomicU64,
    tx: AtomicU64,
    dropped_unrouted: AtomicU64,
    dropped_direction: AtomicU64,
    sniff_dropped: AtomicU64,
    write_errors: AtomicU64,
}

impl Counters {
    fn add(&self, counter: &AtomicU64, amount: u64) {
        if amount > 0 {
            counter.fetch_add(amount, Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> (u64, u64, u64, u64, u64, u64) {
        (
            self.rx.load(Ordering::Relaxed),
            self.tx.load(Ordering::Relaxed),
            self.dropped_unrouted.load(Ordering::Relaxed),
            self.dropped_direction.load(Ordering::Relaxed),
            self.sniff_dropped.load(Ordering::Relaxed),
            self.write_errors.load(Ordering::Relaxed),
        )
    }
}

/// Stop flag plus the condition variable every waiter blocks on, so `close()` and a port becoming
/// available wake everybody without sleeping through a whole interval.
#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Clone, Copy, Default)]
struct GateState {
    stopped: bool,
    /// A physical port should be open: `false` after `close()` and for ports opened on demand.
    wanted: bool,
    /// A physical port is open right now.
    port_open: bool,
    /// Earliest moment the opener thread may try a physical port again (`None`: try now). This is
    /// what turns the reopen loop into the 1 s retry policy instead of a hot spin.
    retry_at: Option<Instant>,
}

impl Gate {
    fn snapshot(&self) -> GateState {
        *lock(&self.state)
    }

    fn stop(&self) {
        lock(&self.state).stopped = true;
        self.changed.notify_all();
    }

    fn set_wanted(&self, wanted: bool) {
        lock(&self.state).wanted = wanted;
        self.changed.notify_all();
    }

    fn set_port_open(&self, open: bool) {
        lock(&self.state).port_open = open;
        self.changed.notify_all();
    }

    /// Do not try the port again before `delay` has passed.
    ///
    /// An attempt already armed for an earlier moment is kept, so repeated failures cannot push
    /// the next try further away than it already was.
    fn schedule_retry(&self, delay: Duration) {
        let at = Instant::now() + delay;
        {
            let mut gate = lock(&self.state);
            let arm = match gate.retry_at {
                Some(prev) => prev > at,
                None => true,
            };
            if arm {
                gate.retry_at = Some(at);
            }
        }
        self.changed.notify_all();
    }

    /// The port is open: the next attempt may happen immediately when it fails again.
    fn clear_retry(&self) {
        lock(&self.state).retry_at = None;
        self.changed.notify_all();
    }

    /// Wait for a state change or for `within` to pass, whichever comes first.
    ///
    /// Callers that wait on something they check themselves (a port appearing) pass a short
    /// `within`, so a wakeup they missed costs at most that much. Never takes another lock.
    fn wait(&self, within: Duration) {
        let guard = lock(&self.state);
        let _ = self
            .changed
            .wait_timeout(guard, within)
            .unwrap_or_else(|e| e.into_inner());
    }
}

/// Everything an endpoint owns, shared with its background thread through a `Weak` handle so
/// dropping the endpoint is enough to stop that thread.
struct Inner {
    name: String,
    kind: EndpointKind,
    /// Device path of a physical port.
    path: Option<String>,
    baud: u32,
    /// A port opened only while a route that uses it is on (the `tunnels:` shorthand): closed, and
    /// left to whatever other program wants the device, in between.
    on_demand: bool,
    /// How to open `path`; the unit tests hand out pty pairs by fake path.
    opener: Arc<PortOpener>,
    /// One open attempt at a time, so the background opener and the synchronous first open of an
    /// on-demand port cannot both install a pair of descriptors.
    open_lock: Mutex<()>,
    /// Symlink of a virtual port.
    link: Option<PathBuf>,
    /// Slave path of a virtual port's pty.
    pty: Option<PathBuf>,
    state: AtomicU8,
    error: Mutex<Option<String>>,
    counters: Counters,
    gate: Gate,
    /// Read side of a physical port; `None` while reconnecting or closed.
    reader: Mutex<Option<Box<dyn serialport::SerialPort>>>,
    /// `st_dev`/`st_ino` of `path` at the moment the port was opened, so the watcher notices a node
    /// that vanished or was replaced underneath the descriptor we hold (`None` = not known).
    identity: Mutex<Option<(u64, u64)>>,
    /// Write side of a physical port, one writer at a time (design 3.3).
    writer: Mutex<Option<Box<dyn serialport::SerialPort>>>,
    /// Master side of a virtual port's pty, kept by embed-log; read side.
    master: Mutex<Option<File>>,
    /// Second descriptor of the same pty master, so that writing never waits for a reader
    /// (design 3.3: one reader and one mutex-guarded writer per endpoint).
    master_writer: Mutex<Option<File>>,
    /// One slave descriptor, kept so that a client closing the port cannot hurt us.
    slave: Mutex<Option<File>>,
    /// Thread that keeps a physical port open.
    opener_thread: Mutex<Option<JoinHandle<()>>>,
    /// Set by the opener thread when it is through with the device, so a teardown can wait for it
    /// without holding its handle (see [`OPENER_EXIT_WAIT`]).
    opener_left: Arc<AtomicBool>,
}

impl Inner {
    fn state(&self) -> EndpointState {
        EndpointState::from_code(self.state.load(Ordering::SeqCst))
    }

    fn set_state(&self, state: EndpointState) {
        self.state.store(state.code(), Ordering::SeqCst);
    }
}

/// One endpoint of the switch: a physical serial port or a virtual port.
///
/// Usable through `&self` from several threads (`Send + Sync`). `close()` (or dropping the last
/// handle) closes the descriptors, stops the background thread and removes the symlink the
/// endpoint created.
pub struct Endpoint {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("name", &self.inner.name)
            .field("kind", &self.inner.kind)
            .field("state", &self.state())
            .finish()
    }
}

impl Endpoint {
    /// A physical serial port, opened by a background thread and reopened whenever it fails.
    ///
    /// Building never fails: a device that is not there leaves the endpoint
    /// [`EndpointState::Reconnecting`] with the open error in its status, and the thread tries
    /// again every second.
    pub fn physical(name: &str, path: &str, baud: u32) -> Endpoint {
        Self::build_physical(name, path, baud, false, default_opener())
    }

    /// A physical port embed-log holds only while a route uses it: `closed` until
    /// [`Endpoint::want_open`], put away again by [`Endpoint::release`]. The ports of a `tunnels:`
    /// entry are these, so another program can own the device while the tunnel is off.
    pub(crate) fn physical_on_demand(
        name: &str,
        path: &str,
        baud: u32,
        opener: Arc<PortOpener>,
    ) -> Endpoint {
        Self::build_physical(name, path, baud, true, opener)
    }

    /// A physical port of the whole run opened through `opener`: the test seam of
    /// [`crate::serial::SerialSwitch::start_with_opener`], whose production calls use
    /// [`Endpoint::physical`].
    pub(crate) fn physical_with_opener(
        name: &str,
        path: &str,
        baud: u32,
        opener: Arc<PortOpener>,
    ) -> Endpoint {
        Self::build_physical(name, path, baud, false, opener)
    }

    /// The one constructor of a physical port; `physical` and its two `pub(crate)` siblings differ
    /// only in `on_demand` (which decides the starting state and whether a route may put the port
    /// away) and in who opens the device.
    fn build_physical(
        name: &str,
        path: &str,
        baud: u32,
        on_demand: bool,
        opener: Arc<PortOpener>,
    ) -> Endpoint {
        let inner = Arc::new(Inner {
            name: name.to_string(),
            kind: EndpointKind::Physical,
            path: Some(path.to_string()),
            baud,
            on_demand,
            opener,
            open_lock: Mutex::new(()),
            link: None,
            pty: None,
            // Wanted and the opener thread is trying: not closed, not yet open. An on-demand port
            // nobody wants yet is simply closed.
            state: AtomicU8::new(if on_demand {
                EndpointState::Closed.code()
            } else {
                EndpointState::Reconnecting.code()
            }),
            error: Mutex::new(None),
            counters: Counters::default(),
            gate: Gate {
                state: Mutex::new(GateState {
                    stopped: false,
                    wanted: !on_demand,
                    port_open: false,
                    retry_at: None,
                }),
                changed: Condvar::new(),
            },
            reader: Mutex::new(None),
            writer: Mutex::new(None),
            identity: Mutex::new(None),
            master: Mutex::new(None),
            master_writer: Mutex::new(None),
            slave: Mutex::new(None),
            opener_thread: Mutex::new(None),
            opener_left: Arc::new(AtomicBool::new(false)),
        });
        start_opener(&inner);
        Endpoint { inner }
    }

    /// A virtual port: a raw pty whose slave is published as a symlink at `link`.
    ///
    /// Fails when the link cannot be published — a regular file or a directory already sitting
    /// there is refused (and never deleted) with an error naming the path.
    pub fn virtual_pty(name: &str, link: &Path) -> anyhow::Result<Endpoint> {
        // Refuse what we must not remove before creating anything, so a refusal leaks no pty.
        refuse_occupied(link)?;
        create_parent_dirs(link)?;
        let pty = open_raw_pty().with_context(|| format!("cannot create the pty of {name}"))?;
        let pty_path = pty.path.clone();
        // A second descriptor of the master: reads and writes then never wait for each other.
        let master_writer = pty
            .master
            .try_clone()
            .with_context(|| format!("cannot duplicate the pty master of {name}"))?;
        if let Err(e) = publish_link(link, &pty_path) {
            // The pty is closed as `pty` is dropped here; nothing is left published.
            return Err(e).with_context(|| {
                format!(
                    "cannot publish the virtual port {name} at {}",
                    link.display()
                )
            });
        }

        let inner = Arc::new(Inner {
            name: name.to_string(),
            kind: EndpointKind::Virtual,
            path: None,
            baud: 0,
            // A pty belongs to embed-log for the whole run; nothing to put away.
            on_demand: false,
            opener: default_opener(),
            open_lock: Mutex::new(()),
            link: Some(link.to_path_buf()),
            pty: Some(pty_path.clone()),
            state: AtomicU8::new(EndpointState::Open.code()),
            error: Mutex::new(None),
            counters: Counters::default(),
            gate: Gate {
                state: Mutex::new(GateState {
                    stopped: false,
                    wanted: false,
                    port_open: true,
                    retry_at: None,
                }),
                changed: Condvar::new(),
            },
            reader: Mutex::new(None),
            writer: Mutex::new(None),
            identity: Mutex::new(None),
            master: Mutex::new(Some(pty.master)),
            master_writer: Mutex::new(Some(master_writer)),
            slave: Mutex::new(Some(pty.slave)),
            opener_thread: Mutex::new(None),
            // No opener thread: nobody has to leave anywhere.
            opener_left: Arc::new(AtomicBool::new(true)),
        });
        info!(
            "[serial {name}] virtual port {} -> {}",
            link.display(),
            pty_path.display()
        );
        Ok(Endpoint { inner })
    }

    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// The pty slave path a virtual port publishes; `None` for a physical port.
    pub fn pty_path(&self) -> Option<PathBuf> {
        self.inner.pty.clone()
    }

    /// The symlink a virtual port is published at; `None` for a physical port.
    pub fn link_path(&self) -> Option<PathBuf> {
        self.inner.link.clone()
    }

    /// The current state.
    pub fn state(&self) -> EndpointState {
        self.inner.state()
    }

    // -- ports opened on demand (the `tunnels:` shorthand) ------------------------------------
    //
    // Only `on_demand` endpoints take part: a port of `serial.ports` belongs to embed-log for the
    // whole run (design D2), so asking it to come and go would take the bench's ports away.

    /// Ask for an on-demand port to be open: the background opener takes it from here and keeps the
    /// 1 s retry policy of design 3.1 for as long as the port is wanted. A port embed-log owns for
    /// the whole run is left alone.
    pub(crate) fn want_open(&self) {
        let inner = &*self.inner;
        if !inner.on_demand {
            return;
        }
        let gate = inner.gate.snapshot();
        if gate.stopped || gate.wanted {
            // Closed for good, or a route already wants it.
            return;
        }
        // The reason of the last failed open belongs to the session that is over.
        *lock(&inner.error) = None;
        inner.gate.set_wanted(true);
        // Not open yet, and wanted now: that is what `reconnecting` says.
        inner.set_state(EndpointState::Reconnecting);
        inner.gate.clear_retry();
    }

    /// Put an on-demand port away again: the descriptors go, the state is `closed` and the device is
    /// left to whoever wants it (the point of a tunnel: another program owns it while it is off).
    /// The background thread stays, so the port can be wanted again. A port embed-log owns for the
    /// whole run is left alone.
    pub(crate) fn release(&self) {
        let inner = &*self.inner;
        if !inner.on_demand {
            return;
        }
        // `wanted` first: an attempt that started before it went away re-checks it before it
        // installs anything, and the lock below makes sure nothing installs after we drop it.
        inner.gate.set_wanted(false);
        let _open = lock(&inner.open_lock);
        drop(lock(&inner.reader).take());
        drop(lock(&inner.writer).take());
        *lock(&inner.identity) = None;
        inner.gate.set_port_open(false);
        inner.gate.clear_retry();
        *lock(&inner.error) = None;
        inner.set_state(EndpointState::Closed);
    }

    /// Open an on-demand port here, in the caller's thread, so whoever switched the route on learns
    /// about a missing device in the same call instead of polling the status.
    ///
    /// A port that is already open answers `Ok(())`, and so does one embed-log owns for the whole
    /// run (it is open, or reopening itself). A failure leaves the endpoint to the background
    /// opener's 1 s retry policy; the caller decides whether the route that wanted it stays on.
    pub(crate) fn open_now(&self) -> Result<(), String> {
        let inner = &self.inner;
        if !inner.on_demand {
            return Ok(());
        }
        if inner.gate.snapshot().stopped {
            let path = inner.path.clone().unwrap_or_else(|| inner.name.clone());
            return Err(format!("cannot open {path}: the endpoint is closed"));
        }
        // An open asked for by hand is wanted, whoever asked for it.
        inner.gate.set_wanted(true);
        attempt_open(inner)
    }

    /// Read one chunk, waiting up to `timeout` for bytes.
    ///
    /// An empty chunk means "nothing arrived": an endpoint never reports I/O trouble here, it
    /// reports it in [`Endpoint::status`] and, for a physical port, reopens itself.
    pub fn read_chunk(&self, timeout: Duration) -> std::io::Result<Vec<u8>> {
        let chunk = match self.inner.kind {
            EndpointKind::Physical => self.read_serial(timeout),
            EndpointKind::Virtual => self.read_pty(timeout),
        };
        self.inner
            .counters
            .add(&self.inner.counters.rx, chunk.len() as u64);
        self.forget_trouble_when_it_works(!chunk.is_empty());
        Ok(chunk)
    }

    /// Write a whole chunk, one writer at a time so chunks never interleave (design 3.3).
    ///
    /// A chunk that cannot be delivered is an error: the caller (a route) drops it, counts
    /// `write_errors` and leaves the route on.
    pub fn write_all(&self, data: &[u8]) -> std::io::Result<()> {
        let result = match self.inner.kind {
            EndpointKind::Physical => self.write_serial(data),
            EndpointKind::Virtual => self.write_pty(data),
        };
        match &result {
            Ok(()) => {
                self.inner
                    .counters
                    .add(&self.inner.counters.tx, data.len() as u64);
                self.forget_trouble_when_it_works(!data.is_empty());
            }
            Err(e) => {
                self.inner
                    .counters
                    .add(&self.inner.counters.write_errors, 1);
                debug!("[serial {}] write failed: {e}", self.inner.name);
            }
        }
        result
    }

    /// The endpoint as it appears in `serial.status`.
    pub fn status(&self) -> EndpointStatus {
        let inner = &*self.inner;
        let (rx_bytes, tx_bytes, dropped_unrouted, dropped_direction, sniff_dropped, write_errors) =
            inner.counters.snapshot();
        let state = self.state();
        // An endpoint that is not open always says why: the reason of the last failure, or that
        // the port simply is not there yet.
        let error = match lock(&inner.error).clone() {
            Some(error) => Some(error),
            None if state == EndpointState::Reconnecting => Some(format!(
                "{} is not open",
                inner.path.clone().unwrap_or_else(|| inner.name.clone())
            )),
            None => None,
        };
        EndpointStatus {
            name: inner.name.clone(),
            kind: inner.kind,
            path: inner.path.clone(),
            link: inner
                .link
                .as_ref()
                .map(|l| l.to_string_lossy().into_owned()),
            pty: inner.pty.as_ref().map(|p| p.to_string_lossy().into_owned()),
            client: match inner.kind {
                EndpointKind::Physical => None,
                EndpointKind::Virtual => Some(ClientState::Unknown),
            },
            state,
            error,
            rx_bytes,
            tx_bytes,
            dropped_unrouted,
            dropped_direction,
            sniff_dropped,
            write_errors,
        }
    }

    /// Close the endpoint: the descriptors go away, the background thread stops and the symlink
    /// this endpoint created is removed (only while it still points at this endpoint's pty).
    pub fn close(&self) {
        self.teardown(true);
    }

    /// Bytes read that no route that is on could deliver.
    pub fn note_dropped_unrouted(&self, bytes: u64) {
        self.inner
            .counters
            .add(&self.inner.counters.dropped_unrouted, bytes);
    }

    /// Bytes read that the route's direction blocked.
    pub fn note_dropped_direction(&self, bytes: u64) {
        self.inner
            .counters
            .add(&self.inner.counters.dropped_direction, bytes);
    }

    /// Chunks a full sniff queue could not take.
    pub fn note_sniff_dropped(&self, chunks: u64) {
        self.inner
            .counters
            .add(&self.inner.counters.sniff_dropped, chunks);
    }

    // -- physical port -----------------------------------------------------------------------

    /// Read from a physical port until bytes arrive or `timeout` passes.
    fn read_serial(&self, timeout: Duration) -> Vec<u8> {
        let inner = &*self.inner;
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; CHUNK_BYTES];
        loop {
            if self.state() == EndpointState::Closed {
                return Vec::new();
            }
            let attempt = {
                let mut guard = lock(&inner.reader);
                match guard.as_mut() {
                    None => ReadAttempt::NoPort,
                    Some(port) => match port.read(&mut buf) {
                        Ok(0) => ReadAttempt::Gone("serial port reached EOF".into()),
                        Ok(n) => ReadAttempt::Data(buf[..n].to_vec()),
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::TimedOut
                                    | ErrorKind::WouldBlock
                                    | ErrorKind::Interrupted
                            ) =>
                        {
                            ReadAttempt::Idle
                        }
                        Err(e) => ReadAttempt::Gone(format!("read error: {e}")),
                    },
                }
            };
            match attempt {
                ReadAttempt::Data(chunk) => return chunk,
                ReadAttempt::Gone(reason) => {
                    self.note_disconnected(reason);
                    return Vec::new();
                }
                ReadAttempt::Idle => {
                    if Instant::now() >= deadline {
                        return Vec::new();
                    }
                }
                ReadAttempt::NoPort => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Vec::new();
                    }
                    // Woken by the opener thread as soon as the port is there.
                    inner.gate.wait(left.min(WAKE_INTERVAL));
                }
            }
        }
    }

    /// Push a whole chunk to a physical port, retrying while the kernel buffer is full.
    fn write_serial(&self, data: &[u8]) -> std::io::Result<()> {
        if self.state() == EndpointState::Closed {
            return Err(self.closed_error());
        }
        let deadline = Instant::now() + WRITE_DEADLINE;
        let mut written = 0usize;
        while written < data.len() {
            let attempt = {
                let mut guard = lock(&self.inner.writer);
                match guard.as_mut() {
                    None => WriteAttempt::NoPort,
                    Some(port) => match port.write(&data[written..]) {
                        Ok(0) => WriteAttempt::Refused,
                        Ok(n) => WriteAttempt::Progress(n),
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::TimedOut
                                    | ErrorKind::WouldBlock
                                    | ErrorKind::Interrupted
                            ) =>
                        {
                            WriteAttempt::Busy
                        }
                        Err(e) => WriteAttempt::Failed(e),
                    },
                }
            };
            match attempt {
                WriteAttempt::Progress(n) => written += n,
                WriteAttempt::NoPort => return Err(self.not_open_error()),
                WriteAttempt::Busy => {
                    if Instant::now() >= deadline {
                        return Err(self.busy_error());
                    }
                    std::thread::sleep(WRITE_RETRY_DELAY);
                }
                WriteAttempt::Refused => {
                    self.note_disconnected("serial port took no bytes".into());
                    return Err(io_error(
                        ErrorKind::WriteZero,
                        format!("{} took no bytes", self.inner.name),
                    ));
                }
                WriteAttempt::Failed(e) => {
                    self.note_disconnected(format!("write error: {e}"));
                    return Err(e);
                }
            }
        }
        // No flush here: `tcdrain` on a tty waits until the peer has taken the bytes, and a peer
        // that reads at its own pace (any pty client, any station) would stall the whole data path.
        // The kernel owns the transmit queue and sends what we handed it.
        Ok(())
    }

    /// An open or I/O failure on a physical port: report it and let the opener thread reopen
    /// (design 3.3: the route stays on, the endpoint goes to its error state).
    fn note_disconnected(&self, reason: String) {
        note_disconnected(&self.inner, reason);
    }

    // -- virtual port ------------------------------------------------------------------------

    /// Read from the pty master, waiting up to `timeout` for bytes.
    fn read_pty(&self, timeout: Duration) -> Vec<u8> {
        let inner = &*self.inner;
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; CHUNK_BYTES];
        loop {
            if self.state() == EndpointState::Closed {
                return Vec::new();
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Vec::new();
            }
            let attempt = {
                let guard = lock(&inner.master);
                let Some(master) = guard.as_ref() else {
                    return Vec::new();
                };
                match wait_for(master.as_raw_fd(), libc::POLLIN, left.min(IO_ATTEMPT)) {
                    Ok(false) => ReadAttempt::Idle,
                    Err(e) => ReadAttempt::Gone(format!("pty read failed: {e}")),
                    Ok(true) => match (&*master).read(&mut buf) {
                        Ok(0) => ReadAttempt::Gone("pty master reached EOF".into()),
                        Ok(n) => ReadAttempt::Data(buf[..n].to_vec()),
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::WouldBlock | ErrorKind::Interrupted
                            ) =>
                        {
                            ReadAttempt::Idle
                        }
                        Err(e) => ReadAttempt::Gone(format!("pty read failed: {e}")),
                    },
                }
            };
            match attempt {
                ReadAttempt::Data(chunk) => return chunk,
                ReadAttempt::Gone(reason) => {
                    // A virtual port has no device to reopen: report it, keep the state open.
                    self.note_error(&reason);
                    return Vec::new();
                }
                ReadAttempt::Idle | ReadAttempt::NoPort => {
                    if Instant::now() >= deadline {
                        return Vec::new();
                    }
                }
            }
        }
    }

    /// Push a whole chunk into the pty master, waiting while the queue to the clients is full.
    fn write_pty(&self, data: &[u8]) -> std::io::Result<()> {
        if self.state() == EndpointState::Closed {
            return Err(self.closed_error());
        }
        let inner = &*self.inner;
        let deadline = Instant::now() + WRITE_DEADLINE;
        let mut written = 0usize;
        while written < data.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(self.busy_error());
            }
            let attempt = {
                let guard = lock(&inner.master_writer);
                let Some(master) = guard.as_ref() else {
                    return Err(self.not_open_error());
                };
                match wait_for(master.as_raw_fd(), libc::POLLOUT, left.min(IO_ATTEMPT)) {
                    Ok(false) => WriteAttempt::Busy,
                    Err(e) => WriteAttempt::Failed(e),
                    Ok(true) => match (&*master).write(&data[written..]) {
                        Ok(0) => WriteAttempt::Refused,
                        Ok(n) => WriteAttempt::Progress(n),
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::WouldBlock | ErrorKind::Interrupted
                            ) =>
                        {
                            WriteAttempt::Busy
                        }
                        Err(e) => WriteAttempt::Failed(e),
                    },
                }
            };
            match attempt {
                WriteAttempt::Progress(n) => written += n,
                WriteAttempt::NoPort => return Err(self.not_open_error()),
                WriteAttempt::Busy => std::thread::sleep(WRITE_RETRY_DELAY),
                WriteAttempt::Refused => {
                    self.note_error("pty master took no bytes");
                    return Err(io_error(
                        ErrorKind::WriteZero,
                        format!("{} took no bytes", inner.name),
                    ));
                }
                WriteAttempt::Failed(e) => {
                    self.note_error(&format!("pty write failed: {e}"));
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    // -- shared ------------------------------------------------------------------------------

    /// Record the trouble that happened, for `serial.status`. A virtual endpoint that works again
    /// clears it; a physical one is cleared when its port is open again.
    fn note_error(&self, reason: &str) {
        note_error(&self.inner, reason);
    }

    /// A virtual port that carries bytes again has nothing left to report; a physical one clears
    /// its error when the opener thread has the port open again.
    fn forget_trouble_when_it_works(&self, worked: bool) {
        if worked && self.inner.kind == EndpointKind::Virtual {
            *lock(&self.inner.error) = None;
        }
    }

    fn closed_error(&self) -> std::io::Error {
        io_error(
            ErrorKind::NotConnected,
            format!("endpoint {} is closed", self.inner.name),
        )
    }

    fn not_open_error(&self) -> std::io::Error {
        let why = if self.state() == EndpointState::Closed {
            "is closed"
        } else {
            "is reconnecting"
        };
        io_error(
            ErrorKind::NotConnected,
            format!("endpoint {} {why}", self.inner.name),
        )
    }

    fn busy_error(&self) -> std::io::Error {
        io_error(
            ErrorKind::TimedOut,
            format!(
                "{} is not taking bytes within {:?}",
                self.inner.name, WRITE_DEADLINE
            ),
        )
    }

    /// Drop the descriptors, stop the background thread and remove our symlink. Idempotent.
    fn teardown(&self, join: bool) {
        let inner = &*self.inner;
        inner.gate.stop();
        inner.gate.set_wanted(false);
        drop(lock(&inner.reader).take());
        drop(lock(&inner.writer).take());
        *lock(&inner.identity) = None;
        inner.gate.set_port_open(false);
        // Closing the master ends the pty; our slave descriptor goes with it.
        drop(lock(&inner.master).take());
        drop(lock(&inner.master_writer).take());
        drop(lock(&inner.slave).take());
        remove_own_link(&inner.link, &inner.pty);
        inner.set_state(EndpointState::Closed);
        let handle = lock(&inner.opener_thread).take();
        if let Some(handle) = handle {
            // Wait for the opener to come out of `open(2)` before calling it done (the reason is in
            // [`OPENER_EXIT_WAIT`]). `close()` promised the endpoint is finished with, so it waits
            // out a device that does not answer; a drop warns and lets the thread go on its own.
            if wait_for_opener(inner, OPENER_EXIT_WAIT) || join {
                if handle.join().is_err() {
                    warn!("[serial {}] the port opener thread panicked", inner.name);
                }
            } else {
                warn!(
                    "[serial {}] the port opener is still inside open() {OPENER_EXIT_WAIT:?} after \
                     the endpoint was dropped; it leaves when the device lets it",
                    inner.name
                );
            }
            // It may have installed a port between the drops above and its last check.
            drop(lock(&inner.reader).take());
            drop(lock(&inner.writer).take());
            *lock(&inner.identity) = None;
            inner.gate.set_port_open(false);
        }
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        // Same as `close()`. The background thread only holds a Weak handle, so it cannot keep us
        // alive; it sees the stop flag and leaves, and we wait a moment for an `open` it is already
        // inside - dropping the endpoint with an open in flight would hand the device to nobody.
        self.teardown(false);
    }
}

/// What one read attempt on a descriptor produced.
enum ReadAttempt {
    Data(Vec<u8>),
    /// Nothing arrived within the attempt's timeout.
    Idle,
    /// No descriptor to read from (a physical port that is reconnecting or closed).
    NoPort,
    /// The device or the pty is gone.
    Gone(String),
}

/// What one write attempt on a descriptor produced.
enum WriteAttempt {
    Progress(usize),
    /// The buffer was full; try again.
    Busy,
    NoPort,
    Refused,
    Failed(std::io::Error),
}

/// Start the thread that opens a physical port and keeps it open (design 3.1).
fn start_opener(inner: &Arc<Inner>) {
    let weak = Arc::downgrade(inner);
    let name = inner.name.clone();
    let left = Arc::clone(&inner.opener_left);
    match std::thread::Builder::new()
        .name(format!("serial-{name}-open"))
        .spawn(move || {
            // However the loop ends - the stop flag, or the endpoint going away - the waiters in
            // `teardown` learn that this thread is through with the device.
            let _left = OpenerLeft(left);
            opener_loop(weak)
        }) {
        Ok(handle) => *lock(&inner.opener_thread) = Some(handle),
        Err(e) => warn!("[serial {name}] cannot start the port opener thread: {e}"),
    }
}

/// Marks an endpoint's opener thread as gone when that thread returns.
struct OpenerLeft(Arc<AtomicBool>);

impl Drop for OpenerLeft {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Wait up to `within` for the opener thread of `inner` to report that it left [`opener_loop`].
///
/// A thread blocked in the kernel's `open` of a device cannot see the stop flag before the open
/// returns, so this is a bound, not a promise; the caller decides what an opener that does not come
/// back is worth ([`OPENER_EXIT_WAIT`]).
fn wait_for_opener(inner: &Inner, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while !inner.opener_left.load(Ordering::Acquire) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

/// Keep a physical port open for the whole run (design 3.1).
///
/// Three jobs, in this order: reopen a port that is not there, once per [`RECONNECT_DELAY`]; watch
/// the node behind an open port, so a device that disappears while nobody reads is noticed; and
/// leave when the endpoint is closed (`close()` or a drop sets the stop flag).
fn opener_loop(inner: Weak<Inner>) {
    let mut next_check = Instant::now();
    while let Some(inner) = inner.upgrade() {
        let gate = inner.gate.snapshot();
        if gate.stopped {
            return;
        }
        if !gate.wanted {
            // Closed, or opened on demand and no route wants it yet.
            inner.gate.wait(WATCH_INTERVAL);
            continue;
        }
        if gate.port_open {
            let now = Instant::now();
            if now >= next_check {
                next_check = now + WATCH_INTERVAL;
                if let Some(reason) = stale_port(&inner) {
                    // Drops both descriptors and arms the next attempt.
                    note_disconnected(&inner, reason);
                    continue;
                }
            }
            inner.gate.wait(WATCH_INTERVAL);
            continue;
        }
        if let Some(at) = gate.retry_at {
            let left = at.saturating_duration_since(Instant::now());
            if !left.is_zero() {
                // Woken early by `close()`; `WATCH_INTERVAL` bounds a wakeup we might miss.
                inner.gate.wait(left.min(WATCH_INTERVAL));
                continue;
            }
        }
        let outcome = attempt_open(&inner);
        if outcome.is_ok() {
            next_check = Instant::now() + WATCH_INTERVAL;
        }
    }
}

/// Why the port we hold is no longer the device behind the configured path, or `None` while it is.
///
/// A descriptor stays usable-looking after a USB unplug: reads from a caller that is not reading
/// never notice, and the node the path pointed at may be a different device by now, so compare the
/// node behind the path with the one we opened (design 3.1 counts "USB disappearance" as a
/// disconnect). A `stat` that fails for any other reason is not evidence and leaves the working
/// descriptor alone.
fn stale_port(inner: &Inner) -> Option<String> {
    let path = inner.path.as_deref()?;
    let want = (*lock(&inner.identity))?;
    match std::fs::metadata(path) {
        Ok(meta) => {
            let now = (meta.dev(), meta.ino());
            (now != want).then(|| {
                format!(
                    "{path} is a different device now ({}:{} instead of {}:{})",
                    now.0, now.1, want.0, want.1
                )
            })
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Some(format!("{path} has disappeared")),
        Err(_) => None,
    }
}

/// `st_dev`/`st_ino` of the path we are about to hand out, or `None` when it cannot be told
/// (then the watcher stays out of the way for this open).
fn node_identity(path: &str) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// One attempt at a physical port: install both descriptor sides, or say in one line why not.
///
/// Shared by the background opener and by the synchronous first open of an on-demand port, so the
/// two leave the same state and the same error behind. One attempt at a time (`open_lock`): two
/// threads opening the same device would each install a pair and one of them would be lost.
fn attempt_open(inner: &Arc<Inner>) -> Result<(), String> {
    let path = inner.path.clone().unwrap_or_default();
    let _open = lock(&inner.open_lock);
    if inner.gate.snapshot().port_open {
        return Ok(());
    }
    match open_port(inner, &path) {
        Ok(()) => {
            *lock(&inner.error) = None;
            inner.set_state(EndpointState::Open);
            info!("[serial {}] {path} open @ {}", inner.name, inner.baud);
            Ok(())
        }
        Err(e) => {
            let reason = format!("cannot open {path}: {e}");
            let gate = inner.gate.snapshot();
            if gate.stopped || !gate.wanted {
                // Closed, or put away by its route while we were opening: a port nobody wants has
                // nothing to report, and its state belongs to whoever put it away.
                return Err(reason);
            }
            *lock(&inner.error) = Some(reason.clone());
            inner.set_state(EndpointState::Reconnecting);
            debug!(
                "[serial {}] open {path} failed: {e}; retrying in {RECONNECT_DELAY:?}",
                inner.name
            );
            inner.gate.schedule_retry(RECONNECT_DELAY);
            Err(reason)
        }
    }
}

/// Record the trouble for `serial.status` (design 3.1: the error is reported, not returned).
fn note_error(inner: &Inner, reason: &str) {
    let mut error = lock(&inner.error);
    if error.as_deref() != Some(reason) {
        *error = Some(reason.to_string());
    }
}

/// An open or I/O failure, or a device node that went away: drop the stale descriptors, report the
/// reason and arm the next attempt one [`RECONNECT_DELAY`] away.
///
/// The stale descriptors have to go before the next open, so a device that comes back under the
/// same path is opened fresh instead of being read through a dead file descriptor (same reasoning
/// as `UartSource::reconnect_port`). The route is not touched: it stays on and resumes by itself.
fn note_disconnected(inner: &Inner, reason: String) {
    if inner.kind != EndpointKind::Physical {
        return;
    }
    let had_port = lock(&inner.reader).take().is_some();
    drop(lock(&inner.writer).take());
    *lock(&inner.identity) = None;
    note_error(inner, &reason);
    if inner.state() == EndpointState::Closed {
        return;
    }
    inner.set_state(EndpointState::Reconnecting);
    // Armed before the wakeup below, so the opener cannot start a new attempt the instant it wakes.
    inner.gate.schedule_retry(RECONNECT_DELAY);
    if had_port {
        inner.gate.set_port_open(false);
    }
    let path = inner.path.clone().unwrap_or_default();
    warn!(
        "[serial {}] {reason}; reopening {path} in {RECONNECT_DELAY:?}",
        inner.name
    );
}

/// Open the device and install both descriptor sides, unless the endpoint closed meanwhile.
fn open_port(inner: &Arc<Inner>, path: &str) -> anyhow::Result<()> {
    let gate = inner.gate.snapshot();
    if gate.stopped || !gate.wanted {
        bail!("the endpoint was closed before {path} could be opened");
    }
    let mut reader = (inner.opener)(path, inner.baud, &inner.name)?;
    // The writer is a second descriptor of the same device, so a blocking read is never delayed by
    // a write and vice versa (design 3.3: one mutex-guarded writer per endpoint).
    let mut writer = reader
        .try_clone()
        .map_err(|e| anyhow!("cannot prepare the writer of {path}: {e}"))?;
    for port in [&mut reader, &mut writer] {
        port.set_timeout(IO_ATTEMPT)
            .map_err(|e| anyhow!("cannot set the I/O timeout of {path}: {e}"))?;
    }
    let gate = inner.gate.snapshot();
    if gate.stopped || !gate.wanted {
        return Err(anyhow!("{path} opened after the endpoint was closed"));
    }
    // What the node looked like the moment we opened it: the watcher compares against this.
    let identity = node_identity(path);
    *lock(&inner.reader) = Some(reader);
    *lock(&inner.writer) = Some(writer);
    *lock(&inner.identity) = identity;
    inner.gate.clear_retry();
    inner.gate.set_port_open(true);
    Ok(())
}

// -- pty and symlink helpers -----------------------------------------------------------------

/// A pty pair in raw mode: the master embed-log keeps and the slave it publishes.
struct Pty {
    master: File,
    slave: File,
    path: PathBuf,
}

/// Create a pty pair and put it in raw mode (design 3.2).
///
/// The master is non-blocking so that a read can honour a timeout; the slave carries the line
/// discipline every client inherits, because a tty keeps its settings while any descriptor is open.
fn open_raw_pty() -> anyhow::Result<Pty> {
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    let mut name = [0 as libc::c_char; PTY_NAME_BYTES];
    // SAFETY: `openpty` writes one descriptor into each of the two pointers we own, writes the
    // slave path into our 128-byte buffer (longer than TTY_NAME_MAX) and touches nothing else; on
    // failure it returns -1 and leaves both descriptors at the -1 we passed, which we check first.
    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            name.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        bail!("openpty failed: {}", std::io::Error::last_os_error());
    }
    // SAFETY: openpty created both descriptors just above and nobody else owns them, so wrapping
    // each in a File (which closes it) is correct and they are closed exactly once.
    let (master, slave) = unsafe { (File::from_raw_fd(master_fd), File::from_raw_fd(slave_fd)) };
    let path = pty_slave_path(&name, slave.as_raw_fd())?;
    set_non_blocking(master.as_raw_fd()).with_context(|| {
        format!(
            "cannot make the pty master of {} non-blocking",
            path.display()
        )
    })?;
    set_raw(slave.as_raw_fd(), &format!("slave {}", path.display()))?;
    // On macOS/BSD the master shares the line discipline with the slave, so this is a no-op there;
    // where the descriptor refuses tcsetattr (some BSDs refuse tcgetattr on the master) the slave's
    // settings are the ones that count, so a failure here is not an error.
    if let Err(e) = set_raw(master.as_raw_fd(), "master") {
        debug!("cannot set the pty master to raw mode: {e}");
    }
    Ok(Pty {
        master,
        slave,
        path,
    })
}

/// The slave path of a freshly created pty.
fn pty_slave_path(name: &[libc::c_char], slave: RawFd) -> anyhow::Result<PathBuf> {
    if name[0] != 0 {
        // SAFETY: openpty wrote a NUL-terminated path into the buffer we passed it.
        let text = unsafe { CStr::from_ptr(name.as_ptr()) };
        let path = PathBuf::from(text.to_string_lossy().into_owned());
        if path.is_absolute() {
            return Ok(path);
        }
    }
    // SAFETY: ttyname returns a pointer into thread-local storage describing our own open
    // descriptor; we copy it into a PathBuf before making any other call.
    let ptr = unsafe { libc::ttyname(slave) };
    if ptr.is_null() {
        bail!(
            "cannot name the pty slave: {}",
            std::io::Error::last_os_error()
        );
    }
    // SAFETY: ttyname returned a non-null pointer to a NUL-terminated path for this descriptor.
    let text = unsafe { CStr::from_ptr(ptr) };
    Ok(PathBuf::from(text.to_string_lossy().into_owned()))
}

/// Raw mode: no echo, no line editing, no signal characters, no translation either way.
fn set_raw(fd: RawFd, what: &str) -> anyhow::Result<()> {
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr fills the struct we pass and returns 0 only once it has written it.
    if unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) } != 0 {
        bail!(
            "cannot read the terminal settings of the pty {what}: {}",
            std::io::Error::last_os_error()
        );
    }
    // SAFETY: tcgetattr returned 0, so the struct is initialised.
    let mut termios = unsafe { termios.assume_init() };
    // SAFETY: cfmakeraw only modifies the struct we own.
    unsafe { libc::cfmakeraw(&mut termios) };
    termios.c_cflag |= libc::CREAD | libc::CLOCAL;
    // SAFETY: tcsetattr reads the struct we pass and applies it to our own descriptor.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &termios) } != 0 {
        bail!(
            "cannot put the pty {what} in raw mode: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

fn set_non_blocking(fd: RawFd) -> anyhow::Result<()> {
    // SAFETY: F_GETFL on our own descriptor; the result is checked before use.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: F_SETFL on our own descriptor, with the flags we just read plus O_NONBLOCK.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

/// Wait until `fd` is ready for `events` or `timeout` passes; `Ok(false)` is a plain timeout.
fn wait_for(fd: RawFd, events: libc::c_short, timeout: Duration) -> std::io::Result<bool> {
    if timeout.is_zero() {
        return Ok(false);
    }
    let ms = timeout.as_millis().clamp(1, libc::c_int::MAX as u128) as libc::c_int;
    let mut pfd = libc::pollfd {
        fd,
        events: events | libc::POLLERR | libc::POLLHUP | libc::POLLNVAL,
        revents: 0,
    };
    // SAFETY: poll writes only the single pollfd we own and pass by pointer.
    let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
    if rc < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(e);
    }
    if rc == 0 {
        return Ok(false);
    }
    if pfd.revents & events != 0 {
        return Ok(true);
    }
    Err(std::io::Error::new(
        ErrorKind::BrokenPipe,
        format!("the terminal is gone (poll events {:#x})", pfd.revents),
    ))
}

/// Refuse a path we are not allowed to remove: only nothing, or a symlink, may be replaced.
fn refuse_occupied(link: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(link) {
        Ok(meta) if meta.file_type().is_symlink() => Ok(()),
        Ok(meta) => {
            let what = if meta.is_dir() {
                "a directory"
            } else {
                "a regular file"
            };
            Err(anyhow!(
                "{} already exists and is {what}: a virtual port needs a free path or a symlink, \
                 and embed-log does not delete it",
                link.display()
            ))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow!("cannot inspect {}: {e}", link.display())),
    }
}

fn create_parent_dirs(link: &Path) -> anyhow::Result<()> {
    let Some(parent) = link.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(parent).with_context(|| {
        format!(
            "cannot create the directory {} of {}",
            parent.display(),
            link.display()
        )
    })
}

/// Point `link` at `pty`, replacing a symlink that is already there.
///
/// A file or a directory that appears between the check and `symlink(2)` is refused; replacing
/// only ever removes a symlink.
fn publish_link(link: &Path, pty: &Path) -> anyhow::Result<()> {
    let target = CString::new(pty.as_os_str().as_encoded_bytes())
        .map_err(|_| anyhow!("{} contains a NUL byte", pty.display()))?;
    let c_link = CString::new(link.as_os_str().as_encoded_bytes())
        .map_err(|_| anyhow!("{} contains a NUL byte", link.display()))?;
    for _ in 0..3 {
        // SAFETY: both C strings are ours and NUL-terminated; symlink(2) only reads them and
        // creates one directory entry, whose result we take from the return value.
        let rc = unsafe { libc::symlink(target.as_ptr(), c_link.as_ptr()) };
        if rc == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EEXIST) {
            return Err(anyhow!("cannot create the symlink {}: {e}", link.display()));
        }
        refuse_occupied(link)?;
        match std::fs::remove_file(link) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => bail!("cannot replace the symlink at {}: {e}", link.display()),
        }
    }
    bail!(
        "cannot create the symlink {}: the path keeps changing under us",
        link.display()
    )
}

/// Remove the symlink of a virtual port, but only while it still points at this run's pty.
fn remove_own_link(link: &Option<PathBuf>, pty: &Option<PathBuf>) {
    let (Some(link), Some(pty)) = (link, pty) else {
        return;
    };
    match std::fs::read_link(link) {
        Ok(target) if target == *pty => {
            if let Err(e) = std::fs::remove_file(link) {
                if e.kind() != ErrorKind::NotFound {
                    warn!(
                        "cannot remove the virtual port link {}: {e}",
                        link.display()
                    );
                }
            }
        }
        Ok(target) => debug!(
            "leaving {} alone: it points at {}, not at {}",
            link.display(),
            target.display(),
            pty.display()
        ),
        Err(_) => {}
    }
}

fn io_error(kind: ErrorKind, message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(kind, message.into())
}

/// Lock a mutex, ignoring poisoning: nothing here leaves data in a state a panic could break.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serialport::SerialPort as _;
    use std::io::{Read as IoRead, Write as IoWrite};

    fn temp_dir(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("el-serial-{tag}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn status(ep: &Endpoint) -> serde_json::Value {
        serde_json::to_value(ep.status()).unwrap()
    }

    fn open_client(link: &Path) -> File {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(link)
            .unwrap_or_else(|e| panic!("open {}: {e}", link.display()))
    }

    /// Read until `want` bytes arrived or `within` passed.
    fn read_up_to<R: IoRead>(reader: &mut R, want: usize, within: Duration) -> Vec<u8> {
        let deadline = Instant::now() + within;
        let mut got = Vec::new();
        let mut buf = [0u8; 256];
        while got.len() < want && Instant::now() < deadline {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        got
    }

    /// Read a chunk out of an endpoint until `want` bytes arrived.
    fn read_from(ep: &Endpoint, want: usize, within: Duration) -> Vec<u8> {
        let deadline = Instant::now() + within;
        let mut got = Vec::new();
        while got.len() < want && Instant::now() < deadline {
            got.extend(ep.read_chunk(Duration::from_millis(50)).unwrap());
        }
        got
    }

    fn wait_for_state(ep: &Endpoint, want: EndpointState, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if ep.state() == want {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        ep.state() == want
    }

    /// Wait for `want`, reading as a route's reader thread would.
    fn wait_for_state_while_reading(ep: &Endpoint, want: EndpointState, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            let _ = ep.read_chunk(Duration::from_millis(20));
            if ep.state() == want {
                return true;
            }
        }
        ep.state() == want
    }

    /// A pty pair standing in for a hot-pluggable serial device, published at `dir/<name>`.
    ///
    /// The endpoint is handed the symlink; `master` is the other end of the wire, i.e. the board.
    /// Dropping it pulls the device, removing the symlink takes its node away.
    struct Simulated {
        master: serialport::TTYPort,
        /// Keeps the slave node alive while the device is plugged in.
        _slave: serialport::TTYPort,
        link: PathBuf,
    }

    impl Simulated {
        fn plug(dir: &Path, name: &str) -> Simulated {
            let (mut master, slave) = serialport::TTYPort::pair().expect("pty pair");
            master.set_timeout(Duration::from_millis(20)).unwrap();
            let slave_path = slave.name().expect("pty slave name");
            let link = dir.join(name);
            std::os::unix::fs::symlink(&slave_path, &link).expect("publish the device");
            Simulated {
                master,
                _slave: slave,
                link,
            }
        }

        /// What the device sent to embed-log.
        fn send(&mut self, data: &[u8]) {
            self.master.write_all(data).unwrap();
            self.master.flush().unwrap();
        }

        /// What embed-log sent to the device.
        fn recv(&mut self, want: usize, within: Duration) -> Vec<u8> {
            read_up_to(&mut self.master, want, within)
        }
    }

    /// The path the endpoint was given, as a `&str`.
    fn path_str(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    /// The contract the switchboard relies on: shared through `&self` across threads.
    #[test]
    fn endpoint_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Endpoint>();
        assert_send_sync::<EndpointStatus>();
    }

    #[test]
    fn virtual_status_names_the_link_the_pty_and_the_state() {
        let link = temp_dir("status").join("sub/v");
        let ep = Endpoint::virtual_pty("V", &link).unwrap();
        let st = status(&ep);
        assert_eq!(st["name"], "V");
        assert_eq!(st["kind"], "virtual");
        assert_eq!(st["link"], link.to_string_lossy().as_ref());
        assert!(
            st.get("path").is_none(),
            "a virtual port has no device path"
        );
        assert_eq!(st["state"], "open");
        assert_eq!(st["client"], "unknown");
        assert_eq!(st["pty"], ep.pty_path().unwrap().to_string_lossy().as_ref());
        for field in [
            "rx_bytes",
            "tx_bytes",
            "dropped_unrouted",
            "dropped_direction",
            "sniff_dropped",
            "write_errors",
        ] {
            assert_eq!(st[field], 0, "{field}");
        }
        assert!(st.get("error").is_none(), "{st}");

        ep.close();
        assert_eq!(status(&ep)["state"], "closed");
        ep.close(); // closing twice changes nothing
        assert_eq!(status(&ep)["state"], "closed");
    }

    #[test]
    fn a_closed_endpoint_reads_empty_and_refuses_writes() {
        let link = temp_dir("closed").join("v");
        let ep = Endpoint::virtual_pty("V", &link).unwrap();
        ep.close();
        assert!(ep.read_chunk(Duration::from_millis(50)).unwrap().is_empty());
        assert!(ep.write_all(b"nope").is_err());
        assert!(std::fs::symlink_metadata(&link).is_err());
    }

    #[test]
    fn bytes_are_counted_in_both_directions() {
        let link = temp_dir("counters").join("v");
        let ep = Endpoint::virtual_pty("V", &link).unwrap();
        let mut client = open_client(&link);
        client.write_all(b"12345").unwrap();
        assert_eq!(
            read_from(&ep, 5, Duration::from_secs(3)),
            b"12345",
            "raw bytes, unchanged"
        );
        ep.write_all(b"abc").unwrap();
        assert_eq!(read_up_to(&mut client, 3, Duration::from_secs(3)), b"abc");

        let st = status(&ep);
        assert_eq!(st["rx_bytes"], 5);
        assert_eq!(st["tx_bytes"], 3);
        ep.close();
    }

    #[test]
    fn several_threads_read_one_endpoint() {
        let link = temp_dir("threads").join("v");
        let ep = Arc::new(Endpoint::virtual_pty("V", &link).unwrap());
        let mut client = open_client(&link);
        let payload: Vec<u8> = (0..64u8).cycle().take(4096).collect();
        let want_len = payload.len();

        // The readers start first: a pty queue holds about a kilobyte, so a client writing 4 kB
        // needs somebody on the other end.
        let readers: Vec<_> = (0..3)
            .map(|_| {
                let ep = Arc::clone(&ep);
                std::thread::spawn(move || {
                    let mut got = Vec::new();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < deadline {
                        let chunk = ep.read_chunk(Duration::from_millis(50)).unwrap();
                        got.extend(chunk);
                        if got.len() >= want_len {
                            break;
                        }
                    }
                    got
                })
            })
            .collect();
        client.write_all(&payload).unwrap();
        let mut all: Vec<u8> = Vec::new();
        for reader in readers {
            all.extend(reader.join().unwrap());
        }
        let mut want = payload.clone();
        want.sort_unstable();
        all.sort_unstable();
        assert_eq!(all, want);
        assert_eq!(status(&ep)["rx_bytes"], want_len as u64);
        ep.close();
    }

    #[test]
    fn a_file_or_a_directory_in_the_way_is_refused_and_kept() {
        let dir = temp_dir("refuse");
        let file = dir.join("file");
        std::fs::write(&file, b"keep").unwrap();
        let e = Endpoint::virtual_pty("F", &file).unwrap_err();
        assert!(e.to_string().contains(&*file.to_string_lossy()), "{e}");
        assert_eq!(std::fs::read(&file).unwrap(), b"keep", "never deleted");

        let sub = dir.join("dir");
        std::fs::create_dir(&sub).unwrap();
        let e = Endpoint::virtual_pty("D", &sub).unwrap_err();
        assert!(e.to_string().contains(&*sub.to_string_lossy()), "{e}");
        assert!(sub.is_dir(), "never deleted");
    }

    #[test]
    fn a_stale_symlink_is_replaced_and_our_own_link_is_removed() {
        let dir = temp_dir("replace");
        let link = dir.join("v");
        std::os::unix::fs::symlink("/dev/null", &link).unwrap();
        let ep = Endpoint::virtual_pty("V", &link).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), ep.pty_path().unwrap());
        ep.close();
        assert!(std::fs::symlink_metadata(&link).is_err());

        // Dropping without close() removes the link we created as well.
        let ep = Endpoint::virtual_pty("V2", &link).unwrap();
        assert!(std::fs::symlink_metadata(&link).is_ok());
        drop(ep);
        assert!(std::fs::symlink_metadata(&link).is_err());
    }

    #[test]
    fn a_link_someone_else_owns_stays() {
        let dir = temp_dir("foreign");
        let link = dir.join("v");
        let ep = Endpoint::virtual_pty("V", &link).unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("/dev/null", &link).unwrap();
        ep.close();
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            PathBuf::from("/dev/null")
        );
    }

    #[test]
    fn symlink_parents_are_created() {
        let dir = temp_dir("parents");
        let link = dir.join("a/b/c/station");
        let ep = Endpoint::virtual_pty("S", &link).unwrap();
        assert!(link.is_symlink());
        ep.close();
    }

    #[test]
    fn a_physical_port_that_is_missing_reconnects_and_never_fails_to_read() {
        let dir = temp_dir("missing");
        let path = dir.join("no-such-tty");
        let ep = Endpoint::physical("P", &path.to_string_lossy(), 115_200);
        assert!(
            wait_for_state(&ep, EndpointState::Reconnecting, Duration::from_secs(3)),
            "{:?}",
            status(&ep)
        );
        let st = status(&ep);
        assert_eq!(st["kind"], "physical");
        assert_eq!(st["path"], path.to_string_lossy().as_ref());
        assert!(
            st["error"]
                .as_str()
                .is_some_and(|e| e.contains(&path.to_string_lossy().into_owned())),
            "{st}"
        );
        // A port that is not there reads as an empty chunk and never as an error.
        assert!(ep.read_chunk(Duration::from_millis(30)).unwrap().is_empty());
        assert!(ep.write_all(b"x").is_err(), "nothing to write to");
        ep.close();
        assert_eq!(status(&ep)["state"], "closed");
    }

    #[test]
    fn a_physical_port_carries_bytes_and_counts_them() {
        let (mut device, slave) = serialport::TTYPort::pair().unwrap();
        let path = slave.name().expect("slave name");
        drop(slave);
        let ep = Endpoint::physical("P", &path, 115_200);
        assert!(
            wait_for_state(&ep, EndpointState::Open, Duration::from_secs(3)),
            "{}",
            status(&ep)
        );

        // Bytes a cooked line discipline would eat, unchanged both ways.
        device
            .write_all(b"\xc0\x00\x0a\x0d\x03\x04\x11\x13\x7f\xff")
            .unwrap();
        assert_eq!(
            read_from(&ep, 10, Duration::from_secs(3)),
            b"\xc0\x00\x0a\x0d\x03\x04\x11\x13\x7f\xff"
        );
        ep.write_all(b"\x11\x13host\xff").unwrap();
        assert_eq!(
            read_up_to(&mut device, 7, Duration::from_secs(3)),
            b"\x11\x13host\xff"
        );

        let st = status(&ep);
        assert_eq!(st["rx_bytes"], 10);
        assert_eq!(st["tx_bytes"], 7);
        assert_eq!(st["write_errors"], 0);
        ep.close();
        assert_eq!(status(&ep)["state"], "closed");
    }

    /// A station that reads slowly (or not at all) must not turn a write into a stall: the chunk
    /// goes into the pty queue and `write_all` returns.
    #[test]
    fn a_write_does_not_wait_for_the_client_to_read() {
        let link = temp_dir("slow-client").join("v");
        let ep = Endpoint::virtual_pty("V", &link).unwrap();
        // Nobody reads the client side (no drain, no reader thread).
        let started = Instant::now();
        ep.write_all(b"hello").unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "write took {:?}",
            started.elapsed()
        );
        assert_eq!(status(&ep)["tx_bytes"], 5);
        // The bytes are really there for a client that opens and reads later.
        let mut late = open_client(&link);
        assert_eq!(read_up_to(&mut late, 5, Duration::from_secs(2)), b"hello");
        ep.close();
    }

    #[test]
    fn clients_may_close_the_virtual_port_at_any_time() {
        let link = temp_dir("reopen").join("v");
        let ep = Endpoint::virtual_pty("V", &link).unwrap();
        for round in 0..4u8 {
            let mut client = open_client(&link);
            client.write_all(&[round, 0xc0, round]).unwrap();
            assert_eq!(
                read_from(&ep, 3, Duration::from_secs(3)),
                vec![round, 0xc0, round]
            );
            drop(client);
            // No client left: reading must not fail and the endpoint stays open.
            assert!(read_from(&ep, 1, Duration::from_millis(150)).is_empty());
            assert_eq!(ep.state(), EndpointState::Open, "round {round}");
        }
        ep.close();
    }

    // -- physical port reconnect (design 3.1) --------------------------------------------------

    /// The reopen policy is the one the UART log sources use, and the retry timer is what enforces
    /// it (without it the opener would spin at a vanished device).
    #[test]
    fn the_reopen_policy_is_the_one_second_of_the_uart_sources() {
        assert_eq!(RECONNECT_DELAY, UART_RECONNECT_DELAY);
        assert_eq!(RECONNECT_DELAY, Duration::from_secs(1));

        let gate = Gate::default();
        assert!(
            gate.snapshot().retry_at.is_none(),
            "an open port retries at once"
        );
        gate.schedule_retry(RECONNECT_DELAY);
        let at = gate.snapshot().retry_at.expect("a retry is armed");
        let left = at.saturating_duration_since(Instant::now());
        assert!(
            left > RECONNECT_DELAY / 2 && left <= RECONNECT_DELAY,
            "armed for {left:?}, not one retry interval away"
        );
        // A second failure never pushes an attempt that is already armed further away.
        gate.schedule_retry(RECONNECT_DELAY * 3);
        let again = gate.snapshot().retry_at.expect("still armed");
        assert!(again <= at, "the retry was pushed further away than it was");
        gate.clear_retry();
        assert!(gate.snapshot().retry_at.is_none());
    }

    /// A hang-up on the wire (the device side closed) is a disconnect: the read reports nothing as
    /// an error, the endpoint says `reconnecting` with the reason, and a write is refused.
    #[test]
    fn a_hangup_on_the_wire_reconnects_and_never_surfaces_io_trouble() {
        let dir = temp_dir("hangup");
        let mut dev = Simulated::plug(&dir, "tty");
        let ep = Endpoint::physical("P", &path_str(&dev.link), 115_200);
        assert!(
            wait_for_state(&ep, EndpointState::Open, Duration::from_secs(3)),
            "{}",
            status(&ep)
        );
        dev.send(b"hi");
        assert_eq!(read_from(&ep, 2, Duration::from_secs(3)), b"hi");

        // The board goes away while the node is still there: reading hits the hang-up.
        drop(dev);
        assert!(
            wait_for_state_while_reading(&ep, EndpointState::Reconnecting, Duration::from_secs(3)),
            "{}",
            status(&ep)
        );
        // The trouble is in the status, not in the `Result` of a read.
        for _ in 0..3 {
            assert!(ep.read_chunk(Duration::from_millis(20)).unwrap().is_empty());
        }
        let st = status(&ep);
        assert_eq!(st["kind"], "physical");
        assert_eq!(st["state"], "reconnecting");
        assert!(
            st["error"].as_str().is_some_and(|e| !e.trim().is_empty()),
            "{st}"
        );

        // Nothing to write to: the chunk is refused and counted, the endpoint keeps retrying.
        let before = status(&ep)["write_errors"].as_u64().unwrap();
        assert!(ep.write_all(b"nobody here").is_err());
        assert_eq!(status(&ep)["write_errors"].as_u64().unwrap(), before + 1);
        assert_eq!(status(&ep)["state"], "reconnecting");
        ep.close();
    }

    /// A write into a dead wire is a disconnect as well: the chunk is refused and counted, the
    /// endpoint goes to `reconnecting` with the reason, and reading stays quiet.
    #[test]
    fn a_write_error_on_the_wire_is_a_disconnect_too() {
        let dir = temp_dir("write-error");
        let mut dev = Simulated::plug(&dir, "tty");
        let ep = Endpoint::physical("P", &path_str(&dev.link), 115_200);
        assert!(
            wait_for_state(&ep, EndpointState::Open, Duration::from_secs(3)),
            "{}",
            status(&ep)
        );
        ep.write_all(b"to the board").unwrap();
        assert_eq!(dev.recv(12, Duration::from_secs(3)), b"to the board");

        // The board is gone and nobody ever read from the port, so a write has to be what notices.
        drop(dev);
        let err = ep
            .write_all(b"gone")
            .expect_err("a write into a dead port cannot succeed");
        let st = status(&ep);
        assert_eq!(st["state"], "reconnecting", "{st} ({err})");
        assert!(
            st["error"]
                .as_str()
                .is_some_and(|e| e.contains("write error")),
            "the write error is the reported reason: {st} ({err})"
        );
        assert_eq!(st["write_errors"], 1, "the dropped chunk is counted");
        assert!(ep.read_chunk(Duration::from_millis(20)).unwrap().is_empty());
        ep.close();
    }

    /// A device node that disappears underneath a port nobody is reading is a disconnect too
    /// (design 3.1: USB disappearance). No read happens in this test, so only the watcher can see it.
    #[test]
    fn a_device_node_that_vanishes_is_noticed_without_any_reading() {
        let dir = temp_dir("node-gone");
        let dev = Simulated::plug(&dir, "tty");
        let path = dev.link.clone();
        let ep = Endpoint::physical("P", &path_str(&path), 115_200);
        assert!(
            wait_for_state(&ep, EndpointState::Open, Duration::from_secs(3)),
            "{}",
            status(&ep)
        );

        // The node is unplugged; the pty behind it stays perfectly healthy, so a descriptor we
        // already hold would still read and write fine, and no caller is reading anyway.
        std::fs::remove_file(&path).unwrap();
        assert!(
            wait_for_state(&ep, EndpointState::Reconnecting, Duration::from_secs(3)),
            "the vanished node was not noticed: {}",
            status(&ep)
        );
        let st = status(&ep);
        assert!(
            st["error"]
                .as_str()
                .is_some_and(|e| e.contains(&path_str(&path))),
            "the error names the path: {st}"
        );
        assert!(ep.read_chunk(Duration::from_millis(20)).unwrap().is_empty());
        drop(dev);
        ep.close();
    }

    /// What a disconnect does, seen from the endpoint: the stale descriptors and the recorded node
    /// identity go, the reason is in the status, and the next attempt is armed one retry interval
    /// away instead of happening at once.
    #[test]
    fn a_disconnect_arms_the_next_attempt_one_interval_away() {
        let dir = temp_dir("arm");
        let path = dir.join("tty");
        let dev = Simulated::plug(&dir, "tty");
        let ep = Endpoint::physical("P", &path_str(&path), 115_200);
        assert!(
            wait_for_state(&ep, EndpointState::Open, Duration::from_secs(3)),
            "{}",
            status(&ep)
        );

        // This is what a failing read or write tells the endpoint.
        note_disconnected(&ep.inner, "read error: simulated".into());

        assert_eq!(ep.state(), EndpointState::Reconnecting);
        assert!(
            lock(&ep.inner.reader).is_none() && lock(&ep.inner.writer).is_none(),
            "the stale descriptors must go before the next open"
        );
        assert!(
            lock(&ep.inner.identity).is_none(),
            "nothing to compare against"
        );
        assert_eq!(
            status(&ep)["error"].as_str(),
            Some("read error: simulated"),
            "the reason is reported"
        );
        let left = ep
            .inner
            .gate
            .snapshot()
            .retry_at
            .expect("the next attempt is armed")
            .saturating_duration_since(Instant::now());
        assert!(
            left > RECONNECT_DELAY / 2 && left <= RECONNECT_DELAY,
            "the retry is armed for {left:?}, not one {RECONNECT_DELAY:?} interval away"
        );

        std::fs::remove_file(&path).unwrap();
        drop(dev);
        ep.close();
    }

    /// Unplug and replug at the same path: `reconnecting` with the error, then `open` again within
    /// about one retry interval, bytes flowing both ways and the error gone.
    #[test]
    fn a_replugged_device_is_back_within_one_retry_and_carries_bytes_again() {
        let dir = temp_dir("replug");
        let path = dir.join("tty");
        let first = Simulated::plug(&dir, "tty");
        let ep = Endpoint::physical("P", &path_str(&path), 115_200);
        // Same path as the device: the endpoint was given the symlink `first` published.
        assert_eq!(first.link, path);
        assert!(
            wait_for_state(&ep, EndpointState::Open, Duration::from_secs(3)),
            "{}",
            status(&ep)
        );

        std::fs::remove_file(&path).unwrap();
        drop(first);
        assert!(
            wait_for_state_while_reading(&ep, EndpointState::Reconnecting, Duration::from_secs(3)),
            "{}",
            status(&ep)
        );
        assert!(
            read_from(&ep, 1, Duration::from_millis(150)).is_empty(),
            "reading while reconnecting stays empty and quiet"
        );

        let since_gone = Instant::now();
        let mut second = Simulated::plug(&dir, "tty");
        assert!(
            wait_for_state(&ep, EndpointState::Open, Duration::from_secs(4)),
            "{}",
            status(&ep)
        );
        assert!(
            since_gone.elapsed() < RECONNECT_DELAY * 2 + Duration::from_secs(2),
            "took {:?}, the policy is one retry per {RECONNECT_DELAY:?}",
            since_gone.elapsed()
        );

        second.send(b"again");
        assert_eq!(read_from(&ep, 5, Duration::from_secs(3)), b"again");
        ep.write_all(b"host").unwrap();
        assert_eq!(second.recv(4, Duration::from_secs(3)), b"host");
        let st = status(&ep);
        assert_eq!(st["state"], "open");
        assert!(
            st.get("error").is_none(),
            "a working port reports nothing: {st}"
        );
        assert_eq!(
            st["rx_bytes"], 5,
            "counters keep adding up across a reconnect"
        );
        assert_eq!(st["tx_bytes"], 4);
        ep.close();
    }

    /// `close()` stops the retry thread: a device that appears afterwards must not be opened, and
    /// a port that is open must not come back.
    #[test]
    fn close_stops_the_retry_thread() {
        let dir = temp_dir("close-retry");

        // Closed while reconnecting: the retry loop is gone, not merely sleeping.
        let path = dir.join("missing");
        let ep = Endpoint::physical("P", &path_str(&path), 115_200);
        assert!(
            wait_for_state(&ep, EndpointState::Reconnecting, Duration::from_secs(3)),
            "{}",
            status(&ep)
        );
        let started = Instant::now();
        ep.close();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "close waited {:?} for the retry thread",
            started.elapsed()
        );
        assert_eq!(status(&ep)["state"], "closed");
        let _dev = Simulated::plug(&dir, "missing");
        std::thread::sleep(RECONNECT_DELAY * 2 + Duration::from_millis(300));
        assert_eq!(
            status(&ep)["state"],
            "closed",
            "the retry thread outlived close()"
        );
        assert!(ep.read_chunk(Duration::from_millis(20)).unwrap().is_empty());
        assert!(ep.write_all(b"x").is_err());

        // Closed while open: the watcher and the retries both stay away.
        let dir2 = temp_dir("close-open");
        let dev = Simulated::plug(&dir2, "tty");
        let ep = Endpoint::physical("Q", &path_str(&dev.link), 115_200);
        assert!(
            wait_for_state(&ep, EndpointState::Open, Duration::from_secs(3)),
            "{}",
            status(&ep)
        );
        ep.close();
        std::thread::sleep(RECONNECT_DELAY + Duration::from_millis(300));
        assert_eq!(
            status(&ep)["state"],
            "closed",
            "a closed port reopened itself"
        );
        assert!(ep.read_chunk(Duration::from_millis(20)).unwrap().is_empty());
    }

    /// The other half of `close_stops_the_retry_thread`: an endpoint that goes away must not leave an
    /// `open(2)` of its device in flight. A thread inside the kernel's open of a tty holds that tty
    /// busy, so whoever closes the other end of the wire - the pty pair a test holds for a board -
    /// blocks in `close(2)` behind it while the open waits for a master that is on its way out: both
    /// wait for each other forever. `SerialSwitch::start` hits this when it rejects a config after
    /// creating the ports and drops them again.
    #[test]
    fn an_endpoint_that_goes_away_waits_for_the_open_it_started() {
        use std::sync::atomic::AtomicUsize;

        /// How long the stand-in `open(2)` takes: far below [`OPENER_EXIT_WAIT`], far above the
        /// moment a caller gets impatient.
        const SLOW_OPEN: Duration = Duration::from_millis(300);

        /// Stands in for the kernel: says that it is inside `open(2)`, stays there a while, then
        /// refuses the path the way something that is not a device does.
        fn slow_open(
            busy: &Arc<AtomicUsize>,
            count: &Arc<AtomicUsize>,
            told: &AtomicBool,
        ) -> anyhow::Result<Box<dyn serialport::SerialPort>> {
            count.fetch_add(1, Ordering::SeqCst);
            busy.fetch_add(1, Ordering::SeqCst);
            told.store(true, Ordering::SeqCst);
            std::thread::sleep(SLOW_OPEN);
            busy.fetch_sub(1, Ordering::SeqCst);
            Err(anyhow!("not a device"))
        }

        /// Wait for the stand-in `open(2)` to report that it is running.
        fn wait_for_entered(entered: &AtomicBool) {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !entered.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let dir = temp_dir("drop-open");
        let path = path_str(&dir.join("slow-tty"));
        let inside = Arc::new(AtomicUsize::new(0));
        let opens = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(AtomicBool::new(false));
        let (busy, count, told) = (
            Arc::clone(&inside),
            Arc::clone(&opens),
            Arc::clone(&entered),
        );
        let opener: Arc<PortOpener> =
            Arc::new(move |_path: &str, _baud: u32, _label: &str| slow_open(&busy, &count, &told));

        // Dropped with an open in flight: the drop waits for it, so nothing is left holding the tty.
        let ep = Endpoint::physical_with_opener("S", &path, 115_200, Arc::clone(&opener));
        wait_for_entered(&entered);
        assert_eq!(inside.load(Ordering::SeqCst), 1, "one open is in flight");
        let started = Instant::now();
        drop(ep);
        assert_eq!(
            inside.load(Ordering::SeqCst),
            0,
            "dropped after {:?} with an open(2) still running",
            started.elapsed()
        );

        // `close()` promises the same thing.
        entered.store(false, Ordering::SeqCst);
        let ep = Endpoint::physical_with_opener("S", &path, 115_200, Arc::clone(&opener));
        wait_for_entered(&entered);
        assert_eq!(inside.load(Ordering::SeqCst), 1, "one open is in flight");
        ep.close();
        assert_eq!(
            inside.load(Ordering::SeqCst),
            0,
            "close() returned with an open(2) still running"
        );
        assert!(wait_for_opener(&ep.inner, Duration::from_millis(100)));

        // Gone is gone: nobody keeps opening the device afterwards.
        let after = opens.load(Ordering::SeqCst);
        std::thread::sleep(RECONNECT_DELAY + SLOW_OPEN);
        assert_eq!(opens.load(Ordering::SeqCst), after, "a gone endpoint");
    }

    // -- ports opened on demand (what the `tunnels:` shorthand is made of) ----------------------

    /// Read until `want` bytes arrived or `within` passed, the way a route's reader thread would.
    fn read_within(ep: &Endpoint, want: usize, within: Duration) -> Vec<u8> {
        let deadline = Instant::now() + within;
        let mut got = Vec::new();
        while got.len() < want && Instant::now() < deadline {
            got.extend(ep.read_chunk(Duration::from_millis(50)).unwrap());
        }
        got
    }

    #[test]
    fn an_on_demand_port_is_closed_until_a_route_wants_it() {
        let (mut device, keeper) = serialport::TTYPort::pair().unwrap();
        let path = keeper.name().expect("slave name");
        // The test keeps a slave descriptor of its own, so the pty outlives the endpoint's: this is
        // about the endpoint letting the port go, not about the device disappearing.
        let ep = Endpoint::physical_on_demand("T", &path, 115_200, default_opener());
        assert_eq!(status(&ep)["state"], "closed", "nobody wants the port yet");
        assert!(
            status(&ep)["error"].is_null(),
            "a port nobody wants has nothing to report: {}",
            status(&ep)
        );
        assert!(ep.read_chunk(Duration::from_millis(30)).unwrap().is_empty());
        assert!(ep.write_all(b"x").is_err(), "a closed port takes no bytes");

        // The route that uses it came on and asked for the device in person: open here and now.
        ep.open_now().expect("the device is there");
        assert_eq!(status(&ep)["state"], "open");
        device.write_all(b"hi").unwrap();
        assert_eq!(read_within(&ep, 2, Duration::from_secs(2)), b"hi");

        // The route went off: the descriptors are gone and the device is free for the next one.
        ep.release();
        assert_eq!(status(&ep)["state"], "closed");
        assert!(
            ep.write_all(b"x").is_err(),
            "the port was not really given up"
        );
        assert!(status(&ep)["error"].is_null(), "{}", status(&ep));

        // The route came back; `want_open` is what a route switched on does, and the background
        // opener is the one that takes the port this time.
        ep.want_open();
        assert!(
            wait_for_state(&ep, EndpointState::Open, Duration::from_secs(3)),
            "{}",
            status(&ep)
        );
        device.write_all(b"again").unwrap();
        assert_eq!(read_within(&ep, 5, Duration::from_secs(2)), b"again");
        ep.close();
        assert_eq!(status(&ep)["state"], "closed");
    }

    #[test]
    fn a_missing_on_demand_port_is_only_reported_to_the_one_who_asks_for_it() {
        let dir = temp_dir("on-demand-missing");
        let path = path_str(&dir.join("no-such-tty"));
        let ep = Endpoint::physical_on_demand("T", &path, 115_200, default_opener());
        assert_eq!(status(&ep)["state"], "closed");
        // The 1 s retry policy of design 3.1 runs only for a port somebody wants.
        std::thread::sleep(RECONNECT_DELAY + Duration::from_millis(300));
        assert_eq!(
            status(&ep)["state"],
            "closed",
            "an unwanted port went looking for the device"
        );
        assert!(status(&ep)["error"].is_null(), "{}", status(&ep));

        // The tunnel that switched its route on wants the answer now, with the path in it.
        let error = ep.open_now().expect_err("{path} is not a device");
        assert!(error.contains(&path), "{error} must name the path");
        assert_eq!(status(&ep)["state"], "reconnecting", "{error}");
        assert!(ep.write_all(b"x").is_err(), "nothing was opened");

        // The route went off again: closed, and quiet about it.
        ep.release();
        assert_eq!(status(&ep)["state"], "closed");
        assert!(status(&ep)["error"].is_null(), "{}", status(&ep));
        std::thread::sleep(RECONNECT_DELAY + Duration::from_millis(300));
        assert_eq!(
            status(&ep)["state"],
            "closed",
            "a put-away port reopened itself"
        );
        ep.close();
    }
}
