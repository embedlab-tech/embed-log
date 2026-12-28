//! The sniff sources of the physical ports (design 3.4).
//!
//! A physical port whose `sniff.parser` is not `off` is recorded as two sources —
//! `<PORT>.rx` (the bytes the device sent, i.e. what embed-log read) and `<PORT>.tx` (the bytes
//! embed-log wrote to the device) — plus the virtual merge `<PORT>` of the two.
//!
//! Two things live here:
//!
//! * *which* sources, merges and tabs a config asks for ([`sniff_plan`]).
//!   [`crate::runtime::server`] registers the answer exactly like the sources of `sources:` — same
//!   labels, kinds, writability, line counters, log files, writer tasks, manifest entries, tabs and
//!   export data — so the writer, the session, `hello`, the UI tabs and the HTML export treat a
//!   sniffed port as they treat any other source.
//! * *how* the bytes get there ([`Sniffer`], Unix only): one thread drains
//!   [`crate::serial::SerialSwitch::subscribe_taps`], feeds every chunk to the parser of its port
//!   and hands the decoded lines to the writer queue of `<PORT>.rx` / `<PORT>.tx`, stamped with the
//!   moment the chunk moved. Forwarding never waits for it.
//!
//! What is *not* sniffed:
//! * virtual ports — their bytes belong to a route, not to a device;
//! * the ports a `tunnels:` entry desugars into, which carry `sniff: off` and `on_demand`, so an
//!   existing tunnel config does not suddenly grow session sources.

use crate::config::models::{AppConfig, MergeConfig, PaneConfig, SniffParser, TabConfig};

// Everything below belongs to the record path and the sniffer, which exist only where there is a
// switch to sniff (design section 8).
#[cfg(unix)]
use crate::config::models::ParserConfig;
#[cfg(unix)]
use crate::models::LogEntry;
#[cfg(unix)]
use crate::parsers::{create_parser, StreamParser, CAPTURE_LINE_PREFIX};
#[cfg(unix)]
use chrono::{DateTime, Local};
#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::fmt::Write as _;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::mpsc::RecvTimeoutError;
#[cfg(unix)]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::thread::JoinHandle;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use tokio::sync::mpsc::error::TrySendError;
#[cfg(unix)]
use tokio::sync::mpsc::Sender;
#[cfg(unix)]
use tracing::{debug, info, warn};

/// Pane kind of a sniff source, next to `uart`, `udp`, `file` and `merge`.
pub const SNIFF_KIND: &str = "sniff";

/// Which way the bytes of a sniff source moved, seen from the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SniffDirection {
    /// The device sent them and embed-log read them.
    Rx,
    /// embed-log wrote them to the device.
    Tx,
}

impl SniffDirection {
    /// The word the source name and the UI use for this direction.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rx => "rx",
            Self::Tx => "tx",
        }
    }

    /// Both directions, in the order they are registered (`rx` first: what the device said).
    pub const ALL: [Self; 2] = [Self::Rx, Self::Tx];

    /// Name of the source that records this direction of `port`.
    pub fn source_name(self, port: &str) -> String {
        format!("{port}.{}", self.as_str())
    }

    /// Pane label of the source that records this direction of `port`.
    pub fn label(self, port: &str) -> String {
        format!("{port} {}", self.as_str())
    }
}

impl std::fmt::Display for SniffDirection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One sniff source: `<PORT>.rx` or `<PORT>.tx`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SniffSource {
    /// Source name, e.g. `RDR_COM.rx`.
    pub name: String,
    /// Name of the physical port the bytes came from, e.g. `RDR_COM`.
    pub port: String,
    /// Which way the bytes moved.
    pub direction: SniffDirection,
    /// Pane label shown in the UI.
    pub label: String,
    /// Decoder configured for the port. Never [`SniffParser::Off`] — an unrecorded port has no
    /// sources at all.
    pub parser: SniffParser,
    /// Keep the raw bytes next to the decoded lines, as `parser.raw_capture` of a UART source.
    pub raw_capture: bool,
}

/// Everything the runtime registers on behalf of the `serial:` section.
#[derive(Debug, Clone, Default)]
pub struct SniffPlan {
    /// The `<PORT>.rx` / `<PORT>.tx` sources, ports in config order, `rx` before `tx`.
    pub sources: Vec<SniffSource>,
    /// One `<PORT>` merge per sniffed port, of its two sources.
    pub merges: Vec<MergeConfig>,
    /// One tab per sniffed port, shown only when the config's `ui` lists no tabs of its own.
    pub tabs: Vec<TabConfig>,
}

impl SniffPlan {
    /// True when no port of the config is recorded.
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }
}

/// The sniff sources, merges and tabs of `config`.
///
/// A port is recorded when it is a physical port of `serial.ports` (never a virtual port, never a
/// port desugared from `tunnels:`) and its `sniff.parser` is not `off` — which is the default, so
/// a config that says nothing about sniffing records every port it owns.
pub fn sniff_plan(config: &AppConfig) -> SniffPlan {
    let mut plan = SniffPlan::default();

    for (port, port_config) in &config.serial.ports {
        // `on_demand` is set only by the `tunnels:` desugaring; those ports are opened while their
        // route is on and are not part of the session.
        if port_config.on_demand || port_config.sniff.parser == SniffParser::Off {
            continue;
        }

        let mut members = Vec::with_capacity(SniffDirection::ALL.len());
        for direction in SniffDirection::ALL {
            let name = direction.source_name(port);
            plan.sources.push(SniffSource {
                label: direction.label(port),
                name: name.clone(),
                port: port.clone(),
                direction,
                parser: port_config.sniff.parser,
                raw_capture: port_config.sniff.raw_capture,
            });
            members.push(name);
        }

        plan.merges.push(MergeConfig {
            name: port.clone(),
            label: None,
            of: members,
        });

        // A config that lays out its own tabs decides what the UI shows; the generated tab is
        // only there for the config that asked for a switch and no layout.
        if !config.ui_lists_tabs {
            plan.tabs.push(TabConfig {
                label: port.clone(),
                panes: vec![PaneConfig::Simple(port.clone())],
                rows: Vec::new(),
            });
        }
    }

    plan
}

// ────────────────────────────────────────────────────────────────────────────────────
// The record path: chunks in, lines out.
//
// The whole section is `#[cfg(unix)]`: its only user is the sniffer below, and a run without a
// pseudo-terminal has no switch to sniff.
// ────────────────────────────────────────────────────────────────────────────────────

/// How long the sniffer waits for a chunk before it looks at the stop flag again.
#[cfg(unix)]
const TAP_POLL: Duration = Duration::from_millis(50);
/// Pause before a full writer queue is offered the same record again.
#[cfg(unix)]
const QUEUE_RETRY: Duration = Duration::from_millis(5);

/// The `hex` flavour of `sniff.parser`: one line per chunk, the bytes in lower-case hex.
///
/// Deliberately not a type in [`crate::parsers::create_parser`]: a type there is a *source* parser
/// the loader validates and `embed-log schema` advertises for `sources:`, and `hex` is a choice
/// about sniffing, not about log sources (design 3.4, and `parser_types` in `commands/schema.rs`).
/// It implements the same [`StreamParser`] shape, so the sniffer feeds every flavour one way.
#[cfg(unix)]
#[derive(Debug, Default)]
struct HexChunks;

#[cfg(unix)]
impl StreamParser for HexChunks {
    /// One line for the whole chunk — design section 9 Q3 fixed a `hex` line as *per read*, not
    /// per byte and not per idle gap. An empty chunk carries nothing and makes no line.
    fn feed(&mut self, data: &[u8]) -> Vec<String> {
        if data.is_empty() {
            return Vec::new();
        }
        let mut line = String::with_capacity(data.len() * 3 - 1);
        for (index, byte) in data.iter().enumerate() {
            if index > 0 {
                line.push(' ');
            }
            // Writing into a `String` cannot fail.
            write!(line, "{byte:02x}").expect("hex fits into a String");
        }
        vec![line]
    }
}

/// One Base64 line of [`CAPTURE_LINE_PREFIX`], the way `parser.raw_capture` of a UART source keeps
/// what it read (`embed-log dictionary decode` and the session reader know the prefix).
#[cfg(unix)]
fn capture_line(bytes: &[u8]) -> String {
    use base64::Engine;
    format!(
        "{CAPTURE_LINE_PREFIX}{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// The parser a sniff source decodes with.
///
/// `slip-coap` is the existing SLIP/UDP/CoAP decoder of `crate::parsers`; `hex` is
/// [`HexChunks`]; `off` never reaches a source ([`sniff_plan`] creates none for it) and falls back
/// to the default decoder rather than to nothing.
#[cfg(unix)]
fn create_sniff_parser(parser: SniffParser) -> Box<dyn StreamParser> {
    match parser {
        SniffParser::Hex => Box::new(HexChunks),
        SniffParser::SlipCoap | SniffParser::Off => create_parser(&ParserConfig {
            parser_type: "slip-coap".to_string(),
            ..ParserConfig::default()
        }),
    }
}

/// The decoder of one sniff source: its parser, its raw-capture switch and the source name its
/// records carry.
///
/// One recorder belongs to exactly one `(port, direction)` pair, which is what keeps a SLIP frame
/// split across two chunks together: the halves of `rx` are never glued to a chunk of `tx`.
#[cfg(unix)]
struct Recorder {
    source: String,
    parser: Box<dyn StreamParser>,
    raw_capture: bool,
}

#[cfg(unix)]
impl Recorder {
    fn new(source: &SniffSource) -> Self {
        Self {
            source: source.name.clone(),
            parser: create_sniff_parser(source.parser),
            raw_capture: source.raw_capture,
        }
    }

    /// The records one chunk of this source produces, all stamped `at` — the moment the bytes moved
    /// (design 3.4), which is why it comes from the tap instead of being taken here.
    fn record(&mut self, at: DateTime<Local>, data: &[u8]) -> Vec<LogEntry> {
        let mut lines = Vec::new();
        if self.raw_capture {
            lines.push(capture_line(data));
        }
        lines.extend(self.parser.feed(data));
        lines
            .into_iter()
            .map(|line| LogEntry::new(at, self.source.clone(), line))
            .collect()
    }
}

// ────────────────────────────────────────────────────────────────────────────────────
// The sniffer: the switch's taps, turned into session records (Unix only: no pty, no switch)
// ────────────────────────────────────────────────────────────────────────────────────

/// Which way a tap moved, as the sniff source that records it.
#[cfg(unix)]
impl From<crate::serial::TapDirection> for SniffDirection {
    fn from(direction: crate::serial::TapDirection) -> Self {
        match direction {
            crate::serial::TapDirection::Rx => Self::Rx,
            crate::serial::TapDirection::Tx => Self::Tx,
        }
    }
}

/// The sniffer of one run: the switch's taps in, session records out (design 3.4).
///
/// It is one thread of its own behind the bounded tap queue the switch hands out, so forwarding
/// pays nothing for a sniffed port: the data path already pushed the chunk into that queue and
/// never looks back. A sniffer that falls behind therefore costs records of its own — the port's
/// `sniff_dropped` counter says how many — and never a byte of a route.
///
/// [`crate::runtime::server`] starts one per run and stops it before the session closes; a sniffer
/// that is dropped without being stopped still leaves the thread, on its own.
#[cfg(unix)]
pub struct Sniffer {
    /// Raised by `stop`/`Drop`; the worker checks it between chunks and while it waits for a queue.
    stop: Arc<AtomicBool>,
    /// `None` when there was nothing to record, so no thread was ever started.
    worker: Mutex<Option<JoinHandle<()>>>,
}

#[cfg(unix)]
impl Sniffer {
    /// Drain the taps of `switch` and record every chunk of a planned source.
    ///
    /// `sinks` maps a source name (`RDR_COM.rx`) to the writer queue the runtime made for it; a
    /// planned source without a queue and a tapped port without a plan are both ignored, so the
    /// two sides do not have to agree exactly. Without a single source to record, no thread and no
    /// tap subscription is made at all.
    pub fn start(
        switch: &crate::serial::SerialSwitch,
        plan: &SniffPlan,
        sinks: HashMap<String, Sender<LogEntry>>,
    ) -> anyhow::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let mut recorders: HashMap<String, Recorder> = plan
            .sources
            .iter()
            .filter(|src| sinks.contains_key(&src.name))
            .map(|src| (src.name.clone(), Recorder::new(src)))
            .collect();
        if recorders.is_empty() {
            return Ok(Self {
                stop,
                worker: Mutex::new(None),
            });
        }

        let taps = switch.subscribe_taps();
        let names: Vec<String> = recorders.keys().cloned().collect();
        let worker_stop = Arc::clone(&stop);
        let worker = std::thread::Builder::new()
            .name("serial-sniff".to_string())
            .spawn(move || sniff_loop(&taps, &sinks, &mut recorders, &worker_stop))
            .map_err(|e| anyhow::anyhow!("cannot start the serial sniffer thread: {e}"))?;
        info!(
            "[serial] sniffing {} source(s): {}",
            names.len(),
            names.join(", ")
        );
        Ok(Self {
            stop,
            worker: Mutex::new(Some(worker)),
        })
    }

    /// Whether a thread is still draining the taps (`false` once it was stopped, or when the plan
    /// had nothing to record).
    pub fn is_running(&self) -> bool {
        self.worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Stop the sniffer and wait for its thread: the queues of the run lose their last sniff
    /// sender before the session is closed. Idempotent.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            if worker.join().is_err() {
                warn!("[serial] the sniffer thread panicked");
            }
        }
    }
}

#[cfg(unix)]
impl std::fmt::Debug for Sniffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sniffer")
            .field("stopped", &self.stop.load(Ordering::Relaxed))
            .field(
                "running",
                &self
                    .worker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some(),
            )
            .finish()
    }
}

#[cfg(unix)]
impl Drop for Sniffer {
    fn drop(&mut self) {
        // A sniffer nobody stopped must not outlive the run. The flag is enough for the thread to
        // leave by itself; joining here could block a `Drop` that runs inside the async runtime.
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// The sniffer thread's body: one chunk at a time, into the recorder and queue of its own source.
#[cfg(unix)]
fn sniff_loop(
    taps: &std::sync::mpsc::Receiver<crate::serial::Tap>,
    sinks: &HashMap<String, Sender<LogEntry>>,
    recorders: &mut HashMap<String, Recorder>,
    stop: &AtomicBool,
) {
    while !stop.load(Ordering::SeqCst) {
        let tap = match taps.recv_timeout(TAP_POLL) {
            Ok(tap) => tap,
            Err(RecvTimeoutError::Timeout) => continue,
            // The switch is gone, so the run is over: there is nothing left to tap.
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let source = SniffDirection::from(tap.direction).source_name(&tap.port);
        let (Some(recorder), Some(sender)) = (recorders.get_mut(&source), sinks.get(&source))
        else {
            // A port of the switch that nobody asked to record.
            continue;
        };
        for entry in recorder.record(tap.at, &tap.data) {
            match hand_over(sender, entry, stop) {
                Handed::WriterGone => {
                    debug!("[serial sniff] the writer of {source} is gone; the sniffer leaves");
                    return;
                }
                Handed::Full => break,
                Handed::Delivered => {}
            }
        }
    }
}

/// What happened to one record on its way to its writer.
#[cfg(unix)]
enum Handed {
    /// The writer took it.
    Delivered,
    /// Its queue stayed full and the run is ending, so the record was given up on.
    Full,
    /// The writer is gone; there is nowhere left to record.
    WriterGone,
}

/// Hand one record to its writer.
///
/// While the run goes on this waits for room (back-pressure from a slow writer, never from the
/// ports); once `stop` is raised it gives the record up instead of hanging the shutdown.
#[cfg(unix)]
fn hand_over(sender: &Sender<LogEntry>, entry: LogEntry, stop: &AtomicBool) -> Handed {
    let mut entry = entry;
    loop {
        match sender.try_send(entry) {
            Ok(()) => return Handed::Delivered,
            Err(TrySendError::Closed(_)) => return Handed::WriterGone,
            Err(TrySendError::Full(waiting)) => {
                if stop.load(Ordering::SeqCst) {
                    debug!(
                        "[serial sniff] {} is full while the run closes; the record is dropped",
                        waiting.source
                    );
                    return Handed::Full;
                }
                std::thread::sleep(QUEUE_RETRY);
                entry = waiting;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::models::{PhysicalPortConfig, SniffConfig, VirtualPortConfig};

    fn port(parser: SniffParser, raw_capture: bool) -> PhysicalPortConfig {
        PhysicalPortConfig {
            path: "/dev/p".to_string(),
            baud: None,
            sniff: SniffConfig {
                parser,
                raw_capture,
            },
            on_demand: false,
        }
    }

    fn config_with(ports: [(&str, PhysicalPortConfig); 2]) -> AppConfig {
        let mut config = AppConfig::default();
        for (name, port) in ports {
            config
                .serial
                .ports
                .insert(name.to_string(), PhysicalPortConfig { ..port });
        }
        config
    }

    #[test]
    fn every_recorded_port_gives_two_sources_and_one_merge() {
        let config = config_with([
            ("A", port(SniffParser::SlipCoap, false)),
            ("B", port(SniffParser::Hex, true)),
        ]);
        let plan = sniff_plan(&config);

        let names: Vec<&str> = plan.sources.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["A.rx", "A.tx", "B.rx", "B.tx"],
            "ports in config order"
        );

        let rx = &plan.sources[0];
        assert_eq!(
            (rx.port.as_str(), rx.direction, rx.label.as_str()),
            ("A", SniffDirection::Rx, "A rx")
        );
        assert_eq!(rx.parser, SniffParser::SlipCoap);
        assert!(!rx.raw_capture);
        let hex_tx = &plan.sources[3];
        assert_eq!(
            (
                hex_tx.port.as_str(),
                hex_tx.direction,
                hex_tx.label.as_str()
            ),
            ("B", SniffDirection::Tx, "B tx")
        );
        assert_eq!(hex_tx.parser, SniffParser::Hex);
        assert!(
            hex_tx.raw_capture,
            "the raw capture of the port reaches the source"
        );

        assert_eq!(plan.merges.len(), 2);
        assert_eq!(plan.merges[0].name, "A");
        assert_eq!(plan.merges[0].of, ["A.rx", "A.tx"]);
        assert_eq!(plan.merges[1].of, ["B.rx", "B.tx"]);
    }

    #[test]
    fn an_unrecorded_port_creates_nothing() {
        let mut config = config_with([
            ("QUIET", port(SniffParser::Off, false)),
            ("LOUD", port(SniffParser::SlipCoap, false)),
        ]);
        config.serial.ports.insert(
            "TUNNEL.a".to_string(),
            PhysicalPortConfig {
                on_demand: true,
                ..port(SniffParser::SlipCoap, false)
            },
        );
        config.serial.virtual_ports.insert(
            "ST".to_string(),
            VirtualPortConfig {
                link: "/tmp/st".to_string(),
            },
        );

        let plan = sniff_plan(&config);
        let names: Vec<&str> = plan.sources.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["LOUD.rx", "LOUD.tx"],
            "off and on-demand ports give up"
        );
        assert!(plan.merges.iter().all(|m| m.name == "LOUD"));
        assert!(plan.tabs.iter().all(|t| t.label == "LOUD"));
        for forbidden in [
            "QUIET",
            "QUIET.rx",
            "QUIET.tx",
            "ST",
            "ST.rx",
            "TUNNEL.a.rx",
        ] {
            assert!(
                !names.contains(&forbidden) && !plan.merges.iter().any(|m| m.name == forbidden),
                "{forbidden} must not be registered"
            );
        }
    }

    #[test]
    fn a_config_that_records_nothing_plans_nothing() {
        assert!(sniff_plan(&AppConfig::default()).is_empty());
        let mut config = AppConfig::default();
        config
            .serial
            .ports
            .insert("P".to_string(), port(SniffParser::Off, false));
        assert!(sniff_plan(&config).is_empty());
    }

    #[test]
    fn one_tab_per_port_until_the_config_lists_tabs() {
        let config = config_with([
            ("A", port(SniffParser::SlipCoap, false)),
            ("B", port(SniffParser::Hex, false)),
        ]);
        let plan = sniff_plan(&config);
        let labels: Vec<&str> = plan.tabs.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["A", "B"]);
        assert_eq!(plan.tabs[0].panes[0].source_name(), "A", "the port's merge");

        let mut laid_out = config_with([
            ("A", port(SniffParser::SlipCoap, false)),
            ("B", port(SniffParser::Hex, false)),
        ]);
        laid_out.ui_lists_tabs = true;
        assert!(
            sniff_plan(&laid_out).tabs.is_empty(),
            "a config that lays out its own tabs keeps its layout"
        );
        assert_eq!(
            sniff_plan(&laid_out).sources.len(),
            4,
            "but it is still recorded"
        );
    }

    #[test]
    fn direction_names_are_the_words_of_the_source_names() {
        assert_eq!(SniffDirection::Rx.as_str(), "rx");
        assert_eq!(SniffDirection::Tx.as_str(), "tx");
        assert_eq!(SniffDirection::Tx.source_name("P"), "P.tx");
        assert_eq!(SniffDirection::Rx.label("P"), "P rx");
        assert_eq!(
            SniffDirection::ALL,
            [SniffDirection::Rx, SniffDirection::Tx]
        );
    }
}

/// The record path and the sniffer thread: parsers, timestamps, direction split, and the pump
/// against a real switch with pty pairs standing in for the devices (as `switchboard`'s tests do).
#[cfg(all(test, unix))]
mod sniffer_tests {
    use super::*;
    use crate::config::models::{
        PhysicalPortConfig, RouteConfig, SerialConfig, SniffConfig, TunnelDirection,
        VirtualPortConfig,
    };
    use crate::serial::{SerialSwitch, TapDirection};
    use serialport::{SerialPort, TTYPort};
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::Receiver;
    use std::time::Instant;

    /// The writer queue of one sniff source, as the runtime hands it to the sniffer.
    type Queue = tokio::sync::mpsc::Receiver<LogEntry>;

    const T: Duration = Duration::from_secs(3);
    const SLIP_END: u8 = 0xC0;

    fn source(
        name: &str,
        port: &str,
        direction: SniffDirection,
        parser: SniffParser,
        raw_capture: bool,
    ) -> SniffSource {
        SniffSource {
            name: name.to_string(),
            port: port.to_string(),
            direction,
            label: format!("{port} {}", direction.as_str()),
            parser,
            raw_capture,
        }
    }

    /// A CON GET /core with `message_id`, wrapped in one SLIP frame (the bench's wire format).
    fn frame(message_id: u16) -> Vec<u8> {
        let coap: &[u8] = &[
            0x40,
            0x01,
            (message_id >> 8) as u8,
            message_id as u8,
            0xb4,
            b'c',
            b'o',
            b'r',
            b'e',
        ];
        let mut udp = Vec::new();
        udp.extend_from_slice(&5683u16.to_be_bytes());
        udp.extend_from_slice(&5683u16.to_be_bytes());
        udp.extend_from_slice(&((8 + coap.len()) as u16).to_be_bytes());
        udp.extend_from_slice(&[0, 0]);
        udp.extend_from_slice(coap);
        let mut framed = vec![SLIP_END];
        framed.extend_from_slice(&udp);
        framed.push(SLIP_END);
        framed
    }

    /// What a recorder makes of one chunk, as `(source, message)` pairs.
    fn lines(records: &[LogEntry]) -> Vec<(String, String)> {
        records
            .iter()
            .map(|r| (r.source.clone(), r.message.clone()))
            .collect()
    }

    #[test]
    fn the_hex_flavour_gives_exactly_one_line_per_chunk() {
        let at = Local::now();
        let mut recorder = Recorder::new(&source(
            "HEX.rx",
            "HEX",
            SniffDirection::Rx,
            SniffParser::Hex,
            false,
        ));

        let records = recorder.record(at, &[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(
            lines(&records),
            vec![("HEX.rx".to_string(), "de ad be ef".to_string())],
            "one line, lower-case hex, the source it belongs to"
        );
        assert_eq!(records[0].timestamp, at, "stamped when the bytes moved");

        // A second chunk is a second line, never a continuation of the first.
        assert_eq!(recorder.record(at, &[0x01, 0xff])[0].message, "01 ff");
        // Nothing came, nothing is recorded.
        assert!(recorder.record(at, &[]).is_empty());
    }

    #[test]
    fn the_slip_coap_flavour_decodes_a_frame_and_keeps_its_state() {
        let at = Local::now();
        let mut recorder = Recorder::new(&source(
            "SLIP.rx",
            "SLIP",
            SniffDirection::Rx,
            SniffParser::SlipCoap,
            false,
        ));
        let whole = frame(0x1234);

        // A frame that arrives in two reads is one line — and it is not there before the last byte.
        let half = whole.len() / 2;
        assert!(
            recorder.record(at, &whole[..half]).is_empty(),
            "a half frame is not a line yet"
        );
        let records = recorder.record(at, &whole[half..]);
        assert_eq!(records.len(), 1, "the two halves make one line");
        let message = &records[0].message;
        for needle in ["c:GET", "1234", "core"] {
            assert!(message.contains(needle), "{message} lacks {needle}");
        }
        assert_eq!(records[0].source, "SLIP.rx");
    }

    #[test]
    fn the_two_directions_of_a_port_never_share_a_frame() {
        let at = Local::now();
        let mut rx = Recorder::new(&source(
            "A.rx",
            "A",
            SniffDirection::Rx,
            SniffParser::SlipCoap,
            false,
        ));
        let mut tx = Recorder::new(&source(
            "A.tx",
            "A",
            SniffDirection::Tx,
            SniffParser::SlipCoap,
            false,
        ));
        let whole = frame(0x0bee);
        let third = whole.len() / 3;

        // One frame, its three thirds delivered to two different recorders: no recorder ever sees
        // the whole of it, so the frame is never decoded as if it had.
        let mut said = lines(&rx.record(at, &whole[..third]));
        said.extend(lines(&tx.record(at, &whole[third..2 * third])));
        said.extend(lines(&tx.record(at, &whole[2 * third..])));
        assert!(
            said.iter().all(|(_, m)| !m.contains("c:GET")),
            "a frame of rx never finishes in tx: {said:?}"
        );
        assert!(
            rx.record(at, b"").is_empty() && tx.record(at, b"").is_empty(),
            "no recorder holds a line for the other's bytes"
        );
    }

    #[test]
    fn raw_capture_keeps_the_bytes_next_to_the_decoded_line() {
        use base64::Engine;

        let at = Local::now();
        let whole = frame(0x0042);
        let mut captured = Recorder::new(&source(
            "A.rx",
            "A",
            SniffDirection::Rx,
            SniffParser::SlipCoap,
            true,
        ));
        let records = captured.record(at, &whole);
        assert_eq!(records.len(), 2, "the bytes first, then what they say");
        let payload = records[0]
            .message
            .strip_prefix(CAPTURE_LINE_PREFIX)
            .unwrap_or_else(|| panic!("{} is not a capture line", records[0].message));
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(payload)
                .expect("the capture line is Base64"),
            whole,
            "the chunk exactly as it moved"
        );
        assert!(records[1].message.contains("c:GET"));
        assert_eq!(
            (records[0].timestamp, records[1].timestamp),
            (at, at),
            "one chunk, one moment"
        );

        let mut plain = Recorder::new(&source(
            "A.rx",
            "A",
            SniffDirection::Rx,
            SniffParser::SlipCoap,
            false,
        ));
        let records = plain.record(at, &whole);
        assert_eq!(records.len(), 1, "off by default: no capture line");
        assert!(!records[0].message.starts_with(CAPTURE_LINE_PREFIX));
    }

    #[test]
    fn a_port_nobody_off_records_the_default_way() {
        // `sniff_plan` never builds a source whose parser is `off`; a recorder handed one still
        // decodes like the default instead of swallowing the chunk.
        let mut recorder = Recorder::new(&source(
            "A.rx",
            "A",
            SniffDirection::Rx,
            SniffParser::Off,
            false,
        ));
        let records = recorder.record(Local::now(), &frame(0x0001));
        assert_eq!(records.len(), 1);
        assert!(records[0].message.contains("c:GET"));
    }

    // ── the pump, over a real switch ────────────────────────────────────────────────

    /// A pty pair standing in for a serial device: `path` is what embed-log opens, `master` is the
    /// board on the other end of the wire.
    struct Device {
        master: TTYPort,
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

        fn send(&mut self, data: &[u8]) {
            self.master.write_all(data).unwrap();
            self.master.flush().unwrap();
        }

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
            std::env::temp_dir().join(format!("el-sniff-{tag}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// One physical port, one virtual port, one route between them that is on.
    struct Bench {
        device: Device,
        switch: SerialSwitch,
        dir: PathBuf,
    }

    fn bench(tag: &str) -> Bench {
        let device = Device::new();
        let dir = temp_dir(tag);
        let config = SerialConfig {
            ports: [(
                "A".to_string(),
                PhysicalPortConfig {
                    path: device.path.clone(),
                    baud: None,
                    sniff: SniffConfig::default(),
                    on_demand: false,
                },
            )]
            .into_iter()
            .collect(),
            virtual_ports: [(
                "ST".to_string(),
                VirtualPortConfig {
                    link: dir.join("st").to_string_lossy().into_owned(),
                },
            )]
            .into_iter()
            .collect(),
            routes: [(
                "R".to_string(),
                RouteConfig {
                    a: "A".to_string(),
                    b: "ST".to_string(),
                    direction: TunnelDirection::Both,
                    enabled: true,
                },
            )]
            .into_iter()
            .collect(),
        };
        let switch = SerialSwitch::start(&config, 115200).expect("the switch comes up");
        Bench {
            device,
            switch,
            dir,
        }
    }

    /// The two queues of one port, as the runtime hands them to the sniffer.
    fn queues() -> (HashMap<String, Sender<LogEntry>>, (Queue, Queue)) {
        let (rx_tx, rx_rx) = tokio::sync::mpsc::channel::<LogEntry>(64);
        let (tx_tx, tx_rx) = tokio::sync::mpsc::channel::<LogEntry>(64);
        let mut sinks = HashMap::new();
        sinks.insert("A.rx".to_string(), rx_tx);
        sinks.insert("A.tx".to_string(), tx_tx);
        (sinks, (rx_rx, tx_rx))
    }

    /// Every record waiting in a queue right now.
    fn drained(queue: &mut Queue) -> Vec<LogEntry> {
        let mut got = Vec::new();
        while let Ok(entry) = queue.try_recv() {
            got.push(entry);
        }
        got
    }

    /// Drain `queue` until one of its records says `needle` (or the patience of the bench runs out).
    fn wait_for(queue: &mut Queue, needle: &str) -> Vec<LogEntry> {
        let deadline = Instant::now() + T;
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            seen.extend(drained(queue));
            if seen.iter().any(|r| r.message.contains(needle)) {
                return seen;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        seen
    }

    #[test]
    fn the_pump_records_both_directions_with_the_time_the_bytes_moved() {
        let mut bench = bench("pump-both");
        let mut station = Station::open(&bench.dir.join("st"));
        let (sinks, (mut rx, mut tx)) = queues();
        let plan = SniffPlan {
            sources: vec![
                source(
                    "A.rx",
                    "A",
                    SniffDirection::Rx,
                    SniffParser::SlipCoap,
                    false,
                ),
                source(
                    "A.tx",
                    "A",
                    SniffDirection::Tx,
                    SniffParser::SlipCoap,
                    false,
                ),
            ],
            merges: vec![],
            tabs: vec![],
        };
        let sniffer = Sniffer::start(&bench.switch, &plan, sinks).expect("the sniffer starts");

        // The board speaks: rx record, and the route carries the same bytes.
        let before = Local::now();
        bench.device.send(&frame(0x1234));
        assert_eq!(
            station.recv(frame(0x1234).len(), T),
            frame(0x1234),
            "sniffing leaves the route alone"
        );
        let rx_seen = wait_for(&mut rx, "1234");
        let after = Local::now();
        assert!(
            rx_seen
                .iter()
                .any(|r| r.source == "A.rx" && r.message.contains("c:GET")),
            "rx: {:?}",
            lines(&rx_seen)
        );
        let stamp = &rx_seen
            .iter()
            .find(|r| r.message.contains("1234"))
            .unwrap()
            .timestamp;
        assert!(
            *stamp >= before - chrono::Duration::milliseconds(50)
                && *stamp <= after + chrono::Duration::milliseconds(50),
            "{stamp} is not the moment the bytes were read (between {before} and {after})"
        );

        // The station answers: the record is a tx one, and it says so.
        let reply = frame(0x0bee);
        station.send(&reply);
        assert_eq!(bench.device.recv(reply.len(), T), reply);
        let tx_seen = wait_for(&mut tx, "0bee");
        assert!(
            tx_seen
                .iter()
                .any(|r| r.source == "A.tx" && r.message.contains("c:GET")),
            "tx: {:?}",
            lines(&tx_seen)
        );
        assert!(
            tx_seen.iter().all(|r| !r.message.contains("1234")),
            "the directions are not mixed up: tx {:?}",
            lines(&tx_seen)
        );
        assert!(
            rx_seen.iter().all(|r| !r.message.contains("0bee")),
            "the directions are not mixed up: rx {:?}",
            lines(&rx_seen)
        );

        sniffer.stop();
        // After the stop, the route still forwards and nothing new is recorded.
        bench.device.send(&frame(0x7777));
        assert_eq!(
            station.recv(frame(0x7777).len(), T),
            frame(0x7777),
            "a stopped sniffer still leaves the route working"
        );
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            drained(&mut rx).iter().all(|r| !r.message.contains("7777")),
            "a stopped sniffer records nothing"
        );
        sniffer.stop();
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
            ),
            "stopping gives the writer back the only copy of its queue"
        );
        bench.switch.stop();
    }

    #[test]
    fn a_tapped_port_nobody_plans_for_costs_nothing_and_blocks_nothing() {
        let mut bench = bench("pump-unplanned");
        let mut station = Station::open(&bench.dir.join("st"));
        let (mut sinks, (_rx, _tx)) = queues();
        // The queues are there, the plan is for another port: the taps are read and ignored.
        let spare = sinks["A.rx"].clone();
        sinks.insert("OTHER.rx".to_string(), spare);
        let plan = SniffPlan {
            sources: vec![source(
                "OTHER.rx",
                "OTHER",
                SniffDirection::Rx,
                SniffParser::Hex,
                false,
            )],
            merges: vec![],
            tabs: vec![],
        };
        let sniffer = Sniffer::start(&bench.switch, &plan, sinks).expect("the sniffer starts");

        bench.device.send(b"not for the record");
        assert_eq!(
            station.recv(18, T),
            b"not for the record".to_vec(),
            "the route still forwards"
        );
        let started = Instant::now();
        sniffer.stop();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stopping an idle sniffer is quick"
        );
        bench.switch.stop();
    }

    #[test]
    fn a_full_record_queue_costs_the_record_not_the_bench() {
        let mut bench = bench("pump-full");
        let mut station = Station::open(&bench.dir.join("st"));
        // Room for one record, and the test keeps it filled: the sniffer parks on a full queue
        // while the route behind it carries on.
        let (queue_tx, mut queue_rx) = tokio::sync::mpsc::channel::<LogEntry>(1);
        queue_tx
            .try_send(LogEntry::new(Local::now(), "A.tx", "kept in the way"))
            .expect("the queue is empty");
        let mut sinks = HashMap::new();
        sinks.insert("A.tx".to_string(), queue_tx);
        let plan = SniffPlan {
            sources: vec![source(
                "A.tx",
                "A",
                SniffDirection::Tx,
                SniffParser::Hex,
                false,
            )],
            merges: vec![],
            tabs: vec![],
        };
        let sniffer = Sniffer::start(&bench.switch, &plan, sinks).expect("the sniffer starts");

        let chunks: Vec<u8> = (0..20u8).flat_map(|chunk| [chunk; 4]).collect();
        for piece in chunks.chunks(4) {
            station.send(piece);
        }
        assert_eq!(
            bench.device.recv(chunks.len(), T),
            chunks,
            "20 chunks forward while the sniffer cannot keep up"
        );
        assert_eq!(
            queue_rx
                .try_recv()
                .expect("the queue still holds what we put in")
                .message,
            "kept in the way",
            "the record of a full queue never pushed its way in"
        );

        let started = Instant::now();
        sniffer.stop();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stop does not wait for a queue nobody drains: {:?}",
            started.elapsed()
        );
        bench.switch.stop();
    }

    #[test]
    fn a_dropped_sniffer_leaves_without_being_stopped() {
        let bench = bench("pump-drop");
        let (sinks, (mut rx, _tx)) = queues();
        let plan = SniffPlan {
            sources: vec![source(
                "A.rx",
                "A",
                SniffDirection::Rx,
                SniffParser::Hex,
                false,
            )],
            merges: vec![],
            tabs: vec![],
        };
        let sniffer = Sniffer::start(&bench.switch, &plan, sinks).expect("the sniffer starts");
        drop(sniffer);

        // The sniffer thread held the last clone of every queue; once it is gone the queue closes,
        // which is how a run ends up with no writer stuck on a sniffer nobody owns.
        let deadline = Instant::now() + T;
        loop {
            match rx.try_recv() {
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
                Ok(entry) => panic!("the dropped sniffer still records {:?}", entry.message),
                Err(_) if Instant::now() > deadline => panic!("the dropped sniffer never left"),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        bench.switch.stop();
    }

    #[test]
    fn a_plan_with_no_queue_starts_no_thread() {
        let bench = bench("pump-empty");
        let sniffer =
            Sniffer::start(&bench.switch, &SniffPlan::default(), HashMap::new()).expect("nothing");
        assert!(!sniffer.is_running(), "nothing to record, nothing to run");
        sniffer.stop();
        bench.switch.stop();
    }

    #[test]
    fn a_tap_turns_into_the_source_of_its_own_direction() {
        assert_eq!(
            SniffDirection::from(TapDirection::Rx).source_name("A"),
            "A.rx"
        );
        assert_eq!(
            SniffDirection::from(TapDirection::Tx).source_name("A"),
            "A.tx"
        );
    }
}
