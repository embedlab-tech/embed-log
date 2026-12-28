//! The tunnels of a Unix machine: routes of the [`SerialSwitch`].
//!
//! The module documentation of [`crate::tunnel`] explains the model; this is the implementation
//! that has a switch to talk to.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use tracing::{debug, info, warn};

use crate::config::models::{AppConfig, SerialConfig, TunnelConfig, TunnelDirection};
use crate::serial::{
    default_opener, EndpointState, EndpointStatus, PortOpener, SerialError, SerialSwitch,
};

use super::{Tunnel, TunnelState, TunnelStatus, Tunnels};

/// How a "port" is opened: the unit tests hand out the slave ends of PTY pairs by fake path.
type OpenPort = PortOpener;

/// Owns the configured tunnels and switches them on and off.
///
/// Build it with [`TunnelManager::new`] (its own switch) or [`TunnelManager::with_switch`] (the
/// switch of the runtime, so a tunnel is a route of the switch `serial.status` shows). Every
/// tunnel is off until someone enables it.
pub struct TunnelManager {
    tunnels: Tunnels,
    /// The switch the tunnel routes live on, or why it could not be started (only possible for a
    /// model the config loader would have refused); every command then reports the reason.
    switch: Result<Arc<SerialSwitch>, String>,
    /// Error of the last failed `on` per tunnel, cleared by the next switch. A port that broke
    /// while the tunnel ran is not in here: the endpoint reports that, and reopens itself.
    open_errors: Mutex<BTreeMap<String, String>>,
}

impl TunnelManager {
    /// Build the manager from the config, with the switch its routes need; every tunnel starts off.
    pub fn new(configs: &BTreeMap<String, TunnelConfig>, default_baud: u32) -> Self {
        Self::with_opener(configs, default_baud, default_opener())
    }

    /// Build the manager over a switch the caller already has (the runtime, so `tunnel.*` and
    /// `serial.status` talk about the same routes).
    ///
    /// The switch has to be started from [`AppConfig::serial_model`], which is what puts a route
    /// `<N>` and the ports `<N>.a` / `<N>.b` of every tunnel on it. Unlike a manager that owns its
    /// switch — which leaves every tunnel off until [`TunnelManager::enable`], because the runtime
    /// switches on the ones of [`TunnelManager::enabled_at_start`] — this one leaves the decision
    /// to the config, the way the other routes of the switch are decided.
    pub fn with_switch(
        configs: &BTreeMap<String, TunnelConfig>,
        default_baud: u32,
        switch: Arc<SerialSwitch>,
    ) -> Self {
        Self {
            tunnels: Tunnels::new(configs, default_baud),
            switch: Ok(switch),
            open_errors: Mutex::new(BTreeMap::new()),
        }
    }

    /// The manager with the way of opening a port replaced: the unit tests hand out pty pairs by
    /// fake path instead of touching a serial port of the machine.
    fn with_opener(
        configs: &BTreeMap<String, TunnelConfig>,
        default_baud: u32,
        open_port: Arc<OpenPort>,
    ) -> Self {
        let model = tunnel_model(configs);
        let switch = SerialSwitch::start_with_opener(&model, default_baud, open_port)
            .map(Arc::new)
            .map_err(|e| format!("cannot start the switch of the tunnels: {e:#}"));
        if let Err(e) = &switch {
            warn!("[tunnel] {e}");
        }
        Self {
            tunnels: Tunnels::new(configs, default_baud),
            switch,
            open_errors: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tunnels.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        self.tunnels.names()
    }

    /// Names of the tunnels configured with `enabled: true`.
    pub fn enabled_at_start(&self) -> Vec<String> {
        self.tunnels.enabled_at_start()
    }

    pub fn status(&self, name: &str) -> Result<TunnelStatus, String> {
        let tunnel = self.tunnels.get(name)?;
        let on = self.on_switch(tunnel)?;
        let open_error = lock(&self.open_errors).get(&tunnel.route).cloned();
        // A failed `on` sticks until the next switch, the way it did when the manager owned the
        // ports; trouble that arrives while the tunnel runs is what the endpoints report.
        let (state, error) = match (open_error, on.enabled) {
            (Some(error), _) => (TunnelState::Failed, Some(error)),
            (None, false) => (TunnelState::Off, None),
            (None, true) => match on.error {
                Some(error) => (TunnelState::Failed, Some(error)),
                None => (TunnelState::Running, None),
            },
        };
        Ok(TunnelStatus {
            name: name.to_string(),
            a: tunnel.config.a.clone(),
            b: tunnel.config.b.clone(),
            baud: tunnel.baud,
            state,
            direction: on.direction,
            bytes_a_to_b: on.bytes_a_to_b,
            bytes_b_to_a: on.bytes_b_to_a,
            dropped_from_a: on.dropped_from_a,
            dropped_from_b: on.dropped_from_b,
            error,
        })
    }

    pub fn status_all(&self) -> Vec<TunnelStatus> {
        self.tunnels
            .names()
            .into_iter()
            .filter_map(|name| self.status(&name).ok())
            .collect()
    }

    /// Switch a tunnel on: open both ports and let the switch forward. Blocking.
    ///
    /// A running tunnel is left as it is; a failed or half-open one is closed and reopened. The
    /// first open of the two on-demand ports happens here, in this thread, so a device that is not
    /// there is the caller's answer: the route goes back off and the error naming the path comes
    /// back as `Err` (and as `failed` in [`TunnelManager::status`]).
    pub fn enable(&self, name: &str) -> Result<TunnelStatus, String> {
        let tunnel = self.tunnels.get(name)?;
        let switch = self.switch_of()?;
        let on = self.on_switch(tunnel)?;
        if on.enabled && on.error.is_none() {
            // Carrying bytes already; opening the ports again would only fail.
            return self.status(name);
        }
        // Close what is left of a failed attempt before reopening, so no descriptor is kept from
        // the session that just failed (and the byte counters of the route start from zero).
        switch
            .route_set(&tunnel.route, Some(false), None)
            .map_err(text)?;
        switch
            .route_set(&tunnel.route, Some(true), None)
            .map_err(text)?;
        if let Err(e) = switch.open_route(&tunnel.route) {
            if let Err(off) = switch.route_set(&tunnel.route, Some(false), None) {
                warn!(
                    "[tunnel {name}] stayed on after a failed open: {}",
                    off.message
                );
            }
            warn!("[tunnel {name}] {e}");
            lock(&self.open_errors).insert(tunnel.route.clone(), e.clone());
            return Err(e);
        }
        lock(&self.open_errors).remove(&tunnel.route);
        let status = self.status(name)?;
        info!(
            "[tunnel {name}] on: {} <-> {} @ {}, direction {}",
            tunnel.config.a,
            tunnel.config.b,
            tunnel.baud,
            status.direction.as_str()
        );
        Ok(status)
    }

    /// Change which way a tunnel forwards. Takes effect at once on a running tunnel (no reopen)
    /// and is kept for the next `enable`: it is the direction of the route, not a copy.
    pub fn set_direction(
        &self,
        name: &str,
        direction: TunnelDirection,
    ) -> Result<TunnelStatus, String> {
        let tunnel = self.tunnels.get(name)?;
        self.switch_of()?
            .route_set(&tunnel.route, None, Some(direction))
            .map_err(text)?;
        info!("[tunnel {name}] direction {}", direction.as_str());
        self.status(name)
    }

    /// Switch a tunnel off: stop forwarding and close both ports. Blocking.
    pub fn disable(&self, name: &str) -> Result<TunnelStatus, String> {
        let tunnel = self.tunnels.get(name)?;
        let switch = self.switch_of()?;
        let was_on = self.on_switch(tunnel)?.enabled;
        switch
            .route_set(&tunnel.route, Some(false), None)
            .map_err(text)?;
        lock(&self.open_errors).remove(&tunnel.route);
        if was_on {
            info!("[tunnel {name}] off, ports closed");
        }
        self.status(name)
    }

    /// Switch every tunnel off (shutdown).
    pub fn disable_all(&self) {
        for name in self.tunnels.names() {
            if let Err(e) = self.disable(&name) {
                debug!("[tunnel {name}] could not be switched off: {e}");
            }
        }
    }

    fn switch_of(&self) -> Result<&SerialSwitch, String> {
        match &self.switch {
            Ok(switch) => Ok(switch),
            Err(e) => Err(e.clone()),
        }
    }

    /// What the switch says about one tunnel: its route and the two ports it is made of.
    fn on_switch(&self, tunnel: &Tunnel) -> Result<OnSwitch, String> {
        let switch = self.switch_of()?;
        let status = switch.status();
        let route = status
            .routes
            .iter()
            .find(|r| r.name == tunnel.route)
            .ok_or_else(|| format!("route {} is not on the switch", tunnel.route))?;
        let endpoint = |wanted: &str| -> Result<&EndpointStatus, String> {
            status
                .endpoints
                .iter()
                .find(|e| e.name == wanted)
                .ok_or_else(|| format!("endpoint {wanted} is not on the switch"))
        };
        let a = endpoint(&tunnel.a_endpoint)?;
        let b = endpoint(&tunnel.b_endpoint)?;
        // Trouble is what an endpoint that does not carry bytes says about itself; an open one that
        // still remembers an old failure has nothing to report.
        let error = [a, b]
            .into_iter()
            .filter(|e| e.state != EndpointState::Open)
            .map(|e| {
                e.error
                    .clone()
                    .unwrap_or_else(|| format!("{} is not open", e.name))
            })
            .next();
        Ok(OnSwitch {
            enabled: route.enabled,
            direction: route.direction,
            bytes_a_to_b: route.bytes_a_to_b,
            bytes_b_to_a: route.bytes_b_to_a,
            dropped_from_a: a.dropped_direction,
            dropped_from_b: b.dropped_direction,
            error,
        })
    }
}

/// The route and the ports of one tunnel, as the switch sees them.
struct OnSwitch {
    enabled: bool,
    direction: TunnelDirection,
    bytes_a_to_b: u64,
    bytes_b_to_a: u64,
    dropped_from_a: u64,
    dropped_from_b: u64,
    /// Why an endpoint is not carrying bytes right now.
    error: Option<String>,
}

/// The switch model of the `tunnels:` section: what [`AppConfig::serial_model`] makes of it, with
/// every route left off.
///
/// The desugaring is the config's own (ports `<N>.a`/`<N>.b` opened on demand, `sniff: off`, route
/// `<N>`), so the manager and `serial.status` describe the same thing. A manager that builds its
/// own switch starts with nothing on: a tunnel is off until [`TunnelManager::enable`] says
/// otherwise, which is what `tunnel.status` has always answered before the runtime enables the
/// tunnels of [`TunnelManager::enabled_at_start`].
fn tunnel_model(configs: &BTreeMap<String, TunnelConfig>) -> SerialConfig {
    let mut model = AppConfig {
        tunnels: configs.clone(),
        ..Default::default()
    }
    .serial_model();
    for route in model.routes.values_mut() {
        route.enabled = false;
    }
    model
}

/// A refused route command as the plain text the tunnel API answers with.
fn text(error: SerialError) -> String {
    error.message
}

/// Lock a mutex, ignoring poisoning: nothing here leaves data in a state a panic could break.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::serial::RouteStatus;
    use serialport::{SerialPort, TTYPort};
    use std::collections::HashMap;
    use std::io::{Read, Write};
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
                direction: TunnelDirection::Both,
            },
        )])
    }

    fn route_of(switch: &SerialSwitch, name: &str) -> RouteStatus {
        switch
            .status()
            .routes
            .into_iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("no route {name} on the switch"))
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
    fn direction_blocks_one_side_at_runtime_and_counts_drops() {
        let (mut master_a, slave_a) = TTYPort::pair().unwrap();
        let (mut master_b, slave_b) = TTYPort::pair().unwrap();
        let mut configs = config(false);
        configs.get_mut("LINK").unwrap().direction = TunnelDirection::AToB;
        let manager = TunnelManager::with_opener(
            &configs,
            115_200,
            pty_opener(HashMap::from([
                ("/fake/a".to_string(), slave_a),
                ("/fake/b".to_string(), slave_b),
            ])),
        );
        let status = manager.enable("LINK").unwrap();
        assert_eq!(status.direction, TunnelDirection::AToB);

        master_a.write_all(b"from A").unwrap();
        assert_eq!(read_exact_within(&mut master_b, 6), b"from A");
        master_b.write_all(b"blocked").unwrap();
        assert!(read_exact_within(&mut master_a, 1).is_empty());

        // Switch to the other way without reopening.
        let status = manager
            .set_direction("LINK", TunnelDirection::BToA)
            .unwrap();
        assert_eq!(status.state, TunnelState::Running);
        assert_eq!(status.direction, TunnelDirection::BToA);
        master_b.write_all(b"from B").unwrap();
        assert_eq!(read_exact_within(&mut master_a, 6), b"from B");
        master_a.write_all(b"dropped!").unwrap();
        assert!(read_exact_within(&mut master_b, 1).is_empty());

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut status = manager.status("LINK").unwrap();
        while status.dropped_from_a < 8 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            status = manager.status("LINK").unwrap();
        }
        assert_eq!(status.bytes_a_to_b, 6);
        assert_eq!(status.bytes_b_to_a, 6);
        assert_eq!(status.dropped_from_b, 7);
        assert_eq!(status.dropped_from_a, 8);
        manager.disable("LINK").unwrap();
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

    /// The other half of a failed `on`: the route the call turned on goes back
    /// off, so a tunnel that could not open its devices keeps none of them.
    #[test]
    fn a_failed_enable_leaves_the_route_off_and_holds_no_device() {
        let (_master_a, slave_a) = TTYPort::pair().unwrap();
        let configs = config(false);
        let switch = Arc::new(
            SerialSwitch::start_with_opener(
                &tunnel_model(&configs),
                115_200,
                pty_opener(HashMap::from([(String::from("/fake/a"), slave_a)])),
            )
            .expect("start the switch of the runtime"),
        );
        let manager = TunnelManager::with_switch(&configs, 115_200, Arc::clone(&switch));

        let error = manager.enable("LINK").unwrap_err();
        assert!(error.contains("/fake/b"), "{error} must name the device");

        let route = route_of(&switch, "LINK");
        assert!(
            !route.enabled,
            "the route the failed `on` turned on was left on: {route:?}"
        );
        let states: Vec<(String, EndpointState)> = switch
            .status()
            .endpoints
            .into_iter()
            .map(|e| (e.name, e.state))
            .collect();
        assert_eq!(
            states,
            vec![
                (String::from("LINK.a"), EndpointState::Closed),
                (String::from("LINK.b"), EndpointState::Closed),
            ],
            "a tunnel that failed to open still holds a device"
        );
        // What the person who typed `tunnel on` is told, until they switch it off or try again.
        assert_eq!(manager.status("LINK").unwrap().state, TunnelState::Failed);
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

    /// The contract of item 4.1: the runtime starts one switch and the tunnels are routes of it,
    /// so `tunnel.*` and `serial.status` never disagree about the same wire.
    #[test]
    fn a_tunnel_is_a_route_of_the_switch_it_was_given() {
        let (mut master_a, slave_a) = TTYPort::pair().unwrap();
        let (mut master_b, slave_b) = TTYPort::pair().unwrap();
        let configs = config(false);
        let switch = Arc::new(
            SerialSwitch::start_with_opener(
                &tunnel_model(&configs),
                115_200,
                pty_opener(HashMap::from([
                    ("/fake/a".to_string(), slave_a),
                    ("/fake/b".to_string(), slave_b),
                ])),
            )
            .expect("start the switch of the runtime"),
        );
        let manager = TunnelManager::with_switch(&configs, 115_200, Arc::clone(&switch));

        assert_eq!(manager.status("LINK").unwrap().state, TunnelState::Off);
        assert!(
            !route_of(&switch, "LINK").enabled,
            "a tunnel is off until someone enables it"
        );

        let status = manager.enable("LINK").unwrap();
        assert_eq!(status.state, TunnelState::Running);
        let route = route_of(&switch, "LINK");
        assert!(route.enabled, "the tunnel came on as a route of the switch");
        assert_eq!((route.a.as_str(), route.b.as_str()), ("LINK.a", "LINK.b"));

        master_a.write_all(b"shared").unwrap();
        assert_eq!(read_exact_within(&mut master_b, 6), b"shared");
        assert_eq!(manager.status("LINK").unwrap().bytes_a_to_b, 6);
        let endpoints: Vec<(String, EndpointState)> = switch
            .status()
            .endpoints
            .into_iter()
            .map(|e| (e.name, e.state))
            .collect();
        assert_eq!(
            endpoints,
            vec![
                ("LINK.a".to_string(), EndpointState::Open),
                ("LINK.b".to_string(), EndpointState::Open),
            ],
            "the ports of the tunnel are the switch's endpoints"
        );

        // Switched from the other side (the way `route off` will do it), the tunnel says off too.
        switch.route_set("LINK", Some(false), None).unwrap();
        assert_eq!(manager.status("LINK").unwrap().state, TunnelState::Off);
        assert_eq!(
            switch
                .status()
                .endpoints
                .iter()
                .map(|e| e.state)
                .collect::<Vec<_>>(),
            vec![EndpointState::Closed, EndpointState::Closed],
            "an off tunnel holds no device"
        );
    }
}
