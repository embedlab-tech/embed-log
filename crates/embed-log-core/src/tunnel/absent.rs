//! Tunnels where there is no serial switch: Windows.
//!
//! A tunnel is a route of the switch (see [`crate::tunnel`]), and the switch needs a
//! pseudo-terminal, which has no Windows equivalent (design section 8). The manager keeps the
//! config and the same public shape here — the server, the control API and the CLI are one binary
//! for every platform — and every command that would touch a port answers with why it cannot.

use std::collections::BTreeMap;

use tracing::debug;

use crate::config::models::{TunnelConfig, TunnelDirection};

use super::{TunnelStatus, Tunnels};

/// Why no tunnel can be switched here. Names the thing to run this on instead of a port to blame.
const UNIX_ONLY: &str = "serial tunnels are routes of the serial switch, which is Unix only: a \
                        pseudo-terminal has no Windows equivalent";

/// Owns the configured tunnels and switches none of them: see the module documentation.
pub struct TunnelManager {
    tunnels: Tunnels,
}

impl TunnelManager {
    /// Read the `tunnels:` section; there is no switch to build.
    pub fn new(configs: &BTreeMap<String, TunnelConfig>, default_baud: u32) -> Self {
        Self {
            tunnels: Tunnels::new(configs, default_baud),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tunnels.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        self.tunnels.names()
    }

    /// Names of the tunnels configured with `enabled: true`; nothing is enabled at start here.
    pub fn enabled_at_start(&self) -> Vec<String> {
        self.tunnels.enabled_at_start()
    }

    pub fn status(&self, name: &str) -> Result<TunnelStatus, String> {
        // A name that is not configured says so here too, the way it does on Unix.
        self.tunnels.get(name)?;
        Err(UNIX_ONLY.to_string())
    }

    pub fn status_all(&self) -> Vec<TunnelStatus> {
        Vec::new()
    }

    pub fn enable(&self, name: &str) -> Result<TunnelStatus, String> {
        self.tunnels.get(name)?;
        Err(UNIX_ONLY.to_string())
    }

    pub fn set_direction(
        &self,
        name: &str,
        _direction: TunnelDirection,
    ) -> Result<TunnelStatus, String> {
        self.tunnels.get(name)?;
        Err(UNIX_ONLY.to_string())
    }

    pub fn disable(&self, name: &str) -> Result<TunnelStatus, String> {
        self.tunnels.get(name)?;
        Err(UNIX_ONLY.to_string())
    }

    /// Nothing is on, so there is nothing to switch off.
    pub fn disable_all(&self) {
        if !self.tunnels.is_empty() {
            debug!("[tunnel] {UNIX_ONLY}");
        }
    }
}
