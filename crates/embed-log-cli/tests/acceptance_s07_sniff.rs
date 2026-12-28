//! S07: sniff sources per physical port. `<PORT>.rx` (device sent), `<PORT>.tx` (written to the
//! device), merge `<PORT>`; parser slip-coap (default), hex, off. Design: docs/design/serial-switch.md
//! section 3.4.
#![cfg(unix)]

mod acceptance_support;

use acceptance_support::*;
use serde_json::json;

fn config(slip: &Device, hex: &Device, quiet: &Device, dir: &std::path::Path) -> String {
    format!(
        "serial:\n  ports:\n    SLIP:\n      path: {}\n    HEX:\n      path: {}\n      sniff:\n        parser: hex\n    QUIET:\n      path: {}\n      sniff:\n        parser: \"off\"\n  virtual:\n    ST:\n      link: {}\n    HV:\n      link: {}\n  routes:\n    R: {{ a: SLIP, b: ST, enabled: true }}\n    H: {{ a: HEX, b: HV, enabled: true }}\n",
        slip.path,
        hex.path,
        quiet.path,
        dir.join("st").display(),
        dir.join("hv").display(),
    )
}

#[test]
fn sniff_sources_exist_per_port_and_parser() {
    let (slip, hex, quiet) = (Device::new(), Device::new(), Device::new());
    let dir = temp_dir("s07-sources");
    let server = Server::start("s07-sources", &config(&slip, &hex, &quiet, &dir));
    let hello = server.control(json!({"type": "hello"}));
    let sources = &hello["sources"];
    for name in ["SLIP.rx", "SLIP.tx", "HEX.rx", "HEX.tx"] {
        assert!(sources.get(name).is_some(), "{name} missing: {sources}");
        assert_eq!(sources[name]["writable"], false, "{name}");
    }
    assert_eq!(sources["SLIP"]["virtual"], true, "merge SLIP: {sources}");
    let members: Vec<&str> = sources["SLIP"]["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert!(
        members.contains(&"SLIP.rx") && members.contains(&"SLIP.tx"),
        "{members:?}"
    );
    for name in ["QUIET", "QUIET.rx", "QUIET.tx", "ST", "ST.rx"] {
        assert!(
            sources.get(name).is_none(),
            "{name} must not exist: {sources}"
        );
    }
    server.stop();
}

#[test]
fn slip_coap_frames_are_decoded_in_both_directions() {
    let (mut slip, hex, quiet) = (Device::new(), Device::new(), Device::new());
    let dir = temp_dir("s07-slip");
    let server = Server::start("s07-slip", &config(&slip, &hex, &quiet, &dir));
    let mut station = Client::open(&dir.join("st"));

    let request = coap_get_core(0x1234);
    station.send(&request);
    assert_eq!(
        slip.recv(request.len(), T),
        request,
        "forwarding is unaffected by sniffing"
    );
    let reply = coap_get_core(0x0bee);
    slip.send(&reply);
    assert_eq!(station.recv(reply.len(), T), reply);

    let decoded = |source: &str, id: &str| {
        server
            .messages_of(source)
            .iter()
            .any(|m| m.contains("c:GET") && m.contains(id) && m.contains("core"))
    };
    assert!(
        eventually(T, || decoded("SLIP.tx", "1234")
            && decoded("SLIP.rx", "0bee")),
        "tx: {:?}\nrx: {:?}",
        server.messages_of("SLIP.tx"),
        server.messages_of("SLIP.rx")
    );
    // Direction is not mixed up.
    assert!(!decoded("SLIP.rx", "1234"));
    assert!(!decoded("SLIP.tx", "0bee"));
    server.stop();
}

#[test]
fn hex_parser_gives_one_line_per_chunk() {
    let (slip, mut hex, quiet) = (Device::new(), Device::new(), Device::new());
    let dir = temp_dir("s07-hex");
    let server = Server::start("s07-hex", &config(&slip, &hex, &quiet, &dir));
    let mut client = Client::open(&dir.join("hv"));
    hex.send(&[0xde, 0xad, 0xbe, 0xef]);
    assert_eq!(client.recv(4, T), [0xde, 0xad, 0xbe, 0xef]);
    assert!(
        eventually(T, || server
            .messages_of("HEX.rx")
            .iter()
            .any(|m| m.contains("de ad be ef"))),
        "{:?}",
        server.messages_of("HEX.rx")
    );
    server.stop();
}

#[test]
fn sniff_timestamp_is_when_the_bytes_moved() {
    let (mut slip, hex, quiet) = (Device::new(), Device::new(), Device::new());
    let dir = temp_dir("s07-time");
    let server = Server::start("s07-time", &config(&slip, &hex, &quiet, &dir));
    let _station = Client::open(&dir.join("st"));
    let before = chrono::Local::now();
    slip.send(&coap_get_core(0x0042));
    assert!(eventually(T, || server
        .messages_of("SLIP.rx")
        .iter()
        .any(|m| m.contains("0042"))));
    let after = chrono::Local::now();
    let record = server
        .records()
        .into_iter()
        .find(|r| {
            r["source_id"] == "SLIP.rx" && r["message"].as_str().unwrap_or("").contains("0042")
        })
        .unwrap();
    let ts = record["timestamp_iso"]
        .as_str()
        .unwrap_or_else(|| panic!("{record}"));
    let ts = chrono::DateTime::parse_from_rfc3339(ts).unwrap_or_else(|e| panic!("{ts}: {e}"));
    assert!(
        ts >= before - chrono::Duration::milliseconds(50)
            && ts <= after + chrono::Duration::milliseconds(50),
        "{ts} not within [{before}, {after}]"
    );
    server.stop();
}
