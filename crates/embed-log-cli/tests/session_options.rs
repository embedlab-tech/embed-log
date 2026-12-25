//! Where `--dir` and `--session` may stand, moved session folders, and searches over several sessions.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

/// Two sessions, recorded elsewhere: their manifests name files that are not there any more.
fn logs(test: &str) -> PathBuf {
    let logs =
        std::env::temp_dir().join(format!("embed-log-options-{test}-{}", std::process::id()));
    for id in ["s1", "s2"] {
        let dir = logs.join(id);
        fs::create_dir_all(&dir).unwrap();
        let old = Path::new("/recorded/elsewhere").join(id);
        let manifest = json!({
            "session_id": id, "session_dir": old, "timestamp_mode": "absolute",
            "tabs": [{"label": "Logs", "panes": ["A"]}], "pane_labels": {"A": "A"},
            "source_files": {"A": old.join("A.log")}, "combined_file": old.join("combined.jsonl"),
        });
        fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
        let lines: String = (1..=3)
            .map(|n| {
                let record = json!({
                    "type": "tx", "source_id": "A", "sequence": n, "line_idx": n, "message": format!("STATE {id}\r"),
                    "session_id": id, "relTs": "+0.1", "relNum": 1, "absTs": "01-01 12:00:00.000", "absNum": 1,
                });
                format!("{record}\n")
            })
            .collect();
        fs::write(dir.join("combined.jsonl"), lines).unwrap();
    }
    fs::write(logs.join("s1/markers.json"), r#"[{"id": 1}]"#).unwrap();
    logs
}

fn run(args: &[&str]) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_embed-log"))
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (text(output.stdout), text(output.stderr))
}

#[test]
fn dir_and_session_work_in_every_place() {
    let logs = logs("places");
    let dir = logs.to_str().unwrap();
    let (wanted, _) = run(&["sessions", "read", "s1", "--dir", dir]);
    assert!(wanted.contains("seq=3 src=A#3 | STATE s1\n"), "{wanted}");
    for args in [
        ["sessions", "--dir", dir, "read", "s1"].as_slice(),
        &["sessions", "--dir", dir, "read", "--session", "s1"],
        &["sessions", "read", "--session", "s1", "--dir", dir],
    ] {
        assert_eq!(run(args).0, wanted, "{args:?}");
    }
    for args in [
        ["sessions", "read", "--dir", dir].as_slice(),
        &["sessions", "read", "s1", "--session", "s2", "--dir", dir],
        &["sessions", "--dir", dir, "new", "--title", "x"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_embed-log"))
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
    }
    fs::remove_dir_all(&logs).ok();
}

#[test]
fn hits_of_several_sessions_say_which() {
    let logs = logs("hits");
    let dir = logs.to_str().unwrap();
    let search = ["sessions", "search", "--dir", dir, "--contains", "STATE"];
    let with = |more: &[&str]| run(&[&search, more].concat()).0;
    let heads = |text: String| -> Vec<String> {
        let heads = text.lines().filter(|line| line.starts_with('@'));
        heads.map(str::to_string).collect()
    };
    assert_eq!(heads(with(&[])), ["@session=s2", "@session=s1"]);
    assert_eq!(
        heads(with(&["--last", "4"])),
        ["@session=s1", "@session=s2"]
    );
    assert!(heads(with(&["--session", "s1"])).is_empty());

    let answer: Value = serde_json::from_str(&with(&["--json", "--limit", "4"])).unwrap();
    assert_eq!(answer["truncated"], true);
    assert_eq!(answer["fields"][5], "session");
    let from: Vec<_> = answer["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r[5])
        .collect();
    assert_eq!(from, ["s2", "s2", "s2", "s1"]);
    let one: Value = serde_json::from_str(&with(&["--json", "--session", "s1"])).unwrap();
    assert_eq!(
        (
            &one["session_id"],
            one["records"][0].as_array().unwrap().len()
        ),
        (&json!("s1"), 5)
    );

    fs::remove_file(logs.join("s2/combined.jsonl")).unwrap();
    let (_, said) = run(&search);
    assert!(said.contains("s2 not searched"), "{said}");
    fs::remove_dir_all(&logs).ok();
}

#[test]
fn a_limit_counts_the_sessions_with_markers() {
    let logs = logs("markers");
    let dir = logs.to_str().unwrap();
    let list = [
        "sessions",
        "list",
        "--dir",
        dir,
        "--with-markers",
        "--limit",
        "1",
    ];
    assert!(run(&list).0.starts_with("s1\t"));
    fs::remove_file(logs.join("s1/markers.json")).unwrap();
    let (out, said) = run(&list);
    assert!(
        out.is_empty() && said.contains("no sessions with markers"),
        "{said}"
    );
    fs::remove_dir_all(&logs).ok();
}
