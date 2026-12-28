//! S04: tunnels run on the switch. On-demand ports (open only while their route is on) and the
//! unchanged TunnelManager API. Design: docs/design/serial-switch.md section 4 (tunnels shorthand).
#![cfg(unix)]

mod acceptance_support;

use std::collections::BTreeMap;

use acceptance_support::{eventually, find, temp_dir, Device, AWKWARD, QUIET, T};
use embed_log_core::config::{load_config, TunnelConfig, TunnelDirection};
use embed_log_core::serial::SerialSwitch;
use embed_log_core::tunnel::{TunnelManager, TunnelState};

fn status(sw: &SerialSwitch) -> serde_json::Value {
    serde_json::to_value(sw.status()).unwrap()
}

/// The endpoint state as embed-log reports it (`open`, `reconnecting`, `closed`).
fn state(sw: &SerialSwitch, endpoint: &str) -> String {
    find(&status(sw)["endpoints"], endpoint)["state"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn tunnel_ports_open_only_while_the_tunnel_route_is_on() {
    let (mut a, mut b) = (Device::new(), Device::new());
    let path = temp_dir("s04-cfg").join("embed-log.yml");
    std::fs::write(
        &path,
        format!(
            "version: 2\ntunnels:\n  LINK:\n    a: {}\n    b: {}\n",
            a.path, b.path
        ),
    )
    .unwrap();
    let cfg = load_config(&path).unwrap();
    let sw = SerialSwitch::start(&cfg.serial_model(), cfg.baudrate).unwrap();

    assert_eq!(
        state(&sw, "LINK.a"),
        "closed",
        "not opened while the tunnel is off"
    );
    assert_eq!(state(&sw, "LINK.b"), "closed");
    a.send(b"lost");
    assert!(b.drain(QUIET).is_empty());

    sw.route_set("LINK", Some(true), None).unwrap();
    assert!(eventually(T, || state(&sw, "LINK.a") == "open"
        && state(&sw, "LINK.b") == "open"));
    a.drain(QUIET);
    b.drain(QUIET);
    a.send(AWKWARD);
    assert_eq!(b.recv(AWKWARD.len(), T), AWKWARD);
    b.send(b"back");
    assert_eq!(a.recv(4, T), b"back");

    sw.route_set("LINK", Some(false), None).unwrap();
    assert!(eventually(T, || state(&sw, "LINK.a") == "closed"
        && state(&sw, "LINK.b") == "closed"));
    a.send(b"after");
    assert!(b.drain(QUIET).is_empty());
    sw.stop();
}

#[test]
fn tunnel_manager_api_is_unchanged() {
    let (mut a, mut b) = (Device::new(), Device::new());
    let configs = BTreeMap::from([(
        "LINK".to_string(),
        TunnelConfig {
            a: a.path.clone(),
            b: b.path.clone(),
            baud: None,
            enabled: false,
            direction: TunnelDirection::Both,
        },
    )]);
    let manager = TunnelManager::new(&configs, 115_200);
    assert_eq!(manager.names(), vec!["LINK".to_string()]);
    assert!(manager.enabled_at_start().is_empty());
    assert_eq!(manager.status("LINK").unwrap().state, TunnelState::Off);

    let st = manager.enable("LINK").unwrap();
    assert_eq!(st.state, TunnelState::Running);
    a.send(AWKWARD);
    assert_eq!(b.recv(AWKWARD.len(), T), AWKWARD);
    b.send(b"pong");
    assert_eq!(a.recv(4, T), b"pong");
    let st = manager.status("LINK").unwrap();
    assert!(eventually(T, || manager
        .status("LINK")
        .unwrap()
        .bytes_a_to_b
        == AWKWARD.len() as u64));
    assert_eq!(st.a, a.path);

    let st = manager
        .set_direction("LINK", TunnelDirection::BToA)
        .unwrap();
    assert_eq!(st.direction, TunnelDirection::BToA);
    a.send(b"blocked");
    assert!(b.drain(QUIET).is_empty());
    assert!(eventually(T, || manager
        .status("LINK")
        .unwrap()
        .dropped_from_a
        == 7));

    assert_eq!(manager.disable("LINK").unwrap().state, TunnelState::Off);
    a.send(b"off");
    assert!(b.drain(QUIET).is_empty());
    assert!(manager.enable("NOPE").unwrap_err().contains("LINK"));
}
