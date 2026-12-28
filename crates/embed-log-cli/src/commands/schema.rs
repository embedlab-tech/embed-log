//! Machine-readable CLI capability discovery.
//!
//! `--help` remains the human interface. This module renders Clap's actual
//! command/argument graph and augments it with the semantics agents cannot
//! infer from flags alone: mutation, targeting, limits, outputs, and stable
//! error codes.

use anyhow::{Context, Result};
use clap::{Arg, ArgAction, Command};
use serde_json::{json, Map, Value};

pub(crate) const SCHEMA_VERSION: u32 = 2;

pub(crate) fn cmd_schema(root: Command, selector: &[String], pretty: bool) -> Result<()> {
    let value = schema_value(root, selector)?;
    if pretty {
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("{}", serde_json::to_string(&value)?);
    }
    Ok(())
}

pub(crate) fn schema_value(mut root: Command, selector: &[String]) -> Result<Value> {
    root.build();
    let normalized = normalize_selector(selector);
    match normalized.as_str() {
        "" => Ok(capability_index(&root)),
        "errors" => Ok(error_catalog()),
        "config" => Ok(config_capabilities()),
        path => {
            let command = find_command(&root, path).with_context(|| {
                format!(
                    "unknown schema selector {path:?}; run `embed-log schema` for the capability index"
                )
            })?;
            Ok(command_schema(path, command))
        }
    }
}

fn normalize_selector(selector: &[String]) -> String {
    if selector.len() == 1 {
        selector[0].trim().replace(' ', ".")
    } else {
        selector
            .iter()
            .map(|part| part.trim_matches('.'))
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(".")
    }
}

fn capability_index(root: &Command) -> Value {
    let mut commands = Vec::new();
    collect_command_paths(root, "", &mut commands);
    json!({
        "schema_version": SCHEMA_VERSION,
        "embed_log_version": env!("CARGO_PKG_VERSION"),
        "kind": "embed-log.capabilities",
        "commands": commands,
        "topics": ["config", "errors"],
        "interfaces": ["browser", "tui", "http", "websocket", "cli"],
        "source_types": ["uart", "file", "udp", "instrument"],
        "parser_types": ["text", "hex-coap", "slip-coap", "zephyr-dict", "zephyr-dict-hex"],
        "config_version": 2,
        "defaults": {
            "endpoint": "127.0.0.1:18080",
            "read_records": 100,
            "time_display": "relative",
            "watch_ttl": "30s"
        },
        "limits": {
            "read_records_max": 1000,
            "around_records_max": 1000,
            "tx_context_records_max": 1000,
            "watch_ttl_max": "24h"
        },
        "agent_skills": {
            "investigation": "embed-log skill"
        },
        "discovery": {
            "command": "embed-log schema <command>",
            "examples": [
                "embed-log schema sessions.read",
                "embed-log schema tx",
                "embed-log schema errors",
                "embed-log schema config"
            ]
        }
    })
}

fn collect_command_paths(command: &Command, prefix: &str, output: &mut Vec<String>) {
    for subcommand in command
        .get_subcommands()
        .filter(|cmd| !cmd.is_hide_set() && cmd.get_name() != "help")
    {
        let path = if prefix.is_empty() {
            subcommand.get_name().to_string()
        } else {
            format!("{prefix}.{}", subcommand.get_name())
        };
        output.push(path.clone());
        collect_command_paths(subcommand, &path, output);
    }
}

fn find_command<'a>(root: &'a Command, path: &str) -> Option<&'a Command> {
    let mut current = root;
    for segment in path.split('.') {
        current = current.get_subcommands().find(|command| {
            command.get_name() == segment
                || command.get_visible_aliases().any(|alias| alias == segment)
        })?;
    }
    (!current.is_hide_set()).then_some(current)
}

fn command_schema(path: &str, command: &Command) -> Value {
    let arguments = command
        .get_arguments()
        .filter(|arg| !arg.is_hide_set() && arg.get_id() != "help" && arg.get_id() != "version")
        .map(|arg| argument_schema(path, command, arg))
        .collect::<Vec<_>>();
    let semantics = semantics(path);
    let subcommands = command
        .get_subcommands()
        .filter(|subcommand| !subcommand.is_hide_set() && subcommand.get_name() != "help")
        .map(|subcommand| subcommand.get_name().to_string())
        .collect::<Vec<_>>();
    let aliases = command
        .get_visible_aliases()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let mut rendered = command.clone();
    let usage = rendered.render_usage().to_string();

    json!({
        "schema_version": SCHEMA_VERSION,
        "embed_log_version": env!("CARGO_PKG_VERSION"),
        "kind": "embed-log.command",
        "command": path,
        "about": command.get_about().map(ToString::to_string),
        "usage": usage,
        "aliases": aliases,
        "subcommands": subcommands,
        "mutates": semantics.mutates,
        "execution": semantics.execution,
        "targeting": semantics.targeting,
        "arguments": arguments,
        "output": semantics.output,
        "errors": semantics.errors,
        "notes": semantics.notes
    })
}

fn argument_schema(path: &str, command: &Command, arg: &Arg) -> Value {
    let action = action_name(arg.get_action());
    let possible_values = arg
        .get_value_parser()
        .possible_values()
        .map(|values| {
            values
                .map(|value| value.get_name().to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let defaults = arg
        .get_default_values()
        .iter()
        .map(|value| value.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let value_names = arg
        .get_value_names()
        .map(|names| names.iter().map(ToString::to_string).collect::<Vec<_>>())
        .unwrap_or_default();
    let conflicts = command
        .get_arg_conflicts_with(arg)
        .into_iter()
        .filter(|other| !other.is_hide_set())
        .map(|other| other.get_id().to_string())
        .collect::<Vec<_>>();

    let mut value = Map::new();
    let id = arg.get_id().as_str();
    value.insert("id".into(), json!(id));
    if let Some(index) = arg.get_index() {
        value.insert("position".into(), json!(index));
    }
    if let Some(long) = arg.get_long() {
        value.insert("long".into(), json!(format!("--{long}")));
    }
    if let Some(short) = arg.get_short() {
        value.insert("short".into(), json!(format!("-{short}")));
    }
    let aliases = arg
        .get_visible_aliases()
        .map(|aliases| {
            aliases
                .iter()
                .map(|alias| format!("--{alias}"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if !aliases.is_empty() {
        value.insert("aliases".into(), json!(aliases));
    }
    value.insert("required".into(), json!(arg.is_required_set()));
    value.insert("action".into(), json!(action));
    value.insert(
        "type".into(),
        json!(argument_type(command.get_name(), id, arg, &possible_values)),
    );
    if matches!(arg.get_action(), ArgAction::Append | ArgAction::Count) {
        value.insert("repeatable".into(), json!(true));
    }
    if !value_names.is_empty() {
        value.insert("value_names".into(), json!(value_names));
    }
    if !possible_values.is_empty() {
        value.insert("enum".into(), json!(possible_values));
    }
    if !defaults.is_empty() {
        value.insert("default".into(), json!(defaults));
    }
    if !conflicts.is_empty() {
        value.insert("conflicts_with".into(), json!(conflicts));
    }
    if let Some(help) = arg.get_help() {
        value.insert("description".into(), json!(help.to_string()));
    }
    add_known_constraints(path, id, &mut value);
    Value::Object(value)
}

fn argument_type(
    command_name: &str,
    id: &str,
    arg: &Arg,
    possible_values: &[String],
) -> &'static str {
    if matches!(arg.get_action(), ArgAction::SetTrue | ArgAction::SetFalse) {
        return "boolean";
    }
    if !possible_values.is_empty() {
        return "enum";
    }
    if matches!(id, "timeout" | "ttl" | "since") {
        return "duration";
    }
    if matches!(
        id,
        "baud"
            | "ws_port"
            | "context"
            | "limit"
            | "last"
            | "lines"
            | "after"
            | "before"
            | "sequence"
            | "before_context"
            | "after_context"
    ) {
        return "integer";
    }
    if matches!(
        id,
        "config"
            | "frontend_dir"
            | "file"
            | "serial"
            | "serial_paths"
            | "save_config"
            | "log_dir"
            | "dir"
            | "output"
    ) {
        return "path";
    }
    if id == "url" {
        return "url";
    }
    if command_name == "run" && id == "host" {
        return "host";
    }
    "string"
}

fn add_known_constraints(command_path: &str, id: &str, value: &mut Map<String, Value>) {
    if command_path == "sessions.around" {
        match id {
            "before" | "after" => {
                value.insert("minimum".into(), json!(0));
                value.insert(
                    "group_constraint".into(),
                    json!("before + after + target <= 1000"),
                );
                return;
            }
            "sequence" => {
                value.insert("minimum".into(), json!(1));
                return;
            }
            _ => {}
        }
    }
    let command_name = command_path.rsplit('.').next().unwrap_or(command_path);
    match (command_name, id) {
        ("read", "limit") => {
            value.insert("minimum".into(), json!(1));
            value.insert("maximum".into(), json!(1000));
        }
        ("read", "last") | ("tx", "context") => {
            value.insert("minimum".into(), json!(0));
            value.insert("maximum".into(), json!(1000));
        }
        ("read", "after") => {
            value.insert("minimum".into(), json!(0));
            value.insert("exclusive_cursor".into(), json!(true));
        }
        ("add", "ttl") => {
            value.insert("maximum".into(), json!("24h"));
        }
        ("run", "ws_port") => {
            value.insert("minimum".into(), json!(1));
            value.insert("maximum".into(), json!(65535));
        }
        ("run", "baud") => {
            value.insert("minimum".into(), json!(1));
        }
        _ => {}
    }
}

fn action_name(action: &ArgAction) -> &'static str {
    match action {
        ArgAction::Set => "set",
        ArgAction::Append => "append",
        ArgAction::SetTrue => "set_true",
        ArgAction::SetFalse => "set_false",
        ArgAction::Count => "count",
        ArgAction::Help => "help",
        ArgAction::HelpShort => "help_short",
        ArgAction::HelpLong => "help_long",
        ArgAction::Version => "version",
        _ => "other",
    }
}

struct Semantics {
    mutates: bool,
    execution: &'static str,
    targeting: Value,
    output: Value,
    errors: &'static [&'static str],
    notes: &'static [&'static str],
}

fn semantics(path: &str) -> Semantics {
    let local = json!({"mode":"local","daemon_required":false});
    let read_target = json!({
        "mode":"daemon_or_url",
        "daemon_required":true,
        "instance_env":"EMBED_LOG_INSTANCE",
        "sole_instance_inference":true
    });
    let mutation_target = json!({
        "mode":"explicit_daemon_or_url",
        "daemon_required":true,
        "instance_env":"EMBED_LOG_INSTANCE",
        "sole_instance_inference":false
    });
    let session_target = json!({
        "mode":"offline_session",
        "resolution":["exact_id","unique_prefix","latest"]
    });
    let json_or_text = json!({"modes":["text","json"]});
    let compact_cursor = json!({
        "modes":["text","json"],
        "default_time":"relative",
        "cursor":"sequence",
        "next_cursor":"next_cursor",
        "bounded":true
    });

    match path {
        "watch" | "sessions" | "trace" | "instrument" | "tunnel" | "serial" | "route" => Semantics {
            mutates: false,
            execution: "command_group",
            targeting: Value::Null,
            output: json!({"modes":[]}),
            errors: &[],
            notes: &["select one advertised subcommand"],
        },
        path if path.starts_with("trace.") => Semantics {
            mutates: matches!(path, "trace.import" | "trace.export"),
            execution: "offline",
            targeting: json!({
                "mode": "offline_trace",
                "resolution": ["session_id", "session_directory", "ctf_file"]
            }),
            output: json_or_text,
            errors: &[],
            notes: &[
                "a session with several traces requires --source",
                "a bare .ctf file uses --metadata or the .metadata file beside it",
            ],
        },
        "run" => Semantics {
            mutates: true,
            execution: "server",
            targeting: local,
            output: json!({"modes":["human","json_with_daemon"]}),
            errors: &[],
            notes: &[
                "daemon mode requires explicit --config and --instance",
                "the daemon endpoint uses --host/--port overrides, then YAML server.listen, then 127.0.0.1:18080",
            ],
        },
        "status" => Semantics {
            mutates: false,
            execution: "daemon",
            targeting: read_target,
            output: json_or_text,
            errors: &[],
            notes: &["read-only status may infer the sole registered daemon"],
        },
        "stats" => Semantics {
            mutates: false,
            execution: "daemon",
            targeting: read_target,
            output: json_or_text,
            errors: &[],
            notes: &["separates process-lifetime source counters from current-session record count", "--brief and --source reduce response size"],
        },
        "export" => Semantics {
            mutates: true,
            execution: "daemon",
            targeting: mutation_target,
            output: json_or_text,
            errors: &[],
            notes: &[
                "atomically publishes the active session's canonical session.html",
                "uses the same Rust renderer as sessions export",
            ],
        },
        "stop" => Semantics {
            mutates: true,
            execution: "daemon",
            targeting: json!({"mode":"registered_daemon_or_explicit_url","instance_env":"EMBED_LOG_INSTANCE","sole_instance_inference":false}),
            output: json_or_text,
            errors: &[],
            notes: &[],
        },
        "tx" => Semantics {
            mutates: true,
            execution: "daemon",
            targeting: mutation_target,
            output: json!({"modes":["text","json"],"bounded_context":true,"next_cursor_on_expectation":true}),
            errors: &["EXPECT_TIMEOUT"],
            notes: &[
                "exactly one of --line, --raw, --file, or --stdin is required",
                "expectations are armed before write and match RX records only",
                "--context is capped at 1000",
            ],
        },
        "instrument.list" => Semantics {
            mutates: false,
            execution: "daemon",
            targeting: mutation_target,
            output: json_or_text,
            errors: &[],
            notes: &["reports configured instrument sources and their current state"],
        },
        "instrument.describe" => Semantics {
            mutates: false,
            execution: "daemon",
            targeting: mutation_target,
            output: json_or_text,
            errors: &["UNKNOWN_INSTRUMENT", "INVALID_VALUE"],
            notes: &["shows channels, controls, allowed policy and state before changing a control"],
        },
        "instrument.set" => Semantics {
            mutates: true,
            execution: "daemon",
            targeting: mutation_target,
            output: json_or_text,
            errors: &["POLICY_DENIED", "INVALID_VALUE", "NOT_CONNECTED", "UNKNOWN_INSTRUMENT", "NOT_AVAILABLE"],
            notes: &[
                "voltage accepts volts up to 5 (3.3V) or millivolts from 800 (3300mV)",
                "output accepts on or off",
                "the server checks the instrument policy and refusal sends nothing",
                "a command that cannot be sent within 1 s fails and is never sent later",
            ],
        },
        "instrument.capture" => Semantics {
            mutates: true,
            execution: "daemon",
            targeting: mutation_target,
            output: json_or_text,
            errors: &["POLICY_DENIED", "INVALID_VALUE", "NOT_CONNECTED", "UNKNOWN_INSTRUMENT", "CAPTURE_BUSY", "NOT_AVAILABLE"],
            notes: &["captures full detail from now for a duration and returns when saved"],
        },
        "instrument.save" => Semantics {
            mutates: true,
            execution: "daemon",
            targeting: mutation_target,
            output: json_or_text,
            errors: &["POLICY_DENIED", "INVALID_VALUE", "UNKNOWN_INSTRUMENT", "NOT_AVAILABLE"],
            notes: &["saves the last period of full detail kept in memory"],
        },
        "tunnel.status" => Semantics {
            mutates: false,
            execution: "daemon",
            targeting: read_target,
            output: json_or_text,
            errors: &[],
            notes: &["lists state off|running|failed, ports, baud and bytes forwarded per direction"],
        },
        "tunnel.on" | "tunnel.off" | "tunnel.direction" => Semantics {
            mutates: true,
            execution: "daemon",
            targeting: mutation_target,
            output: json_or_text,
            errors: &[],
            notes: &[
                "on opens both ports and forwards A RX -> B TX and B RX -> A TX; off closes both ports",
                "a tunnel's ports are held only while it is on, so stop other programs using them first",
                "direction both|a-to-b|b-to-a applies at once without reopening; bytes from a blocked side are dropped and counted",
            ],
        },
        "serial.status" => Semantics {
            mutates: false,
            execution: "daemon",
            targeting: read_target,
            output: json!({"modes":["text","json"],"json_envelope":{"ok":true,"serial":"<status>"}}),
            errors: &["BAD_REQUEST"],
            notes: &[
                "one line per endpoint (port|virtual, path or link -> pty, state, counters) and one per route (a <-> b, on|off, direction, bytes per way)",
                "--json emits {\"ok\":true,\"serial\":{\"endpoints\":[...],\"routes\":[...]}}",
                "a run whose config has no serial: or tunnels: section answers BAD_REQUEST",
            ],
        },
        "route.on" | "route.switch" => Semantics {
            mutates: true,
            execution: "daemon",
            targeting: mutation_target,
            output: json!({"modes":["text","json"],"json_envelope":{"ok":true,"serial":"<status>"}}),
            errors: &["ENDPOINT_BUSY", "UNKNOWN_ROUTE", "BAD_REQUEST"],
            notes: &[
                "every command answers with the whole status after the change, so one call shows what the switch looks like now",
                "on fails with ENDPOINT_BUSY naming the route that already holds one of its endpoints; switch turns those routes off and this one on in one step",
                "an endpoint in no route that is on has its bytes dropped and counted (dropped_unrouted)",
                "every accepted change writes a session timeline marker (route <R> on|off|switch|direction <d>)",
            ],
        },
        "route.off" | "route.direction" => Semantics {
            mutates: true,
            execution: "daemon",
            targeting: mutation_target,
            output: json!({"modes":["text","json"],"json_envelope":{"ok":true,"serial":"<status>"}}),
            errors: &["UNKNOWN_ROUTE", "BAD_REQUEST"],
            notes: &[
                "every command answers with the whole status after the change, so one call shows what the switch looks like now",
                "off closes the route without closing a port another route of the switch holds",
                "direction both|a-to-b|b-to-a applies at once without closing any port; bytes from a blocked side are dropped and counted",
                "every accepted change writes a session timeline marker (route <R> on|off|switch|direction <d>)",
            ],
        },
        "watch.add" => Semantics {
            mutates: true,
            execution: "daemon",
            targeting: mutation_target,
            output: json_or_text,
            errors: &["WATCH_ERROR"],
            notes: &[
                "exactly one of --contains or --regex is required",
                "temporary watches are process-local and are not exported",
            ],
        },
        "watch.remove" => Semantics {
            mutates: true,
            execution: "daemon",
            targeting: mutation_target,
            output: json_or_text,
            errors: &["WATCH_NOT_FOUND", "WATCH_ERROR"],
            notes: &["temporary watches are process-local and are not exported"],
        },
        "watch.wait" => Semantics {
            mutates: false,
            execution: "daemon",
            targeting: mutation_target,
            output: json!({"modes":["text","json"],"next_cursor_on_match":true}),
            errors: &["WATCH_EXPIRED", "WATCH_WAIT_TIMEOUT", "WATCH_NOT_FOUND", "WATCH_ERROR"],
            notes: &["ordinary logs are not streamed while waiting"],
        },
        "sessions.new" => Semantics {
            mutates: true,
            execution: "daemon",
            targeting: mutation_target,
            output: json_or_text,
            errors: &[],
            notes: &["rotation retains source tasks and UART ownership"],
        },
        "sessions.read" => Semantics {
            mutates: false,
            execution: "offline",
            targeting: session_target,
            output: compact_cursor,
            errors: &[],
            notes: &["default text is +time seq= source#local_index | message; --json emits one fixed tuple envelope", "--after is exclusive and globally applied before source filtering", "default limit is 100; hard limit is 1000", "legacy sessions without global sequence are rejected"],
        },
        "sessions.around" => Semantics {
            mutates: false,
            execution: "offline",
            targeting: session_target,
            output: compact_cursor,
            errors: &[],
            notes: &["default text is +time seq= source#local_index | message; --json emits one fixed tuple envelope", "target plus before and after context is capped at 1000 records"],
        },
        "sessions.list" | "sessions.search" => Semantics {
            mutates: false,
            execution: "offline",
            targeting: json!({"mode":"offline_logs_directory"}),
            output: json_or_text,
            errors: &[],
            notes: &["default text is concise records; --json emits one fixed tuple envelope"],
        },
        path if path.starts_with("sessions.") => Semantics {
            mutates: matches!(path, "sessions.export" | "sessions.import"),
            execution: "offline",
            targeting: session_target,
            output: json_or_text,
            errors: &[],
            notes: if path == "sessions.import" {
                &["copies and normalizes an external timestamped log into the selected session", "re-export the session after import to refresh session.html"]
            } else {
                &[]
            },
        },
        "version" | "doctor" | "ports" => Semantics {
            mutates: false,
            execution: "local",
            targeting: local,
            output: json_or_text,
            errors: &[],
            notes: &[],
        },
        "skill" => Semantics {
            mutates: false,
            execution: "local",
            targeting: local,
            output: json!({"modes":["markdown","json"],"stdout_documents":1,"runtime_state":false}),
            errors: &[],
            notes: &["raw Markdown is the token-efficient default; JSON adds version metadata and escaped content"],
        },
        "schema" => Semantics {
            mutates: false,
            execution: "local",
            targeting: local,
            output: json!({"modes":["compact_json","pretty_json"],"stdout_documents":1}),
            errors: &["SCHEMA_SELECTOR_NOT_FOUND"],
            notes: &["schema output contains no runtime state and can be cached by schema_version and embed_log_version"],
        },
        _ => Semantics {
            mutates: false,
            execution: "local",
            targeting: local,
            output: json_or_text,
            errors: &[],
            notes: &[],
        },
    }
}

fn error_catalog() -> Value {
    json!({
        "schema_version": SCHEMA_VERSION,
        "embed_log_version": env!("CARGO_PKG_VERSION"),
        "kind": "embed-log.errors",
        "coverage": "all_json_invocations",
        "contract": {"ok":false,"error":{"code":"<stable code>","message":"<human detail>","details":"<object or null>"}},
        "note": "Every invocation requesting JSON emits one JSON failure document on stdout and exits nonzero. COMMAND_FAILED is the stable fallback when no narrower code applies.",
        "errors": [
            {"code":"CLI_USAGE","commands":["*"],"meaning":"Clap rejected arguments for an invocation requesting JSON."},
            {"code":"COMMAND_FAILED","commands":["*"],"meaning":"The command failed without a narrower stable classification."},
            {"code":"CONFIG_NOT_FOUND","commands":["run","doctor"],"meaning":"The selected configuration file does not exist."},
            {"code":"INSTANCE_REQUIRED","commands":["export","stop","tx","watch.*","sessions.new"],"meaning":"A mutating command had no explicit daemon target."},
            {"code":"INSTANCE_NOT_FOUND","commands":["status","export","stop","tx","watch.*","sessions.new"],"meaning":"The selected registered daemon instance does not exist."},
            {"code":"SESSION_NOT_FOUND","commands":["sessions.*"],"meaning":"The selected offline session could not be resolved."},
            {"code":"SOURCE_NOT_FOUND","commands":["tx","watch.add","sessions.read"],"meaning":"The selected source does not exist."},
            {"code":"SOURCE_NOT_WRITABLE","commands":["tx"],"meaning":"The selected source cannot accept TX."},
            {"code":"ENDPOINT_BUSY","commands":["route.on","route.switch"],"meaning":"An endpoint of the route is held by another route that is on; the message names it."},
            {"code":"UNKNOWN_ROUTE","commands":["route.*"],"meaning":"The config's serial.routes: section has no route of that name."},
            {"code":"BAD_REQUEST","commands":["serial.status","route.*"],"meaning":"The run owns no serial switch, or the route command asked for nothing the switch can change."},
            {"code":"CURSOR_INVALID","commands":["sessions.read","sessions.around"],"meaning":"Stored sequence or requested cursor/context is invalid."},
            {"code":"SCHEMA_SELECTOR_NOT_FOUND","commands":["schema"],"meaning":"The requested command or schema topic is unknown."},
            {"code":"EXPECT_TIMEOUT","commands":["tx"],"meaning":"No matching RX record arrived before the expectation deadline."},
            {"code":"POLICY_DENIED","commands":["instrument.set","instrument.capture","instrument.save"],"meaning":"The instrument policy does not allow the requested control or duration."},
            {"code":"INVALID_VALUE","commands":["instrument.set","instrument.capture","instrument.save"],"meaning":"The control value, duration or name is invalid for the instrument."},
            {"code":"UNKNOWN_INSTRUMENT","commands":["instrument.describe","instrument.set","instrument.capture","instrument.save"],"meaning":"The selected source is not a configured instrument."},
            {"code":"NOT_CONNECTED","commands":["instrument.set","instrument.capture"],"meaning":"The instrument is disconnected, so the command was refused."},
            {"code":"NOT_AVAILABLE","commands":["instrument.set","instrument.capture","instrument.save"],"meaning":"The command was unavailable, or asked for more detail than is kept."},
            {"code":"CAPTURE_BUSY","commands":["instrument.capture"],"meaning":"Another capture is already running for this instrument."},
            {"code":"WATCH_EXPIRED","commands":["watch.wait"],"meaning":"The server-side watch TTL elapsed before a match."},
            {"code":"WATCH_WAIT_TIMEOUT","commands":["watch.wait"],"meaning":"This wait invocation ended while the server-side watch remains active."},
            {"code":"WATCH_NOT_FOUND","commands":["watch.wait","watch.remove"],"meaning":"The watch ID is unknown to the selected process."},
            {"code":"WATCH_ERROR","commands":["watch.add","watch.wait","watch.remove"],"meaning":"The watch control operation failed without a more specific stable code."}
        ]
    })
}

fn config_capabilities() -> Value {
    json!({
        "schema_version": SCHEMA_VERSION,
        "embed_log_version": env!("CARGO_PKG_VERSION"),
        "kind": "embed-log.config-capabilities",
        "canonical_version": 2,
        "format": "yaml",
        "strict_unknown_fields": true,
        "top_level": ["version", "server", "logs", "sources", "ui", "serial", "tunnels"],
        "source_types": ["uart", "file", "udp", "instrument"],
        "parser_types": ["text", "hex-coap", "slip-coap", "zephyr-dict", "zephyr-dict-hex"],
        "instrument_source_fields": ["driver", "path", "mode", "voltage_mv", "on_exit", "policy", "record"],
        "instrument_drivers": ["ppk2", "sim"],
        "instrument_modes": ["source", "ampere"],
        "instrument_on_exit": ["off", "keep"],
        "instrument_policy": {
            "output": "allow",
            "voltage_mv": {"fields": ["min", "max"], "unit": "mV", "min": 800, "max": 5000},
            "capture": {"fields": ["max_duration"], "max": "300s"}
        },
        "instrument_record": {
            "fields": ["interval", "recent", "max_session_size"],
            "interval": "1ms to 1s",
            "recent": "0s to 300s",
            "max_session_size": "MB or GB (powers of 1000)"
        },
        "instrument_units": {
            "duration": ["ms", "s", "min"],
            "size": ["MB", "GB"]
        },
        "default_endpoint": "127.0.0.1:18080",
        "diagnostic_command": "embed-log doctor --config <PATH> --json",
        "documentation": "docs/configuration.md",
        "note": "This is a compact capability descriptor, not a formal JSON Schema for YAML configuration."
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    use crate::Cli;

    #[test]
    fn compact_index_is_deterministic_and_lists_nested_commands() {
        let first = schema_value(Cli::command(), &[]).unwrap();
        let second = schema_value(Cli::command(), &[]).unwrap();
        assert_eq!(first, second);
        let commands = first["commands"].as_array().unwrap();
        for expected in [
            "schema",
            "sessions.read",
            "sessions.around",
            "watch.wait",
            "tx",
        ] {
            assert!(
                commands.iter().any(|value| value == expected),
                "missing {expected}"
            );
        }
        assert!(!commands.iter().any(|value| value == "hello"));
        assert_eq!(first["limits"]["read_records_max"], 1000);
    }

    #[test]
    fn command_descriptor_comes_from_clap_and_adds_semantics() {
        let value = schema_value(Cli::command(), &["sessions.read".into()]).unwrap();
        assert_eq!(value["command"], "sessions.read");
        assert_eq!(value["mutates"], false);
        assert_eq!(value["output"]["cursor"], "sequence");
        let arguments = value["arguments"].as_array().unwrap();
        let limit = arguments.iter().find(|arg| arg["id"] == "limit").unwrap();
        assert_eq!(limit["long"], "--limit");
        assert_eq!(limit["default"], json!(["50"]));
        let time = arguments.iter().find(|arg| arg["id"] == "time").unwrap();
        assert_eq!(time["enum"], json!(["relative", "absolute"]));
    }

    #[test]
    fn trace_schema_marks_export_and_keeps_around_constraints_local() {
        let around = schema_value(Cli::command(), &["trace.around".into()]).unwrap();
        let arguments = around["arguments"].as_array().unwrap();
        let before = arguments.iter().find(|arg| arg["id"] == "before").unwrap();
        assert!(before.get("group_constraint").is_none());
        let export = schema_value(Cli::command(), &["trace.export".into()]).unwrap();
        assert_eq!(export["mutates"], true);
        let import = schema_value(Cli::command(), &["trace.import".into()]).unwrap();
        assert_eq!(import["mutates"], true);
        let summary = schema_value(Cli::command(), &["trace.summary".into()]).unwrap();
        assert_eq!(summary["mutates"], false);
        let sessions_around = schema_value(Cli::command(), &["sessions.around".into()]).unwrap();
        let s_before = sessions_around["arguments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|arg| arg["id"] == "before")
            .unwrap();
        assert_eq!(
            s_before["group_constraint"],
            json!("before + after + target <= 1000")
        );
    }

    #[test]
    fn selector_accepts_dotted_spaced_and_split_paths() {
        let dotted = schema_value(Cli::command(), &["watch.wait".into()]).unwrap();
        let spaced = schema_value(Cli::command(), &["watch wait".into()]).unwrap();
        let split = schema_value(Cli::command(), &["watch".into(), "wait".into()]).unwrap();
        assert_eq!(dotted, spaced);
        assert_eq!(dotted, split);
    }

    #[test]
    fn error_catalog_documents_normalized_json_failures() {
        let value = schema_value(Cli::command(), &["errors".into()]).unwrap();
        assert_eq!(value["coverage"], "all_json_invocations");
        assert!(value["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|error| error["code"] == "EXPECT_TIMEOUT"));
    }

    #[test]
    fn unknown_selector_is_actionable() {
        let error = schema_value(Cli::command(), &["not-a-command".into()]).unwrap_err();
        assert!(error.to_string().contains("embed-log schema"));
    }
}
