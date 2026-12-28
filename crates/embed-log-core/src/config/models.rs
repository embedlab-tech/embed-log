use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::models::TimestampMode;

use super::policy::{InstrumentMode, InstrumentPolicy, OnExit, RecordConfig};

/// One log level of a level profile, e.g. `err` / "Error".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LevelDefinition {
    /// Stable identifier stored in records (`level` field) and used by the UI filter.
    pub id: String,
    /// Display name; defaults to `id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Regex matched against the ANSI-stripped line. Required unless the
    /// profile uses a single `pattern` with a named `level` group.
    #[serde(rename = "match", default, skip_serializing_if = "Option::is_none")]
    pub match_regex: Option<String>,
    /// CSS color (`#rgb`, `#rrggbb`, a color name or `var(--theme-variable)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Whether the level is shown before the viewer changes the filter.
    #[serde(default = "LevelDefinition::default_visible")]
    pub default_visible: bool,
}

impl LevelDefinition {
    fn default_visible() -> bool {
        true
    }
}

/// What happens to a line that matches no level.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnmatchedLevel {
    /// The line has no level ("No level" in the UI).
    #[default]
    None,
    /// The line takes the level of the previous leveled line of the same source.
    Inherit,
}

/// How to detect log levels in a source's lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LevelProfile {
    /// Ordered by importance; with per-level `match` the first match wins.
    pub levels: Vec<LevelDefinition>,
    #[serde(default)]
    pub case_insensitive: bool,
    /// Alternative to per-level `match`: one regex with a named group `level`
    /// whose text (or its alias) is a level `id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<String, String>,
    #[serde(default)]
    pub unmatched: UnmatchedLevel,
    /// Lines matching this regex always take the previous line's level
    /// (multi-line messages, hexdumps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<String>,
}

/// `levels:` of a source: a profile name (`zephyr`, `off` or a key of
/// `level_profiles`) or an inline profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SourceLevels {
    Named(String),
    Inline(LevelProfile),
}

/// One dictionary path (legacy format) or an ordered list; the first is preferred.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DictionaryPaths {
    Single(String),
    Multiple(Vec<String>),
}

impl DictionaryPaths {
    pub fn paths(&self) -> &[String] {
        match self {
            Self::Single(path) => std::slice::from_ref(path),
            Self::Multiple(paths) => paths,
        }
    }

    pub fn paths_mut(&mut self) -> &mut [String] {
        match self {
            Self::Single(path) => std::slice::from_mut(path),
            Self::Multiple(paths) => paths,
        }
    }
}

impl std::ops::Deref for DictionaryPaths {
    type Target = str;

    fn deref(&self) -> &str {
        self.paths().first().map(String::as_str).unwrap_or_default()
    }
}

impl From<String> for DictionaryPaths {
    fn from(path: String) -> Self {
        Self::Single(path)
    }
}

/// How a dictionary names the firmware it belongs to, so the dictionary can follow the device.
/// The firmware sends an identity line on the UART; the dictionary stores the same value in a field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityConfig {
    /// Matches a complete raw UART line (without its line ending). Group 1 is the identity.
    pub line_regex: String,
    /// The dictionary JSON field that holds the same identity as a string.
    pub db_field: String,
}

/// Parser configuration attached to a source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParserConfig {
    #[serde(rename = "type", default = "ParserConfig::default_type")]
    pub parser_type: String,
    /// Path or ordered paths to Zephyr dictionary-logging databases. Required when
    /// `type: zephyr-dict` (binary) or `zephyr-dict-hex`; ignored otherwise.
    #[serde(default)]
    pub database: Option<DictionaryPaths>,
    /// Set by the loader when `database` named a folder: the folder itself. `database`
    /// then holds the dictionary files found in it, newest build first.
    #[serde(skip)]
    pub database_folder: Option<String>,
    /// Follow the firmware: switch to the dictionary whose identity the device sends.
    /// Only for the binary `zephyr-dict` parser on a UART source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<IdentityConfig>,
    /// Reload the active dictionary file automatically when a rebuild overwrites
    /// it. Only for `zephyr-dict` / `zephyr-dict-hex`; needs the control API.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub watch: bool,
    /// Also write every received byte to the `.log` as `[dict-capture:v1] <base64>`
    /// lines, in arrival order, next to the decoded text. Only for `zephyr-dict`
    /// (binary). `embed-log dictionary decode` replays them, so a stream the live
    /// decoder lost can be analysed offline.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub raw_capture: bool,
    /// TSDL metadata file for `zephyr-trace`, resolved relative to the config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<String>,
    /// Link wrapping for `zephyr-trace`: `stream` (default) or `swo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

impl ParserConfig {
    fn default_type() -> String {
        "text".to_string()
    }
}

impl Default for ParserConfig {
    fn default() -> Self {
        Self {
            parser_type: "text".to_string(),
            database: None,
            database_folder: None,
            identity: None,
            watch: false,
            raw_capture: false,
            metadata: None,
            link: None,
        }
    }
}

/// A single log source definition from the config file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub source_type: String, // "uart", "udp", "file", "tcp"
    #[serde(default)]
    pub port: serde_yaml::Value, // string for uart/file, int for udp, {host, port} for tcp
    #[serde(default)]
    pub parser: ParserConfig,
    pub baudrate: Option<u32>,
    // label
    pub label: Option<String>,
    /// Log level detection; `None` means the built-in `zephyr` profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub levels: Option<SourceLevels>,
    /// Instrument driver; only for `type: instrument`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    /// Instrument mode; only for `type: instrument`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<InstrumentMode>,
    /// Configured start voltage in millivolts; only for `type: instrument`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voltage_mv: Option<u32>,
    /// What happens on normal exit; only for `type: instrument`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_exit: Option<OnExit>,
    /// Instrument policy; only for `type: instrument`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<InstrumentPolicy>,
    /// Recording settings; only for `type: instrument`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<RecordConfig>,
}

impl SourceConfig {
    /// `(host, port)` of a `tcp` source, stored together in `port`.
    pub fn tcp_endpoint(&self) -> Option<(String, u16)> {
        let map = self.port.as_mapping()?;
        let host = map
            .get(serde_yaml::Value::String("host".to_string()))?
            .as_str()?
            .to_string();
        let port = map
            .get(serde_yaml::Value::String("port".to_string()))?
            .as_u64()?;
        u16::try_from(port).ok().map(|port| (host, port))
    }
}

/// Frontend plugin definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrontendPluginDefinition {
    pub builtin: Option<String>,
    pub path: Option<String>,
}

/// Per-pane plugin configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PanePluginConfig {
    pub name: String,
    #[serde(default)]
    pub options: HashMap<String, serde_yaml::Value>,
}

impl PanePluginConfig {
    /// Return a stable signature for comparing plugin sets across tabs.
    pub fn signature(&self) -> String {
        serde_json::to_string(&self.options).unwrap_or_default()
    }
}

/// A pane within a tab — references a source and optional plugins.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PaneConfig {
    /// Simple form: just a source name string.
    Simple(String),
    /// Full form: source + plugins.
    Detailed {
        source: String,
        #[serde(default)]
        plugins: Vec<PanePluginEntry>,
    },
}

impl PaneConfig {
    pub fn source_name(&self) -> &str {
        match self {
            Self::Simple(s) => s,
            Self::Detailed { source, .. } => source,
        }
    }
}

/// A plugin entry in a pane config — either a bare name or a {name, options} dict.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PanePluginEntry {
    Name(String),
    Detailed(PanePluginConfig),
}

/// One row of a tab in the window space. Heights are percentages of the tab
/// and widths are proportions scaled to 100.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RowConfig {
    pub views: Vec<String>,
    pub height: f64,
    pub widths: Vec<f64>,
}

/// A tab in the UI, containing 1–3 panes per row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabConfig {
    pub label: String,
    pub panes: Vec<PaneConfig>,
    /// Normalized rows when the tab was configured with `rows`; empty for
    /// legacy/source-list tabs, whose layout is derived from `panes`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<RowConfig>,
}

/// One track of a timeline view: the lanes of a Zephyr trace source or the
/// channels of an instrument source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineTrackConfig {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lanes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<Vec<String>>,
    /// `log` or `linear` (default); only for channels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<String>,
}

/// A timeline view defined in `ui.timelines`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineConfig {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<String>,
    pub tracks: Vec<TimelineTrackConfig>,
}

/// A presentation-only virtual source that interleaves original member
/// records without persisting copies. Referenced from `tabs[].panes` exactly
/// like a physical source name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeConfig {
    pub name: String,
    pub label: Option<String>,
    pub of: Vec<String>,
}

/// Which way a tunnel forwards. Bytes arriving from a blocked side are read and dropped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TunnelDirection {
    /// A RX -> B TX and B RX -> A TX.
    #[default]
    Both,
    /// Only A RX -> B TX; what B sends is dropped.
    AToB,
    /// Only B RX -> A TX; what A sends is dropped.
    BToA,
}

impl TunnelDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::AToB => "a-to-b",
            Self::BToA => "b-to-a",
        }
    }

    /// Whether bytes read from A (`from_a`) or from B are forwarded.
    pub fn forwards(self, from_a: bool) -> bool {
        match self {
            Self::Both => true,
            Self::AToB => from_a,
            Self::BToA => !from_a,
        }
    }
}

impl std::str::FromStr for TunnelDirection {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "both" => Ok(Self::Both),
            "a-to-b" => Ok(Self::AToB),
            "b-to-a" => Ok(Self::BToA),
            other => Err(format!(
                "unknown tunnel direction {other:?}; use both, a-to-b or b-to-a"
            )),
        }
    }
}

/// A serial tunnel: joins two serial ports byte for byte (A RX -> B TX, B RX -> A TX).
///
/// Tunnels are not log sources: their ports are opened only while the tunnel
/// is on, so another program (e.g. a provisioning station) can own them while
/// it is off. Switch at runtime with `embed-log tunnel on|off <name>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TunnelConfig {
    /// First serial port path.
    pub a: String,
    /// Second serial port path.
    pub b: String,
    /// Baud rate used on both ports; defaults to the global baud rate (115200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baud: Option<u32>,
    /// Open both ports and start forwarding when embed-log starts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enabled: bool,
    /// Which way bytes are forwarded; changeable at runtime.
    #[serde(default, skip_serializing_if = "is_both")]
    pub direction: TunnelDirection,
}

fn is_both(direction: &TunnelDirection) -> bool {
    *direction == TunnelDirection::Both
}

/// How the traffic of a physical port is recorded in the session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SniffParser {
    /// SLIP frames carrying UDP/CoAP datagrams (the bench's link format).
    #[default]
    SlipCoap,
    /// One line per chunk, the raw bytes in hex.
    Hex,
    /// The port is not recorded; no sniff sources are created for it.
    Off,
}

/// `sniff:` of a physical port: how its traffic is recorded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SniffConfig {
    /// Decoder for the recorded bytes; `off` records nothing.
    #[serde(default, skip_serializing_if = "is_slip_coap")]
    pub parser: SniffParser,
    /// Also keep the raw bytes, as `parser.raw_capture` of a UART source does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub raw_capture: bool,
}

fn is_slip_coap(parser: &SniffParser) -> bool {
    *parser == SniffParser::SlipCoap
}

impl SniffConfig {
    /// True when the port is recorded the default way (SLIP/CoAP, no raw capture).
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// A physical serial port embed-log owns for the whole run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalPortConfig {
    /// Device path, e.g. `/dev/cu.usbserial-12202`.
    pub path: String,
    /// Baud rate; defaults to the global baud rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baud: Option<u32>,
    /// How the port's traffic is recorded.
    #[serde(default, skip_serializing_if = "SniffConfig::is_default")]
    pub sniff: SniffConfig,
    /// Set only by the `tunnels:` desugaring: the port is opened while its route is on
    /// and closed again when it goes off, so another program can own it meanwhile.
    /// Not a YAML key.
    #[serde(skip)]
    pub on_demand: bool,
}

/// A virtual serial port: a pty whose slave is published at a stable symlink path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VirtualPortConfig {
    /// Stable path other programs open, e.g. `/tmp/bench/rdr-com`.
    pub link: String,
}

/// Which two endpoints are joined, and which way bytes flow while the route is on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteConfig {
    /// Name of a physical or virtual port.
    pub a: String,
    /// Name of another physical or virtual port.
    pub b: String,
    /// Which way bytes are forwarded; changeable at runtime.
    #[serde(default, skip_serializing_if = "is_both")]
    pub direction: TunnelDirection,
    /// Join the endpoints when embed-log starts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enabled: bool,
}

/// The `serial:` section: the ports embed-log owns, the virtual ports it publishes and
/// the routes between them. Design: docs/design/serial-switch.md section 4.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SerialConfig {
    /// Physical serial ports, keyed by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ports: BTreeMap<String, PhysicalPortConfig>,
    /// Virtual ports (ptys behind a symlink), keyed by name.
    #[serde(
        default,
        rename = "virtual",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub virtual_ports: BTreeMap<String, VirtualPortConfig>,
    /// Routes between two endpoints, keyed by name; off unless `enabled`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub routes: BTreeMap<String, RouteConfig>,
}

impl SerialConfig {
    /// True when the section carries nothing, so `config_to_v2_yaml` leaves `serial:` out.
    pub fn is_empty(&self) -> bool {
        self.ports.is_empty() && self.virtual_ports.is_empty() && self.routes.is_empty()
    }
}

/// Server settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "ServerConfig::default_host")]
    pub host: String,
    #[serde(default = "ServerConfig::default_ws_port")]
    pub ws_port: u16,
    #[serde(default = "ServerConfig::default_app_name")]
    pub app_name: String,
    pub verbosity: Option<String>,
    pub job_id: Option<String>,
    pub default_light_theme: Option<String>,
    pub default_dark_theme: Option<String>,
    #[serde(default)]
    pub timestamp_mode: TimestampMode,
    #[serde(default = "ServerConfig::default_queue_size")]
    pub queue_size: usize,
    #[serde(default = "ServerConfig::default_control_api")]
    pub control_api: bool,
}

impl ServerConfig {
    fn default_host() -> String {
        "127.0.0.1".to_string()
    }
    fn default_ws_port() -> u16 {
        18080
    }
    fn default_app_name() -> String {
        "embed-log".to_string()
    }
    fn default_queue_size() -> usize {
        20_000
    }
    fn default_control_api() -> bool {
        true
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: Self::default_host(),
            ws_port: Self::default_ws_port(),
            app_name: Self::default_app_name(),
            verbosity: None,
            job_id: None,
            default_light_theme: None,
            default_dark_theme: None,
            timestamp_mode: TimestampMode::default(),
            queue_size: Self::default_queue_size(),
            control_api: Self::default_control_api(),
        }
    }
}

/// Log output directory settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogsConfig {
    #[serde(default = "LogsConfig::default_dir")]
    pub dir: String,
}

impl LogsConfig {
    fn default_dir() -> String {
        "logs/".to_string()
    }
}

impl Default for LogsConfig {
    fn default() -> Self {
        Self {
            dir: Self::default_dir(),
        }
    }
}

/// Top-level application configuration parsed from YAML.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub sources: Vec<SourceConfig>,
    #[serde(default)]
    pub tabs: Vec<TabConfig>,
    #[serde(default)]
    pub timelines: Vec<TimelineConfig>,
    #[serde(default)]
    pub merges: Vec<MergeConfig>,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub logs: LogsConfig,
    #[serde(default = "AppConfig::default_baudrate")]
    pub baudrate: u32,
    #[serde(default)]
    pub frontend_plugins: HashMap<String, FrontendPluginDefinition>,
    /// Named level profiles referenced by `sources.<name>.levels`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub level_profiles: BTreeMap<String, LevelProfile>,
    /// Named serial tunnels between two ports.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tunnels: BTreeMap<String, TunnelConfig>,
    /// Physical ports, virtual ports and routes of the serial switch.
    #[serde(default, skip_serializing_if = "SerialConfig::is_empty")]
    pub serial: SerialConfig,
    /// The config file laid its own tabs out (`ui.tabs`, or the `tabs:` of a v1 file). Set by the
    /// loader: without it, a config that lists no `ui:` reads back with the tabs the loader
    /// generated per source, and nothing can tell the two apart. The runtime keeps the generated
    /// tabs of the sniffed ports to the second case (design 3.4).
    #[serde(skip)]
    pub ui_lists_tabs: bool,
}

impl AppConfig {
    fn default_baudrate() -> u32 {
        115200
    }

    /// The serial switch model: the `serial:` section plus every `tunnels:` entry
    /// desugared into physical ports `<N>.a` and `<N>.b` (never sniffed, opened only
    /// while the route is on) and a route `<N>`.
    ///
    /// `tunnels:` stays a shorthand the user may keep; everything downstream — the
    /// switchboard, `serial.status`, the CLI — sees one model built here.
    pub fn serial_model(&self) -> SerialConfig {
        let mut model = self.serial.clone();
        for (name, tunnel) in &self.tunnels {
            let a = format!("{name}.a");
            let b = format!("{name}.b");
            for (endpoint, path) in [(&a, &tunnel.a), (&b, &tunnel.b)] {
                model.ports.insert(
                    endpoint.clone(),
                    PhysicalPortConfig {
                        path: path.clone(),
                        baud: tunnel.baud,
                        // Existing tunnel configs must not grow new session sources.
                        sniff: SniffConfig {
                            parser: SniffParser::Off,
                            raw_capture: false,
                        },
                        on_demand: true,
                    },
                );
            }
            model.routes.insert(
                name.clone(),
                RouteConfig {
                    a,
                    b,
                    direction: tunnel.direction,
                    enabled: tunnel.enabled,
                },
            );
        }
        model
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: 2,
            sources: Vec::new(),
            tabs: Vec::new(),
            timelines: Vec::new(),
            merges: Vec::new(),
            server: ServerConfig::default(),
            logs: LogsConfig::default(),
            baudrate: Self::default_baudrate(),
            frontend_plugins: HashMap::new(),
            level_profiles: BTreeMap::new(),
            tunnels: BTreeMap::new(),
            serial: SerialConfig::default(),
            ui_lists_tabs: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(path: &str) -> PhysicalPortConfig {
        PhysicalPortConfig {
            path: path.to_string(),
            baud: None,
            sniff: SniffConfig::default(),
            on_demand: false,
        }
    }

    #[test]
    fn sniff_parser_names_are_kebab_case() {
        for (name, expected) in [
            ("slip-coap", SniffParser::SlipCoap),
            ("hex", SniffParser::Hex),
            ("off", SniffParser::Off),
        ] {
            // Written bare, read bare or quoted.
            assert_eq!(
                serde_yaml::to_string(&expected).unwrap().trim(),
                name,
                "{expected:?}"
            );
            for yaml in [name.to_string(), format!("\"{name}\"")] {
                assert_eq!(
                    serde_yaml::from_str::<SniffParser>(&yaml).unwrap(),
                    expected,
                    "{yaml}"
                );
            }
        }
        assert_eq!(SniffParser::default(), SniffParser::SlipCoap);
        for wrong in ["pcap", "slip_coap", "SLIP_COAP", "slipcoap"] {
            assert!(
                serde_yaml::from_str::<SniffParser>(wrong).is_err(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn serial_types_apply_their_defaults() {
        let port: PhysicalPortConfig = serde_yaml::from_str("path: /dev/p").unwrap();
        assert_eq!(port.baud, None);
        assert_eq!(
            port.sniff.parser,
            SniffParser::SlipCoap,
            "sniff is on by default"
        );
        assert!(!port.sniff.raw_capture);
        assert!(
            !port.on_demand,
            "only the desugaring opens a port on demand"
        );

        let route: RouteConfig = serde_yaml::from_str("a: P\nb: Q").unwrap();
        assert_eq!(route.direction, TunnelDirection::Both);
        assert!(!route.enabled, "a route is off until it is switched on");

        let sniff: SniffConfig = serde_yaml::from_str("parser: hex").unwrap();
        assert_eq!((sniff.parser, sniff.raw_capture), (SniffParser::Hex, false));

        let empty: SerialConfig = serde_yaml::from_str("{}").unwrap();
        assert!(empty.is_empty());
        assert!(SerialConfig::default().is_empty());
    }

    #[test]
    fn serial_types_reject_unknown_fields() {
        for yaml in [
            "links: {}",
            "ports:\n  P:\n    path: /dev/p\n    label: P",
            "ports:\n  P:\n    path: /dev/p\n    baudrate: 9600",
            "ports:\n  P:\n    path: /dev/p\n    on_demand: true",
            "ports:\n  P:\n    path: /dev/p\n    sniff:\n      parser: pcap",
            "ports:\n  P:\n    path: /dev/p\n    sniff:\n      raw: true",
            "virtual:\n  V:\n    link: /tmp/v\n    label: V",
            "routes:\n  R:\n    a: P\n    b: Q\n    enable: true",
            "routes:\n  R:\n    a: P\n    b: Q\n    direction: sideways",
        ] {
            assert!(
                serde_yaml::from_str::<SerialConfig>(yaml).is_err(),
                "must be rejected:\n{yaml}"
            );
        }
    }

    #[test]
    fn virtual_section_is_named_virtual() {
        let config: SerialConfig =
            serde_yaml::from_str("virtual:\n  V:\n    link: /tmp/v\n").unwrap();
        assert_eq!(config.virtual_ports["V"].link, "/tmp/v");
        let yaml = serde_yaml::to_string(&config).unwrap();
        assert!(yaml.contains("virtual:"), "{yaml}");
        assert!(!yaml.contains("virtual_ports:"), "{yaml}");
    }

    #[test]
    fn canonical_serial_yaml_omits_defaults() {
        let config: SerialConfig = serde_yaml::from_str(
            "ports:\n  P:\n    path: /dev/p\n  Q:\n    path: /dev/q\n    baud: 460800\n    sniff:\n      parser: hex\n      raw_capture: true\n",
        )
        .unwrap();
        let yaml = serde_yaml::to_string(&config).unwrap();
        assert!(yaml.contains("path: /dev/q"), "{yaml}");
        assert!(yaml.contains("parser: hex"), "{yaml}");
        assert!(yaml.contains("raw_capture: true"), "{yaml}");
        assert!(
            !yaml.contains("sniff: {}"),
            "a default sniff block is not written:\n{yaml}"
        );
        assert!(!yaml.contains("raw_capture: false"), "{yaml}");
        assert!(!yaml.contains("on_demand"), "{yaml}");
        assert!(!yaml.contains("enabled: false"), "{yaml}");
        let again: SerialConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(again, config);
    }

    #[test]
    fn tunnels_desugar_into_ports_and_a_route() {
        let mut config = AppConfig::default();
        config.serial.ports.insert("P".to_string(), port("/dev/p"));
        config.serial.virtual_ports.insert(
            "V".to_string(),
            VirtualPortConfig {
                link: "/tmp/v".to_string(),
            },
        );
        config.serial.routes.insert(
            "R".to_string(),
            RouteConfig {
                a: "P".to_string(),
                b: "V".to_string(),
                direction: TunnelDirection::Both,
                enabled: true,
            },
        );
        config.tunnels.insert(
            "OLD".to_string(),
            TunnelConfig {
                a: "/dev/x".to_string(),
                b: "/dev/y".to_string(),
                baud: Some(460_800),
                enabled: true,
                direction: TunnelDirection::AToB,
            },
        );

        let model = config.serial_model();
        assert_eq!(model.ports["OLD.a"].path, "/dev/x");
        assert_eq!(model.ports["OLD.b"].path, "/dev/y");
        assert_eq!(model.ports["OLD.a"].baud, Some(460_800));
        assert_eq!(model.ports["OLD.b"].baud, Some(460_800));
        assert_eq!(model.ports["OLD.a"].sniff.parser, SniffParser::Off);
        assert_eq!(model.ports["OLD.b"].sniff.parser, SniffParser::Off);
        assert!(model.ports["OLD.a"].on_demand && model.ports["OLD.b"].on_demand);
        assert!(!model.ports["P"].on_demand, "a configured port stays open");

        let route = &model.routes["OLD"];
        assert_eq!((route.a.as_str(), route.b.as_str()), ("OLD.a", "OLD.b"));
        assert_eq!(route.direction, TunnelDirection::AToB);
        assert!(route.enabled);

        // The serial section is part of the model, and the config itself is not changed.
        assert!(model.routes.contains_key("R"));
        assert!(model.virtual_ports.contains_key("V"));
        assert_eq!(model.ports.len(), 3);
        assert_eq!(config.serial.ports.len(), 1);
        assert_eq!(config.serial.routes.len(), 1);
    }

    #[test]
    fn a_config_without_tunnels_models_its_serial_section_unchanged() {
        let mut config = AppConfig::default();
        config.serial.ports.insert("P".to_string(), port("/dev/p"));
        assert_eq!(config.serial_model(), config.serial);
        assert!(AppConfig::default().serial_model().is_empty());
    }
}
