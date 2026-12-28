//! The serial switch of a running Embed-log daemon: `embed-log serial status` and
//! `embed-log route on|off|switch|direction`.
//!
//! Both commands are thin clients of the control WebSocket: `serial.status`, `route.set` and
//! `route.switch` answer `serial.result` with `ok` and the whole status of the switch, so one round
//! trip shows what the switch looks like after the change (design `docs/design/serial-switch.md`
//! section 5). Targeting follows `embed-log tunnel`: a read may infer the sole running daemon, a
//! mutation needs `--instance`, `EMBED_LOG_INSTANCE` or `--url`.

use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Subcommand, ValueEnum};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use super::daemon::{resolve_endpoint, resolve_mutating_endpoint};
use crate::output::report_json_failure;

/// Switching a route opens or closes the ports it holds and joins the forwarding of both sides;
/// the switch answers in milliseconds, this covers a slow device open.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

/// The id every serial-switch command carries and the answer is matched on, so a status pushed on
/// the same socket is not mistaken for the answer.
const REQUEST_ID: &str = "serial";

/// The code of a JSON failure the switch did not classify (`type: error`, an answer without a
/// `code`); the same stable fallback the rest of the CLI uses.
const FALLBACK_CODE: &str = "COMMAND_FAILED";

/// Which way a route forwards, as the CLI spells it. The words are the ones `serial.status`
/// reports and `tunnel` has always taken, so a status line can be pasted back into a command.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum DirectionArg {
    /// Forward both ways.
    Both,
    /// Forward A -> B only; bytes B sends are dropped and counted.
    AToB,
    /// Forward B -> A only; bytes A sends are dropped and counted.
    BToA,
}

impl DirectionArg {
    /// The word the control API and `serial.status` use for this direction.
    fn as_str(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::AToB => "a-to-b",
            Self::BToA => "b-to-a",
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum SerialCommand {
    /// Show the serial switch: one line per endpoint and per route, with byte counters.
    Status {
        /// Registered daemon name. Defaults to EMBED_LOG_INSTANCE or the only running instance.
        #[arg(long, conflicts_with = "url")]
        instance: Option<String>,
        /// Explicit unregistered HTTP endpoint.
        #[arg(long)]
        url: Option<String>,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum RouteCommand {
    /// Switch a route on, so its two endpoints talk to each other.
    On {
        /// Route name from the config's `serial.routes:` section.
        name: String,
        /// Start out forwarding one way only (bytes from the other side are dropped and counted).
        #[arg(long)]
        direction: Option<DirectionArg>,
        /// Registered daemon name. Defaults to EMBED_LOG_INSTANCE; never inferred.
        #[arg(long, conflicts_with = "url")]
        instance: Option<String>,
        /// Explicit unregistered HTTP endpoint.
        #[arg(long)]
        url: Option<String>,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Switch a route off, so its endpoints talk to nobody (bytes read are dropped and counted).
    Off {
        /// Route name from the config's `serial.routes:` section.
        name: String,
        /// Registered daemon name. Defaults to EMBED_LOG_INSTANCE; never inferred.
        #[arg(long, conflicts_with = "url")]
        instance: Option<String>,
        /// Explicit unregistered HTTP endpoint.
        #[arg(long)]
        url: Option<String>,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Switch a route on in one step: the routes sharing an endpoint with it go off first.
    Switch {
        /// Route name from the config's `serial.routes:` section.
        name: String,
        /// Registered daemon name. Defaults to EMBED_LOG_INSTANCE; never inferred.
        #[arg(long, conflicts_with = "url")]
        instance: Option<String>,
        /// Explicit unregistered HTTP endpoint.
        #[arg(long)]
        url: Option<String>,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Change which way a route forwards, at once and without closing any port.
    Direction {
        /// Route name from the config's `serial.routes:` section.
        name: String,
        /// both, a-to-b (drop what B sends) or b-to-a (drop what A sends).
        direction: DirectionArg,
        /// Registered daemon name. Defaults to EMBED_LOG_INSTANCE; never inferred.
        #[arg(long, conflicts_with = "url")]
        instance: Option<String>,
        /// Explicit unregistered HTTP endpoint.
        #[arg(long)]
        url: Option<String>,
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}

impl SerialCommand {
    pub(crate) fn machine_output(&self) -> bool {
        match self {
            Self::Status { json, .. } => *json,
        }
    }
}

impl RouteCommand {
    pub(crate) fn machine_output(&self) -> bool {
        match self {
            Self::On { json, .. }
            | Self::Off { json, .. }
            | Self::Switch { json, .. }
            | Self::Direction { json, .. } => *json,
        }
    }
}

/// `embed-log serial ...`.
pub(crate) async fn cmd_serial(command: SerialCommand) -> Result<()> {
    match command {
        SerialCommand::Status {
            instance,
            url,
            json,
        } => {
            let (_, endpoint) = resolve_endpoint(instance.as_deref(), url.as_deref())?;
            let request = json!({"id": REQUEST_ID, "type": "serial.status"});
            run_request(&endpoint, request, json, Value::Null).await
        }
    }
}

/// `embed-log route ...`. Every mutation is a `route.set` (or `route.switch`) and answers with the
/// full status, so the same code that prints `serial status` prints its result.
pub(crate) async fn cmd_route(command: RouteCommand) -> Result<()> {
    match command {
        RouteCommand::On {
            name,
            direction,
            instance,
            url,
            json,
        } => {
            let (endpoint, details) = mutation_target(&name, instance.as_deref(), url.as_deref())?;
            let mut request = route_request("route.set", &name);
            request["enabled"] = json!(true);
            if let Some(direction) = direction {
                request["direction"] = json!(direction.as_str());
            }
            run_request(&endpoint, request, json, details).await
        }
        RouteCommand::Off {
            name,
            instance,
            url,
            json,
        } => {
            let (endpoint, details) = mutation_target(&name, instance.as_deref(), url.as_deref())?;
            let mut request = route_request("route.set", &name);
            request["enabled"] = json!(false);
            run_request(&endpoint, request, json, details).await
        }
        RouteCommand::Switch {
            name,
            instance,
            url,
            json,
        } => {
            let (endpoint, details) = mutation_target(&name, instance.as_deref(), url.as_deref())?;
            let request = route_request("route.switch", &name);
            run_request(&endpoint, request, json, details).await
        }
        RouteCommand::Direction {
            name,
            direction,
            instance,
            url,
            json,
        } => {
            let (endpoint, details) = mutation_target(&name, instance.as_deref(), url.as_deref())?;
            let mut request = route_request("route.set", &name);
            request["direction"] = json!(direction.as_str());
            run_request(&endpoint, request, json, details).await
        }
    }
}

/// One control command of the serial switch, carrying the id the answer is matched on.
fn route_request(command_type: &str, name: &str) -> Value {
    json!({"id": REQUEST_ID, "type": command_type, "route": name})
}

/// Where a mutation goes: an explicit daemon or endpoint, never an inferred one, plus the `details`
/// a refused command reports next to its code.
fn mutation_target(
    name: &str,
    instance: Option<&str>,
    url: Option<&str>,
) -> Result<(String, Value)> {
    let (_, endpoint) = resolve_mutating_endpoint(instance, url)?;
    Ok((endpoint, json!({"route": name})))
}

/// Send one control command of the serial switch and print the status it answers with.
///
/// `details` goes into the JSON failure document; a refusal keeps the switch's own code
/// (`ENDPOINT_BUSY`, `UNKNOWN_ROUTE`, `BAD_REQUEST`), which is the machine-readable half of the
/// answer and the same word text mode prints first.
async fn run_request(
    endpoint: &str,
    request: Value,
    json_output: bool,
    details: Value,
) -> Result<()> {
    let ws_url = control_ws_url(endpoint)?;
    let (stream, _) = connect_async(&ws_url)
        .await
        .with_context(|| format!("connect to control WebSocket {ws_url}"))?;
    let (mut write, mut read) = stream.split();
    write
        .send(Message::Text(request.to_string()))
        .await
        .context("send control WebSocket command")?;

    let response = tokio::time::timeout(COMMAND_TIMEOUT, async {
        while let Some(message) = read.next().await {
            let message = message.context("read control WebSocket")?;
            let Message::Text(text) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(&text).context("parse control response")?;
            if value.get("id").and_then(Value::as_str) == Some(REQUEST_ID) {
                return Ok(value);
            }
        }
        anyhow::bail!("control WebSocket closed before the serial answer")
    })
    .await
    .context("timed out waiting for the serial answer")??;

    let answer_type = response.get("type").and_then(Value::as_str);
    if answer_type == Some("error") {
        let error = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(refusal(
            &response,
            format!("{error} (does this embed-log support the serial switch?)"),
            json_output,
            details,
        ));
    }
    if answer_type != Some("serial.result") {
        anyhow::bail!(
            "unexpected answer from the control WebSocket: {}",
            answer_type.unwrap_or("no type")
        );
    }
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = response
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the serial command failed");
        return Err(refusal(&response, error.to_string(), json_output, details));
    }
    let status = response
        .get("serial")
        .cloned()
        .unwrap_or_else(|| json!({"endpoints": [], "routes": []}));
    if json_output {
        println!("{}", json!({"ok": true, "serial": status}));
    } else {
        for line in status_lines(&status) {
            println!("{line}");
        }
    }
    Ok(())
}

/// The error of a refused command: the switch's code, then its message, so text mode names the
/// code the JSON mode puts in `error.code`. `--json` gets the one failure document of the shared
/// CLI contract and nothing more from `main`; the route a command was about is in `details`.
fn refusal(response: &Value, message: String, json_output: bool, details: Value) -> anyhow::Error {
    let code = response
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or(FALLBACK_CODE);
    if json_output {
        return report_json_failure(code, message, details);
    }
    anyhow::anyhow!("{code}: {message}")
}

/// The text status of design section 5: one line per endpoint, then one per route, names aligned.
/// An endpoint that reports an error gets it on the line under its own.
fn status_lines(status: &Value) -> Vec<String> {
    let list = |key: &str| -> Vec<&Value> {
        status
            .get(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().collect())
            .unwrap_or_default()
    };
    let mut rows: Vec<(&str, Vec<String>)> = Vec::new();

    for endpoint in list("endpoints") {
        let kind = text(endpoint, "kind");
        let what = match kind {
            "physical" => format!("port    {}", text(endpoint, "path")),
            "virtual" => match endpoint.get("pty").and_then(Value::as_str) {
                Some(pty) => format!("virtual {} -> {pty}", text(endpoint, "link")),
                None => format!("virtual {}", text(endpoint, "link")),
            },
            other => format!("{other:<7}"),
        };
        let mut line = format!("{what}  {:<12}", text(endpoint, "state"));
        if let Some(client) = endpoint.get("client").and_then(Value::as_str) {
            line.push_str(&format!(" client {client:<7}"));
        }
        line.push_str(&format!(
            " rx {} tx {}  drop {}",
            byte_count(endpoint, "rx_bytes"),
            byte_count(endpoint, "tx_bytes"),
            human_bytes(
                counter(endpoint, "dropped_unrouted") + counter(endpoint, "dropped_direction")
            ),
        ));
        let lost = counter(endpoint, "write_errors") + counter(endpoint, "sniff_dropped");
        if lost > 0 {
            line.push_str(&format!("  lost {lost}"));
        }
        let mut lines = vec![line];
        if let Some(error) = endpoint.get("error").and_then(Value::as_str) {
            lines.push(format!("  error: {error}"));
        }
        rows.push((text(endpoint, "name"), lines));
    }

    for route in list("routes") {
        let state = if route.get("enabled").and_then(Value::as_bool) == Some(true) {
            "on"
        } else {
            "off"
        };
        rows.push((
            text(route, "name"),
            vec![format!(
                "route   {} <-> {}  {state} {:<7} a->b {}  b->a {}",
                text(route, "a"),
                text(route, "b"),
                text(route, "direction"),
                byte_count(route, "bytes_a_to_b"),
                byte_count(route, "bytes_b_to_a"),
            )],
        ));
    }

    if rows.is_empty() {
        return vec!["no serial switch: this run has no serial: or tunnels: section".to_string()];
    }
    let width = rows
        .iter()
        .map(|(name, _)| name.chars().count())
        .max()
        .unwrap_or(0)
        .max(4);
    let mut lines = Vec::new();
    for (name, row) in &rows {
        lines.push(format!("{name:<width$}  {}", row[0], width = width));
        lines.extend(row.iter().skip(1).cloned());
    }
    lines
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("?")
}

fn counter(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// A counter as bytes, the way the design's status example spells them (`rx 1.2 kB`).
fn byte_count(value: &Value, key: &str) -> String {
    human_bytes(counter(value, key))
}

fn human_bytes(count: u64) -> String {
    if count < 1_000 {
        format!("{count} B")
    } else if count < 1_000_000 {
        format!("{:.1} kB", count as f64 / 1_000.0)
    } else {
        format!("{:.1} MB", count as f64 / 1_000_000.0)
    }
}

fn control_ws_url(endpoint: &str) -> Result<String> {
    let base = endpoint.trim_end_matches('/');
    let base = if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if base.starts_with("ws://") || base.starts_with("wss://") {
        base.to_string()
    } else {
        anyhow::bail!("unsupported endpoint {endpoint:?}; use http://, https://, ws://, or wss://")
    };
    Ok(format!("{base}/api/v1/control"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> Value {
        json!({
            "endpoints": [
                {"name": "RDR_COM", "kind": "physical", "path": "/dev/cu.usbserial-12202",
                 "state": "open", "rx_bytes": 1234, "tx_bytes": 3400, "dropped_unrouted": 0,
                 "dropped_direction": 0, "sniff_dropped": 0, "write_errors": 0},
                {"name": "RDR_DOWN", "kind": "physical", "path": "/dev/ttyUSB9",
                 "state": "reconnecting", "error": "device is gone", "rx_bytes": 0, "tx_bytes": 0,
                 "dropped_unrouted": 0, "dropped_direction": 0, "sniff_dropped": 0,
                 "write_errors": 0},
                {"name": "CTRL_STATION", "kind": "virtual", "link": "/tmp/bench/ctrl-com",
                 "pty": "/dev/ttys012", "client": "open", "state": "open", "rx_bytes": 12,
                 "tx_bytes": 5, "dropped_unrouted": 0, "dropped_direction": 0,
                 "sniff_dropped": 0, "write_errors": 0}
            ],
            "routes": [
                {"name": "CTRL", "a": "CTRL_COM", "b": "CTRL_STATION", "enabled": true,
                 "direction": "both", "bytes_a_to_b": 6200, "bytes_b_to_a": 8300},
                {"name": "LINK", "a": "RDR_COM", "b": "CTRL_COM", "enabled": false,
                 "direction": "both", "bytes_a_to_b": 0, "bytes_b_to_a": 0}
            ]
        })
    }

    #[test]
    fn directions_are_the_words_the_switch_reports() {
        for (direction, word) in [
            (DirectionArg::Both, "both"),
            (DirectionArg::AToB, "a-to-b"),
            (DirectionArg::BToA, "b-to-a"),
        ] {
            assert_eq!(direction.as_str(), word);
            let parsed = <DirectionArg as clap::ValueEnum>::from_str(word, true).unwrap();
            assert_eq!(parsed, direction);
            let rendered =
                <DirectionArg as clap::ValueEnum>::to_possible_value(&direction).unwrap();
            assert_eq!(rendered.get_name(), word);
        }
    }

    #[test]
    fn text_status_lists_every_endpoint_and_route() {
        let lines = status_lines(&status());
        let text = lines.join("\n");
        for needle in [
            "RDR_COM",
            "/dev/cu.usbserial-12202",
            "open",
            "rx 1.2 kB",
            "tx 3.4 kB",
            "drop 0 B",
            "CTRL_STATION",
            "/tmp/bench/ctrl-com -> /dev/ttys012",
            "client open",
            "CTRL",
            "CTRL_COM <-> CTRL_STATION",
            "a->b 6.2 kB",
            "LINK",
            "RDR_COM <-> CTRL_COM",
            "reconnecting",
            "device is gone",
        ] {
            assert!(text.contains(needle), "{needle} missing in:\n{text}");
        }
        let link = lines.iter().find(|l| l.contains("LINK")).unwrap();
        assert!(link.contains("off"), "{link}");
        let ctrl = lines.iter().find(|l| l.starts_with("CTRL ")).unwrap();
        assert!(ctrl.contains(" on "), "{ctrl}");
        assert!(!ctrl.contains("off"), "{ctrl}");
    }

    #[test]
    fn an_empty_switch_says_so_instead_of_printing_nothing() {
        let lines = status_lines(&json!({"endpoints": [], "routes": []}));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("no serial switch"), "{}", lines[0]);
        assert!(status_lines(&Value::Null)[0].contains("no serial switch"));
    }

    #[test]
    fn counters_are_read_as_bytes() {
        for (count, want) in [
            (0u64, "0 B"),
            (999, "999 B"),
            (1_000, "1.0 kB"),
            (1_234, "1.2 kB"),
            (1_000_000, "1.0 MB"),
        ] {
            assert_eq!(human_bytes(count), want);
        }
        assert_eq!(byte_count(&json!({"rx_bytes": 42}), "rx_bytes"), "42 B");
        assert_eq!(byte_count(&json!({}), "rx_bytes"), "0 B");
    }

    #[test]
    fn a_refusal_keeps_the_switch_code_in_text_and_reports_once_in_json() {
        let refused = json!({"type": "serial.result", "ok": false, "code": "ENDPOINT_BUSY",
                             "error": "route LINK cannot switch on: RDR_COM is in route RDR"});
        let message = refused["error"].as_str().unwrap().to_string();
        let error = refusal(&refused, message.clone(), false, json!({"route": "LINK"}));
        // Text mode says the code first, so `grep ENDPOINT_BUSY` on a script's output works.
        assert_eq!(format!("{error:#}"), format!("ENDPOINT_BUSY: {message}"));
        assert!(!crate::output::is_json_failure_reported(&error));

        // --json emits the shared failure document itself, so `main` must not add a second one.
        let error = refusal(&refused, message, true, json!({"route": "LINK"}));
        assert!(crate::output::is_json_failure_reported(&error));

        let anonymous = json!({"type": "error", "error": "unknown command: route.set"});
        let error = refusal(&anonymous, "x".into(), false, Value::Null);
        assert_eq!(format!("{error:#}"), "COMMAND_FAILED: x");
    }

    /// The `clap` entry of `embed-log route`, the same shape `main` dispatches.
    #[derive(clap::Parser, Debug)]
    struct RouteCli {
        #[command(subcommand)]
        command: RouteCommand,
    }

    /// The `clap` entry of `embed-log serial`.
    #[derive(clap::Parser, Debug)]
    struct SerialCli {
        #[command(subcommand)]
        command: SerialCommand,
    }

    fn route(args: &[&str]) -> RouteCommand {
        use clap::Parser as _;
        RouteCli::parse_from(args).command
    }

    fn route_rejected(args: &[&str]) -> bool {
        use clap::Parser as _;
        RouteCli::try_parse_from(args).is_err()
    }

    #[test]
    fn every_command_reports_whether_it_prints_json() {
        assert!(!route(&["route", "on", "LINK"]).machine_output());
        for args in [
            &["route", "on", "LINK", "--json"][..],
            &["route", "off", "LINK", "--json"][..],
            &["route", "switch", "LINK", "--json"][..],
            &["route", "direction", "LINK", "a-to-b", "--json"][..],
        ] {
            assert!(route(args).machine_output(), "{args:?}");
        }
        assert!(!route(&["route", "direction", "LINK", "a-to-b"]).machine_output());

        use clap::Parser as _;
        assert!(!SerialCli::parse_from(["serial", "status"])
            .command
            .machine_output());
        assert!(SerialCli::parse_from(["serial", "status", "--json"])
            .command
            .machine_output());
    }

    #[test]
    fn route_arguments_reach_the_right_fields() {
        match route(&["route", "on", "LINK", "--direction", "b-to-a"]) {
            RouteCommand::On {
                name,
                direction,
                json,
                ..
            } => {
                assert_eq!(name, "LINK");
                assert_eq!(direction, Some(DirectionArg::BToA));
                assert!(!json);
            }
            other => panic!("expected on, got {other:?}"),
        }
        assert!(matches!(
            route(&["route", "direction", "LINK", "both"]),
            RouteCommand::Direction {
                direction: DirectionArg::Both,
                ..
            }
        ));
        assert!(matches!(
            route(&["route", "off", "CTRL"]),
            RouteCommand::Off { name, .. } if name == "CTRL"
        ));
        assert!(matches!(
            route(&["route", "switch", "LINK", "--instance", "bench"]),
            RouteCommand::Switch {
                instance: Some(name),
                ..
            } if name == "bench"
        ));
    }

    #[test]
    fn clap_rejects_a_route_invocation_that_cannot_mean_anything() {
        // An unknown direction is a usage error, before any daemon is contacted.
        assert!(route_rejected(&["route", "direction", "LINK", "sideways"]));
        assert!(route_rejected(&[
            "route",
            "on",
            "LINK",
            "--direction",
            "sideways"
        ]));
        assert!(route_rejected(&["route", "on"]));
        assert!(route_rejected(&["route", "direction", "LINK"]));
        // --instance and --url are two answers to the same question.
        assert!(route_rejected(&[
            "route",
            "on",
            "LINK",
            "--instance",
            "a",
            "--url",
            "http://x"
        ]));
    }

    #[test]
    fn a_route_request_carries_the_route_and_what_changes() {
        assert_eq!(
            route_request("route.switch", "LINK"),
            json!({"id": REQUEST_ID, "type": "route.switch", "route": "LINK"})
        );
        assert_eq!(
            route_request("route.set", "CTRL"),
            json!({"id": REQUEST_ID, "type": "route.set", "route": "CTRL"})
        );
    }
}
