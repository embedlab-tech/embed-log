//! The switchboard: routes between the endpoints, their counters and the taps for the sniffer.
//!
//! Design: `docs/design/serial-switch.md` sections 3, 3.3 and 5.
//!
//! [`SerialSwitch::start`] creates every endpoint of the config (a physical port that is missing is
//! fine, a virtual port that cannot be published is not), starts one reader thread per endpoint for
//! the whole run and switches on the routes the config says are on. A reader thread hands each chunk
//! it reads to the peer of the route that is on; bytes of an endpoint in no route that is on are
//! dropped and counted (`dropped_unrouted`), bytes the route's direction blocks are counted
//! (`dropped_direction`), and a chunk a write cannot deliver is dropped and counted
//! (`write_errors`) while the route stays on.
//!
//! # Where the data path and a route change meet
//!
//! A route change must be visible in full the moment it returns: after `route switch LINK` no byte
//! may still go to the station. So a chunk is decided *and* written while holding the forward lock
//! of the endpoint it is written to ([`Core::forward`]), and a change holds the forward locks of the
//! endpoints of every route it touches ([`Core::change`], [`Core::switch`]) — so it waits for the
//! writes already in flight and nobody can decide on stale state afterwards.
//!
//! Lock order, which is why this cannot deadlock:
//!
//! * a route change takes the change lock, then forward locks in endpoint order;
//! * a reader thread ever holds one forward lock and never waits for a second one;
//! * publishing a tap takes the subscriber list while holding a forward lock, and nothing takes a
//!   forward lock while holding the subscriber list.
//!
//! # Taps
//!
//! [`SerialSwitch::subscribe_taps`] hands out a bounded queue ([`TAP_QUEUE_CHUNKS`] chunks) per
//! subscriber. Reader threads push with `try_send`, so a sniffer that stops consuming costs that
//! port a counted drop (`sniff_dropped`) and never stalls the bytes of the bench. Only physical
//! ports are tapped: a virtual port's bytes belong to the route, not to a device.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};
use chrono::{DateTime, Local};
use serde::Serialize;
use tracing::{debug, info, warn};

use crate::config::models::{SerialConfig, TunnelDirection};

use super::endpoint::{Endpoint, EndpointStatus, PortOpener};

/// Error code of a route that cannot be switched on because an endpoint is in another route.
pub const ENDPOINT_BUSY: &str = "ENDPOINT_BUSY";
/// Error code of a route name the config does not have.
pub const UNKNOWN_ROUTE: &str = "UNKNOWN_ROUTE";
/// Error code of a request that asks for no change at all.
pub const BAD_REQUEST: &str = "BAD_REQUEST";

/// Blocking read timeout of a reader thread (design 3.3).
const READ_TIMEOUT: Duration = Duration::from_millis(100);
/// Chunks one tap subscriber's queue holds before chunks start being dropped (design Q3).
const TAP_QUEUE_CHUNKS: usize = 1024;
/// How often a reader may re-decide when route changes keep taking the destination from under it.
const REDECIDE_LIMIT: u32 = 1_000;
/// Pause between two re-decisions: it lets the route change that beat us finish, so the loop
/// converges instead of losing the lock again and again.
const REDECIDE_PAUSE: Duration = Duration::from_millis(1);

/// What went wrong with a route command; `Display` is `"<CODE>: <message>"`.
#[derive(Debug)]
pub struct SerialError {
    /// One of [`ENDPOINT_BUSY`], [`UNKNOWN_ROUTE`], [`BAD_REQUEST`].
    pub code: &'static str,
    /// What the caller should fix; names the route, the endpoint or the other route.
    pub message: String,
}

impl SerialError {
    /// An error with one of the three codes and the message that names what the caller must fix.
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for SerialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for SerialError {}

/// Which way a tapped chunk moved, seen from the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapDirection {
    /// The device sent it and embed-log read it.
    Rx,
    /// embed-log wrote it to the device.
    Tx,
}

/// One chunk of a physical port's traffic, for the sniffer (design 3.4).
#[derive(Debug, Clone)]
pub struct Tap {
    /// Name of the physical port.
    pub port: String,
    /// Which way the bytes moved.
    pub direction: TapDirection,
    /// When embed-log read or wrote the chunk, on the session's clock.
    pub at: DateTime<Local>,
    /// The bytes, exactly as they moved.
    pub data: Vec<u8>,
}

/// One route as `serial.status` shows it (design section 5).
#[derive(Debug, Clone, Serialize)]
pub struct RouteStatus {
    pub name: String,
    pub a: String,
    pub b: String,
    pub enabled: bool,
    pub direction: TunnelDirection,
    /// Bytes forwarded A -> B since the route was switched on.
    pub bytes_a_to_b: u64,
    /// Bytes forwarded B -> A since the route was switched on.
    pub bytes_b_to_a: u64,
}

/// The whole switch as `serial.status` shows it: `{"endpoints": [...], "routes": [...]}`.
#[derive(Debug, Clone, Serialize)]
pub struct SerialStatus {
    pub endpoints: Vec<EndpointStatus>,
    pub routes: Vec<RouteStatus>,
}

fn direction_code(direction: TunnelDirection) -> u8 {
    match direction {
        TunnelDirection::Both => 0,
        TunnelDirection::AToB => 1,
        TunnelDirection::BToA => 2,
    }
}

fn direction_from_code(code: u8) -> TunnelDirection {
    match code {
        1 => TunnelDirection::AToB,
        2 => TunnelDirection::BToA,
        _ => TunnelDirection::Both,
    }
}

/// One route: two endpoints of [`Core::endpoints`], a direction and a switch.
struct Route {
    name: String,
    a: String,
    b: String,
    a_index: usize,
    b_index: usize,
    /// Whether the route is on. Only ever changed while the forward locks of `a` and `b` are held.
    enabled: AtomicBool,
    direction: AtomicU8,
    bytes_a_to_b: AtomicU64,
    bytes_b_to_a: AtomicU64,
}

impl Route {
    fn direction(&self) -> TunnelDirection {
        direction_from_code(self.direction.load(Ordering::SeqCst))
    }

    fn status(&self) -> RouteStatus {
        RouteStatus {
            name: self.name.clone(),
            a: self.a.clone(),
            b: self.b.clone(),
            enabled: self.enabled.load(Ordering::SeqCst),
            direction: self.direction(),
            bytes_a_to_b: self.bytes_a_to_b.load(Ordering::Relaxed),
            bytes_b_to_a: self.bytes_b_to_a.load(Ordering::Relaxed),
        }
    }

    /// The endpoint bytes read here would be written to.
    fn peer_of(&self, from: usize) -> usize {
        if self.a_index == from {
            self.b_index
        } else {
            self.a_index
        }
    }

    fn touches(&self, endpoint: usize) -> bool {
        self.a_index == endpoint || self.b_index == endpoint
    }
}

/// Everything the reader threads and the route commands share.
struct Core {
    /// Endpoints in the order `serial.status` lists them (ports, then virtual ports, by name).
    endpoints: Vec<Arc<Endpoint>>,
    /// Whether the traffic of an endpoint is tapped: physical ports only.
    tapped: Vec<bool>,
    routes: Vec<Route>,
    /// The route each endpoint currently belongs to: `0` for none, otherwise the route index + 1.
    /// Written only while that route's endpoints are forward-locked.
    route_of: Vec<AtomicUsize>,
    /// One lock per endpoint, held by whoever writes to it; a route change takes the locks of the
    /// endpoints of every route it touches before flipping state (see the module documentation).
    forward: Vec<Mutex<()>>,
    /// Change lock: one route command at a time, so the set of routes a change has to wait for is
    /// stable while it takes the forward locks.
    change: Mutex<()>,
    /// One bounded queue per subscriber (design 3.3).
    taps: Mutex<Vec<SyncSender<Tap>>>,
    /// Set by [`SerialSwitch::stop`]; every reader thread leaves on it.
    stopped: AtomicBool,
}

impl Core {
    /// Route an endpoint is in right now, if any.
    fn route_index_of(&self, endpoint: usize) -> Option<usize> {
        match self.route_of[endpoint].load(Ordering::SeqCst) {
            0 => None,
            with_one => Some(with_one - 1),
        }
    }

    /// Lock the forward side of `endpoints`, lowest index first, so two changes cannot wait for
    /// each other's locks.
    fn lock_forward(&self, endpoints: &[usize]) -> Vec<MutexGuard<'_, ()>> {
        endpoints
            .iter()
            .copied()
            .map(|endpoint| lock(&self.forward[endpoint]))
            .collect()
    }

    /// Endpoints a change of `route` has to hold: its own plus those of every route that is on and
    /// shares an endpoint with it, so the change also sees the writes of the routes it displaces.
    /// Call it with the change lock held.
    fn endpoints_to_hold(&self, route: usize) -> Vec<usize> {
        let mut endpoints = vec![self.routes[route].a_index, self.routes[route].b_index];
        for other in self.overlapping_on_routes(route) {
            endpoints.push(self.routes[other].a_index);
            endpoints.push(self.routes[other].b_index);
        }
        endpoints.sort_unstable();
        endpoints.dedup();
        endpoints
    }

    /// Indices of the routes that are on, share an endpoint with `route` and are not `route`.
    fn overlapping_on_routes(&self, route: usize) -> Vec<usize> {
        let target = &self.routes[route];
        self.routes
            .iter()
            .enumerate()
            .filter(|(index, other)| {
                *index != route
                    && other.enabled.load(Ordering::SeqCst)
                    && (target.touches(other.a_index) || target.touches(other.b_index))
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// A route that is on and already holds an endpoint of `route`: the reason it cannot come on.
    /// `None` when `route` is on already (switching on a route that is on is not an error) and when
    /// nothing stands in its way.
    fn conflict(&self, route: usize) -> Option<&Route> {
        if self.routes[route].enabled.load(Ordering::SeqCst) {
            return None;
        }
        self.overlapping_on_routes(route)
            .first()
            .map(|index| &self.routes[*index])
    }

    fn busy_error(&self, route: &Route, busy: &Route) -> SerialError {
        // Name both the endpoint and the route that holds it, as the design asks.
        let shared = if busy.touches(route.a_index) {
            route.a.as_str()
        } else {
            route.b.as_str()
        };
        SerialError::new(
            ENDPOINT_BUSY,
            format!(
                "route {} cannot switch on: {shared} is in route {}",
                route.name, busy.name
            ),
        )
    }

    /// Switch a route on, counting from zero. The forward locks of its endpoints must be held.
    ///
    /// `displace` is what `route switch` passes: the routes in the way were worked out by the
    /// caller and go off right after this returns, so an endpoint that is still claimed by one of
    /// them is not a reason to refuse the route.
    fn come_on_locked(&self, route: usize, displace: bool) -> Result<(), SerialError> {
        let route_ = &self.routes[route];
        if route_.enabled.load(Ordering::SeqCst) {
            return Ok(());
        }
        if !displace {
            if let Some(busy) = self.conflict(route) {
                return Err(self.busy_error(route_, busy));
            }
        }
        // Byte counters of a route start again every time it is switched on (design 3.3).
        route_.bytes_a_to_b.store(0, Ordering::Relaxed);
        route_.bytes_b_to_a.store(0, Ordering::Relaxed);
        // The slots go in before the switch: a reader that sees the route sees it on, because the
        // change still holds the forward locks a reader needs.
        self.route_of[route_.a_index].store(route + 1, Ordering::SeqCst);
        self.route_of[route_.b_index].store(route + 1, Ordering::SeqCst);
        route_.enabled.store(true, Ordering::SeqCst);
        // The ports of a tunnel come with the route that uses them (design section 4); a port
        // embed-log owns for the whole run ignores this.
        self.endpoints[route_.a_index].want_open();
        self.endpoints[route_.b_index].want_open();
        info!(
            "[serial route {}] on: {} <-> {}, direction {}",
            route_.name,
            route_.a,
            route_.b,
            route_.direction().as_str()
        );
        Ok(())
    }

    /// Switch a route off. The forward locks of its endpoints must be held.
    fn switch_off_locked(&self, route: usize) {
        let route_ = &self.routes[route];
        if !route_.enabled.load(Ordering::SeqCst) {
            return;
        }
        self.clear_slot(route_.a_index, route);
        self.clear_slot(route_.b_index, route);
        route_.enabled.store(false, Ordering::SeqCst);
        self.put_away(route_.a_index);
        self.put_away(route_.b_index);
        info!("[serial route {}] off", route_.name);
    }

    /// Put the on-demand ports of an endpoint nobody needs away, so another program can own the
    /// device while no route that is on uses it (design section 4: a tunnel opens its ports only
    /// while it is on). A port embed-log owns for the whole run is left alone, and so is a port the
    /// route that displaced this one has already taken over.
    fn put_away(&self, endpoint: usize) {
        if self.route_index_of(endpoint).is_none() {
            self.endpoints[endpoint].release();
        }
    }

    fn clear_slot(&self, endpoint: usize, route: usize) {
        // Every writer of a slot holds the forward locks of that route's endpoints, so one writer
        // is active at a time here; a reader only ever loads.
        if self.route_of[endpoint].load(Ordering::SeqCst) == route + 1 {
            self.route_of[endpoint].store(0, Ordering::SeqCst);
        } else {
            // Normal on the switch path: the route that displaced this one already owns the
            // endpoint, and this one must not take the slot back.
            debug!(
                "[serial {}] keeps its slot: {} is gone but another route took it",
                self.endpoints[endpoint].name(),
                self.routes[route].name
            );
        }
    }

    /// Hand a chunk read from `from` to the peer of the route that is on (design 3.3).
    fn forward(&self, from: usize, chunk: &[u8]) {
        let bytes = chunk.len() as u64;
        let mut redecided = 0u32;
        loop {
            let Some(route) = self.route_index_of(from) else {
                // Design: an endpoint in no route that is on drops and counts.
                self.endpoints[from].note_dropped_unrouted(bytes);
                return;
            };
            let route_ = &self.routes[route];
            let from_a = route_.a_index == from;
            let peer = route_.peer_of(from);
            {
                // Deciding and writing under the peer's lock is what keeps a route change that has
                // already returned from seeing one more byte go to the old peer.
                let _guard = lock(&self.forward[peer]);
                if self.route_index_of(from) == Some(route) {
                    if route_.enabled.load(Ordering::SeqCst) {
                        if route_.direction().forwards(from_a) {
                            self.write_forwarded(route_, from, peer, from_a, chunk);
                        } else {
                            self.endpoints[from].note_dropped_direction(bytes);
                        }
                    } else {
                        // Defensive: only a change that holds this very lock leaves a slot filled
                        // for a route that is not on.
                        debug!(
                            "[serial {}] {} bytes dropped: route {} is not on yet",
                            self.endpoints[from].name(),
                            bytes,
                            route_.name
                        );
                        self.endpoints[from].note_dropped_unrouted(bytes);
                    }
                    return;
                }
            }
            // A route change took this endpoint elsewhere while we were getting here: decide again
            // for the route that is on now. The pause gives the change the lock, so a reader that
            // keeps losing the race still delivers its chunk instead of dropping it.
            redecided += 1;
            if redecided >= REDECIDE_LIMIT {
                debug!(
                    "[serial {}] {bytes} bytes dropped: the routes would not settle",
                    self.endpoints[from].name()
                );
                self.endpoints[from].note_dropped_unrouted(bytes);
                return;
            }
            std::thread::sleep(REDECIDE_PAUSE);
        }
    }

    /// Write one whole chunk to the peer of a route and account for it.
    fn write_forwarded(&self, route: &Route, from: usize, peer: usize, from_a: bool, chunk: &[u8]) {
        let bytes = chunk.len() as u64;
        let counter = if from_a {
            &route.bytes_a_to_b
        } else {
            &route.bytes_b_to_a
        };
        // Counted before the write, so whoever can see the bytes can see the counter too; taken
        // back when the write fails, so a dropped chunk is not counted as forwarded.
        counter.fetch_add(bytes, Ordering::Relaxed);
        let at = Local::now();
        if let Err(e) = self.endpoints[peer].write_all(chunk) {
            counter.fetch_sub(bytes, Ordering::Relaxed);
            // The chunk is gone, the endpoint reports the error and the route stays on (design 3.3).
            debug!(
                "[serial route {}] {} -> {} dropped {bytes} bytes: {e}",
                route.name,
                self.endpoints[from].name(),
                self.endpoints[peer].name()
            );
            return;
        }
        if self.tapped[peer] {
            self.publish_tap(peer, TapDirection::Tx, at, chunk);
        }
    }

    /// Push one chunk to every tap subscriber without ever blocking (design 3.3).
    fn publish_tap(&self, port: usize, direction: TapDirection, at: DateTime<Local>, data: &[u8]) {
        let mut subscribers = lock(&self.taps);
        if subscribers.is_empty() {
            return;
        }
        let tap = Tap {
            port: self.endpoints[port].name().to_string(),
            direction,
            at,
            data: data.to_vec(),
        };
        let mut dropped = false;
        let mut dead: Vec<usize> = Vec::new();
        for (position, sender) in subscribers.iter().enumerate() {
            match sender.try_send(tap.clone()) {
                Ok(()) => {}
                Err(std::sync::mpsc::TrySendError::Full(_)) => dropped = true,
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => dead.push(position),
            }
        }
        if dropped {
            self.endpoints[port].note_sniff_dropped(1);
        }
        // A subscriber that went away is dropped from the list (back to front, so the positions of
        // the others stay valid).
        for position in dead.into_iter().rev() {
            subscribers.remove(position);
        }
    }
}

/// The switch: every endpoint of the config, its reader thread and the routes between them.
///
/// Build it with [`SerialSwitch::start`], switch routes with [`SerialSwitch::route_set`] and
/// [`SerialSwitch::route_switch`], watch it with [`SerialSwitch::status`] and shut it down with
/// [`SerialSwitch::stop`] (which `Drop` also does).
pub struct SerialSwitch {
    core: Arc<Core>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl SerialSwitch {
    /// Create every endpoint of the config and start the switch.
    ///
    /// A physical port that is missing is not an error (its endpoint reopens itself, design 3.1); a
    /// virtual port that cannot be published is, and the error names the path. Routes with
    /// `enabled: true` are on when the call returns; one that cannot come on because an endpoint is
    /// already claimed by another route that is on is left off and reported in the log (the config
    /// loader rejects such a config, so it only happens for a model built by hand).
    ///
    /// A port with `on_demand` (what a `tunnels:` entry desugars to) is `closed` here and opens with
    /// the first route that uses it; `route_set` asks for it and the endpoint's own thread does the
    /// opening, so a route can come on before the device is there.
    pub fn start(cfg: &SerialConfig, default_baud: u32) -> anyhow::Result<SerialSwitch> {
        Self::start_with_opener(cfg, default_baud, crate::serial::default_opener())
    }

    /// [`Self::start`] with the way of opening a device replaced: the unit tests in
    /// `tunnel/switch.rs` hand out the slave ends of pty pairs by fake path instead of touching a
    /// serial port of the machine.
    pub(crate) fn start_with_opener(
        cfg: &SerialConfig,
        default_baud: u32,
        opener: Arc<PortOpener>,
    ) -> anyhow::Result<SerialSwitch> {
        let mut endpoints: Vec<Arc<Endpoint>> = Vec::new();
        let mut tapped: Vec<bool> = Vec::new();
        let mut by_name: BTreeMap<String, usize> = BTreeMap::new();

        for (name, port) in &cfg.ports {
            let baud = port.baud.unwrap_or(default_baud);
            let endpoint = if port.on_demand {
                Endpoint::physical_on_demand(name, &port.path, baud, Arc::clone(&opener))
            } else {
                Endpoint::physical_with_opener(name, &port.path, baud, Arc::clone(&opener))
            };
            let held = if port.on_demand {
                "only while its route is on"
            } else {
                "for the whole run"
            };
            info!("[serial] port {name} = {} @ {baud} ({held})", port.path);
            claim(&mut by_name, name, "serial.ports", endpoints.len())?;
            endpoints.push(Arc::new(endpoint));
            tapped.push(true);
        }
        for (name, virtual_port) in &cfg.virtual_ports {
            let link = Path::new(&virtual_port.link);
            let endpoint = Endpoint::virtual_pty(name, link)
                .with_context(|| format!("cannot create the virtual port {name}"))?;
            claim(&mut by_name, name, "serial.virtual", endpoints.len())?;
            endpoints.push(Arc::new(endpoint));
            tapped.push(false);
        }

        let mut routes: Vec<Route> = Vec::new();
        for (name, config) in &cfg.routes {
            let resolve = |side: &str, endpoint: &str| -> anyhow::Result<usize> {
                by_name.get(endpoint).copied().ok_or_else(|| {
                    anyhow!("serial.routes.{name}.{side}: unknown endpoint {endpoint}")
                })
            };
            let a = resolve("a", &config.a)?;
            let b = resolve("b", &config.b)?;
            if a == b {
                bail!(
                    "serial.routes.{name}.b: a route joins two different endpoints, both are {}",
                    config.a
                );
            }
            routes.push(Route {
                name: name.clone(),
                a: config.a.clone(),
                b: config.b.clone(),
                a_index: a,
                b_index: b,
                enabled: AtomicBool::new(false),
                direction: AtomicU8::new(direction_code(config.direction)),
                bytes_a_to_b: AtomicU64::new(0),
                bytes_b_to_a: AtomicU64::new(0),
            });
        }

        // One row per endpoint in both tables: the route it belongs to and its forward lock.
        let endpoint_count = endpoints.len();
        let core = Arc::new(Core {
            endpoints,
            tapped,
            routes,
            route_of: (0..endpoint_count).map(|_| AtomicUsize::new(0)).collect(),
            forward: (0..endpoint_count).map(|_| Mutex::new(())).collect(),
            change: Mutex::new(()),
            taps: Mutex::new(Vec::new()),
            stopped: AtomicBool::new(false),
        });

        let switch = SerialSwitch {
            core,
            threads: Mutex::new(Vec::new()),
        };

        // Routes the config says are on, before the readers start moving bytes. `routes` was built
        // from the same BTreeMap, in the same order, so the indices line up.
        for (index, config) in cfg.routes.values().enumerate() {
            if !config.enabled {
                continue;
            }
            if let Err(e) = switch.core.change(index, Some(true), None) {
                warn!(
                    "[serial] leaving route {} off: {e}",
                    switch.core.routes[index].name
                );
            }
        }

        if let Err(e) = switch.start_readers() {
            switch.stop();
            return Err(e);
        }
        Ok(switch)
    }

    /// One reader thread per endpoint, for the whole run (design 3.3).
    fn start_readers(&self) -> anyhow::Result<()> {
        let mut threads = lock(&self.threads);
        for index in 0..self.core.endpoints.len() {
            let core = Arc::clone(&self.core);
            let name = self.core.endpoints[index].name().to_string();
            let handle = std::thread::Builder::new()
                .name(format!("serial-{name}-read"))
                .spawn(move || reader_loop(core, index))
                .map_err(|e| anyhow!("cannot start the reader thread of {name}: {e}"))?;
            threads.push(handle);
        }
        Ok(())
    }

    /// Switch a route on or off and/or set its direction.
    ///
    /// Switching on a route that shares an endpoint with a route that is on fails with
    /// [`ENDPOINT_BUSY`] naming that route and changes nothing at all - the direction such a
    /// command carried is not kept either; switching on a route that is already on is not an error
    /// and does not restart its byte counters. A direction change takes effect at once, on a route
    /// that is on as well as on one that is off (it is kept for the next time it comes on).
    pub fn route_set(
        &self,
        route: &str,
        enabled: Option<bool>,
        direction: Option<TunnelDirection>,
    ) -> Result<SerialStatus, SerialError> {
        let index = self.core.index_of(route)?;
        if enabled.is_none() && direction.is_none() {
            return Err(SerialError::new(
                BAD_REQUEST,
                format!("route {route} needs enabled or direction (or both)"),
            ));
        }
        self.core.change(index, enabled, direction)?;
        Ok(self.status())
    }

    /// Turn the routes that conflict with this one off and this one on, in one step.
    ///
    /// The routes in the way go off and this one comes on while one change lock plus the forward
    /// locks of every endpoint either route touches are held, so no byte reaches a displaced peer
    /// after this returns and the displaced routes are not restored later. Never fails because of
    /// a conflict; an unknown name is [`UNKNOWN_ROUTE`].
    pub fn route_switch(&self, route: &str) -> Result<SerialStatus, SerialError> {
        let index = self.core.index_of(route)?;
        self.core.switch_to(index)?;
        Ok(self.status())
    }

    /// Open the on-demand ports of a route here, in the caller's thread, and report the first
    /// failure by naming the path that could not be opened.
    ///
    /// [`Self::route_set`] only *wants* the ports of an on-demand route: the endpoint's own thread
    /// does the opening and keeps the 1 s retry policy, which is what a route of the bench wants
    /// (a port that is unplugged must not stop the others). A tunnel asks for more — it says
    /// `failed` to the person who switched it on, in the same call — so it calls this right after
    /// the route came on. `Ok(())` means both ports are open; a route whose ports embed-log owns
    /// for the whole run answers `Ok(())` without opening anything, because they are open already
    /// or are reopening themselves.
    ///
    /// Holds the same locks a route change holds, so the route cannot be switched off (and its
    /// ports put away) under this call.
    pub(crate) fn open_route(&self, route: &str) -> Result<(), String> {
        let core = &self.core;
        let index = core.index_of(route).map_err(|e| e.message)?;
        let _change = lock(&core.change);
        let held = core.endpoints_to_hold(index);
        let _forward = core.lock_forward(&held);
        if !core.routes[index].enabled.load(Ordering::SeqCst) {
            return Err(format!("route {route} is not on"));
        }
        for endpoint in [core.routes[index].a_index, core.routes[index].b_index] {
            core.endpoints[endpoint].open_now()?;
        }
        Ok(())
    }

    /// The switch as `serial.status` answers it: `{"endpoints": [...], "routes": [...]}`.
    pub fn status(&self) -> SerialStatus {
        SerialStatus {
            endpoints: self.core.endpoints.iter().map(|e| e.status()).collect(),
            routes: self.core.routes.iter().map(|r| r.status()).collect(),
        }
    }

    /// A queue of everything the physical ports read and write, for the sniffer (item 5.2).
    ///
    /// Each subscriber gets its own bounded queue; a chunk no queue can take is counted in the
    /// port's `sniff_dropped` and the data path carries on.
    pub fn subscribe_taps(&self) -> Receiver<Tap> {
        let (sender, receiver) = sync_channel(TAP_QUEUE_CHUNKS);
        lock(&self.core.taps).push(sender);
        receiver
    }

    /// Stop the reader threads, close every endpoint (state `closed`, symlinks removed).
    ///
    /// Idempotent; `Drop` calls it too.
    pub fn stop(&self) {
        self.core.stopped.store(true, Ordering::SeqCst);
        // Closing first is what wakes a reader that waits on a descriptor.
        for endpoint in &self.core.endpoints {
            endpoint.close();
        }
        let handles = std::mem::take(&mut *lock(&self.threads));
        for handle in handles {
            if handle.join().is_err() {
                warn!("[serial] a reader thread panicked");
            }
        }
    }
}

impl std::fmt::Debug for SerialSwitch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SerialSwitch")
            .field("endpoints", &self.core.endpoints)
            .field(
                "routes",
                &self
                    .core
                    .routes
                    .iter()
                    .map(|r| {
                        (
                            r.name.as_str(),
                            r.enabled.load(Ordering::Relaxed),
                            r.direction(),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
            .field("stopped", &self.core.stopped.load(Ordering::Relaxed))
            .finish()
    }
}

impl Drop for SerialSwitch {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Core {
    fn index_of(&self, route: &str) -> Result<usize, SerialError> {
        self.routes
            .iter()
            .position(|r| r.name == route)
            .ok_or_else(|| {
                let choices: Vec<&str> = self.routes.iter().map(|r| r.name.as_str()).collect();
                SerialError::new(
                    UNKNOWN_ROUTE,
                    if choices.is_empty() {
                        format!("unknown route {route:?}; no routes are configured")
                    } else {
                        format!(
                            "unknown route {route:?}; configured routes: {}",
                            choices.join(", ")
                        )
                    },
                )
            })
    }

    /// Apply an enable/disable and/or a direction change atomically.
    fn change(
        &self,
        route: usize,
        enabled: Option<bool>,
        direction: Option<TunnelDirection>,
    ) -> Result<(), SerialError> {
        let _change = lock(&self.change);
        let held = self.endpoints_to_hold(route);
        let _forward = self.lock_forward(&held);
        if enabled == Some(true) {
            // Refuse before anything is applied, so a command that ends in `ENDPOINT_BUSY` leaves
            // the switch exactly as it was - not even its direction is kept.
            if let Some(busy) = self.conflict(route) {
                return Err(self.busy_error(&self.routes[route], busy));
            }
        }
        if let Some(direction) = direction {
            self.routes[route]
                .direction
                .store(direction_code(direction), Ordering::SeqCst);
        }
        match enabled {
            None => {}
            Some(true) => self.come_on_locked(route, false)?,
            Some(false) => self.switch_off_locked(route),
        }
        Ok(())
    }

    /// Displace the routes that are on and share an endpoint, then come on ourselves.
    ///
    /// The new route goes on *before* the others go off, so an endpoint the two share is never in
    /// no route at all: a reader that looks at its slot during the switch sees one route or the
    /// other, never nothing. The locks it holds cover every write either route could make.
    fn switch_to(&self, route: usize) -> Result<(), SerialError> {
        let _change = lock(&self.change);
        let held = self.endpoints_to_hold(route);
        let _forward = self.lock_forward(&held);
        let displaced = self.overlapping_on_routes(route);
        self.come_on_locked(route, true)?;
        for other in displaced {
            self.switch_off_locked(other);
        }
        Ok(())
    }
}

/// One reader thread of one endpoint (design 3.3).
fn reader_loop(core: Arc<Core>, index: usize) {
    let endpoint = Arc::clone(&core.endpoints[index]);
    let name = endpoint.name().to_string();
    debug!("[serial {name}] reader started");
    while !core.stopped.load(Ordering::SeqCst) {
        let started = Instant::now();
        let mut idle = true;
        match endpoint.read_chunk(READ_TIMEOUT) {
            Ok(chunk) if !chunk.is_empty() => {
                idle = false;
                if core.tapped[index] {
                    // Sniff first and never block on it (design 3.3).
                    core.publish_tap(index, TapDirection::Rx, Local::now(), &chunk);
                }
                core.forward(index, &chunk);
            }
            Ok(_) => {}
            Err(e) => {
                // An endpoint is meant to report trouble in its status instead; either way the
                // reader keeps going, the route stays on and the endpoint fixes itself.
                debug!("[serial {name}] read failed: {e}");
            }
        }
        // A round that carried bytes goes straight back to reading. An idle one always costs the
        // full read timeout: a closed or broken endpoint answers at once, and spinning on it would
        // burn a core for nothing.
        if idle {
            let spent = started.elapsed();
            if spent < READ_TIMEOUT {
                std::thread::sleep(READ_TIMEOUT - spent);
            }
        }
    }
    debug!("[serial {name}] reader stopped");
}

/// Lock a mutex, ignoring poisoning: nothing here leaves data in a state a panic could break.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Remember the name of a freshly created endpoint. The loader keeps `serial.ports` and
/// `serial.virtual` apart; a model built by hand may not repeat a name, because the second
/// endpoint would exist without ever appearing in `status`.
fn claim(
    by_name: &mut BTreeMap<String, usize>,
    name: &str,
    section: &str,
    index: usize,
) -> anyhow::Result<()> {
    if let Some(previous) = by_name.insert(name.to_string(), index) {
        bail!("{section}.{name}: the name is already an endpoint (#{previous})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::models::{PhysicalPortConfig, RouteConfig, SniffConfig, VirtualPortConfig};
    use serialport::{SerialPort, TTYPort};
    use std::io::{Read, Write};
    use std::path::PathBuf;

    const T: Duration = Duration::from_secs(3);
    const QUIET: Duration = Duration::from_millis(400);
    /// A serial port path that cannot exist.
    const NOWHERE: &str = "/definitely/not/a/serial/port";

    /// A pty pair standing in for a serial device: `path` is what embed-log opens, `master` is the
    /// other end of the wire, i.e. the board.
    struct Device {
        master: TTYPort,
        /// Keeps the slave node alive.
        _slave: TTYPort,
        path: String,
    }

    impl Device {
        fn new() -> Device {
            let (mut master, slave) = TTYPort::pair().expect("pty pair");
            master.set_timeout(Duration::from_millis(20)).unwrap();
            let path = slave.name().expect("pty slave name");
            Device {
                master,
                _slave: slave,
                path,
            }
        }

        /// What the board sends to embed-log.
        fn send(&mut self, data: &[u8]) {
            self.master.write_all(data).unwrap();
            self.master.flush().unwrap();
        }

        /// What embed-log wrote to the board.
        fn recv(&mut self, want: usize, within: Duration) -> Vec<u8> {
            let deadline = Instant::now() + within;
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            while got.len() < want && Instant::now() < deadline {
                if let Ok(n) = self.master.read(&mut buf) {
                    got.extend_from_slice(&buf[..n]);
                }
            }
            got
        }

        fn drain(&mut self, within: Duration) -> Vec<u8> {
            self.recv(usize::MAX, within)
        }
    }

    /// A program that opened a virtual port through its symlink, the way a station does.
    struct Station {
        file: std::fs::File,
        rx: Receiver<Vec<u8>>,
    }

    impl Station {
        fn open(link: &Path) -> Station {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(link)
                .unwrap_or_else(|e| panic!("open {}: {e}", link.display()));
            let mut reader = file.try_clone().expect("clone the station handle");
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                loop {
                    match reader.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            if tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Ok(_) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            });
            Station { file, rx }
        }

        fn send(&mut self, data: &[u8]) {
            self.file.write_all(data).expect("write the station");
            self.file.flush().expect("flush the station");
        }

        fn recv(&mut self, want: usize, within: Duration) -> Vec<u8> {
            let deadline = Instant::now() + within;
            let mut got = Vec::new();
            while got.len() < want && Instant::now() < deadline {
                if let Ok(chunk) = self.rx.recv_timeout(Duration::from_millis(50)) {
                    got.extend_from_slice(&chunk);
                }
            }
            got
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("el-switch-{tag}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn port(path: &str) -> PhysicalPortConfig {
        PhysicalPortConfig {
            path: path.to_string(),
            baud: None,
            sniff: SniffConfig::default(),
            on_demand: false,
        }
    }

    fn route(a: &str, b: &str, enabled: bool) -> RouteConfig {
        RouteConfig {
            a: a.into(),
            b: b.into(),
            direction: TunnelDirection::Both,
            enabled,
        }
    }

    /// A port of the `tunnels:` shorthand: open only while a route that uses it is on.
    fn on_demand(path: &str) -> PhysicalPortConfig {
        PhysicalPortConfig {
            path: path.to_string(),
            baud: None,
            sniff: SniffConfig::default(),
            on_demand: true,
        }
    }

    /// The default way of opening a device, with a tally of who was opened how often: a test sees
    /// when the switch asked for a port, which is what "open only while the route is on" means.
    fn counting_opener(opens: Arc<Mutex<BTreeMap<String, usize>>>) -> Arc<PortOpener> {
        let default = crate::serial::default_opener();
        Arc::new(move |path: &str, baud: u32, label: &str| {
            *lock(&opens).entry(path.to_string()).or_insert(0) += 1;
            default(path, baud, label)
        })
    }

    fn opened(opens: &Arc<Mutex<BTreeMap<String, usize>>>, path: &str) -> usize {
        lock(opens).get(path).copied().unwrap_or(0)
    }

    /// Two boards and the LINK route between them.
    fn two_ports(enabled: bool) -> (Device, Device, SerialConfig) {
        let (a, b) = (Device::new(), Device::new());
        let mut cfg = SerialConfig::default();
        cfg.ports.insert("A".into(), port(&a.path));
        cfg.ports.insert("B".into(), port(&b.path));
        cfg.routes.insert("LINK".into(), route("A", "B", enabled));
        (a, b, cfg)
    }

    /// Two boards, one station port, RDR on and LINK off: the desk of design section 3.
    fn bench(tag: &str) -> (Device, Device, PathBuf, SerialSwitch) {
        let dir = temp_dir(tag);
        let (a, b) = (Device::new(), Device::new());
        let link = dir.join("station");
        let mut cfg = SerialConfig::default();
        cfg.ports.insert("A".into(), port(&a.path));
        cfg.ports.insert("B".into(), port(&b.path));
        cfg.virtual_ports.insert(
            "STATION".into(),
            VirtualPortConfig {
                link: link.to_string_lossy().into(),
            },
        );
        cfg.routes.insert("A_LINK".into(), route("A", "B", false));
        cfg.routes.insert("ST".into(), route("B", "STATION", true));
        let sw = started(&cfg, &["A", "B"]);
        (a, b, link, sw)
    }

    fn wait_until(within: Duration, mut ready: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if ready() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        ready()
    }

    /// Start a switch and wait until the endpoints named are open.
    ///
    /// A test must not write to its simulated device before embed-log opened it: a pty with no
    /// slave open throws the bytes away, and the reader thread would never see them.
    fn started(cfg: &SerialConfig, open: &[&str]) -> SerialSwitch {
        let sw = SerialSwitch::start(cfg, 115_200).expect("start the switch");
        assert!(
            wait_until(T, || open.iter().all(|name| state(&sw, name) == "open")),
            "these endpoints never opened: {}",
            serde_json::to_string(&sw.status()).unwrap()
        );
        sw
    }

    fn status(sw: &SerialSwitch) -> serde_json::Value {
        serde_json::to_value(sw.status()).unwrap()
    }

    fn find<'a>(list: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
        list.as_array()
            .and_then(|items| items.iter().find(|item| item["name"] == name))
            .unwrap_or_else(|| panic!("no entry named {name:?} in {list}"))
    }

    fn counter(sw: &SerialSwitch, endpoint: &str, field: &str) -> u64 {
        find(&status(sw)["endpoints"], endpoint)[field]
            .as_u64()
            .unwrap_or_else(|| panic!("{endpoint}.{field}"))
    }

    fn route_field(sw: &SerialSwitch, route: &str, field: &str) -> serde_json::Value {
        find(&status(sw)["routes"], route)[field].clone()
    }

    fn state(sw: &SerialSwitch, endpoint: &str) -> String {
        find(&status(sw)["endpoints"], endpoint)["state"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn the_error_reads_code_colon_message() {
        let error = SerialError::new(ENDPOINT_BUSY, "route LINK cannot switch on");
        assert_eq!(
            error.to_string(),
            "ENDPOINT_BUSY: route LINK cannot switch on"
        );
        assert!(format!("{error:?}").contains("ENDPOINT_BUSY"));
        let _: &dyn std::error::Error = &error;
    }

    #[test]
    fn start_creates_every_endpoint_and_lists_them_with_their_routes() {
        let (a, _b, link, sw) = bench("status");
        let st = status(&sw);
        let names: Vec<&str> = st["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            ["A", "B", "STATION"],
            "ports first, then virtual ports"
        );
        assert_eq!(find(&st["endpoints"], "A")["kind"], "physical");
        assert_eq!(find(&st["endpoints"], "A")["path"], a.path.as_str());
        let station = find(&st["endpoints"], "STATION");
        assert_eq!(station["kind"], "virtual");
        assert_eq!(station["link"], link.to_string_lossy().as_ref());
        assert!(station["pty"].as_str().unwrap().starts_with("/dev/"));
        for field in [
            "rx_bytes",
            "tx_bytes",
            "dropped_unrouted",
            "dropped_direction",
            "sniff_dropped",
            "write_errors",
        ] {
            assert_eq!(find(&st["endpoints"], "A")[field], 0, "{field}");
        }
        assert_eq!(find(&st["routes"], "A_LINK")["enabled"], false);
        assert_eq!(
            find(&st["routes"], "ST")["enabled"],
            true,
            "on per the config"
        );
        assert_eq!(find(&st["routes"], "ST")["a"], "B");
        assert_eq!(find(&st["routes"], "ST")["b"], "STATION");
        assert_eq!(find(&st["routes"], "ST")["direction"], "both");
        assert_eq!(find(&st["routes"], "ST")["bytes_a_to_b"], 0);
        assert_eq!(find(&st["routes"], "ST")["bytes_b_to_a"], 0);
        // Only physical ports are tapped.
        assert_eq!(sw.core.tapped, vec![true, true, false]);
        sw.stop();
    }

    #[test]
    fn a_route_on_at_start_carries_bytes_and_counts_them() {
        let (mut a, mut b, cfg) = two_ports(true);
        let sw = started(&cfg, &["A", "B"]);
        assert_eq!(route_field(&sw, "LINK", "enabled"), serde_json::json!(true));

        // Bytes a line discipline would mangle, both ways.
        let payload: Vec<u8> = vec![0xc0, 0x00, 0x0a, 0x0d, 0x03, 0x11, 0x7f, 0xdb, 0xff];
        a.send(&payload);
        assert_eq!(b.recv(payload.len(), T), payload);
        b.send(b"reply");
        assert_eq!(a.recv(5, T), b"reply");

        assert_eq!(counter(&sw, "A", "rx_bytes"), payload.len() as u64);
        assert_eq!(counter(&sw, "A", "tx_bytes"), 5);
        assert_eq!(counter(&sw, "B", "tx_bytes"), payload.len() as u64);
        assert_eq!(counter(&sw, "B", "rx_bytes"), 5);
        assert_eq!(
            route_field(&sw, "LINK", "bytes_a_to_b"),
            serde_json::json!(payload.len() as u64)
        );
        assert_eq!(
            route_field(&sw, "LINK", "bytes_b_to_a"),
            serde_json::json!(5)
        );
        assert_eq!(counter(&sw, "A", "dropped_unrouted"), 0);
        sw.stop();
    }

    #[test]
    fn route_counters_start_again_when_it_is_switched_on() {
        let (mut a, mut b, cfg) = two_ports(true);
        let sw = started(&cfg, &["A", "B"]);
        a.send(b"12345");
        assert_eq!(b.recv(5, T), b"12345");
        assert_eq!(
            route_field(&sw, "LINK", "bytes_a_to_b"),
            serde_json::json!(5)
        );

        sw.route_set("LINK", Some(false), None).unwrap();
        a.send(b"zz");
        assert!(b.drain(QUIET).is_empty(), "off means nothing passes");
        assert_eq!(counter(&sw, "A", "dropped_unrouted"), 2);

        sw.route_set("LINK", Some(true), None).unwrap();
        assert_eq!(
            route_field(&sw, "LINK", "bytes_a_to_b"),
            serde_json::json!(0),
            "switching on starts the counters again"
        );
        a.send(b"ab");
        assert_eq!(b.recv(2, T), b"ab");
        assert_eq!(
            route_field(&sw, "LINK", "bytes_a_to_b"),
            serde_json::json!(2)
        );
        sw.stop();
    }

    #[test]
    fn switching_on_a_route_that_is_already_on_keeps_its_counters() {
        let (mut a, mut b, cfg) = two_ports(true);
        let sw = started(&cfg, &["A", "B"]);
        a.send(b"abc");
        assert_eq!(b.recv(3, T), b"abc");

        sw.route_set("LINK", Some(true), None).unwrap();
        assert_eq!(
            route_field(&sw, "LINK", "bytes_a_to_b"),
            serde_json::json!(3)
        );
        sw.route_switch("LINK").unwrap();
        assert_eq!(
            route_field(&sw, "LINK", "bytes_a_to_b"),
            serde_json::json!(3)
        );
        assert_eq!(route_field(&sw, "LINK", "enabled"), serde_json::json!(true));
        sw.stop();
    }

    #[test]
    fn a_busy_endpoint_is_refused_and_a_switch_displaces_it() {
        let (mut a, mut b, mut cfg) = two_ports(true);
        let c = Device::new();
        cfg.ports.insert("C".into(), port(&c.path));
        cfg.routes.insert("OTHER".into(), route("A", "C", false));
        let sw = started(&cfg, &["A", "B", "C"]);
        let mut c = c;

        let error = sw.route_set("OTHER", Some(true), None).err().unwrap();
        assert_eq!(error.code, ENDPOINT_BUSY);
        let text = error.to_string();
        assert!(text.starts_with("ENDPOINT_BUSY: "), "{text}");
        assert!(text.contains("LINK") && text.contains("A"), "{text}");
        assert_eq!(
            route_field(&sw, "OTHER", "enabled"),
            serde_json::json!(false)
        );
        assert_eq!(route_field(&sw, "LINK", "enabled"), serde_json::json!(true));

        // A switch displaces the route that held the endpoint and does not restore it later.
        let st = serde_json::to_value(sw.route_switch("OTHER").unwrap()).unwrap();
        assert_eq!(find(&st["routes"], "OTHER")["enabled"], true);
        assert_eq!(find(&st["routes"], "LINK")["enabled"], false);
        a.send(b"to-c");
        assert_eq!(c.recv(4, T), b"to-c");
        assert!(b.drain(QUIET).is_empty(), "B is in no route that is on");
        assert_eq!(counter(&sw, "B", "dropped_unrouted"), 0);

        sw.route_switch("OTHER").unwrap();
        assert_eq!(
            route_field(&sw, "LINK", "enabled"),
            serde_json::json!(false),
            "a switch never restores the others"
        );
        sw.stop();
    }

    #[test]
    fn a_refused_enable_changes_nothing_at_all() {
        // The item says a refused `route set` changes nothing: not the switches, not the byte
        // counters, not even the direction the refused command carried.
        let (mut a, mut b, mut cfg) = two_ports(true);
        let c = Device::new();
        cfg.ports.insert("C".into(), port(&c.path));
        cfg.routes.insert("OTHER".into(), route("A", "C", false));
        let sw = started(&cfg, &["A", "B", "C"]);
        let mut c = c;

        a.send(b"1234");
        assert_eq!(b.recv(4, T), b"1234");

        let error = sw
            .route_set("OTHER", Some(true), Some(TunnelDirection::BToA))
            .expect_err("A is in LINK, so OTHER cannot come on");
        assert_eq!(error.code, ENDPOINT_BUSY);
        assert!(error.message.contains("LINK"), "{error}");
        assert_eq!(
            route_field(&sw, "OTHER", "enabled"),
            serde_json::json!(false),
            "the refused route stayed off"
        );
        assert_eq!(
            route_field(&sw, "OTHER", "direction"),
            serde_json::json!("both"),
            "the refused command did not even leave its direction behind"
        );
        assert_eq!(
            route_field(&sw, "LINK", "bytes_a_to_b"),
            serde_json::json!(4),
            "the route that is on was not restarted"
        );
        assert_eq!(route_field(&sw, "LINK", "enabled"), serde_json::json!(true));

        // The desk is exactly as it was: A still talks to B, and nothing to C.
        a.send(b"5678");
        assert_eq!(b.recv(4, T), b"5678");
        assert!(c.drain(QUIET).is_empty());
        sw.stop();
    }

    #[test]
    fn after_a_switch_returns_the_displaced_peer_gets_no_more_bytes() {
        // Design 3: the switch is one step and no byte is delivered to the old peer after it
        // returns. Bytes are in flight when it is called, so a write to B may be running exactly
        // when it waits for the forward locks.
        let (mut a, mut b, mut c) = (Device::new(), Device::new(), Device::new());
        let mut cfg = SerialConfig::default();
        cfg.ports.insert("A".into(), port(&a.path));
        cfg.ports.insert("B".into(), port(&b.path));
        cfg.ports.insert("C".into(), port(&c.path));
        cfg.routes.insert("AB".into(), route("A", "B", true));
        cfg.routes.insert("AC".into(), route("A", "C", false));
        let sw = started(&cfg, &["A", "B", "C"]);

        for _ in 0..40 {
            a.send(b"01234567");
        }
        sw.route_switch("AC")
            .expect("a switch never fails on a conflict");

        // Whatever B holds at this point was written before the call returned: whole chunks only.
        let stragglers = b.drain(QUIET);
        assert_eq!(
            stragglers.len() % 8,
            0,
            "B got whole chunks written before the switch returned, nothing else: {stragglers:?}"
        );
        // A chunk read before the switch and not yet written goes to the new peer (it is decided
        // again), so the new peer may still hold the traffic that was in flight.
        let in_flight = c.drain(QUIET);
        assert_eq!(
            in_flight.len() % 8,
            0,
            "C got whole chunks of the traffic in flight, nothing else: {in_flight:?}"
        );

        a.send(b"after");
        assert_eq!(c.recv(5, T), b"after", "the new peer took over");
        assert!(
            b.drain(QUIET).is_empty(),
            "no byte reached the old peer after route_switch returned"
        );
        assert_eq!(route_field(&sw, "AB", "enabled"), serde_json::json!(false));
        sw.stop();
    }

    #[test]
    fn a_switch_waits_for_a_write_still_going_to_the_old_peer() {
        // The one step of `route switch` is the forward locks of every endpoint it touches: while
        // a chunk is still being written to the peer it is about to displace, the switch does not
        // return, so nothing can go to that peer afterwards.
        let (mut a, mut b, mut c) = (Device::new(), Device::new(), Device::new());
        let mut cfg = SerialConfig::default();
        cfg.ports.insert("A".into(), port(&a.path));
        cfg.ports.insert("B".into(), port(&b.path));
        cfg.ports.insert("C".into(), port(&c.path));
        cfg.routes.insert("AB".into(), route("A", "B", true));
        cfg.routes.insert("AC".into(), route("A", "C", false));
        let sw = Arc::new(started(&cfg, &["A", "B", "C"]));
        let index = |name: &str| {
            sw.core
                .endpoints
                .iter()
                .position(|e| e.name() == name)
                .expect("endpoint")
        };

        // Pretend a chunk of A's reader is halfway through its write to B: it holds B's forward
        // lock for exactly that.
        let write_in_flight = lock(&sw.core.forward[index("B")]);
        let switching = {
            let sw = Arc::clone(&sw);
            std::thread::spawn(move || sw.route_switch("AC").expect("a switch never fails"))
        };
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            route_field(&sw, "AC", "enabled"),
            serde_json::json!(false),
            "the switch waits for the write that is still going to B"
        );
        assert_eq!(route_field(&sw, "AB", "enabled"), serde_json::json!(true));

        drop(write_in_flight);
        let st = serde_json::to_value(switching.join().expect("the switch finished")).unwrap();
        assert_eq!(find(&st["routes"], "AC")["enabled"], true);
        assert_eq!(find(&st["routes"], "AB")["enabled"], false);
        // From here on the displaced peer is dead to the switchboard.
        a.send(b"only-c");
        assert_eq!(c.recv(6, T), b"only-c", "A now talks to C");
        assert!(
            b.drain(QUIET).is_empty(),
            "no byte reached B after the switch returned"
        );
        sw.stop();
    }

    #[test]
    fn a_displaced_route_stays_off_and_is_refused_when_asked_back() {
        // "The other routes are not restored later": not by traffic, not by the next command.
        let (mut a, mut b, mut c) = (Device::new(), Device::new(), Device::new());
        let mut cfg = SerialConfig::default();
        cfg.ports.insert("A".into(), port(&a.path));
        cfg.ports.insert("B".into(), port(&b.path));
        cfg.ports.insert("C".into(), port(&c.path));
        cfg.routes.insert("AB".into(), route("A", "B", true));
        cfg.routes.insert("AC".into(), route("A", "C", false));
        let sw = started(&cfg, &["A", "B", "C"]);

        sw.route_switch("AC").unwrap();
        assert_eq!(route_field(&sw, "AB", "enabled"), serde_json::json!(false));
        for round in 0..3 {
            let payload = format!("c{round}");
            a.send(payload.as_bytes());
            assert_eq!(c.recv(2, T), payload.as_bytes());
        }
        assert!(b.drain(QUIET).is_empty(), "B is still in no route");

        let error = sw.route_set("AB", Some(true), None).err().unwrap();
        assert_eq!(error.code, ENDPOINT_BUSY);
        assert!(
            error.message.contains("AC") && error.message.contains("A"),
            "{error}: names the route that holds A"
        );
        assert_eq!(route_field(&sw, "AB", "enabled"), serde_json::json!(false));
        a.send(b"still");
        assert_eq!(
            c.recv(5, T),
            b"still",
            "AC was not disturbed by the refusal"
        );
        sw.stop();
    }

    #[test]
    fn a_request_that_asks_for_nothing_and_an_unknown_route_are_reported() {
        let (_a, _b, cfg) = two_ports(false);
        let sw = started(&cfg, &["A", "B"]);

        let error = sw.route_set("LINK", None, None).err().unwrap();
        assert_eq!(error.code, BAD_REQUEST);
        assert!(error.to_string().starts_with("BAD_REQUEST: "), "{error}");

        // The name is checked before the payload.
        for result in [
            sw.route_set("NOPE", Some(true), None),
            sw.route_set("NOPE", None, None),
        ] {
            let error = result.err().unwrap();
            assert_eq!(error.code, UNKNOWN_ROUTE);
            assert!(error.message.contains("NOPE"), "{error}");
            assert!(
                error.message.contains("LINK"),
                "{error}: names the routes that exist"
            );
        }
        assert_eq!(sw.route_switch("NOPE").err().unwrap().code, UNKNOWN_ROUTE);

        // A switch with no routes at all says so.
        let empty = SerialSwitch::start(&SerialConfig::default(), 115_200).unwrap();
        let error = empty.route_set("LINK", Some(true), None).err().unwrap();
        assert!(
            error.message.contains("no routes are configured"),
            "{error}"
        );
        assert_eq!(
            serde_json::to_value(empty.status()).unwrap()["endpoints"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        empty.stop();
        sw.stop();
    }

    #[test]
    fn a_direction_change_applies_at_once_and_does_not_switch() {
        let (mut a, mut b, cfg) = two_ports(true);
        let sw = started(&cfg, &["A", "B"]);
        let st = serde_json::to_value(
            sw.route_set("LINK", None, Some(TunnelDirection::AToB))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(find(&st["routes"], "LINK")["direction"], "a-to-b");
        assert_eq!(find(&st["routes"], "LINK")["enabled"], true);

        a.send(b"down");
        assert_eq!(b.recv(4, T), b"down");
        b.send(b"up");
        assert!(a.drain(QUIET).is_empty(), "B -> A is blocked");
        assert!(wait_until(T, || counter(&sw, "B", "dropped_direction") == 2));
        assert_eq!(counter(&sw, "B", "dropped_unrouted"), 0);

        sw.route_set("LINK", None, Some(TunnelDirection::Both))
            .unwrap();
        b.send(b"again");
        assert_eq!(a.recv(5, T), b"again");
        sw.stop();
    }

    #[test]
    fn a_write_error_drops_the_chunk_counts_it_and_leaves_the_route_on() {
        let (mut a, _b, mut cfg) = two_ports(true);
        // B is a port that is not there: writes to it fail while its endpoint retries.
        cfg.ports.get_mut("B").unwrap().path = NOWHERE.into();
        let sw = started(&cfg, &["A"]);

        a.send(b"gone");
        assert!(wait_until(T, || counter(&sw, "B", "write_errors") >= 1));
        assert_eq!(
            route_field(&sw, "LINK", "bytes_a_to_b"),
            serde_json::json!(0),
            "a chunk that was not written is not forwarded"
        );
        assert_eq!(route_field(&sw, "LINK", "enabled"), serde_json::json!(true));
        assert_eq!(counter(&sw, "A", "rx_bytes"), 4);
        assert_eq!(counter(&sw, "A", "dropped_unrouted"), 0);
        assert_eq!(state(&sw, "B"), "reconnecting");
        sw.stop();
    }

    #[test]
    fn taps_carry_a_physical_port_in_both_directions() {
        let (mut a, _b, cfg) = two_ports(true);
        let sw = started(&cfg, &["A", "B"]);
        let taps = sw.subscribe_taps();

        a.send(b"board");
        let rx = wait_for_tap(&taps, "A", TapDirection::Rx);
        assert_eq!(rx.data, b"board");
        assert!(rx.at >= Local::now() - chrono::Duration::seconds(5));
        let tx = wait_for_tap(&taps, "B", TapDirection::Tx);
        assert_eq!(tx.data, b"board");
        assert_eq!(tx.direction, TapDirection::Tx);
        sw.stop();
    }

    #[test]
    fn bytes_of_an_endpoint_in_no_route_are_dropped_and_counted() {
        let (mut a, mut b, cfg) = two_ports(false);
        let sw = started(&cfg, &["A", "B"]);
        a.send(b"12345");
        assert!(b.drain(QUIET).is_empty());
        assert!(wait_until(T, || counter(&sw, "A", "dropped_unrouted") == 5));
        assert_eq!(
            counter(&sw, "A", "rx_bytes"),
            5,
            "received bytes are counted even when nothing takes them"
        );
        assert_eq!(counter(&sw, "A", "dropped_direction"), 0);
        sw.stop();
    }

    #[test]
    fn a_full_tap_queue_drops_chunks_and_counts_them_without_blocking() {
        let (_a, _b, cfg) = two_ports(true);
        let sw = started(&cfg, &["A", "B"]);
        let _receiver = sw.subscribe_taps();

        // Nobody reads the queue: everything past its depth is dropped and counted, per chunk.
        let overflow = 5;
        for _ in 0..TAP_QUEUE_CHUNKS + overflow {
            sw.core.publish_tap(0, TapDirection::Rx, Local::now(), b"x");
        }
        assert_eq!(counter(&sw, "A", "sniff_dropped"), overflow as u64);
        // The data path is still alive: the reader thread of A is not stuck behind the queue.
        sw.stop();
    }

    #[test]
    fn every_subscriber_gets_its_own_copy_of_a_tap() {
        let (mut a, _b, cfg) = two_ports(true);
        let sw = started(&cfg, &["A", "B"]);
        let first = sw.subscribe_taps();
        let second = sw.subscribe_taps();
        a.send(b"both");
        assert_eq!(wait_for_tap(&first, "A", TapDirection::Rx).data, b"both");
        assert_eq!(wait_for_tap(&second, "A", TapDirection::Rx).data, b"both");

        // A subscriber that goes away is dropped from the list; the others keep working.
        drop(second);
        a.send(b"one");
        assert_eq!(wait_for_tap(&first, "A", TapDirection::Rx).data, b"one");
        sw.stop();
    }

    #[test]
    fn a_virtual_port_that_cannot_be_published_fails_start_and_names_the_path() {
        let dir = temp_dir("start-refused");
        let taken = dir.join("taken");
        std::fs::write(&taken, b"not a pty").unwrap();
        let mut cfg = SerialConfig::default();
        cfg.virtual_ports.insert(
            "STATION".into(),
            VirtualPortConfig {
                link: taken.to_string_lossy().into(),
            },
        );

        let error = SerialSwitch::start(&cfg, 115_200).unwrap_err();
        let text = format!("{error:#}");
        assert!(
            text.contains(&taken.to_string_lossy().to_string()),
            "{text}"
        );
        assert!(text.contains("STATION"), "{text}");
        assert!(taken.exists(), "a file we did not create is never deleted");
    }

    #[test]
    fn a_route_naming_an_endpoint_it_does_not_have_fails_start() {
        let (_a, _b, cfg) = two_ports(true);
        let mut unknown = cfg.clone();
        unknown
            .routes
            .insert("BAD".into(), route("A", "NOPE", false));
        let text = format!("{:#}", SerialSwitch::start(&unknown, 115_200).unwrap_err());
        assert!(text.contains("serial.routes.BAD.b"), "{text}");
        assert!(text.contains("unknown endpoint NOPE"), "{text}");

        let mut itself = cfg.clone();
        itself.routes.insert("LOOP".into(), route("A", "A", false));
        let text = format!("{:#}", SerialSwitch::start(&itself, 115_200).unwrap_err());
        assert!(text.contains("serial.routes.LOOP.b"), "{text}");
        assert!(text.contains("two different endpoints"), "{text}");
    }

    #[test]
    fn a_name_used_by_a_port_and_a_virtual_port_fails_start_and_leaves_nothing_behind() {
        let device = Device::new();
        let dir = temp_dir("dupe");
        let link = dir.join("SAME");
        let mut cfg = SerialConfig::default();
        cfg.ports.insert("SAME".into(), port(&device.path));
        cfg.virtual_ports.insert(
            "SAME".into(),
            VirtualPortConfig {
                link: link.to_string_lossy().into(),
            },
        );

        let text = format!("{:#}", SerialSwitch::start(&cfg, 115_200).unwrap_err());
        assert!(text.contains("serial.virtual.SAME"), "{text}");
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "a refused virtual port leaves no symlink behind"
        );
    }

    #[test]
    fn a_saturated_tap_queue_costs_the_sniff_only() {
        // Design 3.3: a full sniff queue drops the chunk from the sniff and never stalls the bytes
        // of the bench - here: while one subscriber's queue is full and nobody reads it.
        let (mut a, mut b, cfg) = two_ports(true);
        let sw = started(&cfg, &["A", "B"]);
        assert_eq!(
            TAP_QUEUE_CHUNKS, 1024,
            "the design fixes the sniff queue at 1024 chunks"
        );
        let _subscriber = sw.subscribe_taps();
        for _ in 0..TAP_QUEUE_CHUNKS {
            sw.core
                .publish_tap(0, TapDirection::Rx, Local::now(), b"filler");
        }
        assert_eq!(
            counter(&sw, "A", "sniff_dropped"),
            0,
            "the queue is full, not overfull"
        );

        a.send(b"payload");
        assert_eq!(
            b.recv(7, T),
            b"payload",
            "the data path is not behind the queue"
        );
        assert!(
            wait_until(T, || counter(&sw, "A", "sniff_dropped") >= 1),
            "the chunk the sniffer could not take is counted: {}",
            serde_json::to_string(&sw.status()).unwrap()
        );
        assert!(wait_until(T, || counter(&sw, "B", "sniff_dropped") >= 1));
        assert_eq!(counter(&sw, "A", "rx_bytes"), 7);
        assert_eq!(counter(&sw, "B", "tx_bytes"), 7);
        assert_eq!(
            route_field(&sw, "LINK", "bytes_a_to_b"),
            serde_json::json!(7),
            "a lost sniff chunk is still forwarded"
        );
        sw.stop();
    }

    #[test]
    fn a_virtual_port_never_appears_in_the_taps() {
        // bench: A and B are boards, STATION is a virtual port, route ST (B <-> STATION) is on.
        let (_a, mut b, link, sw) = bench("taps-virtual");
        let taps = sw.subscribe_taps();
        let mut station = Station::open(&link);
        let before = Local::now();

        station.send(b"from-station");
        assert_eq!(b.recv(12, T), b"from-station");
        b.send(b"to-station");
        assert_eq!(station.recv(10, T), b"to-station");

        // The bytes went through STATION, but what is tapped is the board: Rx = the board spoke,
        // Tx = embed-log wrote to the board. No tap may name the virtual port.
        let mut rx = Vec::new();
        let mut tx = Vec::new();
        let mut seen = 0usize;
        let deadline = Instant::now() + T;
        while (rx.len() < 10 || tx.len() < 12) && Instant::now() < deadline {
            if let Ok(tap) = taps.recv_timeout(Duration::from_millis(100)) {
                assert_ne!(tap.port, "STATION", "a virtual port is not tapped: {tap:?}");
                assert!(tap.port == "A" || tap.port == "B", "unknown port {tap:?}");
                assert!(tap.at >= before - chrono::Duration::seconds(5), "{tap:?}");
                assert!(
                    tap.at <= Local::now() + chrono::Duration::seconds(5),
                    "{tap:?}"
                );
                match tap.direction {
                    TapDirection::Rx if tap.port == "B" => rx.extend(tap.data),
                    TapDirection::Tx if tap.port == "B" => tx.extend(tap.data),
                    _ => {}
                }
                seen += 1;
            }
        }
        assert_eq!(rx, b"to-station", "rx = what the device sent");
        assert_eq!(tx, b"from-station", "tx = what was written to the device");
        assert!(seen >= 2, "the taps were really delivered ({seen})");
        // A tap that arrives late is still not the virtual port's.
        while let Ok(tap) = taps.recv_timeout(Duration::from_millis(100)) {
            assert_ne!(tap.port, "STATION", "a virtual port is not tapped: {tap:?}");
        }
        sw.stop();
    }

    #[test]
    fn the_switch_is_shared_between_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SerialSwitch>();
        assert_send_sync::<SerialStatus>();
        assert_send_sync::<Tap>();
        assert_send_sync::<SerialError>();
    }

    #[test]
    fn switching_routes_under_traffic_never_loses_or_duplicates_a_chunk() {
        // A talks to either B or C. Bytes flow from A while a control thread flips the routes:
        // every chunk must reach exactly one peer, and every flip must return.
        let (mut a, mut b, mut c) = (Device::new(), Device::new(), Device::new());
        let mut cfg = SerialConfig::default();
        cfg.ports.insert("A".into(), port(&a.path));
        cfg.ports.insert("B".into(), port(&b.path));
        cfg.ports.insert("C".into(), port(&c.path));
        cfg.routes.insert("AB".into(), route("A", "B", true));
        cfg.routes.insert("AC".into(), route("A", "C", false));
        let sw = Arc::new(started(&cfg, &["A", "B", "C"]));

        let rx_b = collector(&mut b);
        let rx_c = collector(&mut c);
        let chunk = b"01234567";
        let rounds = 200u32;

        let stop = Arc::new(AtomicBool::new(false));
        let flipper = {
            let sw = Arc::clone(&sw);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut n = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    let name = if n % 2 == 0 { "AC" } else { "AB" };
                    sw.route_switch(name).expect("a switch never fails");
                    n += 1;
                }
                n
            })
        };

        let mut sent = 0usize;
        for round in 0..rounds {
            a.send(chunk);
            sent += chunk.len();
            if round % 4 == 0 {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        stop.store(true, Ordering::Relaxed);
        let flips = flipper.join().expect("the flipper finished");
        assert!(
            flips > 10,
            "the routes were actually flipped ({flips} times)"
        );

        // Let the last chunks arrive, then take everything both peers hold.
        let (to_b, to_c) = drain_pair(&rx_b, &rx_c, sent, Duration::from_secs(3));
        assert_eq!(
            to_b + to_c,
            sent,
            "every chunk reached exactly one peer ({to_b} at B, {to_c} at C): {}",
            serde_json::to_string(&sw.status()).unwrap()
        );
        assert_eq!(
            counter(&sw, "A", "dropped_unrouted"),
            0,
            "a flip never leaves A in no route at all"
        );
        sw.stop();
    }

    /// Read a device's master in the background so a write to it never blocks on a full buffer.
    fn collector(device: &mut Device) -> Receiver<Vec<u8>> {
        use std::sync::mpsc::channel;
        let (tx, rx) = channel();
        let mut reader = device.master.try_clone().expect("clone the master");
        reader
            .set_timeout(Duration::from_millis(20))
            .expect("a reading timeout");
        std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(_) => break,
                }
            }
        });
        rx
    }

    /// Count what the two background readers delivered: poll both until `want` bytes are there,
    /// then keep listening a little longer, so a chunk delivered twice is seen twice.
    fn drain_pair(
        first: &Receiver<Vec<u8>>,
        second: &Receiver<Vec<u8>>,
        want: usize,
        within: Duration,
    ) -> (usize, usize) {
        let mut deadline = Instant::now() + within;
        let mut to_first = 0usize;
        let mut to_second = 0usize;
        let mut reached = false;
        while Instant::now() < deadline {
            if let Ok(chunk) = first.recv_timeout(Duration::from_millis(20)) {
                to_first += chunk.len();
            }
            if let Ok(chunk) = second.recv_timeout(Duration::from_millis(20)) {
                to_second += chunk.len();
            }
            if !reached && to_first + to_second >= want {
                // Everything arrived; give a stray second copy a moment to show up.
                reached = true;
                deadline = Instant::now() + Duration::from_millis(200);
            }
        }
        (to_first, to_second)
    }

    #[test]
    fn stop_closes_every_endpoint_removes_the_symlink_and_may_be_called_twice() {
        let (_a, _b, link, sw) = bench("stop");
        assert!(std::fs::symlink_metadata(&link).is_ok());
        sw.stop();
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "our symlink is gone"
        );
        for endpoint in status(&sw)["endpoints"].as_array().unwrap() {
            assert_eq!(endpoint["state"], "closed", "{endpoint}");
        }
        // Idempotent, and the switch still answers questions afterwards.
        sw.stop();
        assert_eq!(status(&sw)["routes"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn dropping_the_switch_closes_it_too() {
        let (_a, _b, link, sw) = bench("drop");
        let sw_box = Box::new(sw);
        assert!(std::fs::symlink_metadata(&link).is_ok());
        drop(sw_box);
        assert!(std::fs::symlink_metadata(&link).is_err());
    }

    #[test]
    fn a_reader_thread_keeps_working_after_the_endpoint_went_away_and_came_back() {
        // One reader thread per endpoint for the whole run: a route that goes off and on again
        // still moves bytes, because the thread was never stopped.
        let (mut a, mut b, cfg) = two_ports(true);
        let sw = started(&cfg, &["A", "B"]);
        for round in 0..3 {
            sw.route_set("LINK", Some(false), None).unwrap();
            sw.route_set("LINK", Some(true), None).unwrap();
            let payload = format!("round{round}");
            a.send(payload.as_bytes());
            assert_eq!(b.recv(payload.len(), T), payload.as_bytes());
        }
        sw.stop();
    }

    fn wait_for_tap(receiver: &Receiver<Tap>, port: &str, direction: TapDirection) -> Tap {
        let deadline = Instant::now() + T;
        while Instant::now() < deadline {
            if let Ok(tap) = receiver.recv_timeout(Duration::from_millis(100)) {
                if tap.port == port && tap.direction == direction {
                    return tap;
                }
            }
        }
        panic!("no {direction:?} tap of {port} within {T:?}");
    }

    // -- ports opened on demand (the `tunnels:` shorthand, design section 4) --------------------

    #[test]
    fn an_on_demand_port_opens_with_its_route_and_is_put_away_when_it_goes_off() {
        let (mut a, mut b) = (Device::new(), Device::new());
        let mut cfg = SerialConfig::default();
        cfg.ports.insert("A".into(), on_demand(&a.path));
        cfg.ports.insert("B".into(), on_demand(&b.path));
        cfg.routes.insert("LINK".into(), route("A", "B", false));
        let opens = Arc::new(Mutex::new(BTreeMap::new()));
        let sw =
            SerialSwitch::start_with_opener(&cfg, 115_200, counting_opener(Arc::clone(&opens)))
                .expect("start the switch");

        // Off: the device belongs to whoever else wants it. Not opened, not tried, nothing to
        // report about it, and no byte travels.
        assert_eq!(state(&sw, "A"), "closed");
        assert_eq!(state(&sw, "B"), "closed");
        assert_eq!(opened(&opens, &a.path), 0, "an off route opens nothing");
        a.send(b"lost");
        assert!(
            b.drain(QUIET).is_empty(),
            "bytes crossed a route that is off"
        );

        // On: both ports came with it, once each, and the bytes cross.
        sw.route_set("LINK", Some(true), None).unwrap();
        assert!(
            wait_until(T, || state(&sw, "A") == "open" && state(&sw, "B") == "open"),
            "{}",
            status(&sw)
        );
        assert_eq!(opened(&opens, &a.path), 1);
        assert_eq!(opened(&opens, &b.path), 1);
        a.drain(QUIET);
        b.drain(QUIET); // whatever "lost" made it into the port while it opened
        a.send(b"north");
        assert_eq!(b.recv(5, T), b"north");
        b.send(b"south");
        assert_eq!(a.recv(5, T), b"south");

        // Off again: put away, not merely quiet.
        sw.route_set("LINK", Some(false), None).unwrap();
        assert!(
            wait_until(T, || state(&sw, "A") == "closed"
                && state(&sw, "B") == "closed"),
            "{}",
            status(&sw)
        );
        a.send(b"after");
        assert!(b.drain(QUIET).is_empty(), "a closed port still forwarded");

        // The same route can come back, and coming back means opening the device again.
        sw.route_set("LINK", Some(true), None).unwrap();
        assert!(
            wait_until(T, || state(&sw, "A") == "open" && state(&sw, "B") == "open"),
            "{}",
            status(&sw)
        );
        assert_eq!(
            opened(&opens, &a.path),
            2,
            "coming on again opened it again"
        );
        a.drain(QUIET);
        b.drain(QUIET); // "after", waiting in the port since it was put away
        a.send(b"again");
        assert_eq!(b.recv(5, T), b"again");
        sw.stop();
    }

    #[test]
    fn a_switch_keeps_the_port_the_two_routes_share_and_puts_away_the_rest() {
        let (mut a, mut b, mut c) = (Device::new(), Device::new(), Device::new());
        let mut cfg = SerialConfig::default();
        for (name, device) in [("A", &a), ("B", &b), ("C", &c)] {
            cfg.ports.insert(name.into(), on_demand(&device.path));
        }
        // The hand-over of design section 6: A talks to B, then to C, and must not go dark in
        // between (a USB re-open of the board's port costs seconds).
        cfg.routes.insert("TO_B".into(), route("A", "B", false));
        cfg.routes.insert("TO_C".into(), route("A", "C", false));
        let opens = Arc::new(Mutex::new(BTreeMap::new()));
        let sw =
            SerialSwitch::start_with_opener(&cfg, 115_200, counting_opener(Arc::clone(&opens)))
                .expect("start the switch");

        sw.route_set("TO_B", Some(true), None).unwrap();
        assert!(
            wait_until(T, || state(&sw, "A") == "open" && state(&sw, "B") == "open"),
            "{}",
            status(&sw)
        );
        assert_eq!(opened(&opens, &a.path), 1);
        assert_eq!(
            opened(&opens, &c.path),
            0,
            "the route that is off opens nothing"
        );
        a.drain(QUIET);
        b.drain(QUIET);

        sw.route_switch("TO_C").unwrap();
        assert_eq!(
            opened(&opens, &a.path),
            1,
            "A is in the route that came on too: it stays open, nobody put it away"
        );
        assert_eq!(state(&sw, "A"), "open");
        assert!(
            wait_until(T, || state(&sw, "B") == "closed"
                && state(&sw, "C") == "open"),
            "{}",
            status(&sw)
        );
        assert_eq!(
            route_field(&sw, "TO_B", "enabled"),
            serde_json::json!(false)
        );

        a.send(b"to-c");
        assert_eq!(c.recv(4, T), b"to-c");
        assert!(
            b.drain(QUIET).is_empty(),
            "the displaced peer still gets bytes"
        );
        sw.stop();
    }

    #[test]
    fn opening_the_ports_of_a_route_reports_the_device_that_is_not_there() {
        let (_a, b) = (Device::new(), Device::new());
        let mut cfg = SerialConfig::default();
        cfg.ports.insert("A".into(), on_demand(NOWHERE));
        cfg.ports.insert("B".into(), on_demand(&b.path));
        cfg.routes.insert("LINK".into(), route("A", "B", false));
        let opens = Arc::new(Mutex::new(BTreeMap::new()));
        let sw =
            SerialSwitch::start_with_opener(&cfg, 115_200, counting_opener(Arc::clone(&opens)))
                .expect("start the switch");

        assert_eq!(state(&sw, "A"), "closed");
        assert_eq!(opened(&opens, NOWHERE), 0, "nobody wanted the port yet");

        // The route comes on even with a device missing (design 3.1: it keeps reopening itself)...
        sw.route_set("LINK", Some(true), None).unwrap();
        // ...and whoever switched it on hears about the missing device in the same call.
        let error = sw.open_route("LINK").expect_err("A is not a device");
        assert!(error.contains(NOWHERE), "{error} must name the path");
        assert_eq!(state(&sw, "A"), "reconnecting", "{error}");
        assert!(opened(&opens, NOWHERE) >= 1, "the open was attempted");

        // The route is the owner's to take off again; both ports end up closed.
        sw.route_set("LINK", Some(false), None).unwrap();
        assert!(
            wait_until(T, || state(&sw, "A") == "closed"
                && state(&sw, "B") == "closed"),
            "{}",
            status(&sw)
        );
        let error = sw
            .open_route("LINK")
            .expect_err("an off route has nothing to open");
        assert!(error.contains("is not on"), "{error}");
        sw.stop();
    }
}
