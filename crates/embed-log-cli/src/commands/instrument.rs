//! Instrument discovery and control through the daemon's control WebSocket.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::{Args, Subcommand};
use serde_json::{json, Value};

use super::daemon::resolve_mutating_endpoint;
use super::sessions::{
    resolve_session, resolve_sessions_dir, LogDirArgs, SessionArg, SessionRecord,
};
use super::watch::ControlClient;
use crate::output::report_json_failure;
use embed_log_core::config::parse_duration_ns;
use embed_log_core::instrument::{
    host_to_recording_t, load_session_recording, recording_clock, stats_json, LoadedRecording,
    Range,
};

#[derive(Debug, Args)]
pub(crate) struct InstrumentArgs {
    /// Registered daemon name. Defaults to EMBED_LOG_INSTANCE; never inferred.
    #[arg(long, global = true, conflicts_with = "url")]
    pub instance: Option<String>,
    /// Explicit unregistered HTTP endpoint.
    #[arg(long, global = true)]
    pub url: Option<String>,
    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: InstrumentCommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum InstrumentCommand {
    /// List configured instruments and their current state.
    List,
    /// Describe one instrument's channels, controls, policy and state.
    Describe {
        /// Configured source name of the instrument.
        source: String,
    },
    /// Set one control within the instrument's policy.
    Set {
        /// Configured source name of the instrument.
        source: String,
        /// Control id from `instrument describe`, such as voltage or output.
        control: String,
        /// Natural voltage (5V, 5000mV) or output state (on/off).
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// Capture full detail from now for a duration and save it.
    Capture {
        /// Configured source name of the instrument.
        source: String,
        /// Duration such as 5s, 500ms or 1min.
        duration: String,
    },
    /// Save full detail from the last period kept in memory.
    Save {
        /// Configured source name of the instrument.
        source: String,
        /// How far back to save, such as 10s, 500ms or 1min.
        #[arg(long)]
        last: String,
    },
    /// Average, charge and energy of a saved recording, or of a range of it.
    Stats {
        #[command(flatten)]
        session: SessionArg,
        /// Source name of the recording. Needed only where the session has several.
        #[arg(long)]
        source: Option<String>,
        /// Channel id, such as current.
        #[arg(long, default_value = "current")]
        channel: String,
        /// Recording time at the start of the range, in nanoseconds.
        #[arg(long)]
        from: Option<u64>,
        /// Recording time at the end of the range, in nanoseconds.
        #[arg(long)]
        to: Option<u64>,
        /// Receive time sequence of the log record that starts the range.
        #[arg(long)]
        from_seq: Option<u64>,
        /// Receive time sequence of the log record that ends the range.
        #[arg(long)]
        to_seq: Option<u64>,
        #[command(flatten)]
        log_dir: LogDirArgs,
        /// Text charge unit: uAh, mAh, Ah or C.
        #[arg(long)]
        charge_unit: Option<String>,
    },
}

impl InstrumentArgs {
    pub(crate) fn machine_output(&self) -> bool {
        self.json
    }
}

pub(crate) async fn cmd_instrument(args: InstrumentArgs) -> Result<()> {
    if let InstrumentCommand::Stats {
        session,
        source,
        channel,
        from,
        to,
        from_seq,
        to_seq,
        log_dir,
        charge_unit,
    } = &args.command
    {
        return cmd_instrument_stats(
            args.json,
            session.get(),
            source.as_deref(),
            channel,
            *from,
            *to,
            *from_seq,
            *to_seq,
            log_dir,
            charge_unit.as_deref(),
        );
    }
    let mut capture_timeout_ms = None;
    let request = match &args.command {
        InstrumentCommand::List => json!({"type": "instrument.list"}),
        InstrumentCommand::Describe { source } => {
            json!({"type": "instrument.describe", "source_id": source})
        }
        InstrumentCommand::Set {
            source,
            control,
            value,
        } => {
            let control_value = match control.as_str() {
                "voltage" => {
                    let Some(mv) = parse_voltage_mv(value) else {
                        return fail(
                            args.json,
                            "INVALID_VALUE",
                            format!(
                                "{} voltage must be 800 to 5000 mV; type volts up to 5 (3.3V) or millivolts from 800 (3300mV), got {value:?}",
                                source
                            ),
                            json!({"source": source, "control": control, "value": value}),
                        );
                    };
                    json!(mv)
                }
                "output" => {
                    let Some(on) = parse_switch(value) else {
                        return fail(
                            args.json,
                            "INVALID_VALUE",
                            format!("{} output expects on or off, got {value:?}", source),
                            json!({"source": source, "control": control, "value": value}),
                        );
                    };
                    json!(on)
                }
                _ => json!(value),
            };
            json!({
                "type": "instrument.set",
                "source_id": source,
                "control": control,
                "value": control_value,
                "origin": "cli",
            })
        }
        InstrumentCommand::Capture { source, duration } => {
            let Some(duration_ms) = parse_duration_ms(duration) else {
                return fail(
                    args.json,
                    "INVALID_VALUE",
                    format!(
                        "{} capture needs a duration with ms, s or min (got {duration:?})",
                        source
                    ),
                    json!({"source": source, "duration": duration}),
                );
            };
            capture_timeout_ms = Some(duration_ms);
            json!({
                "type": "instrument.capture",
                "source_id": source,
                "duration_ms": duration_ms,
            })
        }
        InstrumentCommand::Save { source, last } => {
            let Some(last_ms) = parse_duration_ms(last) else {
                return fail(
                    args.json,
                    "INVALID_VALUE",
                    format!(
                        "{} save needs --last with ms, s or min (got {last:?})",
                        source
                    ),
                    json!({"source": source, "last": last}),
                );
            };
            json!({
                "type": "instrument.save",
                "source_id": source,
                "last_ms": last_ms,
            })
        }
        InstrumentCommand::Stats { .. } => unreachable!("stats handled before the control request"),
    };

    let (_, endpoint) = resolve_mutating_endpoint(args.instance.as_deref(), args.url.as_deref())?;
    let mut client = ControlClient::connect(&endpoint).await?;
    let timeout = capture_timeout_ms
        .map(|ms| Duration::from_millis(ms.saturating_add(10_000)))
        .unwrap_or(Duration::from_secs(10));
    let response = client.request_with_timeout(request, timeout).await?;
    client.close().await;

    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = response.get("error").cloned().unwrap_or(Value::Null);
        let (code, message, details) = match error.as_object() {
            Some(object) => (
                object
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("COMMAND_FAILED")
                    .to_string(),
                object
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("instrument command failed")
                    .to_string(),
                object.get("details").cloned().unwrap_or(Value::Null),
            ),
            None => (
                "COMMAND_FAILED".to_string(),
                error
                    .as_str()
                    .unwrap_or("instrument command failed")
                    .to_string(),
                Value::Null,
            ),
        };
        return fail(args.json, &code, message, details);
    }

    let mut output = response;
    if let Some(object) = output.as_object_mut() {
        object.remove("type");
        object.remove("id");
    }
    if args.json {
        println!("{}", serde_json::to_string(&output)?);
    } else {
        match &args.command {
            InstrumentCommand::List => {
                for instrument in output["instruments"].as_array().into_iter().flatten() {
                    println!(
                        "{} ({}, {}): {} output {}, {} mV",
                        instrument["source"].as_str().unwrap_or("?"),
                        instrument["driver"].as_str().unwrap_or("?"),
                        instrument["model"].as_str().unwrap_or("?"),
                        if instrument["connected"].as_bool() == Some(true) {
                            "connected"
                        } else {
                            "disconnected"
                        },
                        if instrument["output"].as_bool() == Some(true) {
                            "on"
                        } else {
                            "off"
                        },
                        instrument["voltage_mv"].as_u64().unwrap_or(0)
                    );
                }
            }
            InstrumentCommand::Describe { source } => {
                println!(
                    "{} ({}, {}): {} output {}, {} mV{}",
                    source,
                    output["driver"].as_str().unwrap_or("?"),
                    output["model"].as_str().unwrap_or("?"),
                    if output["connected"].as_bool() == Some(true) {
                        "connected"
                    } else {
                        "disconnected"
                    },
                    if output["state"]["output"].as_bool() == Some(true) {
                        "on"
                    } else {
                        "off"
                    },
                    output["state"]["voltage_mv"].as_u64().unwrap_or(0),
                    if output["state"]["settling"].as_bool() == Some(true) {
                        " (settling)"
                    } else {
                        ""
                    }
                );
            }
            InstrumentCommand::Set {
                source, control, ..
            } => {
                println!(
                    "{} {}={} {}",
                    source,
                    control,
                    output["value"],
                    output["applied"].as_str().unwrap_or("sent")
                );
            }
            InstrumentCommand::Capture { source, .. } | InstrumentCommand::Save { source, .. } => {
                println!(
                    "{} saved {} samples to {} ({} lost)",
                    source,
                    output["samples"].as_u64().unwrap_or(0),
                    output["file"].as_str().unwrap_or("?"),
                    output["lost"].as_u64().unwrap_or(0)
                );
            }
            InstrumentCommand::Stats { .. } => unreachable!("stats is printed on its own"),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_instrument_stats(
    json_output: bool,
    session: &str,
    source: Option<&str>,
    channel: &str,
    from: Option<u64>,
    to: Option<u64>,
    from_seq: Option<u64>,
    to_seq: Option<u64>,
    log_dir: &LogDirArgs,
    charge_unit: Option<&str>,
) -> Result<()> {
    let logs_root = resolve_sessions_dir(log_dir)?;
    let found = resolve_session(&logs_root, session)
        .and_then(|session| pick_recording(&session, source).map(|found| (session, found)));
    let (session, (source, recording)) = match found {
        Ok(found) => found,
        Err(error) => {
            return fail(
                json_output,
                "NOT_AVAILABLE",
                format!("{error:#}"),
                json!({"session": session, "source": source, "dir": logs_root.display().to_string()}),
            )
        }
    };
    let range = match (from, to, from_seq, to_seq) {
        (None, None, None, None) => Range {
            from: 0,
            to: recording.end(),
        },
        (Some(from), Some(to), None, None) => Range { from, to },
        (None, None, Some(from_seq), Some(to_seq)) => {
            match sequence_range(
                &session.dir,
                recording.metadata(),
                from_seq,
                to_seq,
            ) {
                Ok(range) => range,
                Err(error) => {
                    return fail(
                        json_output,
                        "INVALID_VALUE",
                        error,
                        json!({"from_seq": from_seq, "to_seq": to_seq}),
                    )
                }
            }
        }
        _ => {
            return fail(
                json_output,
                "INVALID_VALUE",
                format!(
                    "{} stats needs --from and --to, or --from-seq and --to-seq, or no range for the whole recording",
                    source
                ),
                json!({"from": from, "to": to, "from_seq": from_seq, "to_seq": to_seq}),
            )
        }
    };
    let Some(stats) = recording.stats(channel, range) else {
        return fail(
            json_output,
            "INVALID_VALUE",
            format!(
                "{} stats range {}..{} or channel {} is not valid",
                source, range.from, range.to, channel
            ),
            json!({"channel": channel, "from": range.from, "to": range.to}),
        );
    };
    if let Some(unit) = charge_unit {
        if !matches!(unit, "uAh" | "mAh" | "Ah" | "C") {
            return fail(
                json_output,
                "INVALID_VALUE",
                format!("--charge-unit expects uAh, mAh, Ah or C (got {unit:?})"),
                json!({"charge_unit": unit}),
            );
        }
    }
    let mut answer = stats_json(channel, range.from, range.to, &stats);
    if json_output {
        if let Some(object) = answer.as_object_mut() {
            object.insert("ok".to_string(), json!(true));
            object.insert("source".to_string(), json!(source));
        }
        println!("{}", serde_json::to_string(&answer)?);
    } else {
        println!(
            "{} {}..{}: avg={} min={} max={}",
            channel,
            range.from,
            range.to,
            format_amps_opt(stats.avg),
            format_amps_opt(stats.min),
            format_amps_opt(stats.max),
        );
        println!(
            "charge={} energy={}",
            format_charge(stats.charge_c, charge_unit),
            format_energy(stats.energy_j),
        );
        println!(
            "measured={}ns lost={}ns settling={}ns complete={}",
            stats.measured_ns, stats.lost_ns, stats.settling_ns, stats.complete
        );
    }
    Ok(())
}

/// The recording `source` of a session, or its only one.
pub(crate) fn pick_recording(
    session: &SessionRecord,
    source: Option<&str>,
) -> Result<(String, Arc<LoadedRecording>)> {
    let names: Vec<&str> = session
        .manifest
        .get("recordings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("source").and_then(Value::as_str))
        .collect();
    let source = match (source, names.as_slice()) {
        (Some(source), _) => source,
        (None, [only]) => only,
        (None, []) => anyhow::bail!("session {} has no recorded current", session.id),
        (None, _) => anyhow::bail!(
            "session {} has {} recordings; name one of: {}",
            session.id,
            names.len(),
            names.join(", ")
        ),
    };
    let folder = session
        .dir
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let root = session.dir.parent().unwrap_or(Path::new("."));
    let recording = load_session_recording(root, &folder, source).map_err(anyhow::Error::msg)?;
    Ok((source.to_string(), recording))
}

fn sequence_range(
    session_dir: &Path,
    metadata: &serde_json::Value,
    from_seq: u64,
    to_seq: u64,
) -> Result<Range, String> {
    let text = std::fs::read_to_string(session_dir.join("combined.jsonl"))
        .map_err(|error| format!("read combined.jsonl: {error}"))?;
    let mut from_host = None;
    let mut to_host = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let record: serde_json::Value = serde_json::from_str(line)
            .map_err(|error| format!("parse combined record: {error}"))?;
        let sequence = record.get("sequence").and_then(serde_json::Value::as_u64);
        if sequence == Some(from_seq) || sequence == Some(to_seq) {
            let host_ms = record
                .get("timestamp_num")
                .and_then(serde_json::Value::as_f64)
                .or_else(|| record.get("absNum").and_then(serde_json::Value::as_f64))
                .ok_or_else(|| format!("sequence {sequence:?} has no receive time"))?;
            if sequence == Some(from_seq) {
                from_host = Some(host_ms);
            }
            if sequence == Some(to_seq) {
                to_host = Some(host_ms);
            }
        }
    }
    let from_host = from_host.ok_or_else(|| format!("sequence {from_seq} not found"))?;
    let to_host = to_host.ok_or_else(|| format!("sequence {to_seq} not found"))?;
    let clock = recording_clock(metadata);
    Ok(Range {
        from: host_to_recording_t(&clock, from_host),
        to: host_to_recording_t(&clock, to_host),
    })
}

pub(crate) fn format_amps_opt(value: Option<f64>) -> String {
    match value {
        Some(amps) => {
            let abs = amps.abs();
            if abs < 1e-3 {
                format!("{:.2}uA", amps * 1e6)
            } else if abs < 1.0 {
                format!("{:.2}mA", amps * 1e3)
            } else {
                format!("{:.2}A", amps)
            }
        }
        None => "unavailable".to_string(),
    }
}

pub(crate) fn format_charge(charge_c: Option<f64>, unit: Option<&str>) -> String {
    let Some(charge) = charge_c else {
        return "unavailable".to_string();
    };
    let ah = charge / 3600.0;
    match unit {
        Some("C") => fitting_prefix(charge, "C"),
        Some("Ah") => format!("{:.6} Ah", ah),
        Some("mAh") => format!("{:.3} mAh", ah * 1e3),
        Some("uAh") => format!("{:.3} µAh", ah * 1e6),
        _ => fitting_prefix(ah, "Ah"),
    }
}

pub(crate) fn format_energy(energy_j: Option<f64>) -> String {
    let Some(energy) = energy_j else {
        return "unavailable".to_string();
    };
    let wh = energy / 3600.0;
    fitting_prefix(wh, "Wh")
}

/// Three significant prefixes: micro, milli, whole.
pub(crate) fn fitting_prefix(value: f64, suffix: &str) -> String {
    let abs = value.abs();
    if abs < 1e-3 {
        format!("{:.3} µ{}", value * 1e6, suffix)
    } else if abs < 1.0 {
        format!("{:.3} m{}", value * 1e3, suffix)
    } else {
        format!("{:.3} {}", value, suffix)
    }
}

fn fail(json_output: bool, code: &str, message: String, details: Value) -> Result<()> {
    if json_output {
        Err(report_json_failure(code, message, details))
    } else {
        anyhow::bail!(message)
    }
}

/// Parse a capture or save duration for the control protocol, in milliseconds.
fn parse_duration_ms(text: &str) -> Option<u64> {
    let ns = parse_duration_ns(text)?;
    if ns == 0 {
        return None;
    }
    Some(((ns + 500_000) / 1_000_000).max(1))
}

/// Parse `3300mV`, `3.3V`, `3.3`, `5v`, or millivolts from 800.
fn parse_voltage_mv(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let (number, multiplier) = if let Some(number) = lower.strip_suffix("mv") {
        (number, 1.0)
    } else if let Some(number) = lower.strip_suffix('v') {
        (number, 1000.0)
    } else {
        (lower.as_str(), 0.0)
    };
    let value: f64 = number.trim().parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let mv = if multiplier == 0.0 {
        if value <= 5.0 {
            value * 1000.0
        } else if value >= 800.0 {
            value
        } else {
            return None;
        }
    } else {
        value * multiplier
    };
    let mv = mv.round();
    if mv > i64::MAX as f64 {
        return None;
    }
    Some(mv as i64)
}

fn parse_switch(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voltage_text_is_parsed_naturally() {
        assert_eq!(parse_voltage_mv("3300mV"), Some(3300));
        assert_eq!(parse_voltage_mv("3.3V"), Some(3300));
        assert_eq!(parse_voltage_mv("3.3"), Some(3300));
        assert_eq!(parse_voltage_mv("5v"), Some(5000));
        assert_eq!(parse_voltage_mv("1800"), Some(1800));
        assert_eq!(parse_voltage_mv("12"), None);
        assert_eq!(parse_voltage_mv("fast"), None);
        assert_eq!(parse_voltage_mv("-1"), None);
        assert_eq!(parse_voltage_mv(""), None);
    }

    #[test]
    fn duration_text_accepts_ms_s_and_min() {
        assert_eq!(parse_duration_ms("100ms"), Some(100));
        assert_eq!(parse_duration_ms("2.5s"), Some(2500));
        assert_eq!(parse_duration_ms("1min"), Some(60_000));
        assert_eq!(parse_duration_ms("0s"), None);
        assert_eq!(parse_duration_ms("10"), None);
    }

    #[test]
    fn switch_text_accepts_on_and_off_only() {
        assert_eq!(parse_switch("on"), Some(true));
        assert_eq!(parse_switch("off"), Some(false));
        assert_eq!(parse_switch("maybe"), None);
    }
}
