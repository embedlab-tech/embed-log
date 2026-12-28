//! S08: documentation and config capability for the serial switch.
#![cfg(unix)]

mod acceptance_support;

use acceptance_support::binary;

fn repo_file(path: &str) -> String {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

#[test]
fn configuration_doc_has_a_serial_switch_section() {
    let doc = repo_file("docs/configuration.md");
    assert!(doc.contains("## Serial switch"), "section heading");
    let section = doc.split("## Serial switch").nth(1).unwrap();
    let section = section.split("\n## ").next().unwrap();
    for needle in [
        "serial:",
        "ports:",
        "virtual:",
        "routes:",
        "link:",
        "sniff:",
        "slip-coap",
        "hex",
        "raw_capture",
        "ENDPOINT_BUSY",
        "route switch",
        "dropped_unrouted",
        ".rx",
        ".tx",
        "tunnels",
    ] {
        assert!(
            section.contains(needle),
            "configuration.md Serial switch section lacks {needle:?}"
        );
    }
    assert!(
        doc.contains("| `serial` |"),
        "top-level keys table lists serial"
    );
}

#[test]
fn cli_doc_and_skill_mention_the_commands() {
    let cli = repo_file("docs/cli.md");
    for needle in [
        "embed-log serial status",
        "embed-log route on",
        "embed-log route off",
        "embed-log route switch",
        "embed-log route direction",
    ] {
        assert!(cli.contains(needle), "cli.md lacks {needle:?}");
    }
    let skill = repo_file("skills/embed-log/SKILL.md");
    assert!(
        skill.contains("embed-log route switch"),
        "skill mentions route switch"
    );
}

#[test]
fn config_capabilities_list_serial() {
    let out = std::process::Command::new(binary())
        .args(["schema", "config"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let top: Vec<&str> = v["top_level"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    assert!(top.contains(&"serial"), "{top:?}");
    assert!(top.contains(&"tunnels"), "{top:?}");
}
