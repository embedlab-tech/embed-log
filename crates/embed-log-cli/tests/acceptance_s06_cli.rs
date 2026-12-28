//! S06: CLI `embed-log serial status` and `embed-log route on|off|switch|direction`.
//! Design: docs/design/serial-switch.md section 5.
#![cfg(unix)]

mod acceptance_support;

use acceptance_support::*;
use serde_json::Value;

fn json_of(out: &std::process::Output) -> Value {
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(text.trim()).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

fn text_of(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn status_text_and_json() {
    let (rdr, ctrl) = (Device::new(), Device::new());
    let dir = temp_dir("s06-status");
    let server = Server::start("s06-status", &desk_config(&rdr, &ctrl, &dir));

    let out = server.cli(&["serial", "status"]);
    assert!(out.status.success(), "{}", text_of(&out));
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    for needle in ["RDR_COM", "CTRL_STATION", "LINK", &rdr.path, "ctrl-com"] {
        assert!(text.contains(needle), "{needle} missing in:\n{text}");
    }
    let link_line = text.lines().find(|l| l.contains("LINK")).unwrap();
    assert!(link_line.contains("off"), "{link_line}");

    let out = server.cli(&["serial", "status", "--json"]);
    assert!(out.status.success(), "{}", text_of(&out));
    let v = json_of(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(find(&v["serial"]["routes"], "CTRL")["enabled"], true, "{v}");
    assert_eq!(
        find(&v["serial"]["endpoints"], "RDR_COM")["kind"],
        "physical"
    );
    server.stop();
}

#[test]
fn route_commands() {
    let (mut rdr, mut ctrl) = (Device::new(), Device::new());
    let dir = temp_dir("s06-route");
    let server = Server::start("s06-route", &desk_config(&rdr, &ctrl, &dir));

    let busy = server.cli(&["route", "on", "LINK"]);
    assert!(!busy.status.success(), "busy endpoint must fail");
    assert!(
        text_of(&busy).contains("ENDPOINT_BUSY"),
        "{}",
        text_of(&busy)
    );

    let busy_json = server.cli(&["route", "on", "LINK", "--json"]);
    assert!(!busy_json.status.success());
    let v = json_of(&busy_json);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "ENDPOINT_BUSY", "{v}");

    let sw = server.cli(&["route", "switch", "LINK"]);
    assert!(sw.status.success(), "{}", text_of(&sw));
    rdr.send(b"hello");
    assert_eq!(ctrl.recv(5, T), b"hello");

    let d = server.cli(&["route", "direction", "LINK", "a-to-b", "--json"]);
    assert!(d.status.success(), "{}", text_of(&d));
    assert_eq!(
        find(&json_of(&d)["serial"]["routes"], "LINK")["direction"],
        "a-to-b"
    );
    ctrl.send(b"nope");
    assert!(rdr.drain(QUIET).is_empty(), "b-to-a is blocked now");

    let off = server.cli(&["route", "off", "LINK"]);
    assert!(off.status.success(), "{}", text_of(&off));
    let on = server.cli(&["route", "on", "CTRL", "--direction", "both", "--json"]);
    assert!(on.status.success(), "{}", text_of(&on));
    assert_eq!(
        find(&json_of(&on)["serial"]["routes"], "CTRL")["enabled"],
        true
    );

    let unknown = server.cli(&["route", "switch", "NOPE"]);
    assert!(!unknown.status.success());
    assert!(
        text_of(&unknown).contains("UNKNOWN_ROUTE"),
        "{}",
        text_of(&unknown)
    );

    let bad = std::process::Command::new(binary())
        .args([
            "route",
            "direction",
            "LINK",
            "sideways",
            "--url",
            &server.url,
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success(), "clap rejects an unknown direction");
    server.stop();
}

#[test]
fn mutations_need_an_explicit_target() {
    let out = std::process::Command::new(binary())
        .args(["route", "switch", "LINK"])
        .env(
            "EMBED_LOG_RUNTIME_DIR",
            temp_dir("s06-target").join("runtime"),
        )
        .env_remove("EMBED_LOG_INSTANCE")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let text = text_of(&out);
    assert!(
        text.contains("--instance") || text.contains("--url"),
        "{text}"
    );
}

#[test]
fn schema_describes_the_new_commands() {
    for selector in ["serial.status", "route.switch", "route.direction"] {
        let out = std::process::Command::new(binary())
            .args(["schema", selector])
            .output()
            .unwrap();
        assert!(out.status.success(), "schema {selector}: {}", text_of(&out));
        let v = json_of(&out);
        assert_eq!(v["command"], selector, "{v}");
    }
    let v = json_of(
        &std::process::Command::new(binary())
            .args(["schema", "route.switch"])
            .output()
            .unwrap(),
    );
    assert_eq!(v["mutates"], true);
    let v = json_of(
        &std::process::Command::new(binary())
            .args(["schema", "serial.status"])
            .output()
            .unwrap(),
    );
    assert_eq!(v["mutates"], false);
}
