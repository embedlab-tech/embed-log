//! S05: the switch inside `embed-log run`; control API serial.status / route.set / route.switch;
//! route changes as session markers. Design: docs/design/serial-switch.md section 5.
#![cfg(unix)]

mod acceptance_support;

use std::process::Command;

use acceptance_support::*;
use serde_json::json;

#[test]
fn control_api_reports_and_switches_routes() {
    let (rdr, mut ctrl) = (Device::new(), Device::new());
    let dir = temp_dir("s05-links");
    let server = Server::start("s05-api", &desk_config(&rdr, &ctrl, &dir));

    let st = server.control(json!({"type": "serial.status"}));
    assert_eq!(st["type"], "serial.result", "{st}");
    assert_eq!(st["ok"], true, "{st}");
    let serial = &st["serial"];
    assert_eq!(find(&serial["routes"], "RDR")["enabled"], true, "{serial}");
    assert_eq!(find(&serial["routes"], "LINK")["enabled"], false);
    let station = find(&serial["endpoints"], "CTRL_STATION");
    assert_eq!(station["kind"], "virtual");
    assert!(
        std::fs::read_link(dir.join("ctrl-com")).is_ok(),
        "symlink published at start"
    );

    // Busy endpoint.
    let busy = server.control(json!({"type": "route.set", "route": "LINK", "enabled": true}));
    assert_eq!(busy["type"], "serial.result");
    assert_eq!(busy["ok"], false, "{busy}");
    assert_eq!(busy["code"], "ENDPOINT_BUSY", "{busy}");
    assert!(
        busy["error"].as_str().unwrap().contains("RDR")
            || busy["error"].as_str().unwrap().contains("CTRL")
    );

    // Unknown route, bad request.
    let unknown = server.control(json!({"type": "route.switch", "route": "NOPE"}));
    assert_eq!(
        (unknown["ok"].clone(), unknown["code"].clone()),
        (json!(false), json!("UNKNOWN_ROUTE"))
    );
    let bad =
        server.control(json!({"type": "route.set", "route": "LINK", "direction": "sideways"}));
    assert_eq!(
        (bad["ok"].clone(), bad["code"].clone()),
        (json!(false), json!("BAD_REQUEST")),
        "{bad}"
    );
    let empty = server.control(json!({"type": "route.set", "route": "LINK"}));
    assert_eq!(
        empty["code"], "BAD_REQUEST",
        "neither enabled nor direction: {empty}"
    );

    // Station traffic works before the switch.
    let mut station_c = Client::open(&dir.join("ctrl-com"));
    station_c.send(b"prov");
    assert_eq!(ctrl.recv(4, T), b"prov");

    // Switch to the board link.
    let sw = server.control(json!({"type": "route.switch", "route": "LINK"}));
    assert_eq!(sw["ok"], true, "{sw}");
    assert_eq!(find(&sw["serial"]["routes"], "LINK")["enabled"], true);
    assert_eq!(find(&sw["serial"]["routes"], "CTRL")["enabled"], false);
    let mut rdr = rdr;
    rdr.send(b"sync");
    assert_eq!(ctrl.recv(4, T), b"sync");

    // Direction change alone.
    let dir_only =
        server.control(json!({"type": "route.set", "route": "LINK", "direction": "b-to-a"}));
    assert_eq!(dir_only["ok"], true, "{dir_only}");
    assert_eq!(
        find(&dir_only["serial"]["routes"], "LINK")["direction"],
        "b-to-a"
    );
    assert_eq!(find(&dir_only["serial"]["routes"], "LINK")["enabled"], true);

    // Every change is a marker in the session.
    assert!(
        eventually(T, || {
            let labels = server.marker_labels();
            labels.iter().any(|l| l.contains("route LINK switch"))
                && labels
                    .iter()
                    .any(|l| l.contains("route LINK direction b-to-a"))
        }),
        "markers: {:?}",
        server.marker_labels()
    );

    let out = server.stop();
    assert!(
        std::fs::symlink_metadata(dir.join("ctrl-com")).is_err(),
        "symlink removed at shutdown\n{out}"
    );
    assert!(std::fs::symlink_metadata(dir.join("rdr-com")).is_err());
}

#[test]
fn route_set_on_and_off_are_markers_too() {
    let (rdr, ctrl) = (Device::new(), Device::new());
    let dir = temp_dir("s05-onoff");
    let server = Server::start("s05-onoff", &desk_config(&rdr, &ctrl, &dir));
    let off = server.control(json!({"type": "route.set", "route": "RDR", "enabled": false}));
    assert_eq!(off["ok"], true, "{off}");
    let on = server.control(
        json!({"type": "route.set", "route": "RDR", "enabled": true, "direction": "a-to-b"}),
    );
    assert_eq!(on["ok"], true, "{on}");
    let rdr_route = find(&on["serial"]["routes"], "RDR");
    assert_eq!(
        (rdr_route["enabled"].clone(), rdr_route["direction"].clone()),
        (json!(true), json!("a-to-b"))
    );
    assert!(
        eventually(T, || {
            let labels = server.marker_labels();
            labels.iter().any(|l| l.contains("route RDR off"))
                && labels.iter().any(|l| l.contains("route RDR on"))
        }),
        "markers: {:?}",
        server.marker_labels()
    );
    server.stop();
}

#[test]
fn a_regular_file_at_a_virtual_link_fails_the_start() {
    let dir = temp_dir("s05-refuse");
    let file = dir.join("taken");
    std::fs::write(&file, b"do not delete").unwrap();
    let port = free_port();
    let cfg = Server::config_text(
        port,
        &format!(
            "serial:\n  virtual:\n    V:\n      link: {}\n",
            file.display()
        ),
    );
    std::fs::write(dir.join("embed-log.yml"), cfg).unwrap();
    let out = Command::new(binary())
        .args(["run", "--config", "embed-log.yml", "--no-open-browser"])
        .current_dir(&dir)
        .env("EMBED_LOG_RUNTIME_DIR", dir.join("runtime"))
        .output()
        .unwrap();
    assert!(!out.status.success(), "start must fail");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains(&*file.to_string_lossy()),
        "error names the path:\n{text}"
    );
    assert_eq!(std::fs::read(&file).unwrap(), b"do not delete");
}

#[test]
fn a_missing_physical_port_does_not_fail_the_start() {
    let dir = temp_dir("s05-missing");
    let server = Server::start(
        "s05-missing",
        &format!(
            "serial:\n  ports:\n    P:\n      path: {}\n",
            dir.join("no-such-tty").display()
        ),
    );
    let st = server.control(json!({"type": "serial.status"}));
    let p = find(&st["serial"]["endpoints"], "P");
    assert_eq!(p["state"], "reconnecting", "{p}");
    assert!(p["error"].is_string());
    server.stop();
}

#[test]
fn tunnel_commands_still_work_next_to_the_switch() {
    let (mut a, mut b) = (Device::new(), Device::new());
    let server = Server::start(
        "s05-tunnel",
        &format!("tunnels:\n  OLD:\n    a: {}\n    b: {}\n", a.path, b.path),
    );
    let on = server.control(json!({"type": "tunnel.set", "tunnel": "OLD", "enabled": true}));
    assert_eq!(on["ok"], true, "{on}");
    a.send(b"tun");
    assert_eq!(b.recv(3, T), b"tun");
    // The tunnel is a route of the switch, visible in serial.status.
    let st = server.control(json!({"type": "serial.status"}));
    assert_eq!(
        find(&st["serial"]["routes"], "OLD")["enabled"],
        true,
        "{st}"
    );
    let off = server.control(json!({"type": "tunnel.set", "tunnel": "OLD", "enabled": false}));
    assert_eq!(off["tunnels"][0]["state"], "off", "{off}");
    server.stop();
}
