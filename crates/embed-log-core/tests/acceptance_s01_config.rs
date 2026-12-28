//! S01: config model `serial.ports`, `serial.virtual`, `serial.routes`; tunnels desugar.
//! Design: docs/design/serial-switch.md section 4.
#![cfg(unix)]

mod acceptance_support;

use acceptance_support::temp_dir;
use embed_log_core::config::{
    config_to_v2_yaml, load_config, AppConfig, SniffParser, TunnelDirection,
};

const FULL: &str = r#"
version: 2
sources:
  READER:
    type: uart
    path: /dev/fake-reader-log
serial:
  ports:
    RDR_COM:
      path: /dev/fake-c
      baud: 460800
    CTRL_COM:
      path: /dev/fake-d
      sniff:
        parser: hex
        raw_capture: true
    QUIET:
      path: /dev/fake-q
      sniff:
        parser: "off"
  virtual:
    RDR_STATION:
      link: /tmp/bench/rdr-com
    CTRL_STATION:
      link: /tmp/bench/ctrl-com
  routes:
    RDR:
      a: RDR_COM
      b: RDR_STATION
      enabled: true
    CTRL:
      a: CTRL_COM
      b: CTRL_STATION
      enabled: true
    LINK:
      a: RDR_COM
      b: CTRL_COM
      direction: a-to-b
tunnels:
  OLD:
    a: /dev/fake-x
    b: /dev/fake-y
"#;

fn load(tag: &str, yaml: &str) -> Result<AppConfig, String> {
    let path = temp_dir(tag).join("embed-log.yml");
    std::fs::write(&path, yaml).unwrap();
    load_config(&path).map_err(|e| e.to_string())
}

fn err(tag: &str, yaml: &str) -> String {
    match load(tag, yaml) {
        Ok(_) => panic!("config {tag} must be rejected:\n{yaml}"),
        Err(e) => e,
    }
}

fn with_serial(serial: &str) -> String {
    format!("version: 2\nserial:\n{serial}")
}

#[test]
fn full_serial_section_loads() {
    let cfg = load("full", FULL).unwrap();
    let s = &cfg.serial;

    let rdr = &s.ports["RDR_COM"];
    assert_eq!(rdr.path, "/dev/fake-c");
    assert_eq!(rdr.baud, Some(460_800));
    assert_eq!(
        rdr.sniff.parser,
        SniffParser::SlipCoap,
        "sniff defaults to slip-coap"
    );
    assert!(!rdr.sniff.raw_capture);
    let ctrl = &s.ports["CTRL_COM"];
    assert_eq!(ctrl.baud, None);
    assert_eq!(ctrl.sniff.parser, SniffParser::Hex);
    assert!(ctrl.sniff.raw_capture);
    assert_eq!(s.ports["QUIET"].sniff.parser, SniffParser::Off);

    assert_eq!(s.virtual_ports["CTRL_STATION"].link, "/tmp/bench/ctrl-com");

    let link = &s.routes["LINK"];
    assert_eq!((link.a.as_str(), link.b.as_str()), ("RDR_COM", "CTRL_COM"));
    assert_eq!(link.direction, TunnelDirection::AToB);
    assert!(!link.enabled, "routes are off by default");
    assert!(s.routes["RDR"].enabled);
    assert_eq!(s.routes["CTRL"].direction, TunnelDirection::Both);

    // The serial section does not swallow the tunnels section.
    assert!(cfg.tunnels.contains_key("OLD"));
    assert!(!s.routes.contains_key("OLD"));
}

#[test]
fn config_without_serial_is_unchanged() {
    let cfg = load(
        "none",
        "version: 2\nsources:\n  A:\n    type: file\n    path: a.log\n",
    )
    .unwrap();
    assert!(cfg.serial.ports.is_empty());
    assert!(cfg.serial.virtual_ports.is_empty());
    assert!(cfg.serial.routes.is_empty());
    assert!(cfg.serial_model().routes.is_empty());
}

#[test]
fn tunnels_desugar_into_the_serial_model() {
    let cfg = load("desugar", FULL).unwrap();
    let model = cfg.serial_model();
    let a = &model.ports["OLD.a"];
    let b = &model.ports["OLD.b"];
    assert_eq!(a.path, "/dev/fake-x");
    assert_eq!(b.path, "/dev/fake-y");
    assert_eq!(a.sniff.parser, SniffParser::Off, "tunnel ports never sniff");
    assert_eq!(b.sniff.parser, SniffParser::Off);
    assert!(
        a.on_demand && b.on_demand,
        "tunnel ports open only while the tunnel is on"
    );
    assert!(!model.ports["RDR_COM"].on_demand);
    let route = &model.routes["OLD"];
    assert_eq!((route.a.as_str(), route.b.as_str()), ("OLD.a", "OLD.b"));
    assert!(!route.enabled);
    // The serial section itself is part of the model too.
    assert!(model.routes.contains_key("LINK"));
    assert!(model.virtual_ports.contains_key("RDR_STATION"));
}

#[test]
fn round_trip_keeps_serial_and_tunnels_apart() {
    let cfg = load("rt1", FULL).unwrap();
    let yaml = config_to_v2_yaml(&cfg).unwrap();
    assert!(yaml.contains("serial:"), "{yaml}");
    assert!(yaml.contains("tunnels:"), "{yaml}");
    let again = load("rt2", &yaml).unwrap();
    assert_eq!(again.serial, cfg.serial);
    assert_eq!(again.tunnels, cfg.tunnels);
    assert!(
        !again.serial.ports.contains_key("OLD.a"),
        "desugared ports are not written back"
    );
}

#[test]
fn route_endpoints_must_exist_and_differ() {
    let unknown = with_serial(
        "  ports:\n    P:\n      path: /dev/p\n  routes:\n    LINK:\n      a: P\n      b: NOPE\n",
    );
    let e = err("unknown-b", &unknown);
    assert!(e.contains("serial.routes.LINK.b"), "{e}");
    assert!(e.contains("NOPE"), "{e}");

    let same = with_serial(
        "  ports:\n    P:\n      path: /dev/p\n  routes:\n    LOOP:\n      a: P\n      b: P\n",
    );
    let e = err("same", &same);
    assert!(e.contains("serial.routes.LOOP"), "{e}");
}

#[test]
fn one_enabled_route_per_endpoint() {
    let yaml = with_serial(
        "  ports:\n    P:\n      path: /dev/p\n    Q:\n      path: /dev/q\n  virtual:\n    V:\n      link: /tmp/el-v\n  routes:\n    R1:\n      a: P\n      b: V\n      enabled: true\n    R2:\n      a: P\n      b: Q\n      enabled: true\n",
    );
    let e = err("busy", &yaml);
    assert!(e.contains("R1") && e.contains("R2"), "{e}");
    assert!(e.contains('P'), "{e}");
    // The same two routes with only one enabled are fine.
    load(
        "busy-ok",
        &yaml.replacen("enabled: true\n    R2", "enabled: false\n    R2", 1),
    )
    .unwrap();
}

#[test]
fn virtual_link_must_be_absolute() {
    let e = err(
        "rel",
        &with_serial("  virtual:\n    V:\n      link: relative/v\n"),
    );
    assert!(e.contains("serial.virtual.V.link"), "{e}");
}

#[test]
fn a_path_is_used_once() {
    let with_source = "version: 2\nsources:\n  LOG:\n    type: uart\n    path: /dev/same\nserial:\n  ports:\n    P:\n      path: /dev/same\n";
    let e = err("dup-src", with_source);
    assert!(e.contains("serial.ports.P"), "{e}");
    assert!(e.contains("LOG"), "{e}");

    let two_ports =
        with_serial("  ports:\n    P:\n      path: /dev/same\n    Q:\n      path: /dev/same\n");
    let e = err("dup-port", &two_ports);
    assert!(e.contains("/dev/same"), "{e}");

    let with_tunnel = "version: 2\ntunnels:\n  T:\n    a: /dev/same\n    b: /dev/other\nserial:\n  ports:\n    P:\n      path: /dev/same\n";
    let e = err("dup-tunnel", with_tunnel);
    assert!(e.contains("/dev/same"), "{e}");

    let links = with_serial(
        "  virtual:\n    V:\n      link: /tmp/el-same\n    W:\n      link: /tmp/el-same\n",
    );
    let e = err("dup-link", &links);
    assert!(e.contains("/tmp/el-same"), "{e}");
}

#[test]
fn names_share_one_namespace_with_sources_and_sniff_sources() {
    let port_vs_virtual = with_serial(
        "  ports:\n    X:\n      path: /dev/x\n  virtual:\n    X:\n      link: /tmp/el-x\n",
    );
    let e = err("ns-pv", &port_vs_virtual);
    assert!(e.contains('X'), "{e}");

    let route_vs_port = with_serial(
        "  ports:\n    X:\n      path: /dev/x\n    Y:\n      path: /dev/y\n  routes:\n    X:\n      a: X\n      b: Y\n",
    );
    err("ns-rp", &route_vs_port);

    // A port with sniff on reserves <PORT>, <PORT>.rx and <PORT>.tx in the source namespace.
    for reserved in ["P", "P.rx", "P.tx"] {
        let yaml = format!(
            "version: 2\nsources:\n  \"{reserved}\":\n    type: file\n    path: x.log\nserial:\n  ports:\n    P:\n      path: /dev/p\n"
        );
        let e = err("ns-sniff", &yaml);
        assert!(e.contains(reserved), "{reserved}: {e}");
    }
    // With sniff off the names are free.
    load(
        "ns-off",
        "version: 2\nsources:\n  P.rx:\n    type: file\n    path: x.log\nserial:\n  ports:\n    P:\n      path: /dev/p\n      sniff:\n        parser: \"off\"\n",
    )
    .unwrap();
}

#[test]
fn unknown_fields_and_values_are_rejected() {
    err(
        "typo-port",
        &with_serial("  ports:\n    P:\n      path: /dev/p\n      baudrate: 9600\n"),
    );
    err("typo-route", &with_serial("  ports:\n    P:\n      path: /dev/p\n    Q:\n      path: /dev/q\n  routes:\n    R:\n      a: P\n      b: Q\n      enable: true\n"));
    err("typo-serial", "version: 2\nserial:\n  links: {}\n");
    err(
        "bad-parser",
        &with_serial("  ports:\n    P:\n      path: /dev/p\n      sniff:\n        parser: pcap\n"),
    );
    err("bad-direction", &with_serial("  ports:\n    P:\n      path: /dev/p\n    Q:\n      path: /dev/q\n  routes:\n    R:\n      a: P\n      b: Q\n      direction: sideways\n"));
    err(
        "zero-baud",
        &with_serial("  ports:\n    P:\n      path: /dev/p\n      baud: 0\n"),
    );
}
