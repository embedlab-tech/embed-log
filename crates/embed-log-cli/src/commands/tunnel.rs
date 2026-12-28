//! Serial tunnels of a running Embed-log daemon: status, on, off.

use std::time::Duration;

use anyhow::{Context, Result};
use clap::Subcommand;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use super::daemon::{resolve_endpoint, resolve_mutating_endpoint};

/// Opening two serial ports or joining the forwarding threads takes well under this.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Subcommand)]
pub(crate) enum TunnelCommand {
    /// Show the configured tunnels: state, ports and forwarded byte counts.
    Status {
        /// Only this tunnel.
        name: Option<String>,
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
    /// Open both ports of a tunnel and start forwarding (A RX -> B TX, B RX -> A TX).
    On {
        /// Tunnel name from the config's `tunnels:` section.
        name: String,
        /// Forward only one way (bytes from the other side are dropped). Kept until changed.
        #[arg(long, value_parser = ["both", "a-to-b", "b-to-a"])]
        direction: Option<String>,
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
    /// Change which way a tunnel forwards, at once and without reopening the ports.
    Direction {
        /// Tunnel name from the config's `tunnels:` section.
        name: String,
        /// both, a-to-b (drop what B sends) or b-to-a (drop what A sends).
        #[arg(value_parser = ["both", "a-to-b", "b-to-a"])]
        direction: String,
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
    /// Stop forwarding and close both ports of a tunnel.
    Off {
        /// Tunnel name from the config's `tunnels:` section.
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
}

impl TunnelCommand {
    pub(crate) fn machine_output(&self) -> bool {
        match self {
            Self::Status { json, .. }
            | Self::On { json, .. }
            | Self::Direction { json, .. }
            | Self::Off { json, .. } => *json,
        }
    }
}

pub(crate) async fn cmd_tunnel(command: TunnelCommand) -> Result<()> {
    let (endpoint, request, json_output) = match command {
        TunnelCommand::Status {
            name,
            instance,
            url,
            json,
        } => {
            let (_, endpoint) = resolve_endpoint(instance.as_deref(), url.as_deref())?;
            let mut request = json!({"id": "tunnel", "type": "tunnel.status"});
            if let Some(name) = name {
                request["tunnel"] = json!(name);
            }
            (endpoint, request, json)
        }
        TunnelCommand::On {
            name,
            direction,
            instance,
            url,
            json,
        } => set_request(name, instance, url, json, Some(true), direction)?,
        TunnelCommand::Direction {
            name,
            direction,
            instance,
            url,
            json,
        } => set_request(name, instance, url, json, None, Some(direction))?,
        TunnelCommand::Off {
            name,
            instance,
            url,
            json,
        } => set_request(name, instance, url, json, Some(false), None)?,
    };
    run_request(&endpoint, request, json_output).await
}

fn set_request(
    name: String,
    instance: Option<String>,
    url: Option<String>,
    json: bool,
    enabled: Option<bool>,
    direction: Option<String>,
) -> Result<(String, Value, bool)> {
    let (_, endpoint) = resolve_mutating_endpoint(instance.as_deref(), url.as_deref())?;
    let mut request = json!({"id": "tunnel", "type": "tunnel.set", "tunnel": name});
    if let Some(enabled) = enabled {
        request["enabled"] = json!(enabled);
    }
    if let Some(direction) = direction {
        request["direction"] = json!(direction);
    }
    Ok((endpoint, request, json))
}

async fn run_request(endpoint: &str, request: Value, json_output: bool) -> Result<()> {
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
            if value.get("id").and_then(Value::as_str) == Some("tunnel") {
                return Ok(value);
            }
        }
        anyhow::bail!("control WebSocket closed before the tunnel answer")
    })
    .await
    .context("timed out waiting for the tunnel answer")??;

    if response.get("type").and_then(Value::as_str) == Some("error") {
        anyhow::bail!(
            "control command failed: {} (does this embed-log support tunnels?)",
            response
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
        );
    }
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        anyhow::bail!(
            "{}",
            response
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("tunnel command failed")
        );
    }
    let tunnels = response
        .get("tunnels")
        .cloned()
        .unwrap_or_else(|| json!([]));
    if json_output {
        println!("{}", json!({"ok": true, "tunnels": tunnels}));
    } else {
        print_tunnels(&tunnels);
    }
    Ok(())
}

fn print_tunnels(tunnels: &Value) {
    let list = tunnels.as_array().map(Vec::as_slice).unwrap_or_default();
    if list.is_empty() {
        println!("no tunnels configured");
        return;
    }
    for tunnel in list {
        let field = |key: &str| tunnel.get(key).and_then(Value::as_str).unwrap_or("?");
        let count = |key: &str| tunnel.get(key).and_then(Value::as_u64).unwrap_or(0);
        println!(
            "{}: {} {}  {} <-> {} @ {}  (A->B {} B, B->A {} B)",
            field("name"),
            field("state"),
            field("direction"),
            field("a"),
            field("b"),
            tunnel.get("baud").and_then(Value::as_u64).unwrap_or(0),
            count("bytes_a_to_b"),
            count("bytes_b_to_a"),
        );
        let (dropped_a, dropped_b) = (count("dropped_from_a"), count("dropped_from_b"));
        if dropped_a > 0 || dropped_b > 0 {
            println!("  dropped: from A {dropped_a} B, from B {dropped_b} B");
        }
        if let Some(error) = tunnel.get("error").and_then(Value::as_str) {
            println!("  error: {error}");
        }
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
