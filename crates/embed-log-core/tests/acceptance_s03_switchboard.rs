//! S03: SerialSwitch. Routes on/off/switch, direction, exclusivity, counters, taps.
//! Design: docs/design/serial-switch.md sections 3 and 3.3.
#![cfg(unix)]
#![allow(clippy::err_expect)]

mod acceptance_support;

use std::path::PathBuf;
use std::time::Duration;

use acceptance_support::{eventually, find, temp_dir, Client, Device, AWKWARD, QUIET, T};
use embed_log_core::config::{
    PhysicalPortConfig, RouteConfig, SerialConfig, SniffConfig, TunnelDirection, VirtualPortConfig,
};
use embed_log_core::serial::{SerialSwitch, TapDirection};

struct Bench {
    rdr: Device,
    ctrl: Device,
    rdr_link: PathBuf,
    ctrl_link: PathBuf,
    sw: SerialSwitch,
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

/// The desk of design section 3: two boards, two stations, RDR and CTRL on, LINK off.
fn bench(tag: &str) -> Bench {
    let dir = temp_dir(tag);
    let (rdr, ctrl) = (Device::new(), Device::new());
    let (rdr_link, ctrl_link) = (dir.join("rdr-com"), dir.join("ctrl-com"));
    let mut cfg = SerialConfig::default();
    cfg.ports.insert("RDR_COM".into(), port(&rdr.path));
    cfg.ports.insert("CTRL_COM".into(), port(&ctrl.path));
    cfg.virtual_ports.insert(
        "RDR_STATION".into(),
        VirtualPortConfig {
            link: rdr_link.to_string_lossy().into(),
        },
    );
    cfg.virtual_ports.insert(
        "CTRL_STATION".into(),
        VirtualPortConfig {
            link: ctrl_link.to_string_lossy().into(),
        },
    );
    cfg.routes
        .insert("RDR".into(), route("RDR_COM", "RDR_STATION", true));
    cfg.routes
        .insert("CTRL".into(), route("CTRL_COM", "CTRL_STATION", true));
    cfg.routes
        .insert("LINK".into(), route("RDR_COM", "CTRL_COM", false));
    let sw = SerialSwitch::start(&cfg, 115_200).expect("start switch");
    let st = status(&sw);
    assert!(
        eventually(T, || {
            let st = status(&sw);
            find(&st["endpoints"], "RDR_COM")["state"] == "open"
                && find(&st["endpoints"], "CTRL_COM")["state"] == "open"
        }),
        "{st}"
    );
    Bench {
        rdr,
        ctrl,
        rdr_link,
        ctrl_link,
        sw,
    }
}

fn status(sw: &SerialSwitch) -> serde_json::Value {
    serde_json::to_value(sw.status()).unwrap()
}

fn counter(sw: &SerialSwitch, endpoint: &str, field: &str) -> u64 {
    find(&status(sw)["endpoints"], endpoint)[field]
        .as_u64()
        .unwrap_or_else(|| panic!("{endpoint}.{field}"))
}

#[test]
fn status_lists_endpoints_and_routes() {
    let b = bench("s03-status");
    let st = status(&b.sw);
    let rdr = find(&st["endpoints"], "RDR_COM");
    assert_eq!(rdr["kind"], "physical");
    assert_eq!(rdr["path"], b.rdr.path.as_str());
    let station = find(&st["endpoints"], "CTRL_STATION");
    assert_eq!(station["kind"], "virtual");
    assert_eq!(station["link"], b.ctrl_link.to_string_lossy().as_ref());
    assert!(station["pty"].as_str().unwrap().starts_with("/dev/"));
    for field in [
        "rx_bytes",
        "tx_bytes",
        "dropped_unrouted",
        "dropped_direction",
        "sniff_dropped",
        "write_errors",
    ] {
        assert_eq!(rdr[field], 0, "{field}");
    }
    let link = find(&st["routes"], "LINK");
    assert_eq!(link["a"], "RDR_COM");
    assert_eq!(link["b"], "CTRL_COM");
    assert_eq!(link["enabled"], false);
    assert_eq!(link["direction"], "both");
    assert_eq!(link["bytes_a_to_b"], 0);
    assert_eq!(link["bytes_b_to_a"], 0);
    assert_eq!(find(&st["routes"], "RDR")["enabled"], true);
    b.sw.stop();
}

#[test]
fn station_mode_forwards_both_ways_unchanged() {
    let mut b = bench("s03-station");
    let mut station = Client::open(&b.ctrl_link);

    station.send(AWKWARD);
    assert_eq!(
        b.ctrl.recv(AWKWARD.len(), T),
        AWKWARD,
        "station -> controller"
    );
    b.ctrl.send(b"\xc0reply\xc0");
    assert_eq!(
        station.recv(7, T),
        b"\xc0reply\xc0",
        "controller -> station"
    );
    assert!(
        b.rdr.drain(QUIET).is_empty(),
        "nothing leaks to the other board"
    );

    assert_eq!(counter(&b.sw, "CTRL_COM", "tx_bytes"), AWKWARD.len() as u64);
    assert_eq!(counter(&b.sw, "CTRL_COM", "rx_bytes"), 7);
    let st = status(&b.sw);
    let ctrl_route = find(&st["routes"], "CTRL");
    assert_eq!(
        ctrl_route["bytes_a_to_b"], 7,
        "a = CTRL_COM -> b = CTRL_STATION"
    );
    assert_eq!(ctrl_route["bytes_b_to_a"], AWKWARD.len() as u64);
    b.sw.stop();
}

#[test]
fn busy_endpoint_is_refused_and_switch_takes_over() {
    let mut b = bench("s03-switch");
    let mut station = Client::open(&b.ctrl_link);

    let e =
        b.sw.route_set("LINK", Some(true), None)
            .err()
            .expect("LINK shares endpoints with RDR and CTRL");
    assert_eq!(e.code, "ENDPOINT_BUSY");
    let text = e.to_string();
    assert!(
        text.contains("ENDPOINT_BUSY") && (text.contains("RDR") || text.contains("CTRL")),
        "{text}"
    );
    assert_eq!(
        find(&status(&b.sw)["routes"], "LINK")["enabled"],
        false,
        "nothing changed"
    );

    let st = serde_json::to_value(b.sw.route_switch("LINK").expect("switch")).unwrap();
    assert_eq!(find(&st["routes"], "LINK")["enabled"], true);
    assert_eq!(find(&st["routes"], "RDR")["enabled"], false);
    assert_eq!(find(&st["routes"], "CTRL")["enabled"], false);

    // Boards are linked now.
    b.rdr.send(AWKWARD);
    assert_eq!(
        b.ctrl.recv(AWKWARD.len(), T),
        AWKWARD,
        "reader -> controller"
    );
    b.ctrl.send(b"sync");
    assert_eq!(b.rdr.recv(4, T), b"sync", "controller -> reader");
    assert!(
        station.drain(QUIET).is_empty(),
        "the station gets nothing after the switch"
    );

    // What the station still writes is dropped and counted, never delivered.
    station.send(b"late");
    assert!(b.ctrl.drain(QUIET).is_empty());
    assert!(b.rdr.drain(Duration::from_millis(50)).is_empty());
    assert!(eventually(T, || counter(
        &b.sw,
        "CTRL_STATION",
        "dropped_unrouted"
    ) == 4));

    // And back: switching CTRL on takes CTRL_COM away from LINK.
    let st = serde_json::to_value(b.sw.route_switch("CTRL").unwrap()).unwrap();
    assert_eq!(find(&st["routes"], "LINK")["enabled"], false);
    assert_eq!(find(&st["routes"], "CTRL")["enabled"], true);
    assert_eq!(
        find(&st["routes"], "RDR")["enabled"],
        false,
        "switch does not restore other routes"
    );
    b.ctrl.send(b"hi");
    assert_eq!(station.recv(2, T), b"hi");
    b.sw.stop();
}

#[test]
fn unrouted_physical_port_drops_and_counts() {
    let mut b = bench("s03-unrouted");
    b.sw.route_set("RDR", Some(false), None).unwrap();
    let mut station = Client::open(&b.rdr_link);
    b.rdr.send(b"12345");
    assert!(station.drain(QUIET).is_empty());
    assert!(eventually(T, || counter(
        &b.sw,
        "RDR_COM",
        "dropped_unrouted"
    ) == 5));
    assert_eq!(
        counter(&b.sw, "RDR_COM", "rx_bytes"),
        5,
        "received bytes are still counted"
    );
    b.sw.stop();
}

#[test]
fn direction_applies_at_once_and_counts_drops() {
    let mut b = bench("s03-direction");
    let mut station = Client::open(&b.ctrl_link);
    // CTRL: a = CTRL_COM, b = CTRL_STATION. a-to-b: only the board talks.
    let st = serde_json::to_value(
        b.sw.route_set("CTRL", None, Some(TunnelDirection::AToB))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(find(&st["routes"], "CTRL")["direction"], "a-to-b");
    assert_eq!(
        find(&st["routes"], "CTRL")["enabled"],
        true,
        "direction alone does not switch"
    );

    b.ctrl.send(b"up");
    assert_eq!(station.recv(2, T), b"up");
    station.send(b"down");
    assert!(b.ctrl.drain(QUIET).is_empty());
    assert!(eventually(T, || counter(
        &b.sw,
        "CTRL_STATION",
        "dropped_direction"
    ) == 4));

    b.sw.route_set("CTRL", None, Some(TunnelDirection::Both))
        .unwrap();
    station.send(b"ok");
    assert_eq!(b.ctrl.recv(2, T), b"ok");
    b.sw.stop();
}

#[test]
fn route_on_off_and_unknown() {
    let mut b = bench("s03-onoff");
    let mut station = Client::open(&b.rdr_link);
    b.sw.route_set("RDR", Some(false), None).unwrap();
    b.rdr.send(b"x");
    assert!(station.drain(QUIET).is_empty());
    b.sw.route_set("RDR", Some(true), None).unwrap();
    b.rdr.send(b"y");
    assert_eq!(station.recv(1, T), b"y");
    // Switching on a route that is already on is not an error.
    b.sw.route_set("RDR", Some(true), None).unwrap();

    let e = b.sw.route_set("NOPE", Some(true), None).err().unwrap();
    assert_eq!(e.code, "UNKNOWN_ROUTE");
    assert!(e.to_string().contains("NOPE"));
    assert_eq!(
        b.sw.route_switch("NOPE").err().unwrap().code,
        "UNKNOWN_ROUTE"
    );
    b.sw.stop();
}

#[test]
fn taps_carry_both_directions_of_physical_ports_with_timestamps() {
    let mut b = bench("s03-taps");
    let taps = b.sw.subscribe_taps();
    let mut station = Client::open(&b.ctrl_link);
    let before = chrono::Local::now();
    b.ctrl.send(b"from-board");
    assert_eq!(station.recv(10, T), b"from-board");
    station.send(b"to-board");
    assert_eq!(b.ctrl.recv(8, T), b"to-board");

    let mut rx = Vec::new();
    let mut tx = Vec::new();
    let deadline = std::time::Instant::now() + T;
    while (rx.len() < 10 || tx.len() < 8) && std::time::Instant::now() < deadline {
        if let Ok(tap) = taps.recv_timeout(Duration::from_millis(100)) {
            assert_eq!(tap.port, "CTRL_COM", "virtual ports are not tapped");
            assert!(tap.at >= before - chrono::Duration::milliseconds(5));
            match tap.direction {
                TapDirection::Rx => rx.extend(tap.data),
                TapDirection::Tx => tx.extend(tap.data),
            }
        }
    }
    assert_eq!(rx, b"from-board", "rx = bytes the device sent");
    assert_eq!(tx, b"to-board", "tx = bytes written to the device");
    b.sw.stop();
}

#[test]
fn stop_closes_everything_and_removes_symlinks() {
    let b = bench("s03-stop");
    assert!(std::fs::symlink_metadata(&b.rdr_link).is_ok());
    b.sw.stop();
    assert!(std::fs::symlink_metadata(&b.rdr_link).is_err());
    assert!(std::fs::symlink_metadata(&b.ctrl_link).is_err());
    let st = status(&b.sw);
    for ep in st["endpoints"].as_array().unwrap() {
        assert_eq!(ep["state"], "closed", "{ep}");
    }
}
