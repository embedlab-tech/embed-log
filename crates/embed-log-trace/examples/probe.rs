//! Prints what the library says, one JSON value per line, for the Python acceptance tests. Locked.
//!
//! probe decode METADATA CTF
//! probe frames STREAM CHUNK_SIZE [swo]
//! probe analyse METADATA CTF GAPS THREAD   (GAPS: `offset:events`, comma separated; events 0 for a link gap)
//! probe check METADATA CTF GAPS RULE...
//! probe diff METADATA CTF_BEFORE CTF_AFTER

use std::io::Write;

use embed_log_trace::{FrameDecoder, Gap, GapReason, Item, Metadata, SwoFilter, Trace};
use serde_json::{json, Map};

fn load(metadata: &str, ctf: &str, gaps: &str) -> Trace {
    let metadata = Metadata::parse(&std::fs::read_to_string(metadata).unwrap()).expect("metadata");
    let gaps: Vec<Gap> = gaps
        .split(',')
        .filter(|g| !g.is_empty())
        .map(|g| {
            let (offset, events) = g.split_once(':').unwrap();
            let events = events.parse().unwrap();
            Gap {
                offset: offset.parse().unwrap(),
                reason: if events > 0 {
                    GapReason::Device
                } else {
                    GapReason::Link
                },
                events: (events > 0).then_some(events),
            }
        })
        .collect();
    Trace::build(&metadata, &std::fs::read(ctf).unwrap(), &gaps).expect("trace")
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let read = |i: usize| std::fs::read(&args[i]).expect("input file");
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    match args[0].as_str() {
        "decode" => {
            let text = read(1);
            let metadata = match Metadata::parse(&String::from_utf8_lossy(&text)) {
                Ok(metadata) => metadata,
                Err(e) => {
                    writeln!(out, "{}", json!({"metadata_error": e.to_string()})).unwrap();
                    return;
                }
            };
            for event in metadata.events(&read(2)) {
                let line = match event {
                    Ok(e) => {
                        let fields: Map<_, _> = e
                            .fields
                            .iter()
                            .map(|(k, v)| (k.to_string(), json!(v)))
                            .collect();
                        json!([e.offset, e.timestamp_ns, e.id, e.name, fields])
                    }
                    Err(e) => json!({"offset": e.offset, "error": e.reason}),
                };
                writeln!(out, "{line}").unwrap();
            }
        }
        "frames" => {
            let mut filter = args.get(3).map(|_| SwoFilter::new(1));
            let mut decoder = FrameDecoder::new();
            for chunk in read(1).chunks(args[2].parse().expect("chunk size")) {
                let mut items = Vec::new();
                match &mut filter {
                    Some(filter) => {
                        let mut bytes = Vec::new();
                        filter.push(chunk, &mut bytes);
                        decoder.push(&bytes, &mut items);
                    }
                    None => decoder.push(chunk, &mut items),
                }
                for item in items {
                    let line = match item {
                        Item::Events(bytes) => json!({"events": bytes}),
                        Item::Text(bytes) => json!({"text": bytes}),
                        Item::Info(info) => json!({"info": info}),
                        Item::Gap(gap) => json!({"gap": gap}),
                        Item::Boot { offset, boot_id } => {
                            json!({"boot": boot_id, "offset": offset})
                        }
                    };
                    writeln!(out, "{line}").unwrap();
                }
            }
        }
        "analyse" => {
            let trace = load(&args[1], &args[2], &args[3]);
            for value in [
                json!(trace.states()),
                json!(trace.summary()),
                json!(trace.spans()),
                json!(trace.blocked(&args[4])),
            ] {
                writeln!(out, "{value}").unwrap();
            }
        }
        "check" => {
            let trace = load(&args[1], &args[2], &args[3]);
            for rule in &args[4..] {
                let line = match trace.check(rule) {
                    Ok(result) => json!(result),
                    Err(e) => json!({"error": e.reason}),
                };
                writeln!(out, "{line}").unwrap();
            }
        }
        "diff" => {
            let changes = load(&args[1], &args[2], "").diff(&load(&args[1], &args[3], ""));
            writeln!(out, "{}", json!(changes)).unwrap();
        }
        other => panic!("unknown command {other}"),
    }
}
