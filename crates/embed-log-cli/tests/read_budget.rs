use std::fs;
use std::process::Command;

use serde_json::{json, Value};

/// Following `next_cursor` must bring every record, also when one alone is larger than the byte budget.
#[test]
fn a_small_byte_budget_skips_no_record() {
    let logs = std::env::temp_dir().join(format!("embed-log-read-budget-{}", std::process::id()));
    let dir = logs.join("s");
    fs::create_dir_all(&dir).unwrap();
    let combined = dir.join("combined.jsonl");
    let manifest = json!({
        "session_id": "s", "session_dir": dir, "timestamp_mode": "absolute",
        "tabs": [{"label": "Logs", "panes": ["A"]}], "pane_labels": {"A": "A"},
        "source_files": {"A": dir.join("A.log")}, "combined_file": combined,
    });
    fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    let lines: String = (1..=3)
        .map(|n| {
            let message = "x".repeat(if n == 2 { 600 } else { 5 });
            let record = json!({
                "type": "rx", "source_id": "A", "sequence": n, "line_idx": n, "message": message,
                "session_id": "s", "relTs": "+0.1", "relNum": 1, "absTs": "01-01 12:00:00.000", "absNum": 1,
            });
            format!("{record}\n")
        })
        .collect();
    fs::write(&combined, lines).unwrap();

    let (mut cursor, mut seen) = (0, Vec::new());
    for _ in 0..5 {
        let output = Command::new(env!("CARGO_BIN_EXE_embed-log"))
            .args(["sessions", "read", "s", "--json", "--after"])
            .arg(cursor.to_string())
            .args(["--max-bytes", "256", "--max-message-bytes", "256", "--dir"])
            .arg(&logs)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stdout.len() <= 257, "over the budget");
        let page: Value = serde_json::from_slice(&output.stdout).unwrap();
        let records = page["records"].as_array().unwrap();
        seen.extend(records.iter().map(|record| record[1].as_u64().unwrap()));
        cursor = page["next_cursor"].as_u64().unwrap();
        if page["truncated"] == false {
            break;
        }
    }
    fs::remove_dir_all(&logs).ok();
    assert_eq!(seen, [1, 2, 3]);
}
