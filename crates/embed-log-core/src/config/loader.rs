use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

use super::models::*;
use super::policy::*;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config file not found: {0}")]
    NotFound(PathBuf),
    #[error("invalid YAML: {0}")]
    InvalidYaml(#[from] serde_yaml::Error),
    #[error("unsupported config version: {0} (expected 1 or 2)")]
    UnsupportedVersion(u32),
    #[error("{0}")]
    Validation(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct V2Config {
    version: u32,
    #[serde(default)]
    server: V2ServerConfig,
    #[serde(default)]
    logs: LogsConfig,
    #[serde(default)]
    sources: serde_yaml::Mapping,
    #[serde(default)]
    ui: Option<V2UiConfig>,
    #[serde(default)]
    merges: Vec<MergeConfig>,
    #[serde(default)]
    level_profiles: std::collections::BTreeMap<String, LevelProfile>,
    #[serde(default)]
    tunnels: std::collections::BTreeMap<String, TunnelConfig>,
    #[serde(default)]
    serial: SerialConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct V2ServerConfig {
    #[serde(default)]
    listen: Option<String>,
    #[serde(default)]
    app_name: Option<String>,
    #[serde(default)]
    verbosity: Option<String>,
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    default_light_theme: Option<String>,
    #[serde(default)]
    default_dark_theme: Option<String>,
    #[serde(default)]
    timestamp_mode: crate::models::TimestampMode,
    #[serde(default)]
    queue_size: Option<usize>,
    #[serde(default)]
    control_api: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct V2SourceConfig {
    #[serde(rename = "type")]
    source_type: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<serde_yaml::Value>,
    #[serde(default)]
    baud: Option<u32>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    parser: ParserConfig,
    #[serde(default)]
    levels: Option<SourceLevels>,
    #[serde(default)]
    driver: Option<serde_yaml::Value>,
    #[serde(default)]
    mode: Option<serde_yaml::Value>,
    #[serde(default)]
    voltage_mv: Option<serde_yaml::Value>,
    #[serde(default)]
    on_exit: Option<serde_yaml::Value>,
    #[serde(default)]
    policy: Option<serde_yaml::Value>,
    #[serde(default)]
    record: Option<serde_yaml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct V2UiConfig {
    #[serde(default)]
    tabs: Vec<V2TabConfig>,
    #[serde(default)]
    timelines: Option<serde_yaml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct V2TabConfig {
    title: String,
    #[serde(default)]
    sources: Option<Vec<String>>,
    #[serde(default)]
    rows: Option<serde_yaml::Value>,
}

/// Load and validate an embed-log config from a YAML file.
///
/// Version 2 is the canonical format. Version 1 remains readable during the
/// migration so existing projects can move independently.
pub fn load_config(path: &Path) -> Result<AppConfig, ConfigError> {
    let text =
        std::fs::read_to_string(path).map_err(|_| ConfigError::NotFound(path.to_path_buf()))?;
    let raw: serde_yaml::Value = serde_yaml::from_str(&text)?;

    let version = raw.get("version").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    if !matches!(version, 1 | 2) {
        return Err(ConfigError::UnsupportedVersion(version));
    }

    let mut config = if version == 2 {
        parse_v2_config(raw)?
    } else {
        reject_removed_fields(&raw)?;
        let mut config: AppConfig = serde_yaml::from_value(raw)?;
        config.version = 1;
        // A v1 file always names its own tabs; there is no layout generated for it.
        config.ui_lists_tabs = !config.tabs.is_empty();
        config
    };

    validate_config(&mut config, path)?;
    Ok(config)
}

fn parse_v2_config(raw: serde_yaml::Value) -> Result<AppConfig, ConfigError> {
    let v2: V2Config = serde_yaml::from_value(raw)?;
    if v2.version != 2 {
        return Err(ConfigError::UnsupportedVersion(v2.version));
    }

    let mut server = ServerConfig::default();
    if let Some(listen) = v2.server.listen.as_deref() {
        let (host, port) = parse_listen(listen)?;
        server.host = host;
        server.ws_port = port;
    }
    if let Some(value) = v2.server.app_name {
        server.app_name = value;
    }
    server.verbosity = v2.server.verbosity;
    server.job_id = v2.server.job_id;
    server.default_light_theme = v2.server.default_light_theme;
    server.default_dark_theme = v2.server.default_dark_theme;
    server.timestamp_mode = v2.server.timestamp_mode;
    if let Some(value) = v2.server.queue_size {
        server.queue_size = value;
    }
    if let Some(value) = v2.server.control_api {
        server.control_api = value;
    }

    let mut sources = Vec::with_capacity(v2.sources.len());
    for (name, raw_source) in v2.sources {
        let name = name
            .as_str()
            .ok_or_else(|| ConfigError::validation("version 2 source names must be strings"))?;
        let raw_keys: Vec<String> = raw_source
            .as_mapping()
            .map(|map| {
                map.keys()
                    .filter_map(|key| key.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let source: V2SourceConfig = serde_yaml::from_value(raw_source)
            .map_err(|e| ConfigError::validation(format!("sources.{name}: {e}")))?;
        if source.source_type == "instrument" {
            for key in ["host", "port", "baud", "parser", "levels"] {
                if raw_keys.iter().any(|raw_key| raw_key == key) {
                    return Err(ConfigError::validation(format!(
                        "sources.{name}.{key} is not valid for instrument sources"
                    )));
                }
            }
        } else {
            for key in [
                "driver",
                "mode",
                "voltage_mv",
                "on_exit",
                "policy",
                "record",
            ] {
                if raw_keys.iter().any(|raw_key| raw_key == key) {
                    return Err(ConfigError::validation(format!(
                        "sources.{name}.{key} is only valid for instrument sources"
                    )));
                }
            }
        }
        let has_path = source.path.is_some();
        let has_host = source.host.is_some();
        let has_port = source.port.is_some();
        if has_path && matches!(source.source_type.as_str(), "udp" | "tcp") {
            return Err(ConfigError::validation(format!(
                "sources.{name}.path is not valid for {} sources",
                source.source_type
            )));
        }
        if has_host && source.source_type != "tcp" {
            return Err(ConfigError::validation(format!(
                "sources.{name}.host is only valid for tcp sources"
            )));
        }
        if has_port && !matches!(source.source_type.as_str(), "udp" | "tcp") {
            return Err(ConfigError::validation(format!(
                "sources.{name}.port is only valid for udp sources; use path"
            )));
        }
        if source.baud.is_some() && source.source_type != "uart" {
            return Err(ConfigError::validation(format!(
                "sources.{name}.baud is only valid for uart sources"
            )));
        }
        let mut instrument = None;
        let port = match source.source_type.as_str() {
            "uart" | "file" => serde_yaml::Value::String(source.path.clone().ok_or_else(|| {
                ConfigError::validation(format!(
                    "sources.{name}.path is required for {} sources",
                    source.source_type
                ))
            })?),
            "instrument" => {
                let parsed = parse_instrument_source(name, &source)?;
                let port = parsed.port.clone();
                instrument = Some(parsed);
                port
            }
            "udp" => {
                let udp_port = source.port.as_ref().and_then(yaml_u64).ok_or_else(|| {
                    ConfigError::validation(format!(
                        "sources.{name}.port must be an integer from 0 to 65535 for udp sources"
                    ))
                })?;
                if udp_port > u16::MAX as u64 {
                    return Err(ConfigError::validation(format!(
                        "sources.{name}.port must be an integer from 0 to 65535 for udp sources"
                    )));
                }
                serde_yaml::to_value(udp_port)?
            }
            "tcp" => {
                let host = source
                    .host
                    .as_deref()
                    .map(str::trim)
                    .filter(|host| !host.is_empty())
                    .ok_or_else(|| {
                        ConfigError::validation(format!(
                            "sources.{name}.host is required for tcp sources"
                        ))
                    })?;
                let tcp_port = source.port.as_ref().and_then(yaml_u64).ok_or_else(|| {
                    ConfigError::validation(format!(
                        "sources.{name}.port must be an integer from 0 to 65535 for tcp sources"
                    ))
                })?;
                if tcp_port > u16::MAX as u64 {
                    return Err(ConfigError::validation(format!(
                        "sources.{name}.port must be an integer from 0 to 65535 for tcp sources"
                    )));
                }
                let mut endpoint = serde_yaml::Mapping::new();
                endpoint.insert(
                    serde_yaml::Value::String("host".to_string()),
                    serde_yaml::Value::String(host.to_string()),
                );
                endpoint.insert(
                    serde_yaml::Value::String("port".to_string()),
                    serde_yaml::Value::Number(tcp_port.into()),
                );
                serde_yaml::Value::Mapping(endpoint)
            }
            _ => serde_yaml::Value::Null,
        };
        let (driver, mode, voltage_mv, on_exit, policy, record) = match instrument {
            Some(parsed) => (
                Some(parsed.driver),
                Some(parsed.mode),
                Some(parsed.voltage_mv),
                Some(parsed.on_exit),
                parsed.policy,
                Some(parsed.record),
            ),
            None => (None, None, None, None, None, None),
        };
        sources.push(SourceConfig {
            name: name.to_string(),
            source_type: source.source_type,
            port,
            parser: source.parser,
            baudrate: source.baud,
            label: source.label,
            levels: source.levels,
            driver,
            mode,
            voltage_mv,
            on_exit,
            policy,
            record,
        });
    }

    let timelines = parse_v2_timelines(
        v2.ui.as_ref().and_then(|ui| ui.timelines.as_ref()),
        &sources,
        &v2.merges,
    )?;
    let known_views: HashSet<String> = sources
        .iter()
        .map(|source| source.name.clone())
        .chain(v2.merges.iter().map(|merge| merge.name.clone()))
        .chain(timelines.iter().map(|timeline| timeline.id.clone()))
        .collect();
    // Whether the file itself laid the UI out, as opposed to the tabs generated per source below:
    // the runtime needs the difference, because the ports it sniffs add a tab only to a config
    // that left the layout to it (design 3.4).
    let ui_lists_tabs = v2.ui.as_ref().is_some_and(|ui| !ui.tabs.is_empty());
    let tabs = match v2.ui {
        Some(ui) => {
            let mut tabs = Vec::with_capacity(ui.tabs.len());
            let timeline_ids: HashSet<&str> = timelines
                .iter()
                .map(|timeline| timeline.id.as_str())
                .collect();
            let mut row_view_origins: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            let mut source_view_origins: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            let mut source_timeline_origins: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for (i, tab) in ui.tabs.into_iter().enumerate() {
                match (tab.sources, tab.rows) {
                    (Some(_), Some(_)) => {
                        return Err(ConfigError::validation(format!(
                            "ui.tabs[{i}] has both rows and sources; use one"
                        )));
                    }
                    (None, None) => {
                        return Err(ConfigError::validation(format!(
                            "ui.tabs[{i}] must have either rows or sources"
                        )));
                    }
                    (Some(sources_list), None) => {
                        for (j, view) in sources_list.iter().enumerate() {
                            let location = format!("ui.tabs[{i}].sources[{j}]");
                            if let Some(previous) = row_view_origins.get(view) {
                                return Err(ConfigError::validation(format!(
                                    "{location} view {view:?} appears more than once (also at {previous})"
                                )));
                            }
                            if timeline_ids.contains(view.as_str()) {
                                if let Some(previous) = source_timeline_origins.get(view) {
                                    return Err(ConfigError::validation(format!(
                                        "{location} view {view:?} appears more than once (also at {previous})"
                                    )));
                                }
                                source_timeline_origins.insert(view.clone(), location.clone());
                            }
                            source_view_origins.entry(view.clone()).or_insert(location);
                        }
                        tabs.push(TabConfig {
                            label: tab.title,
                            panes: sources_list.into_iter().map(PaneConfig::Simple).collect(),
                            rows: Vec::new(),
                        });
                    }
                    (None, Some(raw_rows)) => {
                        let (panes, rows) = parse_v2_rows(i, &raw_rows, &known_views)?;
                        for (j, row) in rows.iter().enumerate() {
                            for (k, view) in row.views.iter().enumerate() {
                                let location = format!("ui.tabs[{i}].rows[{j}].views[{k}]");
                                if let Some(previous) = row_view_origins.get(view) {
                                    return Err(ConfigError::validation(format!(
                                        "{location} view {view:?} appears more than once (also at {previous})"
                                    )));
                                }
                                if let Some(previous) = source_view_origins.get(view) {
                                    return Err(ConfigError::validation(format!(
                                        "{location} view {view:?} appears more than once (also at {previous})"
                                    )));
                                }
                                row_view_origins.insert(view.clone(), location);
                            }
                        }
                        tabs.push(TabConfig {
                            label: tab.title,
                            panes,
                            rows,
                        });
                    }
                }
            }
            tabs
        }
        None => sources
            .iter()
            .map(|source| TabConfig {
                label: source.label.clone().unwrap_or_else(|| source.name.clone()),
                panes: vec![PaneConfig::Simple(source.name.clone())],
                rows: Vec::new(),
            })
            .collect(),
    };

    Ok(AppConfig {
        version: 2,
        sources,
        tabs,
        timelines,
        merges: v2.merges,
        server,
        logs: v2.logs,
        baudrate: 115_200,
        frontend_plugins: Default::default(),
        level_profiles: v2.level_profiles,
        tunnels: v2.tunnels,
        serial: v2.serial,
        ui_lists_tabs,
    })
}

fn parse_v2_timelines(
    raw: Option<&serde_yaml::Value>,
    sources: &[SourceConfig],
    merges: &[MergeConfig],
) -> Result<Vec<TimelineConfig>, ConfigError> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let items = raw.as_sequence().ok_or_else(|| {
        ConfigError::validation("ui.timelines must be a list of timeline definitions")
    })?;
    let sources_by_name: std::collections::HashMap<&str, &SourceConfig> = sources
        .iter()
        .map(|source| (source.name.as_str(), source))
        .collect();
    let reserved: HashSet<&str> = sources
        .iter()
        .map(|source| source.name.as_str())
        .chain(merges.iter().map(|merge| merge.name.as_str()))
        .collect();
    let mut timelines = Vec::with_capacity(items.len());
    let mut ids = HashSet::new();
    let mut used_sources: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    for (i, item) in items.iter().enumerate() {
        let loc = format!("ui.timelines[{i}]");
        let map = item
            .as_mapping()
            .ok_or_else(|| ConfigError::validation(format!("{loc} must be a mapping")))?;
        for key in map.keys() {
            let key = key.as_str().unwrap_or_default();
            if !matches!(key, "id" | "title" | "span" | "tracks") {
                return Err(ConfigError::validation(format!(
                    "{loc} unknown field {key:?}"
                )));
            }
        }
        let id = match map.get(serde_yaml::Value::String("id".to_string())) {
            Some(value) => value
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| {
                    ConfigError::validation(format!("{loc}.id must be a non-empty string"))
                })?
                .to_string(),
            None => {
                return Err(ConfigError::validation(format!("{loc}.id is required")));
            }
        };
        if reserved.contains(id.as_str()) {
            return Err(ConfigError::validation(format!(
                "{loc}.id must not match a source or merge: {id:?}"
            )));
        }
        if !ids.insert(id.clone()) {
            return Err(ConfigError::validation(format!(
                "{loc}.id duplicate timeline id: {id:?}"
            )));
        }
        let title = match map.get(serde_yaml::Value::String("title".to_string())) {
            None | Some(serde_yaml::Value::Null) => None,
            Some(value) => {
                let title = value.as_str().ok_or_else(|| {
                    ConfigError::validation(format!("{loc}.title must be a string"))
                })?;
                if title.trim().is_empty() {
                    return Err(ConfigError::validation(format!(
                        "{loc}.title must not be empty"
                    )));
                }
                Some(title.to_string())
            }
        };
        let span = match map.get(serde_yaml::Value::String("span".to_string())) {
            None | Some(serde_yaml::Value::Null) => None,
            Some(value) => {
                let span = value.as_str().ok_or_else(|| {
                    ConfigError::validation(format!(
                        "{loc}.span must be a duration such as 30s or 500ms"
                    ))
                })?;
                if !valid_timeline_span(span) {
                    return Err(ConfigError::validation(format!(
                        "{loc}.span must be a positive duration such as 30s or 500ms (got {span:?})"
                    )));
                }
                Some(span.to_string())
            }
        };
        let track_items = map
            .get(serde_yaml::Value::String("tracks".to_string()))
            .and_then(serde_yaml::Value::as_sequence)
            .filter(|tracks| !tracks.is_empty())
            .ok_or_else(|| {
                ConfigError::validation(format!("{loc}.tracks must contain at least one track"))
            })?;
        let mut tracks = Vec::with_capacity(track_items.len());
        let mut kinds = HashSet::new();
        for (j, raw_track) in track_items.iter().enumerate() {
            let track_loc = format!("{loc}.tracks[{j}]");
            let track = raw_track
                .as_mapping()
                .ok_or_else(|| ConfigError::validation(format!("{track_loc} must be a mapping")))?;
            for key in track.keys() {
                let key = key.as_str().unwrap_or_default();
                if !matches!(key, "source" | "lanes" | "channels" | "scale") {
                    return Err(ConfigError::validation(format!(
                        "{track_loc} unknown field {key:?}"
                    )));
                }
            }
            let source = match track.get(serde_yaml::Value::String("source".to_string())) {
                Some(value) => value
                    .as_str()
                    .filter(|source| !source.trim().is_empty())
                    .ok_or_else(|| {
                        ConfigError::validation(format!(
                            "{track_loc}.source must be a non-empty string"
                        ))
                    })?
                    .to_string(),
                None => {
                    return Err(ConfigError::validation(format!(
                        "{track_loc}.source is required"
                    )));
                }
            };
            let config = sources_by_name.get(source.as_str()).ok_or_else(|| {
                ConfigError::validation(format!("{track_loc}.source unknown source: {source:?}"))
            })?;
            let instrument = config.source_type == "instrument";
            let parser_type = config.parser.parser_type.as_str();
            if !instrument && parser_type != "zephyr-trace" {
                return Err(ConfigError::validation(format!(
                    "{track_loc}.source {source:?} is neither a zephyr-trace nor an instrument source (parser: {parser_type:?})"
                )));
            }
            let other_fields: &[&str] = if instrument {
                &["lanes"]
            } else {
                &["channels", "scale"]
            };
            for field in other_fields {
                if track.contains_key(serde_yaml::Value::String(field.to_string())) {
                    let kind = if instrument {
                        "an instrument"
                    } else {
                        "a trace"
                    };
                    return Err(ConfigError::validation(format!(
                        "{track_loc}.{field} does not apply to {kind} source"
                    )));
                }
            }
            if let Some(previous) = used_sources.insert(source.clone(), i) {
                let where_ = if previous == i {
                    loc.clone()
                } else {
                    format!("ui.timelines[{previous}]")
                };
                return Err(ConfigError::validation(format!(
                    "{track_loc}.source {source:?} is already in {where_}; a source may be in one timeline only"
                )));
            }
            let lanes = match track.get(serde_yaml::Value::String("lanes".to_string())) {
                None | Some(serde_yaml::Value::Null) => None,
                Some(value) => {
                    let values = value.as_sequence().ok_or_else(|| {
                        ConfigError::validation(format!(
                            "{track_loc}.lanes must be a list of lanes"
                        ))
                    })?;
                    let mut lanes = Vec::with_capacity(values.len());
                    for (k, raw_lane) in values.iter().enumerate() {
                        let lane = raw_lane.as_str().ok_or_else(|| {
                            ConfigError::validation(format!(
                                "{track_loc}.lanes[{k}] must be a string"
                            ))
                        })?;
                        if !matches!(lane, "threads" | "isr" | "spans") {
                            return Err(ConfigError::validation(format!(
                                "{track_loc}.lanes contains unknown lane: {lane:?} (use threads, isr or spans)"
                            )));
                        }
                        lanes.push(lane.to_string());
                    }
                    Some(lanes)
                }
            };
            // Always filled for an instrument, so that the browser can tell the two kinds apart.
            let channels = match track.get(serde_yaml::Value::String("channels".to_string())) {
                None | Some(serde_yaml::Value::Null) => {
                    instrument.then(|| vec!["current".to_string(), "D0".to_string()])
                }
                Some(value) => {
                    let values = value
                        .as_sequence()
                        .filter(|values| !values.is_empty())
                        .ok_or_else(|| {
                            ConfigError::validation(format!(
                                "{track_loc}.channels must be a list of channels"
                            ))
                        })?;
                    let mut channels = Vec::with_capacity(values.len());
                    for value in values {
                        // Both drivers offer the same two channels.
                        match value.as_str() {
                            Some(channel @ ("current" | "D0")) => channels.push(channel.to_string()),
                            _ => {
                                return Err(ConfigError::validation(format!(
                                    "{track_loc}.channels contains unknown channel: {} (use current or D0)",
                                    yaml_text(value)
                                )))
                            }
                        }
                    }
                    Some(channels)
                }
            };
            let scale = match track.get(serde_yaml::Value::String("scale".to_string())) {
                None | Some(serde_yaml::Value::Null) => None,
                Some(value) => match value.as_str() {
                    Some(scale @ ("log" | "linear")) => Some(scale.to_string()),
                    _ => {
                        return Err(ConfigError::validation(format!(
                            "{track_loc}.scale must be log or linear (got {})",
                            yaml_text(value)
                        )))
                    }
                },
            };
            kinds.insert(instrument);
            tracks.push(TimelineTrackConfig {
                source,
                lanes,
                channels,
                scale,
            });
        }
        // The two kinds have different clocks; one view for both needs the shared time axis.
        if kinds.len() > 1 {
            return Err(ConfigError::validation(format!(
                "{loc}.tracks cannot mix trace and instrument sources yet; use one timeline for each"
            )));
        }
        timelines.push(TimelineConfig {
            id,
            title,
            span,
            tracks,
        });
    }
    Ok(timelines)
}

fn valid_timeline_span(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let Ok(value) = number.parse::<f64>() else {
        return false;
    };
    value.is_finite() && value > 0.0 && matches!(unit, "ns" | "us" | "µs" | "ms" | "s" | "m")
}

fn parse_v2_rows(
    tab_index: usize,
    raw_rows: &serde_yaml::Value,
    known_views: &HashSet<String>,
) -> Result<(Vec<PaneConfig>, Vec<RowConfig>), ConfigError> {
    let tab = format!("ui.tabs[{tab_index}]");
    let raw_rows = raw_rows.as_sequence().ok_or_else(|| {
        ConfigError::validation(format!("{tab}.rows must be a list of 1 to 4 rows"))
    })?;
    if raw_rows.is_empty() || raw_rows.len() > 4 {
        return Err(ConfigError::validation(format!(
            "{tab}.rows must contain 1 to 4 rows"
        )));
    }

    let mut parsed = Vec::with_capacity(raw_rows.len());
    for (j, raw_row) in raw_rows.iter().enumerate() {
        let loc = format!("{tab}.rows[{j}]");
        let map = raw_row
            .as_mapping()
            .ok_or_else(|| ConfigError::validation(format!("{loc} must be a mapping")))?;
        for key in map.keys() {
            let key = key.as_str().unwrap_or_default();
            if !matches!(key, "views" | "height" | "widths") {
                return Err(ConfigError::validation(format!(
                    "{loc} unknown field {key:?}"
                )));
            }
        }

        let views_value = map
            .get(serde_yaml::Value::String("views".to_string()))
            .ok_or_else(|| {
                ConfigError::validation(format!("{loc}.views must contain 1 to 3 views"))
            })?;
        let views_seq = views_value.as_sequence().ok_or_else(|| {
            ConfigError::validation(format!("{loc}.views must contain 1 to 3 views"))
        })?;
        if views_seq.is_empty() || views_seq.len() > 3 {
            return Err(ConfigError::validation(format!(
                "{loc}.views must contain 1 to 3 views"
            )));
        }
        let mut views = Vec::with_capacity(views_seq.len());
        for (k, raw_view) in views_seq.iter().enumerate() {
            let view = raw_view.as_str().ok_or_else(|| {
                ConfigError::validation(format!("{loc}.views[{k}] must be a string"))
            })?;
            if !known_views.contains(view) {
                return Err(ConfigError::validation(format!(
                    "{loc}.views[{k}] unknown view: {view:?}"
                )));
            }
            views.push(view.to_string());
        }

        let height = match map.get(serde_yaml::Value::String("height".to_string())) {
            None | Some(serde_yaml::Value::Null) => None,
            Some(value) => {
                let height = value.as_f64().ok_or_else(|| {
                    ConfigError::validation(format!("{loc}.height must be a number from 10 to 90"))
                })?;
                if !height.is_finite() || !(10.0..=90.0).contains(&height) {
                    return Err(ConfigError::validation(format!(
                        "{loc}.height must be from 10 to 90 (got {height})"
                    )));
                }
                Some(height)
            }
        };

        let widths = match map.get(serde_yaml::Value::String("widths".to_string())) {
            None | Some(serde_yaml::Value::Null) => None,
            Some(value) => {
                let values = value.as_sequence().ok_or_else(|| {
                    ConfigError::validation(format!(
                        "{loc}.widths must have one positive number per view"
                    ))
                })?;
                if values.len() != views.len() {
                    return Err(ConfigError::validation(format!(
                        "{loc}.widths must have one number per view ({} views, {} widths)",
                        views.len(),
                        values.len()
                    )));
                }
                let mut widths = Vec::with_capacity(values.len());
                for (k, raw_width) in values.iter().enumerate() {
                    let width = raw_width.as_f64().ok_or_else(|| {
                        ConfigError::validation(format!(
                            "{loc}.widths[{k}] must be a positive number"
                        ))
                    })?;
                    if !width.is_finite() || width <= 0.0 {
                        return Err(ConfigError::validation(format!(
                            "{loc}.widths[{k}] must be a positive number (got {width})"
                        )));
                    }
                    widths.push(width);
                }
                Some(widths)
            }
        };

        parsed.push((views, height, widths));
    }

    let missing: Vec<usize> = parsed
        .iter()
        .enumerate()
        .filter(|(_, (_, height, _))| height.is_none())
        .map(|(index, _)| index)
        .collect();
    let explicit_sum: f64 = parsed.iter().filter_map(|(_, height, _)| *height).sum();
    let heights = if missing.is_empty() {
        let explicit: Vec<f64> = parsed
            .iter()
            .map(|(_, height, _)| height.expect("all heights present"))
            .collect();
        scale_to_100(&explicit)
    } else {
        let share = (100.0 - explicit_sum) / missing.len() as f64;
        if share < 10.0 - 1e-9 {
            let at = missing[0];
            return Err(ConfigError::validation(format!(
                "{tab}.rows[{at}].height must leave at least 10 per row (heights are 10 to 90)"
            )));
        }
        let values: Vec<f64> = parsed
            .iter()
            .map(|(_, height, _)| height.unwrap_or(share))
            .collect();
        fill_last_to_100(values)
    };

    let mut panes = Vec::new();
    let mut rows = Vec::with_capacity(parsed.len());
    for ((views, _, widths), height) in parsed.into_iter().zip(heights) {
        let widths = match widths {
            Some(widths) => scale_to_100(&widths),
            None => scale_to_100(&vec![1.0; views.len()]),
        };
        panes.extend(views.iter().cloned().map(PaneConfig::Simple));
        rows.push(RowConfig {
            views,
            height,
            widths,
        });
    }
    Ok((panes, rows))
}

fn scale_to_100(values: &[f64]) -> Vec<f64> {
    let sum: f64 = values.iter().sum();
    let scaled: Vec<f64> = values.iter().map(|value| value * 100.0 / sum).collect();
    fill_last_to_100(scaled)
}

fn fill_last_to_100(mut values: Vec<f64>) -> Vec<f64> {
    if values.len() > 1 {
        let prior: f64 = values[..values.len() - 1].iter().sum();
        if let Some(last) = values.last_mut() {
            *last = 100.0 - prior;
        }
    }
    values
}

#[derive(Debug)]
struct ParsedInstrument {
    port: serde_yaml::Value,
    driver: String,
    mode: InstrumentMode,
    voltage_mv: u32,
    on_exit: OnExit,
    policy: Option<InstrumentPolicy>,
    record: RecordConfig,
}

fn parse_instrument_source(
    name: &str,
    source: &V2SourceConfig,
) -> Result<ParsedInstrument, ConfigError> {
    let driver = parse_instrument_driver(name, source.driver.as_ref())?;
    let mode = parse_instrument_mode(name, source.mode.as_ref())?;
    let voltage_mv = parse_instrument_voltage(name, source.voltage_mv.as_ref(), &driver)?;
    let on_exit = parse_instrument_on_exit(name, source.on_exit.as_ref())?;
    let policy = match source.policy.as_ref() {
        Some(raw) => Some(parse_instrument_policy(name, raw)?),
        None => None,
    };
    validate_policy_controls(name, &driver, mode, policy.as_ref())?;
    if mode == InstrumentMode::Source {
        if let Some(policy) = policy.as_ref() {
            if policy.voltage_mv.is_some() {
                if let PolicyCheck::Broken(rule) =
                    check_policy(Some(policy), "voltage", PolicyValue::VoltageMv(voltage_mv))
                {
                    return Err(ConfigError::validation(format!(
                        "sources.{name}.voltage_mv: {}",
                        rule.message
                    )));
                }
            }
        }
    }
    let record = match source.record.as_ref() {
        Some(raw) => parse_instrument_record(name, raw)?,
        None => RecordConfig::default(),
    };
    let port = match source.path.as_deref() {
        Some(path) if !path.trim().is_empty() => serde_yaml::Value::String(path.to_string()),
        Some(_) => {
            return Err(ConfigError::validation(format!(
                "sources.{name}.path must not be empty for instrument sources"
            )));
        }
        None if driver == "sim" => {
            return Err(ConfigError::validation(format!(
                "sources.{name}.path is required for driver sim"
            )));
        }
        None => serde_yaml::Value::String("auto".to_string()),
    };
    Ok(ParsedInstrument {
        port,
        driver,
        mode,
        voltage_mv,
        on_exit,
        policy,
        record,
    })
}

fn parse_instrument_driver(
    name: &str,
    raw: Option<&serde_yaml::Value>,
) -> Result<String, ConfigError> {
    let Some(raw) = raw else {
        return Err(ConfigError::validation(format!(
            "sources.{name}.driver is required for instrument sources (use 'ppk2' or 'sim')"
        )));
    };
    let Some(value) = raw.as_str() else {
        return Err(ConfigError::validation(format!(
            "sources.{name}.driver must be a string (got {})",
            yaml_text(raw)
        )));
    };
    match value {
        "ppk2" | "sim" => Ok(value.to_string()),
        other => Err(ConfigError::validation(format!(
            "sources.{name}.driver unsupported: {other:?} (use 'ppk2' or 'sim')"
        ))),
    }
}

fn parse_instrument_mode(
    name: &str,
    raw: Option<&serde_yaml::Value>,
) -> Result<InstrumentMode, ConfigError> {
    let Some(raw) = raw else {
        return Ok(InstrumentMode::Source);
    };
    let Some(value) = raw.as_str() else {
        return Err(ConfigError::validation(format!(
            "sources.{name}.mode must be a string (got {})",
            yaml_text(raw)
        )));
    };
    match value {
        "source" => Ok(InstrumentMode::Source),
        "ampere" => Ok(InstrumentMode::Ampere),
        other => Err(ConfigError::validation(format!(
            "sources.{name}.mode unsupported: {other:?} (use 'source' or 'ampere')"
        ))),
    }
}

fn parse_instrument_on_exit(
    name: &str,
    raw: Option<&serde_yaml::Value>,
) -> Result<OnExit, ConfigError> {
    let Some(raw) = raw else {
        return Ok(OnExit::Off);
    };
    let Some(value) = raw.as_str() else {
        return Err(ConfigError::validation(format!(
            "sources.{name}.on_exit must be a string (got {})",
            yaml_text(raw)
        )));
    };
    match value {
        "off" => Ok(OnExit::Off),
        "keep" => Ok(OnExit::Keep),
        other => Err(ConfigError::validation(format!(
            "sources.{name}.on_exit unsupported: {other:?} (use 'off' or 'keep')"
        ))),
    }
}

fn parse_instrument_voltage(
    name: &str,
    raw: Option<&serde_yaml::Value>,
    driver: &str,
) -> Result<u32, ConfigError> {
    let Some(raw) = raw else {
        return Err(ConfigError::validation(format!(
            "sources.{name}.voltage_mv is required for instrument sources"
        )));
    };
    let Some(value) = raw.as_i64() else {
        return Err(ConfigError::validation(format!(
            "sources.{name}.voltage_mv must be an integer number of millivolts (got {})",
            yaml_text(raw)
        )));
    };
    if value < VOLTAGE_MV_MIN as i64 || value > VOLTAGE_MV_MAX as i64 {
        return Err(ConfigError::validation(format!(
            "sources.{name}.voltage_mv must be between {VOLTAGE_MV_MIN} and {VOLTAGE_MV_MAX} mV for {driver} (got {value})"
        )));
    }
    Ok(value as u32)
}

fn parse_instrument_policy(
    name: &str,
    raw: &serde_yaml::Value,
) -> Result<InstrumentPolicy, ConfigError> {
    let serde_yaml::Value::Mapping(map) = raw else {
        return Err(ConfigError::validation(format!(
            "sources.{name}.policy must be a mapping of policy controls (got {})",
            yaml_text(raw)
        )));
    };
    let mut policy = InstrumentPolicy::default();
    for (key, value) in map {
        let Some(key_name) = key.as_str() else {
            return Err(ConfigError::validation(format!(
                "sources.{name}.policy keys must be strings (got {})",
                yaml_text(key)
            )));
        };
        match key_name {
            "output" => {
                let Some(value_text) = value.as_str() else {
                    return Err(ConfigError::validation(format!(
                        "sources.{name}.policy.output must be 'allow' (got {})",
                        yaml_text(value)
                    )));
                };
                if value_text == "allow" {
                    policy.output = Some(PolicyOutput::Allow);
                } else {
                    return Err(ConfigError::validation(format!(
                        "sources.{name}.policy.output must be 'allow' (got {value_text:?})"
                    )));
                }
            }
            "voltage_mv" => {
                policy.voltage_mv = Some(parse_voltage_policy(name, value)?);
            }
            "capture" => {
                policy.capture = Some(parse_capture_policy(name, value)?);
            }
            other => {
                return Err(ConfigError::validation(format!(
                    "sources.{name}.policy.{other} unknown: not a policy control (use 'output', 'voltage_mv', or 'capture')"
                )));
            }
        }
    }
    Ok(policy)
}

fn parse_voltage_policy(name: &str, raw: &serde_yaml::Value) -> Result<VoltagePolicy, ConfigError> {
    let serde_yaml::Value::Mapping(map) = raw else {
        return Err(ConfigError::validation(format!(
            "sources.{name}.policy.voltage_mv must be a mapping with both min and max (got {})",
            yaml_text(raw)
        )));
    };
    for key in map.keys() {
        let Some(key_name) = key.as_str() else {
            return Err(ConfigError::validation(format!(
                "sources.{name}.policy.voltage_mv keys must be 'min' and 'max' (got {})",
                yaml_text(key)
            )));
        };
        if !matches!(key_name, "min" | "max") {
            return Err(ConfigError::validation(format!(
                "sources.{name}.policy.voltage_mv.{key_name} unknown: voltage_mv needs both min and max"
            )));
        }
    }
    let min_raw = map.get(serde_yaml::Value::String("min".to_string()));
    let max_raw = map.get(serde_yaml::Value::String("max".to_string()));
    let (min_raw, max_raw) = match (min_raw, max_raw) {
        (None, None) => {
            return Err(ConfigError::validation(format!(
                "sources.{name}.policy.voltage_mv: both min and max are required (missing min and max)"
            )));
        }
        (None, Some(_)) => {
            return Err(ConfigError::validation(format!(
                "sources.{name}.policy.voltage_mv: min is required (voltage_mv needs both min and max)"
            )));
        }
        (Some(_), None) => {
            return Err(ConfigError::validation(format!(
                "sources.{name}.policy.voltage_mv: max is required (voltage_mv needs both min and max)"
            )));
        }
        (Some(min), Some(max)) => (min, max),
    };
    let min = parse_policy_mv(name, "min", min_raw)?;
    let max = parse_policy_mv(name, "max", max_raw)?;
    if min > max {
        return Err(ConfigError::validation(format!(
            "sources.{name}.policy.voltage_mv min {min} mV must not exceed max {max} mV"
        )));
    }
    Ok(VoltagePolicy { min, max })
}

fn parse_policy_mv(name: &str, field: &str, raw: &serde_yaml::Value) -> Result<u32, ConfigError> {
    let Some(value) = raw.as_i64() else {
        return Err(ConfigError::validation(format!(
            "sources.{name}.policy.voltage_mv.{field} must be an integer mV (got {})",
            yaml_text(raw)
        )));
    };
    if value < VOLTAGE_MV_MIN as i64 || value > VOLTAGE_MV_MAX as i64 {
        return Err(ConfigError::validation(format!(
            "sources.{name}.policy.voltage_mv.{field} must be between {VOLTAGE_MV_MIN} and {VOLTAGE_MV_MAX} mV (got {value})"
        )));
    }
    Ok(value as u32)
}

fn parse_capture_policy(name: &str, raw: &serde_yaml::Value) -> Result<CapturePolicy, ConfigError> {
    let serde_yaml::Value::Mapping(map) = raw else {
        return Err(ConfigError::validation(format!(
            "sources.{name}.policy.capture must be a mapping with max_duration (got {})",
            yaml_text(raw)
        )));
    };
    for key in map.keys() {
        let Some(key_name) = key.as_str() else {
            return Err(ConfigError::validation(format!(
                "sources.{name}.policy.capture keys must be strings (got {})",
                yaml_text(key)
            )));
        };
        if key_name != "max_duration" {
            return Err(ConfigError::validation(format!(
                "sources.{name}.policy.capture.{key_name} unknown: use max_duration"
            )));
        }
    }
    let Some(raw_duration) = map.get(serde_yaml::Value::String("max_duration".to_string())) else {
        return Err(ConfigError::validation(format!(
            "sources.{name}.policy.capture.max_duration is required"
        )));
    };
    let text = yaml_text(raw_duration);
    let ns = parse_duration_ns(&text).ok_or_else(|| {
        ConfigError::validation(format!(
            "sources.{name}.policy.capture.max_duration must be a duration with ms, s or min (got {text})"
        ))
    })?;
    if ns > MAX_CAPTURE_NS {
        return Err(ConfigError::validation(format!(
            "sources.{name}.policy.capture.max_duration must be at most 300s (got {text})"
        )));
    }
    Ok(CapturePolicy {
        max_duration_ns: ns,
    })
}

fn parse_instrument_record(
    name: &str,
    raw: &serde_yaml::Value,
) -> Result<RecordConfig, ConfigError> {
    let serde_yaml::Value::Mapping(map) = raw else {
        return Err(ConfigError::validation(format!(
            "sources.{name}.record must be a mapping (got {})",
            yaml_text(raw)
        )));
    };
    let mut record = RecordConfig::default();
    for (key, value) in map {
        let Some(key_name) = key.as_str() else {
            return Err(ConfigError::validation(format!(
                "sources.{name}.record keys must be strings (got {})",
                yaml_text(key)
            )));
        };
        let text = yaml_text(value);
        match key_name {
            "interval" => {
                let ns = parse_duration_ns(&text).ok_or_else(|| {
                    ConfigError::validation(format!(
                        "sources.{name}.record.interval must be a duration with ms, s or min (got {text})"
                    ))
                })?;
                if !(INTERVAL_NS_MIN..=INTERVAL_NS_MAX).contains(&ns) {
                    return Err(ConfigError::validation(format!(
                        "sources.{name}.record.interval must be between 1ms and 1s (got {text})"
                    )));
                }
                record.interval_ns = ns;
            }
            "recent" => {
                let ns = parse_duration_ns(&text).ok_or_else(|| {
                    ConfigError::validation(format!(
                        "sources.{name}.record.recent must be a duration with ms, s or min (got {text})"
                    ))
                })?;
                if ns > RECENT_NS_MAX {
                    return Err(ConfigError::validation(format!(
                        "sources.{name}.record.recent must be between 0s and 300s (got {text})"
                    )));
                }
                record.recent_ns = ns;
            }
            "max_session_size" => {
                let bytes = parse_size_bytes(&text).ok_or_else(|| {
                    ConfigError::validation(format!(
                        "sources.{name}.record.max_session_size must be a size with MB or GB (got {text})"
                    ))
                })?;
                record.max_session_size_bytes = bytes;
            }
            other => {
                return Err(ConfigError::validation(format!(
                    "sources.{name}.record.{other} unknown: use 'interval', 'recent', or 'max_session_size'"
                )));
            }
        }
    }
    Ok(record)
}

fn validate_policy_controls(
    name: &str,
    driver: &str,
    mode: InstrumentMode,
    policy: Option<&InstrumentPolicy>,
) -> Result<(), ConfigError> {
    if mode == InstrumentMode::Ampere {
        if let Some(policy) = policy {
            if policy.voltage_mv.is_some() {
                return Err(ConfigError::validation(format!(
                    "sources.{name}.policy.voltage_mv is not available: driver {driver} in ampere mode has only the 'output' control"
                )));
            }
        }
    }
    Ok(())
}

fn yaml_text(value: &serde_yaml::Value) -> String {
    match value {
        serde_yaml::Value::String(text) => text.clone(),
        serde_yaml::Value::Number(number) => number.to_string(),
        serde_yaml::Value::Bool(value) => value.to_string(),
        serde_yaml::Value::Null => "null".to_string(),
        other => format!("{other:?}"),
    }
}

/// Serialize the normalized runtime configuration using canonical YAML v2.
pub fn config_to_v2_yaml(config: &AppConfig) -> anyhow::Result<String> {
    let mut source_map = serde_json::Map::new();
    for source in &config.sources {
        let mut value = serde_json::Map::new();
        value.insert("type".to_string(), serde_json::json!(source.source_type));
        match source.source_type.as_str() {
            "udp" => {
                value.insert(
                    "port".to_string(),
                    serde_json::json!(yaml_u64(&source.port).unwrap_or_default()),
                );
            }
            "tcp" => {
                if let Some((host, port)) = source.tcp_endpoint() {
                    value.insert("host".to_string(), serde_json::json!(host));
                    value.insert("port".to_string(), serde_json::json!(port));
                }
            }
            _ => {
                value.insert(
                    "path".to_string(),
                    serde_json::json!(yaml_string(&source.port).unwrap_or_default()),
                );
            }
        }
        if let Some(baud) = source.baudrate {
            value.insert("baud".to_string(), serde_json::json!(baud));
        }
        if let Some(label) = &source.label {
            value.insert("label".to_string(), serde_json::json!(label));
        }
        if source.parser != ParserConfig::default() {
            value.insert("parser".to_string(), serde_json::to_value(&source.parser)?);
        }
        if let Some(levels) = &source.levels {
            value.insert("levels".to_string(), serde_json::to_value(levels)?);
        }
        if source.source_type == "instrument" {
            if let Some(driver) = &source.driver {
                value.insert("driver".to_string(), serde_json::json!(driver));
            }
            if let Some(mode) = source.mode {
                value.insert("mode".to_string(), serde_json::json!(mode.as_str()));
            }
            if let Some(voltage_mv) = source.voltage_mv {
                value.insert("voltage_mv".to_string(), serde_json::json!(voltage_mv));
            }
            if let Some(on_exit) = source.on_exit {
                value.insert("on_exit".to_string(), serde_json::json!(on_exit.as_str()));
            }
            if let Some(policy) = &source.policy {
                let mut policy_map = serde_json::Map::new();
                if policy.output.is_some() {
                    policy_map.insert("output".to_string(), serde_json::json!("allow"));
                }
                if let Some(voltage) = policy.voltage_mv {
                    policy_map.insert(
                        "voltage_mv".to_string(),
                        serde_json::json!({ "min": voltage.min, "max": voltage.max }),
                    );
                }
                if let Some(capture) = policy.capture {
                    policy_map.insert(
                        "capture".to_string(),
                        serde_json::json!({
                            "max_duration": format_duration_ns(capture.max_duration_ns)
                        }),
                    );
                }
                value.insert("policy".to_string(), serde_json::Value::Object(policy_map));
            }
            if let Some(record) = &source.record {
                value.insert(
                    "record".to_string(),
                    serde_json::json!({
                        "interval": format_duration_ns(record.interval_ns),
                        "recent": format_duration_ns(record.recent_ns),
                        "max_session_size": format_size_bytes(record.max_session_size_bytes),
                    }),
                );
            }
        }
        source_map.insert(source.name.clone(), serde_json::Value::Object(value));
    }

    let tabs: Vec<_> = config
        .tabs
        .iter()
        .map(|tab| {
            if tab.rows.is_empty() {
                serde_json::json!({
                    "title": tab.label,
                    "sources": tab.panes.iter().map(PaneConfig::source_name).collect::<Vec<_>>(),
                })
            } else {
                let rows: Vec<_> = tab
                    .rows
                    .iter()
                    .map(|row| {
                        serde_json::json!({
                            "views": row.views,
                            "height": row.height,
                            "widths": row.widths,
                        })
                    })
                    .collect();
                serde_json::json!({
                    "title": tab.label,
                    "rows": rows,
                })
            }
        })
        .collect();
    let mut server = serde_json::Map::new();
    server.insert(
        "listen".to_string(),
        serde_json::json!(format!("{}:{}", config.server.host, config.server.ws_port)),
    );
    server.insert(
        "app_name".to_string(),
        serde_json::json!(config.server.app_name),
    );
    server.insert(
        "timestamp_mode".to_string(),
        serde_json::json!(config.server.timestamp_mode),
    );
    server.insert(
        "queue_size".to_string(),
        serde_json::json!(config.server.queue_size),
    );
    server.insert(
        "control_api".to_string(),
        serde_json::json!(config.server.control_api),
    );
    for (key, value) in [
        ("verbosity", config.server.verbosity.as_ref()),
        ("job_id", config.server.job_id.as_ref()),
        (
            "default_light_theme",
            config.server.default_light_theme.as_ref(),
        ),
        (
            "default_dark_theme",
            config.server.default_dark_theme.as_ref(),
        ),
    ] {
        if let Some(value) = value {
            server.insert(key.to_string(), serde_json::json!(value));
        }
    }

    let mut ui = serde_json::Map::new();
    if !config.timelines.is_empty() {
        ui.insert(
            "timelines".to_string(),
            serde_json::to_value(&config.timelines)?,
        );
    }
    ui.insert("tabs".to_string(), serde_json::Value::Array(tabs));
    let mut root = serde_json::json!({
        "version": 2,
        "server": server,
        "logs": { "dir": config.logs.dir },
        "sources": source_map,
        "ui": serde_json::Value::Object(ui),
    });
    if !config.merges.is_empty() {
        root["merges"] = serde_json::to_value(&config.merges)?;
    }
    if !config.level_profiles.is_empty() {
        root["level_profiles"] = serde_json::to_value(&config.level_profiles)?;
    }
    if !config.tunnels.is_empty() {
        root["tunnels"] = serde_json::to_value(&config.tunnels)?;
    }
    // The desugared tunnel ports live in `serial_model()`, never in this section.
    if !config.serial.is_empty() {
        root["serial"] = serde_json::to_value(&config.serial)?;
    }
    Ok(serde_yaml::to_string(&root)?)
}

fn parse_listen(listen: &str) -> Result<(String, u16), ConfigError> {
    let (host, port) = listen.rsplit_once(':').ok_or_else(|| {
        ConfigError::validation(format!("server.listen must be HOST:PORT (got {listen:?})"))
    })?;
    if host.trim().is_empty() {
        return Err(ConfigError::validation(
            "server.listen host must not be empty",
        ));
    }
    let port = port.parse::<u16>().map_err(|_| {
        ConfigError::validation(format!(
            "server.listen port must be an integer from 1 to 65535 (got {port:?})"
        ))
    })?;
    if port == 0 {
        return Err(ConfigError::validation(
            "server.listen port must be an integer from 1 to 65535 (got 0)",
        ));
    }
    Ok((host.to_string(), port))
}

/// Reject compatibility-only fields that were removed from the runtime.
fn reject_removed_fields(raw: &serde_yaml::Value) -> Result<(), ConfigError> {
    if let Some(server) = raw.get("server").and_then(|v| v.as_mapping()) {
        for key in ["open_browser", "ws_ui", "verbose"] {
            if server.contains_key(serde_yaml::Value::String(key.to_string())) {
                return Err(ConfigError::validation(format!(
                    "server.{key} was removed because it had no effect"
                )));
            }
        }
    }

    let Some(sources) = raw.get("sources").and_then(|v| v.as_sequence()) else {
        return Ok(());
    };
    for (i, source) in sources.iter().enumerate() {
        let Some(map) = source.as_mapping() else {
            continue;
        };
        for key in ["inject_port", "forward_port", "forward_ports"] {
            if map.contains_key(serde_yaml::Value::String(key.to_string())) {
                return Err(ConfigError::validation(format!(
                    "sources[{i}].{key} was removed; use the /api/v1/control WebSocket API instead"
                )));
            }
        }
        if map
            .get(serde_yaml::Value::String("type".to_string()))
            .and_then(serde_yaml::Value::as_str)
            == Some("network_capture")
        {
            return Err(ConfigError::validation(format!(
                "sources[{i}].type 'network_capture' was removed; use an explicit UDP source instead"
            )));
        }
        if map
            .get(serde_yaml::Value::String("parser".to_string()))
            .and_then(serde_yaml::Value::as_mapping)
            .and_then(|parser| {
                parser
                    .get(serde_yaml::Value::String("type".to_string()))
                    .and_then(serde_yaml::Value::as_str)
            })
            == Some("cbor-datagram")
        {
            return Err(ConfigError::validation(format!(
                "sources[{i}].parser.type 'cbor-datagram' was removed; use text or a retained protocol parser"
            )));
        }
        for key in [
            "interface",
            "bpf_filter",
            "network_backend",
            "mock_interval",
            "udp",
            "snaplen",
            "promisc",
            "pcap",
            "payload",
        ] {
            if map.contains_key(serde_yaml::Value::String(key.to_string())) {
                return Err(ConfigError::validation(format!(
                    "sources[{i}].{key} was removed with network capture support"
                )));
            }
        }
    }
    Ok(())
}

/// Validate the parsed config, applying defaults and checking constraints.
fn validate_config(config: &mut AppConfig, config_path: &Path) -> Result<(), ConfigError> {
    for (name, plugin) in &config.frontend_plugins {
        if plugin.builtin.as_deref() == Some("hex-coap") {
            return Err(ConfigError::validation(format!(
                "frontend_plugins.{name}.builtin 'hex-coap' was removed; attach parser.type 'hex-coap' to the source instead"
            )));
        }
    }

    crate::levels::validate_level_config(config).map_err(ConfigError::validation)?;

    let mut source_names = HashSet::new();

    // ── Validate sources ──
    for (i, src) in config.sources.iter_mut().enumerate() {
        let ctx = || format!("sources[{i}]");

        if src.name.is_empty() {
            return Err(ConfigError::validation(format!(
                "{}.name must be non-empty",
                ctx()
            )));
        }
        if !source_names.insert(src.name.clone()) {
            return Err(ConfigError::validation(format!(
                "{}.name duplicate: {:?}",
                ctx(),
                src.name
            )));
        }

        let stype = src.source_type.to_lowercase();
        match stype.as_str() {
            "uart" => {
                // port must be a non-empty string
                let port = yaml_string(&src.port).ok_or_else(|| {
                    ConfigError::validation(format!(
                        "{}.port must be a string for uart sources",
                        ctx()
                    ))
                })?;
                if port.is_empty() {
                    return Err(ConfigError::validation(format!(
                        "{}.port must not be empty",
                        ctx()
                    )));
                }
            }
            "udp" => {
                // port must be an integer
                yaml_u64(&src.port).ok_or_else(|| {
                    ConfigError::validation(format!(
                        "{}.port must be an integer for udp sources",
                        ctx()
                    ))
                })?;
            }
            "instrument" => {
                let path = yaml_string(&src.port).ok_or_else(|| {
                    ConfigError::validation(format!(
                        "{}.port must be a string path for instrument sources",
                        ctx()
                    ))
                })?;
                if path.trim().is_empty() {
                    return Err(ConfigError::validation(format!(
                        "{}.port must not be empty",
                        ctx()
                    )));
                }
            }
            "file" => {
                let port = yaml_string(&src.port).ok_or_else(|| {
                    ConfigError::validation(format!(
                        "{}.port must be a string for file sources",
                        ctx()
                    ))
                })?;
                if port.is_empty() {
                    return Err(ConfigError::validation(format!(
                        "{}.port must not be empty",
                        ctx()
                    )));
                }
                // File paths are relative to the config file, like `logs.dir`
                // and `parser.database`, not to the process working directory.
                let resolved = super::paths::resolve_relative_to_config(config_path, port);
                src.port = serde_yaml::Value::String(resolved.display().to_string());
            }
            "tcp" => {
                let map = src.port.as_mapping().ok_or_else(|| {
                    ConfigError::validation(format!(
                        "sources.{}.host and sources.{}.port are required for tcp sources",
                        src.name, src.name
                    ))
                })?;
                let host = map
                    .get(serde_yaml::Value::String("host".to_string()))
                    .and_then(serde_yaml::Value::as_str)
                    .map(str::trim)
                    .filter(|host| !host.is_empty())
                    .ok_or_else(|| {
                        ConfigError::validation(format!(
                            "sources.{}.host is required for tcp sources",
                            src.name
                        ))
                    })?;
                let port = map
                    .get(serde_yaml::Value::String("port".to_string()))
                    .and_then(yaml_u64)
                    .filter(|port| *port <= u16::MAX as u64)
                    .ok_or_else(|| {
                        ConfigError::validation(format!(
                            "sources.{}.port must be an integer from 0 to 65535 for tcp sources",
                            src.name
                        ))
                    })?;
                let _ = (host, port);
            }
            other => {
                return Err(ConfigError::validation(format!(
                    "{}.type unsupported: {other:?} (use 'uart', 'udp', 'file', or 'tcp')",
                    ctx()
                )));
            }
        }

        // Validate parser type
        let parser_type = &src.parser.parser_type;
        if !matches!(
            parser_type.as_str(),
            "text" | "hex-coap" | "slip-coap" | "zephyr-dict" | "zephyr-dict-hex" | "zephyr-trace"
        ) {
            return Err(ConfigError::validation(format!(
                "{}.parser.type unsupported: {parser_type:?} (use 'text', 'hex-coap', 'slip-coap', 'zephyr-dict', 'zephyr-dict-hex', or 'zephyr-trace')",
                ctx()
            )));
        }
        if parser_type == "zephyr-trace" {
            if stype == "udp" {
                return Err(ConfigError::validation(format!(
                    "sources.{}.parser.type 'zephyr-trace' is not valid for udp sources",
                    src.name
                )));
            }
            if let Some(link) = src.parser.link.as_deref() {
                if !matches!(link, "stream" | "swo") {
                    return Err(ConfigError::validation(format!(
                        "sources.{}.parser.link unknown: {:?} (use 'stream' or 'swo')",
                        src.name, link
                    )));
                }
            }
            let metadata = src
                .parser
                .metadata
                .as_deref()
                .filter(|path| !path.trim().is_empty())
                .ok_or_else(|| {
                    ConfigError::validation(format!(
                        "sources.{}.parser.metadata is required for parser.type 'zephyr-trace'",
                        src.name
                    ))
                })?;
            let resolved = super::paths::resolve_relative_to_config(config_path, metadata);
            let text = std::fs::read_to_string(&resolved).map_err(|e| {
                ConfigError::validation(format!(
                    "sources.{}.parser.metadata cannot be read from {}: {e}",
                    src.name,
                    resolved.display()
                ))
            })?;
            crate::trace_lib::Metadata::parse(&text).map_err(|e| {
                ConfigError::validation(format!(
                    "sources.{}.parser.metadata cannot be parsed: {e}",
                    src.name
                ))
            })?;
            src.parser.metadata = Some(resolved.display().to_string());
        } else {
            if src.parser.metadata.is_some() {
                return Err(ConfigError::validation(format!(
                    "sources.{}.parser.metadata is only valid for parser.type 'zephyr-trace'",
                    src.name
                )));
            }
            if src.parser.link.is_some() {
                return Err(ConfigError::validation(format!(
                    "sources.{}.parser.link is only valid for parser.type 'zephyr-trace'",
                    src.name
                )));
            }
        }
        if src.parser.watch && !matches!(parser_type.as_str(), "zephyr-dict" | "zephyr-dict-hex") {
            return Err(ConfigError::validation(format!(
                "{}.parser.watch is only valid for parser.type 'zephyr-dict' or 'zephyr-dict-hex' (got {parser_type:?})",
                ctx()
            )));
        }
        if src.parser.raw_capture && parser_type != "zephyr-dict" {
            return Err(ConfigError::validation(format!(
                "{}.parser.raw_capture is only valid for parser.type 'zephyr-dict' (got {parser_type:?})",
                ctx()
            )));
        }
        if let Some(identity) = &src.parser.identity {
            if parser_type != "zephyr-dict" || stype != "uart" {
                return Err(ConfigError::validation(format!(
                    "{}.parser.identity is only valid for parser.type 'zephyr-dict' on a UART source (got {parser_type:?} on {stype:?})",
                    ctx()
                )));
            }
            let regex = regex::Regex::new(&identity.line_regex).map_err(|e| {
                ConfigError::validation(format!("{}.parser.identity.line_regex: {e}", ctx()))
            })?;
            if identity.line_regex.chars().count() > 1024
                || regex.captures_len() < 2
                || regex.is_match("")
                || identity.db_field.trim().is_empty()
            {
                return Err(ConfigError::validation(format!(
                    "{}.parser.identity needs a line_regex of at most 1024 characters with a capture group that does not match an empty line, and a db_field",
                    ctx()
                )));
            }
        }
        if parser_type == "slip-coap" && stype != "uart" {
            return Err(ConfigError::validation(format!(
                "{}.parser.type 'slip-coap' is only valid for UART sources (got source type {stype:?})",
                ctx()
            )));
        }
        if matches!(parser_type.as_str(), "zephyr-dict" | "zephyr-dict-hex") {
            let paths = src
                .parser
                .database
                .as_ref()
                .map(|db| db.paths())
                .unwrap_or_default();
            if paths.is_empty() || paths.iter().any(|path| path.trim().is_empty()) {
                return Err(ConfigError::validation(format!(
                    "{}.parser.database is required for parser.type '{parser_type}'",
                    ctx()
                )));
            }
            for path in src.parser.database.as_mut().unwrap().paths_mut() {
                *path = super::paths::resolve_relative_to_config(config_path, path)
                    .display()
                    .to_string();
            }
            // A folder is expanded once, here: everything downstream sees plain files.
            let database = src.parser.database.as_mut().unwrap();
            if database
                .paths()
                .iter()
                .any(|path| std::path::Path::new(path).is_dir())
            {
                if database.paths().len() != 1 {
                    return Err(ConfigError::validation(format!(
                        "{}.parser.database: a folder must be the only entry",
                        ctx()
                    )));
                }
                let folder = database.paths()[0].clone();
                let found = super::paths::discover_dictionaries(std::path::Path::new(&folder))
                    .map_err(|e| {
                        ConfigError::validation(format!("{}.parser.database: {e}", ctx()))
                    })?;
                if found.is_empty() {
                    return Err(ConfigError::validation(format!(
                        "{}.parser.database: no log_dictionary*.json found in {folder}",
                        ctx()
                    )));
                }
                *database = DictionaryPaths::Multiple(found);
                src.parser.database_folder = Some(folder);
            }
        }
    }

    // ── Validate merges ──
    let mut merge_names: HashSet<String> = HashSet::new();
    for (i, merge) in config.merges.iter().enumerate() {
        let ctx = || format!("merges[{i}]");

        if merge.name.is_empty() {
            return Err(ConfigError::validation(format!(
                "{}.name must be non-empty",
                ctx()
            )));
        }
        if source_names.contains(&merge.name) {
            return Err(ConfigError::validation(format!(
                "{}.name {:?} collides with an existing source name",
                ctx(),
                merge.name
            )));
        }
        if !merge_names.insert(merge.name.clone()) {
            return Err(ConfigError::validation(format!(
                "{}.name duplicate: {:?}",
                ctx(),
                merge.name
            )));
        }
        if merge.of.len() < 2 {
            return Err(ConfigError::validation(format!(
                "{}.of must list at least 2 source names",
                ctx()
            )));
        }
        let mut seen = HashSet::new();
        for name in &merge.of {
            if !source_names.contains(name) {
                return Err(ConfigError::validation(format!(
                    "{}.of references unknown source: {name:?}",
                    ctx()
                )));
            }
            if !seen.insert(name.clone()) {
                return Err(ConfigError::validation(format!(
                    "{}.of lists {name:?} more than once",
                    ctx()
                )));
            }
        }
    }

    // ── Validate tabs ──
    let timeline_names: HashSet<String> = config
        .timelines
        .iter()
        .map(|timeline| timeline.id.clone())
        .collect();
    if config.tabs.is_empty() && !config.sources.is_empty() {
        // Tabs are optional; if missing, each source gets its own tab.
        // We'll handle this in the runtime, not here.
    }

    let ui_tabs_prefix = if config.version == 2 {
        "ui.tabs"
    } else {
        "tabs"
    };
    for (i, tab) in config.tabs.iter().enumerate() {
        let ctx = || format!("{ui_tabs_prefix}[{i}]");

        if tab.label.is_empty() {
            return Err(ConfigError::validation(format!(
                "{}.label must be non-empty",
                ctx()
            )));
        }
        if tab.rows.is_empty() && (tab.panes.is_empty() || tab.panes.len() > 3) {
            return Err(ConfigError::validation(format!(
                "{}.panes must contain 1 to 3 pane definitions",
                ctx()
            )));
        }

        for (j, pane) in tab.panes.iter().enumerate() {
            let pane_source = pane.source_name();
            if !source_names.contains(pane_source)
                && !merge_names.contains(pane_source)
                && !timeline_names.contains(pane_source)
            {
                return Err(ConfigError::validation(format!(
                    "{}.panes[{j}] unknown source: {pane_source:?}",
                    ctx()
                )));
            }
        }
    }

    // ── Validate server verbosity ──
    if let Some(ref v) = config.server.verbosity {
        if v != "quiet" && v != "events" && v != "full" {
            return Err(ConfigError::validation(format!(
                "server.verbosity must be one of: quiet, events, full (got {v:?})"
            )));
        }
    }

    validate_tunnels(config)?;
    validate_serial(config)?;
    validate_serial_paths(config)?;

    Ok(())
}

/// A tunnel needs two different, non-empty ports; the path itself is checked in
/// [`validate_serial_paths`], which knows every user of a device path.
fn validate_tunnels(config: &AppConfig) -> Result<(), ConfigError> {
    for (name, tunnel) in &config.tunnels {
        if name.is_empty() {
            return Err(ConfigError::validation("tunnel names must be non-empty"));
        }
        for (side, path) in [("a", &tunnel.a), ("b", &tunnel.b)] {
            if path.is_empty() {
                return Err(ConfigError::validation(format!(
                    "tunnels.{name}.{side} must be a non-empty serial port path"
                )));
            }
        }
        if tunnel.baud == Some(0) {
            return Err(ConfigError::validation(format!(
                "tunnels.{name}.baud must be greater than zero"
            )));
        }
    }
    Ok(())
}

/// Claim a device path for one config key; the error names both the path and the previous user.
fn claim_path(
    owners: &mut HashMap<String, String>,
    path: &str,
    key: &str,
) -> Result<(), ConfigError> {
    match owners.insert(path.to_string(), key.to_string()) {
        Some(previous) if previous != key => Err(ConfigError::validation(format!(
            "{key} {path:?} is already used by {previous}"
        ))),
        _ => Ok(()),
    }
}

/// A device path has exactly one user (design 3.1): a physical port of the switch, a UART
/// log source or a tunnel shorthand. Two UART sources on one path stay allowed, as before.
fn validate_serial_paths(config: &AppConfig) -> Result<(), ConfigError> {
    let mut owners: HashMap<String, String> = HashMap::new();
    for src in config
        .sources
        .iter()
        .filter(|src| src.source_type.eq_ignore_ascii_case("uart"))
    {
        if let Some(path) = yaml_string(&src.port) {
            let key = format!("source {:?}", src.name);
            owners.entry(path.to_string()).or_insert(key);
        }
    }
    for (name, tunnel) in &config.tunnels {
        for (side, path) in [("a", &tunnel.a), ("b", &tunnel.b)] {
            claim_path(&mut owners, path, &format!("tunnels.{name}.{side}"))?;
        }
    }
    for (name, port) in &config.serial.ports {
        claim_path(
            &mut owners,
            &port.path,
            &format!("serial.ports.{name}.path"),
        )?;
    }
    Ok(())
}

/// The serial switch rules of design section 4. Every error names the key path of the
/// offending value, e.g. `serial.routes.LINK.b: unknown endpoint "NOPE"`.
fn validate_serial(config: &AppConfig) -> Result<(), ConfigError> {
    let serial = &config.serial;

    // ── Endpoints: one namespace for physical and virtual ports ──
    let mut endpoints: BTreeMap<&str, String> = BTreeMap::new();
    for (name, port) in &serial.ports {
        if name.is_empty() {
            return Err(ConfigError::validation(
                "serial.ports: port names must be non-empty",
            ));
        }
        if port.path.trim().is_empty() {
            return Err(ConfigError::validation(format!(
                "serial.ports.{name}.path must be a non-empty serial port path"
            )));
        }
        if port.baud == Some(0) {
            return Err(ConfigError::validation(format!(
                "serial.ports.{name}.baud must be greater than zero"
            )));
        }
        endpoints.insert(name.as_str(), format!("serial.ports.{name}"));
    }

    let mut links: BTreeMap<&str, &str> = BTreeMap::new();
    for (name, virtual_port) in &serial.virtual_ports {
        if name.is_empty() {
            return Err(ConfigError::validation(
                "serial.virtual: virtual port names must be non-empty",
            ));
        }
        if virtual_port.link.trim().is_empty() || !Path::new(virtual_port.link.trim()).is_absolute()
        {
            return Err(ConfigError::validation(format!(
                "serial.virtual.{name}.link must be an absolute path other programs can open (got {:?})",
                virtual_port.link
            )));
        }
        if let Some(previous) = links.insert(virtual_port.link.as_str(), name.as_str()) {
            return Err(ConfigError::validation(format!(
                "serial.virtual.{name}.link {:?} is already the link of virtual port {previous:?}",
                virtual_port.link
            )));
        }
        if let Some(previous) = endpoints.insert(name.as_str(), format!("serial.virtual.{name}")) {
            return Err(ConfigError::validation(format!(
                "serial.virtual.{name}: endpoint name {name:?} is already used by {previous}"
            )));
        }
    }

    // Every name of the model (design 4): the serial names plus what the `tunnels:`
    // shorthand stands for, a route `<N>` and its ports `<N>.a` and `<N>.b`.
    let mut names: BTreeMap<String, String> = endpoints
        .iter()
        .map(|(name, key)| ((*name).to_string(), key.clone()))
        .collect();
    for (name, route) in &serial.routes {
        if name.is_empty() {
            return Err(ConfigError::validation(
                "serial.routes: route names must be non-empty",
            ));
        }
        let key = format!("serial.routes.{name}");
        if let Some(previous) = names.insert(name.clone(), key.clone()) {
            return Err(ConfigError::validation(format!(
                "{key}: name {name:?} is already used by {previous}"
            )));
        }
        for (side, endpoint) in [("a", &route.a), ("b", &route.b)] {
            if !endpoints.contains_key(endpoint.as_str()) {
                return Err(ConfigError::validation(format!(
                    "{key}.{side}: unknown endpoint {endpoint:?} (names of serial.ports and serial.virtual)"
                )));
            }
        }
        if route.a == route.b {
            return Err(ConfigError::validation(format!(
                "{key}: a and b must name two different endpoints, both are {:?}",
                route.a
            )));
        }
    }
    for name in config.tunnels.keys() {
        for (used, key) in [
            (name.clone(), format!("tunnels.{name}")),
            (format!("{name}.a"), format!("tunnels.{name}.a")),
            (format!("{name}.b"), format!("tunnels.{name}.b")),
        ] {
            if let Some(previous) = names.insert(used.clone(), key.clone()) {
                return Err(ConfigError::validation(format!(
                    "{key}: name {used:?} is already used by {previous}"
                )));
            }
        }
    }

    // ── Exclusivity: an endpoint is in at most one route that starts on ──
    let mut on: BTreeMap<&str, &str> = BTreeMap::new();
    for (name, route) in serial.routes.iter().filter(|(_, route)| route.enabled) {
        for (side, endpoint) in [("a", &route.a), ("b", &route.b)] {
            if let Some(previous) = on.insert(endpoint.as_str(), name.as_str()) {
                return Err(ConfigError::validation(format!(
                    "serial.routes.{name}.{side}: endpoint {endpoint:?} is already enabled by route {previous:?}; an endpoint is in at most one route that is on"
                )));
            }
        }
    }

    // ── Sources and merges share this namespace; a port that is sniffed also reserves
    // the sources its sniffer creates, `<PORT>.rx` and `<PORT>.tx` (design 3.4) ──
    let mut sources: BTreeMap<&str, String> = config
        .sources
        .iter()
        .map(|src| (src.name.as_str(), format!("source {:?}", src.name)))
        .collect();
    for merge in &config.merges {
        sources
            .entry(merge.name.as_str())
            .or_insert_with(|| format!("merge {:?}", merge.name));
    }
    for (name, key) in &names {
        if let Some(owner) = sources.get(name.as_str()) {
            return Err(ConfigError::validation(format!(
                "{key}: name {name:?} collides with {owner}"
            )));
        }
    }
    for (name, port) in &serial.ports {
        if port.sniff.parser == SniffParser::Off {
            continue;
        }
        for suffix in [".rx", ".tx"] {
            let created = format!("{name}{suffix}");
            let owner = sources.get(created.as_str()).or_else(|| {
                names
                    .get(&created)
                    .filter(|key| **key != format!("serial.ports.{name}"))
            });
            if let Some(owner) = owner {
                return Err(ConfigError::validation(format!(
                    "serial.ports.{name}.sniff: port {name:?} is recorded as {name}.rx and {name}.tx, and {created:?} is already used by {owner}"
                )));
            }
        }
    }

    Ok(())
}

impl ConfigError {
    fn validation(msg: impl Into<String>) -> Self {
        Self::Validation(msg.into())
    }
}

/// Extract a string from a serde_yaml::Value.
fn yaml_string(value: &serde_yaml::Value) -> Option<&str> {
    match value {
        serde_yaml::Value::String(s) => Some(s.as_str()),
        _ => None,
    }
}

/// Extract a u64 from a serde_yaml::Value.
fn yaml_u64(value: &serde_yaml::Value) -> Option<u64> {
    match value {
        serde_yaml::Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sample_config_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("config-samples")
    }

    fn load_sample(name: &str) -> Result<AppConfig, ConfigError> {
        let path = sample_config_dir().join(name);
        load_config(&path)
    }

    #[test]
    fn version_two_mapping_normalizes_sources_listen_and_ui() {
        let yaml = r#"
version: 2
server:
  listen: 0.0.0.0:19090
logs:
  dir: artifacts
sources:
  DUT:
    type: uart
    path: /dev/ttyUSB0
    baud: 921600
  HOST:
    type: udp
    port: 16000
ui:
  tabs:
    - title: Device
      sources: [DUT, HOST]
"#;
        let path = std::env::temp_dir().join("embed-log-v2-normalization-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let cfg = load_config(&path).unwrap();
        assert_eq!(cfg.version, 2);
        assert_eq!(cfg.server.host, "0.0.0.0");
        assert_eq!(cfg.server.ws_port, 19090);
        assert_eq!(cfg.sources[0].name, "DUT");
        assert_eq!(cfg.sources[0].baudrate, Some(921_600));
        assert_eq!(cfg.sources[1].port.as_u64(), Some(16_000));
        assert_eq!(cfg.tabs[0].label, "Device");
        assert_eq!(cfg.tabs[0].panes.len(), 2);
        assert!(cfg.ui_lists_tabs, "the file listed this layout itself");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn version_two_defaults_to_18080_and_generates_tabs() {
        let yaml = r#"
version: 2
sources:
  LOG:
    type: file
    path: device.log
"#;
        let path = std::env::temp_dir().join("embed-log-v2-defaults-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let cfg = load_config(&path).unwrap();
        assert_eq!(cfg.server.host, "127.0.0.1");
        assert_eq!(cfg.server.ws_port, 18080);
        assert_eq!(cfg.tabs.len(), 1);
        assert_eq!(cfg.tabs[0].label, "LOG");
        assert!(
            !cfg.ui_lists_tabs,
            "the tabs were generated per source, not listed by the file"
        );
        std::fs::remove_file(path).ok();
    }

    /// The runtime tells the two apart because a port it sniffs adds a tab to a config that left
    /// the layout to it, and no tab to a config that wrote one (design 3.4).
    #[test]
    fn only_a_ui_section_of_its_own_counts_as_a_listed_layout() {
        let write = |name: &str, body: &str| {
            let path = std::env::temp_dir().join(name);
            std::fs::write(&path, body).unwrap();
            path
        };
        let listed = write(
            "embed-log-v2-ui-listed-test.yml",
            "version: 2\nsources:\n  LOG:\n    type: file\n    path: device.log\nui:\n  tabs:\n    - title: All\n      sources: [LOG]\n",
        );
        assert!(load_config(&listed).unwrap().ui_lists_tabs);

        let empty = write(
            "embed-log-v2-ui-empty-test.yml",
            "version: 2\nsources:\n  LOG:\n    type: file\n    path: device.log\nui:\n  tabs: []\n",
        );
        assert!(
            !load_config(&empty).unwrap().ui_lists_tabs,
            "a ui that lists no tabs leaves the layout where it was"
        );

        let v1 = write(
            "embed-log-v1-ui-listed-test.yml",
            "version: 1\nsources:\n  - name: LOG\n    type: file\n    port: device.log\ntabs:\n  - label: All\n    panes: [LOG]\n",
        );
        assert!(
            load_config(&v1).unwrap().ui_lists_tabs,
            "v1 always names its tabs"
        );

        for path in [listed, empty, v1] {
            std::fs::remove_file(path).ok();
        }
    }

    #[test]
    fn version_two_rejects_legacy_source_fields() {
        let yaml = r#"
version: 2
server:
  listen: 127.0.0.1:18080
sources:
  DUT:
    type: uart
    port: /dev/ttyUSB0
"#;
        let path = std::env::temp_dir().join("embed-log-v2-legacy-fields-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let err = load_config(&path).unwrap_err().to_string();
        assert!(
            err.contains("port is only valid for udp sources; use path"),
            "{err}"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn version_two_rejects_legacy_server_fields() {
        let yaml = r#"
version: 2
server:
  host: 127.0.0.1
sources: {}
"#;
        let path = std::env::temp_dir().join("embed-log-v2-legacy-server-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let err = load_config(&path).unwrap_err().to_string();
        assert!(err.contains("unknown field `host`"), "{err}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn version_two_rejects_invalid_listen_endpoint() {
        let yaml = "version: 2\nserver:\n  listen: localhost\nsources: {}\n";
        let path = std::env::temp_dir().join("embed-log-v2-listen-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let err = load_config(&path).unwrap_err().to_string();
        assert!(err.contains("server.listen must be HOST:PORT"), "{err}");
        std::fs::remove_file(path).ok();
    }

    fn load_yaml(name: &str, yaml: &str) -> Result<AppConfig, ConfigError> {
        let path = std::env::temp_dir().join(format!("{name}-{}.yml", std::process::id()));
        std::fs::write(&path, yaml).unwrap();
        let result = load_config(&path);
        std::fs::remove_file(&path).ok();
        result
    }

    #[test]
    fn tunnels_parse_and_round_trip() {
        let yaml = r#"
version: 2
sources:
  READER:
    type: uart
    path: /dev/cu.usbserial-12200
tunnels:
  DUT_LINK:
    a: /dev/cu.usbserial-12202
    b: /dev/cu.usbserial-12203
    baud: 460800
    direction: b-to-a
  IDLE:
    a: /dev/ttyA
    b: /dev/ttyB
    enabled: true
"#;
        let cfg = load_yaml("embed-log-tunnels", yaml).unwrap();
        let link = &cfg.tunnels["DUT_LINK"];
        assert_eq!(link.a, "/dev/cu.usbserial-12202");
        assert_eq!(link.b, "/dev/cu.usbserial-12203");
        assert_eq!(link.baud, Some(460_800));
        assert!(!link.enabled);
        assert_eq!(link.direction, TunnelDirection::BToA);
        assert!(cfg.tunnels["IDLE"].enabled);
        assert_eq!(cfg.tunnels["IDLE"].direction, TunnelDirection::Both);

        let yaml = config_to_v2_yaml(&cfg).unwrap();
        let again = load_yaml("embed-log-tunnels-round-trip", &yaml).unwrap();
        assert_eq!(again.tunnels, cfg.tunnels);
    }

    #[test]
    fn tunnels_reject_shared_ports_and_unknown_fields() {
        let used_by_source = r#"
version: 2
sources:
  READER:
    type: uart
    path: /dev/ttyA
tunnels:
  LINK:
    a: /dev/ttyA
    b: /dev/ttyB
"#;
        let error = load_yaml("embed-log-tunnel-source", used_by_source)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("already used by source \"READER\""),
            "{error}"
        );

        let same_port = r#"
version: 2
tunnels:
  LINK:
    a: /dev/ttyA
    b: /dev/ttyA
"#;
        let error = load_yaml("embed-log-tunnel-same", same_port)
            .unwrap_err()
            .to_string();
        assert!(error.contains("tunnels.LINK.b"), "{error}");

        let typo = r#"
version: 2
tunnels:
  LINK:
    a: /dev/ttyA
    b: /dev/ttyB
    baudrate: 9600
"#;
        assert!(load_yaml("embed-log-tunnel-typo", typo).is_err());
    }

    #[test]
    fn serial_section_parses_and_round_trips_next_to_tunnels() {
        let yaml = r#"
version: 2
sources:
  READER:
    type: uart
    path: /dev/ttyR
serial:
  ports:
    RDR:
      path: /dev/ttyA
      baud: 460800
    CTRL:
      path: /dev/ttyB
      sniff:
        parser: "off"
  virtual:
    STATION:
      link: /tmp/bench/ctrl
  routes:
    LINK:
      a: RDR
      b: CTRL
      direction: a-to-b
tunnels:
  OLD:
    a: /dev/ttyX
    b: /dev/ttyY
"#;
        let cfg = load_yaml("embed-log-serial-section", yaml).unwrap();
        assert_eq!(cfg.serial.ports["RDR"].baud, Some(460_800));
        assert_eq!(cfg.serial.ports["RDR"].sniff.parser, SniffParser::SlipCoap);
        assert_eq!(cfg.serial.ports["CTRL"].sniff.parser, SniffParser::Off);
        assert_eq!(cfg.serial.virtual_ports["STATION"].link, "/tmp/bench/ctrl");
        assert_eq!(cfg.serial.routes["LINK"].direction, TunnelDirection::AToB);
        assert!(!cfg.serial.routes["LINK"].enabled);

        // `serial:` and `tunnels:` stay apart, and the desugared ports are not written back.
        let yaml = config_to_v2_yaml(&cfg).unwrap();
        assert!(yaml.contains("serial:"), "{yaml}");
        assert!(yaml.contains("tunnels:"), "{yaml}");
        assert!(
            !yaml.contains("OLD.a"),
            "the desugared tunnel ports are not written back:\n{yaml}"
        );
        let again = load_yaml("embed-log-serial-round-trip", &yaml).unwrap();
        assert_eq!(again.serial, cfg.serial);
        assert_eq!(again.tunnels, cfg.tunnels);

        // The model adds them again on the next load.
        let model = again.serial_model();
        assert_eq!(model.ports["OLD.a"].path, "/dev/ttyX");
        assert!(model.ports["OLD.b"].on_demand);
        assert_eq!(model.routes["OLD"].a, "OLD.a");
    }

    #[test]
    fn a_config_without_serial_is_unchanged_and_writes_no_serial_key() {
        let cfg = load_yaml(
            "embed-log-serial-absent",
            "version: 2\nsources:\n  LOG:\n    type: file\n    path: a.log\n",
        )
        .unwrap();
        assert!(cfg.serial.is_empty());
        assert!(cfg.serial_model().is_empty());
        let yaml = config_to_v2_yaml(&cfg).unwrap();
        assert!(!yaml.contains("serial:"), "{yaml}");
        assert!(!yaml.contains("tunnels:"), "{yaml}");
    }

    #[test]
    fn serial_section_rejects_unknown_fields() {
        let error = load_yaml(
            "embed-log-serial-typo",
            "version: 2\nserial:\n  links: {}\n",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("unknown field `links`"), "{error}");
    }

    /// The `serial:` body of a v2 config, ready to paste after `serial:`.
    fn serial_config(body: &str) -> String {
        format!("version: 2\nserial:\n{body}")
    }

    fn serial_error(tag: &str, body: &str) -> String {
        load_yaml(tag, &serial_config(body))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn serial_ports_need_a_path_and_a_positive_baud() {
        let error = serial_error(
            "serial-zero-baud",
            "  ports:\n    P:\n      path: /dev/ttyP\n      baud: 0\n",
        );
        assert!(error.contains("serial.ports.P.baud"), "{error}");
        assert!(error.contains("greater than zero"), "{error}");

        let error = serial_error("serial-empty-path", "  ports:\n    P:\n      path: ' '\n");
        assert!(error.contains("serial.ports.P.path"), "{error}");

        // An unset baud rate means the global one, which is fine.
        load_yaml(
            "serial-no-baud",
            &serial_config("  ports:\n    P:\n      path: /dev/ttyP\n"),
        )
        .unwrap();
    }

    #[test]
    fn route_endpoints_are_checked_at_their_key_path() {
        let error = serial_error(
            "serial-route-unknown",
            "  ports:\n    P:\n      path: /dev/ttyP\n  routes:\n    LINK:\n      a: P\n      b: GONE\n",
        );
        assert!(error.contains("serial.routes.LINK.b"), "{error}");
        assert!(error.contains("GONE"), "{error}");

        let error = serial_error(
            "serial-route-loop",
            "  ports:\n    P:\n      path: /dev/ttyP\n  routes:\n    LOOP:\n      a: P\n      b: P\n",
        );
        assert!(error.contains("serial.routes.LOOP"), "{error}");
        assert!(error.contains("different endpoints"), "{error}");
    }

    #[test]
    fn one_enabled_route_claims_an_endpoint() {
        let two_overlapping = |a_on: bool, b_on: bool| {
            format!(
                "  ports:\n    P:\n      path: /dev/ttyP\n    Q:\n      path: /dev/ttyQ\n  routes:\n    A:\n      a: P\n      b: Q\n      enabled: {a_on}\n    B:\n      a: P\n      b: Q\n      enabled: {b_on}\n"
            )
        };
        let error = serial_error("serial-two-enabled", &two_overlapping(true, true));
        for needle in ["serial.routes.B", "P", "A"] {
            assert!(error.contains(needle), "{needle}: {error}");
        }
        // Overlapping routes are fine as long as at most one of them starts on.
        for (a_on, b_on) in [(true, false), (false, true), (false, false)] {
            load_yaml(
                "serial-one-enabled",
                &serial_config(&two_overlapping(a_on, b_on)),
            )
            .unwrap();
        }
    }

    #[test]
    fn a_device_path_has_one_user() {
        let yaml = "version: 2\nsources:\n  LOG:\n    type: uart\n    path: /dev/ttyShared\nserial:\n  ports:\n    P:\n      path: /dev/ttyShared\n";
        let error = load_yaml("serial-path-source", yaml)
            .unwrap_err()
            .to_string();
        assert!(error.contains("serial.ports.P.path"), "{error}");
        assert!(error.contains("source \"LOG\""), "{error}");

        let yaml = "version: 2\ntunnels:\n  T:\n    a: /dev/ttyShared\n    b: /dev/ttyOther\nserial:\n  ports:\n    P:\n      path: /dev/ttyShared\n";
        let error = load_yaml("serial-path-tunnel", yaml)
            .unwrap_err()
            .to_string();
        assert!(error.contains("/dev/ttyShared"), "{error}");
        assert!(error.contains("tunnels.T.a"), "{error}");

        // Two UART sources on one path stayed legal before the switch and stay legal.
        load_yaml(
            "serial-two-uart-sources",
            "version: 2\nsources:\n  A:\n    type: uart\n    path: /dev/ttySame\n  B:\n    type: uart\n    path: /dev/ttySame\n",
        )
        .unwrap();
    }

    #[test]
    fn virtual_links_are_absolute_and_used_once() {
        let error = serial_error(
            "serial-link-relative",
            "  virtual:\n    V:\n      link: bench/v\n",
        );
        assert!(error.contains("serial.virtual.V.link"), "{error}");
        assert!(error.contains("absolute"), "{error}");

        let error = serial_error(
            "serial-link-twice",
            "  virtual:\n    V:\n      link: /tmp/bench/v\n    W:\n      link: /tmp/bench/v\n",
        );
        assert!(error.contains("/tmp/bench/v"), "{error}");
    }

    #[test]
    fn serial_names_live_in_one_namespace() {
        // A port and a virtual port cannot share a name.
        let error = serial_error(
            "serial-ns-port-virtual",
            "  ports:\n    X:\n      path: /dev/ttyX\n  virtual:\n    X:\n      link: /tmp/bench/x\n",
        );
        assert!(error.contains("serial.virtual.X"), "{error}");
        assert!(error.contains("serial.ports.X"), "{error}");

        // Neither can a route, nor a tunnel and the names its shorthand stands for.
        let error = serial_error(
            "serial-ns-route-port",
            "  ports:\n    X:\n      path: /dev/ttyX\n    Y:\n      path: /dev/ttyY\n  routes:\n    X:\n      a: X\n      b: Y\n",
        );
        assert!(error.contains("serial.routes.X"), "{error}");
        let error = load_yaml(
            "serial-ns-tunnel-port",
            "version: 2\nserial:\n  ports:\n    OLD.a:\n      path: /dev/ttyA\ntunnels:\n  OLD:\n    a: /dev/ttyB\n    b: /dev/ttyC\n",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("tunnels.OLD.a"), "{error}");

        // Sources and merges are the same namespace.
        let error = load_yaml(
            "serial-ns-source",
            "version: 2\nsources:\n  LINK:\n    type: file\n    path: a.log\nserial:\n  routes:\n    LINK:\n      a: P\n      b: Q\n  ports:\n    P:\n      path: /dev/ttyP\n    Q:\n      path: /dev/ttyQ\n",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("serial.routes.LINK"), "{error}");
        assert!(error.contains("source \"LINK\""), "{error}");
        let error = load_yaml(
            "serial-ns-merge",
            "version: 2\nsources:\n  A:\n    type: file\n    path: a.log\n  B:\n    type: file\n    path: b.log\nmerges:\n  - name: ALL\n    of: [A, B]\nserial:\n  ports:\n    ALL:\n      path: /dev/ttyAll\n",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("merge \"ALL\""), "{error}");
    }

    #[test]
    fn a_sniffed_port_reserves_its_source_names() {
        for (parser, reserved) in [("slip-coap", true), ("hex", true), ("\"off\"", false)] {
            let yaml = format!(
                "version: 2\nsources:\n  P.rx:\n    type: file\n    path: a.log\nserial:\n  ports:\n    P:\n      path: /dev/ttyP\n      sniff:\n        parser: {parser}\n"
            );
            let result = load_yaml("serial-sniff-name", &yaml);
            if reserved {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("serial.ports.P.sniff"), "{error}");
                assert!(error.contains("P.rx"), "{error}");
                assert!(error.contains("source \"P.rx\""), "{error}");
            } else {
                result.unwrap();
            }
        }

        // The merged view of the port is a source name too.
        let error = load_yaml(
            "serial-sniff-merge-name",
            "version: 2\nsources:\n  A:\n    type: file\n    path: a.log\n  B:\n    type: file\n    path: b.log\nmerges:\n  - name: P\n    of: [A, B]\nserial:\n  ports:\n    P:\n      path: /dev/ttyP\n",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("merge \"P\""), "{error}");
    }

    #[test]
    fn level_profiles_resolve_per_source_and_round_trip() {
        let yaml = r#"
version: 2
level_profiles:
  my-fw:
    case_insensitive: true
    unmatched: inherit
    continuation: '^\s{2,}'
    levels:
      - id: fatal
        label: Fatal
        match: '\[FATAL\]'
        color: red
      - id: err
        match: '<err>'
      - id: trace
        label: Trace
        match: '\[TRACE\]'
        default_visible: false
sources:
  DUT:
    type: udp
    port: 5001
    levels: my-fw
  HOST:
    type: udp
    port: 5002
    levels: off
  AUX:
    type: udp
    port: 5003
  GW:
    type: udp
    port: 5004
    levels:
      pattern: '^(?P<level>[EWID])/'
      aliases: { E: err, W: wrn }
      levels:
        - { id: err, color: '#f00' }
        - { id: wrn }
        - { id: i }
        - { id: d, default_visible: false }
"#;
        let config = load_yaml("levels-ok", yaml).unwrap();
        let levels = crate::levels::source_levels_json(&config);
        assert_eq!(levels["DUT"]["levels"][0]["id"], "fatal");
        assert_eq!(levels["DUT"]["levels"][0]["color"], "red");
        assert_eq!(levels["DUT"]["levels"][2]["default_visible"], false);
        assert_eq!(
            levels["DUT"]["levels"][1]["label"], "err",
            "label defaults to id"
        );
        assert!(levels["HOST"].is_null(), "levels: off");
        assert_eq!(
            levels["AUX"]["levels"][3]["id"], "dbg",
            "built-in zephyr profile"
        );
        assert_eq!(levels["GW"]["levels"].as_array().unwrap().len(), 4);

        // The canonical YAML writer keeps profiles and per-source settings.
        let yaml = config_to_v2_yaml(&config).unwrap();
        let reloaded = load_yaml("levels-roundtrip", &yaml).unwrap();
        assert_eq!(reloaded.level_profiles, config.level_profiles);
        for source in &config.sources {
            let reloaded_source = reloaded
                .sources
                .iter()
                .find(|s| s.name == source.name)
                .unwrap();
            assert_eq!(reloaded_source.levels, source.levels, "{}", source.name);
        }
    }

    #[test]
    fn invalid_level_configuration_is_rejected_with_its_location() {
        let base = "version: 2\nsources:\n  DUT:\n    type: udp\n    port: 5001\n";
        for (extra, expected) in [
            ("    levels: nope\n", "sources.DUT.levels: unknown level profile 'nope'"),
            (
                "    levels: fw\nlevel_profiles:\n  fw:\n    levels:\n      - { id: err, match: '(' }\n",
                "level_profiles.fw.levels[0].match is not a valid regex",
            ),
            (
                "level_profiles:\n  zephyr:\n    levels:\n      - { id: err, match: x }\n",
                "'zephyr' is a reserved profile name",
            ),
            (
                "    levels:\n      levels:\n        - { id: err, match: x, color: 'red;x' }\n",
                "sources.DUT.levels.levels[0].color",
            ),
        ] {
            let error = load_yaml("levels-bad", &format!("{base}{extra}")).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn version_two_round_trip_serializer_uses_canonical_keys() {
        let mut cfg = AppConfig::default();
        cfg.sources.push(SourceConfig {
            name: "DUT".to_string(),
            source_type: "uart".to_string(),
            port: serde_yaml::Value::String("/dev/ttyUSB0".to_string()),
            parser: ParserConfig::default(),
            baudrate: Some(115_200),
            label: None,
            levels: None,
            driver: None,
            mode: None,
            voltage_mv: None,
            on_exit: None,
            policy: None,
            record: None,
        });
        cfg.tabs.push(TabConfig {
            label: "DUT".to_string(),
            panes: vec![PaneConfig::Simple("DUT".to_string())],
            rows: Vec::new(),
        });
        let yaml = config_to_v2_yaml(&cfg).unwrap();
        assert!(yaml.contains("version: 2"));
        assert!(yaml.contains("listen: 127.0.0.1:18080"));
        assert!(yaml.contains("path: /dev/ttyUSB0"));
        assert!(yaml.contains("baud: 115200"));
        assert!(!yaml.contains("baudrate:"));
        assert!(!yaml.contains("ws_port:"));

        let path = std::env::temp_dir().join("embed-log-v2-round-trip-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let loaded = load_config(&path).unwrap();
        assert_eq!(loaded.sources[0].name, "DUT");
        assert_eq!(loaded.sources[0].baudrate, Some(115_200));
        assert_eq!(loaded.server.ws_port, 18080);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn sample_configs_use_version_two_without_legacy_fields() {
        // Verify maintained samples use canonical v2 and do not contain
        // removed inject/forward directives (except in comments).
        let dir = sample_config_dir();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.extension().map(|e| e == "yml").unwrap_or(false) {
                let text = std::fs::read_to_string(&path).unwrap();
                for (i, line) in text.lines().enumerate() {
                    let trimmed = line.trim();
                    if trimmed.starts_with('#') {
                        continue;
                    }
                    assert!(
                        !trimmed.starts_with("inject_port:"),
                        "{}:{} has inject_port: {}",
                        path.display(),
                        i + 1,
                        trimmed
                    );
                    assert!(
                        !trimmed.starts_with("forward_port:"),
                        "{}:{} has forward_port: {}",
                        path.display(),
                        i + 1,
                        trimmed
                    );
                    assert!(
                        !trimmed.starts_with("forward_ports:"),
                        "{}:{} has forward_ports: {}",
                        path.display(),
                        i + 1,
                        trimmed
                    );
                }
                let config = load_config(&path)
                    .unwrap_or_else(|error| panic!("failed to parse {}: {error}", path.display()));
                assert_eq!(config.version, 2, "{} is not config v2", path.display());
            }
        }
    }

    #[test]
    fn removed_server_noop_fields_are_rejected() {
        let yaml = r#"
version: 1
server:
  open_browser: false
sources:
  - name: DUT
    type: udp
    port: 6000
tabs:
  - label: T
    panes: [DUT]
"#;
        let path = std::env::temp_dir().join("noop-server-field-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let err = load_config(&path).unwrap_err().to_string();
        assert!(err.contains("server.open_browser was removed"), "{err}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn legacy_inject_forward_fields_are_rejected() {
        let yaml = r#"
version: 1
sources:
  - name: DUT
    type: uart
    port: /dev/ttyUSB0
    inject_port: 5001
    forward_port: 5002
tabs:
  - label: T
    panes: [DUT]
"#;
        let path = std::env::temp_dir().join("legacy-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let err = load_config(&path).unwrap_err().to_string();
        assert!(err.contains("inject_port was removed"), "{err}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn merge_config_parses_and_pane_can_reference_it() {
        let yaml = r#"
version: 1
sources:
  - name: MCU_LINK_TX
    type: uart
    port: /dev/ttyUSB0
  - name: MCU_LINK_RX
    type: uart
    port: /dev/ttyUSB1
merges:
  - name: MCU_LINK
    label: MCU Link
    of: [MCU_LINK_TX, MCU_LINK_RX]
tabs:
  - label: T
    panes: [MCU_LINK]
"#;
        let path = std::env::temp_dir().join("merge-valid-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let cfg = load_config(&path).unwrap();
        assert_eq!(cfg.merges.len(), 1);
        assert_eq!(cfg.merges[0].of, vec!["MCU_LINK_TX", "MCU_LINK_RX"]);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn merge_name_colliding_with_source_is_rejected() {
        let yaml = r#"
version: 1
sources:
  - name: DUT
    type: udp
    port: 6000
  - name: OTHER
    type: udp
    port: 6001
merges:
  - name: DUT
    of: [DUT, OTHER]
tabs:
  - label: T
    panes: [DUT]
"#;
        let path = std::env::temp_dir().join("merge-collide-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let err = load_config(&path).unwrap_err().to_string();
        assert!(
            err.contains("collides with an existing source name"),
            "{err}"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn merge_of_unknown_source_is_rejected() {
        let yaml = r#"
version: 1
sources:
  - name: DUT
    type: udp
    port: 6000
merges:
  - name: MERGED
    of: [DUT, GHOST]
tabs:
  - label: T
    panes: [DUT]
"#;
        let path = std::env::temp_dir().join("merge-unknown-source-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let err = load_config(&path).unwrap_err().to_string();
        assert!(err.contains("unknown source"), "{err}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn merge_of_with_fewer_than_two_sources_is_rejected() {
        let yaml = r#"
version: 1
sources:
  - name: DUT
    type: udp
    port: 6000
merges:
  - name: MERGED
    of: [DUT]
tabs:
  - label: T
    panes: [DUT]
"#;
        let path = std::env::temp_dir().join("merge-too-few-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let err = load_config(&path).unwrap_err().to_string();
        assert!(err.contains("at least 2 source names"), "{err}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn removed_frontend_hex_coap_plugin_has_migration_error() {
        let yaml = r#"
version: 1
frontend_plugins:
  coap:
    builtin: hex-coap
sources:
  - name: COAP
    type: udp
    port: 6000
tabs:
  - label: CoAP
    panes: [COAP]
"#;
        let path = std::env::temp_dir().join("removed-frontend-hex-coap.yml");
        std::fs::write(&path, yaml).unwrap();
        let error = load_config(&path).unwrap_err().to_string();
        assert!(error.contains("parser.type 'hex-coap'"), "{error}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn hex_coap_parser_is_valid_for_textual_sources() {
        let yaml = r#"
version: 2
sources:
  COAP:
    type: file
    path: capture.log
    parser:
      type: hex-coap
"#;
        let path = std::env::temp_dir().join("hex-coap-valid-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let cfg = load_config(&path).unwrap();
        assert_eq!(cfg.sources[0].parser.parser_type, "hex-coap");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn zephyr_dict_parser_parses_with_database_path() {
        let yaml = r#"
version: 1
sources:
  - name: DUT
    type: uart
    port: /dev/ttyUSB0
    parser:
      type: zephyr-dict
      database: /tmp/database.json
tabs:
  - label: T
    panes: [DUT]
"#;
        let path = std::env::temp_dir().join("zephyr-dict-valid-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let cfg = load_config(&path).unwrap();
        assert_eq!(cfg.sources[0].parser.parser_type, "zephyr-dict");

        let expected_database = if cfg!(windows) {
            "C:/tmp/database.json"
        } else {
            "/tmp/database.json"
        };

        assert_eq!(
            cfg.sources[0].parser.database.as_deref(),
            Some(expected_database)
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn file_source_path_resolves_against_config_dir() {
        let dir = std::env::temp_dir().join(format!("file-src-rel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("embed-log.yml");
        std::fs::write(
            &path,
            "version: 2\nsources:\n  DUT:\n    type: file\n    path: dut.log\n",
        )
        .unwrap();
        let config = load_config(&path).unwrap();
        assert_eq!(
            yaml_string(&config.sources[0].port).unwrap(),
            crate::config::paths::resolve_relative_to_config(&path, "dut.log")
                .display()
                .to_string()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parser_identity_is_validated() {
        let path = std::env::temp_dir().join(format!("parser-identity-{}.yml", std::process::id()));
        let yaml = |parser: &str, source: &str, identity: &str| {
            let place = if source == "uart" {
                "path: /dev/ttyUSB0"
            } else {
                "port: 6000"
            };
            format!("version: 2\nsources:\n  UART_A:\n    type: {source}\n    {place}\n    parser:\n      type: {parser}\n      database: d.json\n      identity: {identity}\n")
        };
        let good = "{line_regex: '^@@ID:([0-9a-f]+)$', db_field: fw_id}";
        std::fs::write(&path, yaml("zephyr-dict", "uart", good)).unwrap();
        let cfg = load_config(&path).unwrap();
        let identity = cfg.sources[0].parser.identity.as_ref().unwrap();
        assert_eq!(
            (identity.line_regex.as_str(), identity.db_field.as_str()),
            ("^@@ID:([0-9a-f]+)$", "fw_id")
        );

        for (parser, source, identity, why) in [
            (
                "zephyr-dict-hex",
                "uart",
                good,
                "the hex parser has no raw lines",
            ),
            (
                "zephyr-dict",
                "udp",
                good,
                "only a UART can switch at runtime",
            ),
            (
                "zephyr-dict",
                "uart",
                "{line_regex: '^@@ID:[0-9a-f]+$', db_field: fw_id}",
                "no capture group",
            ),
            (
                "zephyr-dict",
                "uart",
                "{line_regex: '^(.*)$', db_field: fw_id}",
                "matches an empty line",
            ),
            (
                "zephyr-dict",
                "uart",
                "{line_regex: '^(', db_field: fw_id}",
                "not a regex",
            ),
            (
                "zephyr-dict",
                "uart",
                "{line_regex: '^@@(x)$', db_field: ' '}",
                "blank field",
            ),
            (
                "zephyr-dict",
                "uart",
                "{line_regex: '^@@(x)$', db_field: f, extra: 1}",
                "unknown key",
            ),
        ] {
            std::fs::write(&path, yaml(parser, source, identity)).unwrap();
            assert!(load_config(&path).is_err(), "{why}");
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn dictionary_folder_is_expanded_newest_build_first() {
        let root = std::env::temp_dir().join(format!("dictionary-folder-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).unwrap();
        // The loader resolves a relative folder to its canonical path (/tmp is a link on macOS).
        let root = root.canonicalize().unwrap();
        let make = |relative: &str, age_secs: u64| {
            let path = root.join("build").join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "{}").unwrap();
            let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
            path.display().to_string()
        };
        let old = make("app-old/zephyr/log_dictionary.json", 3600);
        let new = make("app-new/log_dictionary.json", 60);
        make("app-new/readme.json", 10); // not a dictionary
        let yaml = |database: &str| {
            format!("version: 2\nsources:\n  UART_A:\n    type: uart\n    path: /dev/ttyUSB0\n    parser:\n      type: zephyr-dict\n      database: {database}\n")
        };
        let config_path = root.join("embed-log.yml");
        std::fs::write(&config_path, yaml("build")).unwrap();
        let config = load_config(&config_path).unwrap();
        let parser = &config.sources[0].parser;
        assert_eq!(
            parser.database.as_ref().unwrap().paths(),
            [new.clone(), old.clone()]
        );
        assert_eq!(
            parser.database_folder,
            Some(root.join("build").display().to_string())
        );
        // The folder is not part of the serialized config; the files are plain paths.
        assert!(!serde_json::to_string(parser)
            .unwrap()
            .contains("database_folder"));

        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::write(&config_path, yaml("empty")).unwrap();
        assert!(load_config(&config_path)
            .unwrap_err()
            .to_string()
            .contains("no log_dictionary*.json"));

        std::fs::write(&config_path, yaml(&format!("[build, {old}]"))).unwrap();
        assert!(load_config(&config_path)
            .unwrap_err()
            .to_string()
            .contains("only entry"));

        // A file keeps working exactly as before and is not a folder.
        std::fs::write(&config_path, yaml(&old)).unwrap();
        assert_eq!(
            load_config(&config_path).unwrap().sources[0]
                .parser
                .database_folder,
            None
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn dictionary_path_lists_are_ordered_resolved_and_validated() {
        for parser in ["zephyr-dict", "zephyr-dict-hex"] {
            let path = std::env::temp_dir().join(format!(
                "dictionary-list-{parser}-{}.yml",
                std::process::id()
            ));
            let prefix = format!("version: 2\nsources:\n  UART_A:\n    type: uart\n    path: /dev/ttyUSB0\n    parser:\n      type: {parser}\n      database: ");
            std::fs::write(&path, format!("{prefix}[first.json, second.json]\n")).unwrap();
            let config = load_config(&path).unwrap();
            let database = config.sources[0].parser.database.as_ref().unwrap();
            assert_eq!(database.paths().len(), 2);
            for (actual, relative) in database.paths().iter().zip(["first.json", "second.json"]) {
                assert_eq!(
                    *actual,
                    crate::config::paths::resolve_relative_to_config(&path, relative)
                        .display()
                        .to_string()
                );
            }
            assert_eq!(&**database, database.paths()[0]);
            assert!(serde_json::to_value(database).unwrap().is_array());
            for invalid in ["[]", "['']", "[first.json, ' ']", "[first.json, 7]"] {
                std::fs::write(&path, format!("{prefix}{invalid}\n")).unwrap();
                assert!(load_config(&path).is_err(), "{invalid}");
            }
            std::fs::write(&path, format!("{prefix}first.json\n")).unwrap();
            let config = load_config(&path).unwrap();
            assert!(serde_json::to_value(&config.sources[0].parser.database)
                .unwrap()
                .is_string());
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn zephyr_dict_parser_without_database_is_rejected() {
        let yaml = r#"
version: 1
sources:
  - name: DUT
    type: uart
    port: /dev/ttyUSB0
    parser:
      type: zephyr-dict
tabs:
  - label: T
    panes: [DUT]
"#;
        let path = std::env::temp_dir().join("zephyr-dict-missing-db-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let err = load_config(&path).unwrap_err().to_string();
        assert!(err.contains("parser.database is required"), "{err}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn both_dictionary_parser_names_require_a_database() {
        for name in ["zephyr-dict", "zephyr-dict-hex"] {
            let yaml = format!("version: 2\nsources:\n  DUT:\n    type: uart\n    path: /dev/ttyUSB0\n    parser:\n      type: {name}\n");
            let path = std::env::temp_dir().join(format!("{name}-database-validation.yml"));
            std::fs::write(&path, &yaml).unwrap();
            let error = load_config(&path).unwrap_err().to_string();
            assert!(
                error.contains("parser.database is required"),
                "{name}: {error}"
            );
            std::fs::write(&path, format!("{yaml}      database: database.json\n")).unwrap();
            let config = load_config(&path).unwrap();
            assert_eq!(config.sources[0].parser.parser_type, name);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn raw_capture_is_opt_in_and_only_for_the_binary_dictionary_parser() {
        let base =
            "version: 2\nsources:\n  DUT:\n    type: uart\n    path: /dev/ttyUSB0\n    parser:\n";
        let path = std::env::temp_dir().join("dictionary-raw-capture-validation.yml");
        std::fs::write(
            &path,
            format!("{base}      type: zephyr-dict\n      database: d.json\n"),
        )
        .unwrap();
        assert!(!load_config(&path).unwrap().sources[0].parser.raw_capture);
        std::fs::write(
            &path,
            format!(
                "{base}      type: zephyr-dict\n      database: d.json\n      raw_capture: true\n"
            ),
        )
        .unwrap();
        assert!(load_config(&path).unwrap().sources[0].parser.raw_capture);
        for other in ["zephyr-dict-hex\n      database: d.json", "text"] {
            std::fs::write(
                &path,
                format!("{base}      type: {other}\n      raw_capture: true\n"),
            )
            .unwrap();
            let error = load_config(&path).unwrap_err().to_string();
            assert!(
                error.contains("parser.raw_capture is only valid"),
                "{error}"
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn dictionary_watch_is_opt_in_and_only_for_dictionary_parsers() {
        let base =
            "version: 2\nsources:\n  DUT:\n    type: uart\n    path: /dev/ttyUSB0\n    parser:\n";
        let path = std::env::temp_dir().join("dictionary-watch-validation.yml");
        std::fs::write(
            &path,
            format!("{base}      type: zephyr-dict\n      database: d.json\n"),
        )
        .unwrap();
        assert!(!load_config(&path).unwrap().sources[0].parser.watch);
        std::fs::write(
            &path,
            format!("{base}      type: zephyr-dict\n      database: d.json\n      watch: true\n"),
        )
        .unwrap();
        assert!(load_config(&path).unwrap().sources[0].parser.watch);
        std::fs::write(
            &path,
            format!("{base}      type: text\n      watch: true\n"),
        )
        .unwrap();
        let error = load_config(&path).unwrap_err().to_string();
        assert!(error.contains("parser.watch is only valid"), "{error}");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn control_api_defaults_to_true() {
        let yaml = r#"
version: 1
sources:
  - name: DUT
    type: udp
    port: 6000
tabs:
  - label: T
    panes: [DUT]
"#;
        let path = std::env::temp_dir().join("control-api-test.yml");
        std::fs::write(&path, yaml).unwrap();
        let cfg = load_config(&path).unwrap();
        assert!(cfg.server.control_api, "control_api should default to true");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn control_api_can_be_disabled() {
        let yaml = r#"
version: 1
server:
  control_api: false
sources:
  - name: DUT
    type: udp
    port: 6000
tabs:
  - label: T
    panes: [DUT]
"#;
        let path = std::env::temp_dir().join("control-api-disabled.yml");
        std::fs::write(&path, yaml).unwrap();
        let cfg = load_config(&path).unwrap();
        assert!(!cfg.server.control_api, "control_api should be false");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn parse_double_uart_udp_two_tabs() {
        let cfg = load_sample("double_uart_udp_two_tabs.yml").unwrap();
        assert_eq!(cfg.version, 2);
        assert_eq!(cfg.sources.len(), 3);
        assert_eq!(cfg.tabs.len(), 2);
        assert_eq!(cfg.server.ws_port, 18080);
        assert_eq!(cfg.baudrate, 115200);
    }

    #[test]
    fn parse_single_uart_single_tab() {
        let cfg = load_sample("single_uart_single_tab.yml").unwrap();
        assert_eq!(cfg.sources.len(), 1);
        assert_eq!(cfg.sources[0].source_type, "uart");
        assert_eq!(cfg.tabs.len(), 1);
    }

    #[test]
    fn parse_single_file_single_tab() {
        let cfg = load_sample("single_file_single_tab.yml").unwrap();
        assert_eq!(cfg.sources.len(), 1);
        assert_eq!(cfg.sources[0].source_type, "file");
    }

    #[test]
    fn parse_reference_full_annotated() {
        let cfg = load_sample("reference_full_annotated.yml").unwrap();
        assert_eq!(cfg.sources.len(), 2);
        assert_eq!(cfg.tabs.len(), 1);
        assert!(cfg.frontend_plugins.is_empty());
        assert_eq!(cfg.server.default_light_theme.as_deref(), Some("whitesand"));
        assert_eq!(cfg.server.default_dark_theme.as_deref(), Some("one-dark"));
    }

    #[test]
    fn reject_unknown_source_type() {
        let yaml = r#"
version: 1
sources:
  - name: BAD
    type: bluetooth
    port: "hci0"
tabs:
  - label: T
    panes: [BAD]
"#;
        let result: Result<AppConfig, _> = serde_yaml::from_str(yaml);
        // serde will parse it, but validation should catch it
        if let Ok(mut cfg) = result {
            let err = validate_config(&mut cfg, Path::new("test")).unwrap_err();
            assert!(err.to_string().contains("unsupported"), "got: {err}");
        }
    }

    #[test]
    fn reject_tab_with_unknown_source() {
        let yaml = r#"
version: 1
sources:
  - name: A
    type: udp
    port: 6000
tabs:
  - label: T
    panes: [A, NONEXISTENT]
"#;
        let mut cfg: AppConfig = serde_yaml::from_str(yaml).unwrap();
        let err = validate_config(&mut cfg, Path::new("test")).unwrap_err();
        assert!(err.to_string().contains("unknown source"), "got: {err}");
    }

    fn tab_with_panes(count: usize) -> AppConfig {
        let names: Vec<String> = (0..count).map(|i| format!("S{i}")).collect();
        let sources: String = names
            .iter()
            .enumerate()
            .map(|(i, name)| format!("  - name: {name}\n    type: udp\n    port: {}\n", 6000 + i))
            .collect();
        let yaml = format!(
            "version: 1\nsources:\n{sources}tabs:\n  - label: T\n    panes: [{}]\n",
            names.join(", ")
        );
        serde_yaml::from_str(&yaml).unwrap()
    }

    #[test]
    fn a_tab_holds_one_to_three_panes() {
        for count in 1..=3 {
            let mut cfg = tab_with_panes(count);
            validate_config(&mut cfg, Path::new("test")).unwrap_or_else(|e| panic!("{count}: {e}"));
        }
    }

    #[test]
    fn reject_too_many_panes() {
        let mut cfg = tab_with_panes(4);
        let err = validate_config(&mut cfg, Path::new("test")).unwrap_err();
        assert!(err.to_string().contains("1 to 3 pane"), "got: {err}");
    }

    #[test]
    fn parse_all_sample_configs() {
        let dir = sample_config_dir();
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "yml"))
            .collect();

        assert!(
            !entries.is_empty(),
            "no sample configs found in {}",
            dir.display()
        );

        for entry in entries {
            let path = entry.path();
            let name = path.file_name().unwrap().to_string_lossy();
            let result = load_config(&path);
            assert!(
                result.is_ok(),
                "failed to parse {name}: {}",
                result.unwrap_err()
            );
        }
    }

    #[test]
    fn missing_config_file() {
        let err = load_config(Path::new("/nonexistent/config.yml")).unwrap_err();
        assert!(matches!(err, ConfigError::NotFound(_)));
    }

    #[test]
    fn invalid_yaml() {
        let dir = std::env::temp_dir().join("embed-log-test-invalid");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.yml");
        std::fs::write(&path, "{{invalid yaml: [").unwrap();
        let err = load_config(&path).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidYaml(_)));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Write a config to a uniquely-named temp file and load it.
    fn load_inline(test: &str, body: &str) -> Result<AppConfig, ConfigError> {
        let path = std::env::temp_dir().join(format!(
            "embed-log-loader-{}-{test}.yml",
            std::process::id()
        ));
        std::fs::write(&path, body).unwrap();
        let result = load_config(&path);
        std::fs::remove_file(&path).ok();
        result
    }

    #[test]
    fn removed_cbor_parser_has_actionable_error() {
        let err = load_inline(
            "removed-cbor-parser",
            "version: 1\nsources:\n  - name: SENSOR\n    type: udp\n    port: 6000\n    parser:\n      type: cbor-datagram\ntabs:\n  - label: Sensor\n    panes: [SENSOR]\n",
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(msg) if msg.contains("'cbor-datagram' was removed") && msg.contains("retained protocol parser")),
            "expected removed CBOR parser error"
        );
    }

    #[test]
    fn removed_network_capture_source_has_actionable_error() {
        let err = load_inline(
            "removed-network-capture",
            "version: 1\nsources:\n  - name: NET\n    type: network_capture\n    interface: lo\ntabs:\n  - label: Network\n    panes: [NET]\n",
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::Validation(msg) if msg.contains("'network_capture' was removed") && msg.contains("explicit UDP source")),
            "expected removed network capture error"
        );
    }
}
