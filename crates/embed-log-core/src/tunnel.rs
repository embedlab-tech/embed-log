//! Serial tunnels: join two serial ports byte for byte.
//!
//! Every byte received on port A is written to port B and every byte received
//! on port B is written to port A (A RX -> B TX, B RX -> A TX). A tunnel opens
//! its ports only while it is on, so another program can own them while it is
//! off (e.g. a provisioning station talking to each board on its own, before
//! the boards are joined).
//!
//! A tunnel is a **route of the serial switch** (design section 4): the `tunnels:` section
//! desugars, through [`crate::config::AppConfig::serial_model`], into two physical ports `<N>.a`
//! and `<N>.b` opened on demand and a route `<N>`. [`TunnelManager`] is the old face of
//! `crate::serial::SerialSwitch`, not a second forwarder — it keeps no threads and no
//! descriptors — and answers `tunnel.status`, `tunnel.set` and `embed-log tunnel ...` from the
//! route and its two endpoints, so one tunnel, one route and one `serial.status` never disagree.
//!
//! A tunnel can be limited to one direction (`a-to-b` / `b-to-a`) at any time, without reopening
//! the ports; bytes from the blocked side are read and dropped (and counted by the endpoint that
//! read them), so they do not pile up in the port buffers.
//!
//! Ports are opened with the route and put away when it goes off. `TunnelManager::enable` opens
//! them synchronously: a device that is not there fails the call with the path in it, the route
//! goes back off and the tunnel reports `failed` until it is switched on or off again. An endpoint
//! that breaks while the tunnel runs is the switch's business (design 3.1): it reports
//! `reconnecting` with the error and reopens itself within a second, and the route stays on.
//!
//! The switch, and with it the tunnels, is Unix only (design section 8): the implementation here
//! is `tunnel/switch.rs`, and where there is no pseudo-terminal the same type keeps its shape and
//! answers every command with the reason (`tunnel/absent.rs`), so the server and the CLI build
//! and run everywhere.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::config::models::{TunnelConfig, TunnelDirection};

#[cfg(not(unix))]
mod absent;
#[cfg(unix)]
mod switch;

#[cfg(not(unix))]
pub use absent::TunnelManager;
#[cfg(unix)]
pub use switch::TunnelManager;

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
    pub direction: TunnelDirection,
    /// Bytes forwarded from A to B since the tunnel was last switched on.
    pub bytes_a_to_b: u64,
    /// Bytes forwarded from B to A since the tunnel was last switched on.
    pub bytes_b_to_a: u64,
    /// Bytes read from A and dropped because the direction blocks them (the counter of the port,
    /// so it counts over the whole run, not only since the tunnel came on).
    pub dropped_from_a: u64,
    /// Bytes read from B and dropped because the direction blocks them.
    pub dropped_from_b: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One tunnel: what the config says about it, and the names the switch knows its parts under.
///
/// The route is the tunnel and is named after it; its two ports are `<N>.a` and `<N>.b`, the way
/// [`crate::config::AppConfig::serial_model`] desugars them.
#[cfg_attr(not(unix), allow(dead_code))] // only the Unix manager can ask the switch about them
pub(crate) struct Tunnel {
    config: TunnelConfig,
    baud: u32,
    route: String,
    a_endpoint: String,
    b_endpoint: String,
}

impl Tunnel {
    fn new(name: &str, config: &TunnelConfig, default_baud: u32) -> Self {
        Self {
            config: config.clone(),
            baud: config.baud.unwrap_or(default_baud),
            route: name.to_string(),
            a_endpoint: format!("{name}.a"),
            b_endpoint: format!("{name}.b"),
        }
    }
}

/// The configured tunnels, as the manager on every platform holds them.
///
/// Switching them is the Unix manager's business; this is only the list, the names and the errors
/// about names, which the two platforms answer the same way.
pub(crate) struct Tunnels {
    items: BTreeMap<String, Tunnel>,
}

impl Tunnels {
    pub(crate) fn new(configs: &BTreeMap<String, TunnelConfig>, default_baud: u32) -> Self {
        Self {
            items: configs
                .iter()
                .map(|(name, config)| (name.clone(), Tunnel::new(name, config, default_baud)))
                .collect(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.items.keys().cloned().collect()
    }

    pub(crate) fn enabled_at_start(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|(_, tunnel)| tunnel.config.enabled)
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub(crate) fn get(&self, name: &str) -> Result<&Tunnel, String> {
        self.items.get(name).ok_or_else(|| {
            let choices = self.names().join(", ");
            if choices.is_empty() {
                format!("unknown tunnel {name:?}; no tunnels are configured")
            } else {
                format!("unknown tunnel {name:?}; configured tunnels: {choices}")
            }
        })
    }
}

impl Default for TunnelManager {
    fn default() -> Self {
        Self::new(&BTreeMap::new(), 115_200)
    }
}
