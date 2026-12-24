//! Answers questions about a trace, one JSON line per line of stdin, for the acceptance tests. Locked.
//!
//! viewer METADATA CTF GAPS TICKS_PER_SEC PUSH_SIZE...
//! Lines `clock TIME_NS HOST_MS` come before the questions and get no answer.
//! GAPS as in probe.rs; TICKS_PER_SEC 0: unknown; PUSH_SIZE: whole events per push in turn, none for one push.

use std::io::{BufRead, Write};

use embed_log_trace::{Gap, GapReason, Metadata, Viewer};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let metadata = Metadata::parse(&std::fs::read_to_string(&args[0]).unwrap()).expect("metadata");
    let bytes = std::fs::read(&args[1]).unwrap();
    let mut ends: Vec<usize> = metadata
        .events(&bytes)
        .skip(1)
        .map(|e| e.expect("event").offset)
        .collect();
    if !bytes.is_empty() {
        ends.push(bytes.len());
    }
    let mut gaps: Vec<Gap> = args[2]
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
    let sizes: Vec<usize> = args[4..].iter().map(|n| n.parse().unwrap()).collect();
    let mut viewer = Viewer::new(metadata);
    if args[3] != "0" {
        viewer.ticks_per_sec(args[3].parse().unwrap());
    }
    let (mut event, mut from) = (0, 0);
    for turn in 0.. {
        let count = if sizes.is_empty() {
            ends.len()
        } else {
            sizes[turn % sizes.len()]
        };
        event = (event + count).min(ends.len());
        let to = if event == 0 { 0 } else { ends[event - 1] };
        let last = event == ends.len();
        let split = gaps.partition_point(|g| last || g.offset < to as u64);
        let now: Vec<Gap> = gaps.drain(..split).collect();
        viewer.push(&bytes[from..to], &now).expect("push");
        from = to;
        if last {
            break;
        }
    }
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        if let Some(pair) = line.strip_prefix("clock ") {
            let (time, host) = pair.split_once(' ').unwrap();
            viewer.clock(time.parse().unwrap(), host.parse().unwrap());
        } else {
            writeln!(out, "{}", viewer.query(&line)).unwrap();
        }
    }
}
