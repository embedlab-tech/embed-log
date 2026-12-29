//! `sessions export --window`: a small HTML report that holds only some time ranges.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use regex::Regex;
use serde_json::{json, Value};

const BASE_MS: i64 = 1_798_072_200_000; // 2026-12-24T00:30:00Z

/// Ten records, one per second. The recorder's clock was five hours ahead of UTC, so a wrong zone shows.
fn logs(test: &str) -> PathBuf {
    let logs =
        std::env::temp_dir().join(format!("embed-log-snippet-{test}-{}", std::process::id()));
    let dir = logs.join("s1");
    fs::create_dir_all(&dir).unwrap();
    let manifest = json!({
        "session_id": "s1", "timestamp_mode": "absolute", "first_log_at": "2026-12-24T05:30:00+05:00",
        "tabs": [{"label": "Logs", "panes": ["A", "B"]}, {"label": "Both", "panes": ["ALL"]},
                 {"label": "Trace", "panes": ["t1"]}],
        "merges": [{"name": "ALL", "label": null, "of": ["A", "B"]}],
        "timelines": [{"id": "t1"}],
        "source_files": {}, "combined_file": dir.join("combined.jsonl"),
    });
    fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    let lines: String = (0..10)
        .map(|n| {
            let record = json!({
                "type": "rx", "source_id": if n % 2 == 0 { "A" } else { "B" }, "sequence": n + 1,
                "line_idx": n / 2, "message": format!("line {n}"), "session_id": "s1",
                "absTs": format!("12-24 05:30:0{n}.000"), "absNum": BASE_MS + n * 1000,
            });
            format!("{record}\n")
        })
        .collect();
    fs::write(dir.join("combined.jsonl"), lines).unwrap();
    let marker = |line: i64| json!({"paneId": "A", "lineIdx": line, "numTs": BASE_MS + line * 2000, "description": format!("mark {line}")});
    fs::write(
        dir.join("markers.json"),
        json!([marker(0), marker(3)]).to_string(),
    )
    .unwrap();
    logs
}

fn export(logs: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_embed-log"))
        .args(["sessions", "export", "s1", "--dir", logs.to_str().unwrap()])
        .args(args)
        .output()
        .unwrap()
}

fn rows(html: &str, pane: &str) -> Vec<Value> {
    let data = Regex::new(&format!(r#"data-pane="{pane}">(\[.*?\])</script>"#)).unwrap();
    serde_json::from_str(&data.captures(html).unwrap()[1]).unwrap()
}

fn sequences(rows: &[Value]) -> Vec<i64> {
    rows.iter()
        .map(|row| row[3]["sequence"].as_i64().unwrap())
        .collect()
}

#[test]
fn windows_keep_matching_records_with_their_identity() {
    let logs = logs("keep");
    let output = export(
        &logs,
        &[
            "--window",
            "2026-12-24T05:30:01..2026-12-24 05:30:02.500",
            "--window",
            "2026-12-24T00:30:06Z..2026-12-24T00:30:07Z",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    assert!(!logs.join("s1/session.html").exists());
    let html = fs::read_to_string(logs.join("s1/snippet.html")).unwrap();
    assert_eq!(sequences(&rows(&html, "A")), [3, 7]);
    assert_eq!(sequences(&rows(&html, "B")), [2, 8]);
    assert_eq!(sequences(&rows(&html, "ALL")), [2, 3, 7, 8]);
    assert_eq!(rows(&html, "A")[1][3]["lineIdx"], 3);
    // Time since the start of the whole session, not of the snippet.
    assert_eq!(rows(&html, "A")[0][3]["relNum"], 2000);
    assert!(html.contains("Snippet: 4 of 10 records, 2 time windows."));
    assert!(html.contains("mark 3") && !html.contains("mark 0"));
    assert!(!html.contains("@font-face") && !html.contains(r#""t1""#));
    fs::remove_dir_all(logs).unwrap();
}

#[test]
fn full_export_is_not_a_snippet() {
    let logs = logs("full");
    assert!(export(&logs, &[]).status.success());
    let html = fs::read_to_string(logs.join("s1/session.html")).unwrap();
    assert_eq!(rows(&html, "A").len() + rows(&html, "B").len(), 10);
    assert!(rows(&html, "A")[0][3].get("lineIdx").is_none());
    assert!(html.contains("@font-face") && !html.contains("snippet-note"));
    fs::remove_dir_all(logs).unwrap();
}

#[test]
fn bad_windows_fail_and_write_nothing() {
    let logs = logs("bad");
    let good = "2026-12-24T05:30:01..2026-12-24T05:30:02";
    let full = logs.join("session.html");
    for (args, message) in [
        (
            ["--window", "2026-12-25T05:30:01..2026-12-25T05:30:02"].as_slice(),
            "no records inside",
        ),
        (
            &["--window", "2026-12-24T05:30:02..2026-12-24T05:30:01"],
            "ends before it starts",
        ),
        (&["--window", "2026-12-24T05:30:02"], "use START..END"),
        (
            &["--window", "yesterday..2026-12-24T05:30:02"],
            "invalid time",
        ),
        (
            &["--window", good, "--format", "raw"],
            "only with --format html",
        ),
        (
            &["--window", good, "--output", full.to_str().unwrap()],
            "give the snippet another name",
        ),
    ] {
        let output = export(&logs, args);
        let text =
            String::from_utf8_lossy(&output.stderr) + String::from_utf8_lossy(&output.stdout);
        assert!(
            !output.status.success() && text.contains(message),
            "{args:?}: {text}"
        );
    }
    assert!(!full.exists() && !logs.join("s1/snippet.html").exists());
    fs::remove_dir_all(logs).unwrap();
}
