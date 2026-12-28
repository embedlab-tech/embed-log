//! Serial tunnels: join two serial ports byte for byte.
//!
//! Every byte received on port A is written to port B and every byte received
//! on port B is written to port A (A RX -> B TX, B RX -> A TX). A tunnel opens
//! its ports only while it is on, so another program can own them while it is
//! off (e.g. a provisioning station talking to each board on its own, before
//! the boards are joined).
//!
//! Each direction runs on its own OS thread with a blocking read (100 ms
//! timeout) so forwarding adds no scheduling latency. When either direction
//! fails (I/O error, USB unplug) both stop, the ports are closed and the tunnel
//! reports `failed` with the error until it is switched on or off again.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde::Serialize;
use tracing::{info, warn};

use crate::config::models::TunnelConfig;

type OpenPort =
    dyn Fn(&str, u32, &str) -> anyhow::Result<Box<dyn serialport::SerialPort>> + Send + Sync;

/// Runtime state of one tunnel as reported by `tunnel.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TunnelState {
    Off,
    Running,
    Failed,
}

/// Status of one tunnel (control API `tunnel.status` / `tunnel.set` answer).
#[derive(Debug, Clone, Serialize)]
pub struct TunnelStatus {
    pub name: String,
    pub a: String,
    pub b: String,
    pub baud: u32,
    pub state: TunnelState,
    /// Bytes forwarded from A to B since the tunnel was last switched on.
    pub bytes_a_to_b: u64,
    /// Bytes forwarded from B to A since the tunnel was last switched on.
    pub bytes_b_to_a: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    failed: AtomicBool,
    a_to_b: AtomicU64,
    b_to_a: AtomicU64,
    error: Mutex<Option<String>>,
}

impl Shared {
    fn fail(&self, message: String) {
        let mut error = self.error.lock().unwrap_or_else(|e| e.into_inner());
        if error.is_none() {
            *error = Some(message);
        }
        self.failed.store(true, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
    }
}

struct Running {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

struct Tunnel {
    config: TunnelConfig,
    baud: u32,
    running: Mutex<Option<Running>>,
    /// Error of the last failed `on` (open failure), cleared by the next switch.
    open_error: Mutex<Option<String>>,
}

/// Owns the configured tunnels and switches them on and off.
pub struct TunnelManager {
    tunnels: BTreeMap<String, Tunnel>,
    open_port: Arc<OpenPort>,
}

impl Default for TunnelManager {
    fn default() -> Self {
        Self::new(&BTreeMap::new(), 115_200)
    }
}

impl TunnelManager {
    /// Build the manager from the config; every tunnel starts off.
    pub fn new(configs: &BTreeMap<String, TunnelConfig>, default_baud: u32) -> Self {
        Self::with_opener(
            configs,
            default_baud,
            Arc::new(crate::sources::uart::open_serial_with_fallback),
        )
    }

    fn with_opener(
        configs: &BTreeMap<String, TunnelConfig>,
        default_baud: u32,
        open_port: Arc<OpenPort>,
    ) -> Self {
        let tunnels = configs
            .iter()
            .map(|(name, config)| {
                (
                    name.clone(),
                    Tunnel {
                        config: config.clone(),
                        baud: config.baud.unwrap_or(default_baud),
                        running: Mutex::new(None),
                        open_error: Mutex::new(None),
                    },
                )
            })
            .collect();
        Self { tunnels, open_port }
    }

    pub fn is_empty(&self) -> bool {
        self.tunnels.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        self.tunnels.keys().cloned().collect()
    }

    /// Names of the tunnels configured with `enabled: true`.
    pub fn enabled_at_start(&self) -> Vec<String> {
        self.tunnels
            .iter()
            .filter(|(_, tunnel)| tunnel.config.enabled)
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub fn status(&self, name: &str) -> Result<TunnelStatus, String> {
        let tunnel = self.get(name)?;
        let running = tunnel.running.lock().unwrap_or_else(|e| e.into_inner());
        let open_error = tunnel
            .open_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (state, a_to_b, b_to_a, error) = match running.as_ref() {
            Some(run) => {
                let failed = run.shared.failed.load(Ordering::SeqCst);
                (
                    if failed {
                        TunnelState::Failed
                    } else {
                        TunnelState::Running
                    },
                    run.shared.a_to_b.load(Ordering::Relaxed),
                    run.shared.b_to_a.load(Ordering::Relaxed),
                    run.shared
                        .error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone(),
                )
            }
            None if open_error.is_some() => (TunnelState::Failed, 0, 0, open_error),
            None => (TunnelState::Off, 0, 0, None),
        };
        Ok(TunnelStatus {
            name: name.to_string(),
            a: tunnel.config.a.clone(),
            b: tunnel.config.b.clone(),
            baud: tunnel.baud,
            state,
            bytes_a_to_b: a_to_b,
            bytes_b_to_a: b_to_a,
            error,
        })
    }

    pub fn status_all(&self) -> Vec<TunnelStatus> {
        self.tunnels
            .keys()
            .filter_map(|name| self.status(name).ok())
            .collect()
    }

    /// Switch a tunnel on: open both ports and start forwarding. Blocking.
    ///
    /// A running tunnel is left as is; a failed one is closed and reopened.
    pub fn enable(&self, name: &str) -> Result<TunnelStatus, String> {
        let tunnel = self.get(name)?;
        {
            let mut running = tunnel.running.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(run) = running.as_ref() {
                if !run.shared.failed.load(Ordering::SeqCst) {
                    drop(running);
                    return self.status(name);
                }
            }
            if let Some(run) = running.take() {
                stop_running(run);
            }
            *tunnel.open_error.lock().unwrap_or_else(|e| e.into_inner()) = None;

            match self.start(name, tunnel) {
                Ok(run) => *running = Some(run),
                Err(e) => {
                    warn!("[tunnel {name}] {e}");
                    *tunnel.open_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.clone());
                    return Err(e);
                }
            }
        }
        self.status(name)
    }

    /// Switch a tunnel off: stop forwarding and close both ports. Blocking.
    pub fn disable(&self, name: &str) -> Result<TunnelStatus, String> {
        let tunnel = self.get(name)?;
        let run = tunnel
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        *tunnel.open_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(run) = run {
            stop_running(run);
            info!("[tunnel {name}] off, ports closed");
        }
        self.status(name)
    }

    /// Switch every tunnel off (shutdown).
    pub fn disable_all(&self) {
        for name in self.tunnels.keys() {
            let _ = self.disable(name);
        }
    }

    fn get(&self, name: &str) -> Result<&Tunnel, String> {
        self.tunnels.get(name).ok_or_else(|| {
            let choices = self.names().join(", ");
            if choices.is_empty() {
                format!("unknown tunnel {name:?}; no tunnels are configured")
            } else {
                format!("unknown tunnel {name:?}; configured tunnels: {choices}")
            }
        })
    }

    fn start(&self, name: &str, tunnel: &Tunnel) -> Result<Running, String> {
        let label = format!("tunnel {name}");
        let port_a = (self.open_port)(&tunnel.config.a, tunnel.baud, &label)
            .map_err(|e| format!("cannot open {}: {e}", tunnel.config.a))?;
        let port_b = (self.open_port)(&tunnel.config.b, tunnel.baud, &label)
            .map_err(|e| format!("cannot open {}: {e}", tunnel.config.b))?;
        let writer_a = port_a
            .try_clone()
            .map_err(|e| format!("cannot clone {}: {e}", tunnel.config.a))?;
        let writer_b = port_b
            .try_clone()
            .map_err(|e| format!("cannot clone {}: {e}", tunnel.config.b))?;

        let shared = Arc::new(Shared::default());
        let mut threads = Vec::with_capacity(2);
        for (reader, writer, from, to, a_to_b) in [
            (port_a, writer_b, &tunnel.config.a, &tunnel.config.b, true),
            (port_b, writer_a, &tunnel.config.b, &tunnel.config.a, false),
        ] {
            let shared = shared.clone();
            let direction = format!("{from} -> {to}");
            let thread = std::thread::Builder::new()
                .name(format!(
                    "tunnel-{name}-{}",
                    if a_to_b { "ab" } else { "ba" }
                ))
                .spawn(move || pump(reader, writer, &shared, a_to_b, &direction))
                .map_err(|e| format!("cannot start forwarding thread: {e}"))?;
            threads.push(thread);
        }
        info!(
            "[tunnel {name}] on: {} <-> {} @ {}",
            tunnel.config.a, tunnel.config.b, tunnel.baud
        );
        Ok(Running { shared, threads })
    }
}

fn stop_running(run: Running) {
    run.shared.stop.store(true, Ordering::SeqCst);
    for thread in run.threads {
        let _ = thread.join();
    }
}

/// Forward one direction until stopped or until an I/O error.
fn pump(
    mut reader: Box<dyn serialport::SerialPort>,
    mut writer: Box<dyn serialport::SerialPort>,
    shared: &Shared,
    a_to_b: bool,
    direction: &str,
) {
    let counter = if a_to_b {
        &shared.a_to_b
    } else {
        &shared.b_to_a
    };
    let mut buf = [0u8; 4096];
    while !shared.stop.load(Ordering::SeqCst) {
        match reader.read(&mut buf) {
            // A serial timeout is an error, not EOF; macOS USB unplug can return EOF.
            Ok(0) => {
                shared.fail(format!("{direction}: serial port reached EOF"));
                break;
            }
            Ok(n) => {
                if let Err(e) = writer.write_all(&buf[..n]).and_then(|()| writer.flush()) {
                    shared.fail(format!("{direction}: write error: {e}"));
                    break;
                }
                counter.fetch_add(n as u64, Ordering::Relaxed);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                ) => {}
            Err(e) => {
                shared.fail(format!("{direction}: read error: {e}"));
                break;
            }
        }
    }
    if shared.failed.load(Ordering::SeqCst) {
        warn!(
            "[tunnel] {direction} stopped: {}",
            shared
                .error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_deref()
                .unwrap_or("failed")
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serialport::{SerialPort, TTYPort};
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    /// Hands out the slave ends of PTY pairs by fake path.
    fn pty_opener(slaves: HashMap<String, TTYPort>) -> Arc<OpenPort> {
        let slaves = Mutex::new(slaves);
        Arc::new(move |path: &str, _baud: u32, _name: &str| {
            let mut slaves = slaves.lock().unwrap();
            let port = slaves
                .get(path)
                .ok_or_else(|| anyhow::anyhow!("no such port {path}"))?;
            let mut clone = port.try_clone_native()?;
            clone.set_timeout(Duration::from_millis(50))?;
            if !path.ends_with("keep") {
                slaves.remove(path);
            }
            Ok(Box::new(clone) as Box<dyn SerialPort>)
        })
    }

    fn read_exact_within(port: &mut TTYPort, want: usize) -> Vec<u8> {
        port.set_timeout(Duration::from_millis(50)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got = Vec::new();
        let mut buf = [0u8; 256];
        while got.len() < want && Instant::now() < deadline {
            if let Ok(n) = port.read(&mut buf) {
                got.extend_from_slice(&buf[..n]);
            }
        }
        got
    }

    fn config(enabled: bool) -> BTreeMap<String, TunnelConfig> {
        BTreeMap::from([(
            "LINK".to_string(),
            TunnelConfig {
                a: "/fake/a".into(),
                b: "/fake/b".into(),
                baud: Some(460_800),
                enabled,
            },
        )])
    }

    #[test]
    fn forwards_both_directions_and_counts_bytes() {
        let (mut master_a, slave_a) = TTYPort::pair().unwrap();
        let (mut master_b, slave_b) = TTYPort::pair().unwrap();
        let manager = TunnelManager::with_opener(
            &config(true),
            115_200,
            pty_opener(HashMap::from([
                ("/fake/a".to_string(), slave_a),
                ("/fake/b".to_string(), slave_b),
            ])),
        );
        assert_eq!(manager.enabled_at_start(), vec!["LINK".to_string()]);
        assert_eq!(manager.status("LINK").unwrap().state, TunnelState::Off);

        let status = manager.enable("LINK").unwrap();
        assert_eq!(status.state, TunnelState::Running);
        assert_eq!(status.baud, 460_800);

        // Binary payload, including bytes a line-based forwarder would mangle.
        let a_payload: Vec<u8> = vec![0xc0, 0x00, 0x0a, 0x0d, 0xdb, 0xdc, 0xff, 0x41];
        master_a.write_all(&a_payload).unwrap();
        assert_eq!(read_exact_within(&mut master_b, a_payload.len()), a_payload);

        let b_payload = b"reply from B\r\n".to_vec();
        master_b.write_all(&b_payload).unwrap();
        assert_eq!(read_exact_within(&mut master_a, b_payload.len()), b_payload);

        // Counters move right after the write that the peer may already have read.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut status = manager.status("LINK").unwrap();
        while status.bytes_b_to_a < b_payload.len() as u64 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            status = manager.status("LINK").unwrap();
        }
        assert_eq!(status.bytes_a_to_b, a_payload.len() as u64);
        assert_eq!(status.bytes_b_to_a, b_payload.len() as u64);

        // Enabling a running tunnel is a no-op (the opener would fail a second open).
        assert_eq!(manager.enable("LINK").unwrap().state, TunnelState::Running);

        let status = manager.disable("LINK").unwrap();
        assert_eq!(status.state, TunnelState::Off);
        // Off closed both slave ends: the write may fail (EPIPE/EIO), nothing may arrive.
        let _ = master_a.write_all(b"dropped");
        assert!(read_exact_within(&mut master_b, 1).is_empty());
    }

    #[test]
    fn open_failure_reports_failed_and_off_clears_it() {
        let (_master_a, slave_a) = TTYPort::pair().unwrap();
        let manager = TunnelManager::with_opener(
            &config(false),
            115_200,
            pty_opener(HashMap::from([("/fake/a".to_string(), slave_a)])),
        );
        assert!(manager.enabled_at_start().is_empty());
        let error = manager.enable("LINK").unwrap_err();
        assert!(error.contains("/fake/b"), "{error}");
        let status = manager.status("LINK").unwrap();
        assert_eq!(status.state, TunnelState::Failed);
        assert!(status.error.unwrap().contains("/fake/b"));
        assert_eq!(manager.disable("LINK").unwrap().state, TunnelState::Off);
    }

    #[test]
    fn unknown_tunnel_lists_choices() {
        let manager =
            TunnelManager::with_opener(&config(false), 115_200, pty_opener(HashMap::new()));
        let error = manager.enable("NOPE").unwrap_err();
        assert!(error.contains("LINK"), "{error}");
        let error = TunnelManager::default().status("NOPE").unwrap_err();
        assert!(error.contains("no tunnels are configured"), "{error}");
    }
}
