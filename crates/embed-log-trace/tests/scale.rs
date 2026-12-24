//! Criterion 6: 10 million events of every kind the viewer draws. Locked. Meaningful only in a release build.

use std::time::{Duration, Instant};

use embed_log_trace::{Metadata, Viewer};

const EVENTS: u64 = 10_000_000;
const THREADS: u64 = 12;
const ISR_ENTER: u16 = 0x1b;
const ISR_EXIT: u16 = 0x1c;
const NAMED_EVENT: u16 = 0x62;

fn event(out: &mut Vec<u8>, ns: u64, id: u16) {
    out.extend(ns.to_le_bytes());
    out.extend(id.to_le_bytes());
}

fn text(out: &mut Vec<u8>, value: &str) {
    let mut name = [0u8; 20];
    name[..value.len()].copy_from_slice(value.as_bytes());
    out.extend(name);
}

/// `thread_switched_out` / `thread_switched_in` of Zephyr v4.5.0: u32 id and a 20 byte name.
fn switch(out: &mut Vec<u8>, ns: u64, id: u16, thread: u64) {
    event(out, ns, id);
    out.extend((0x2000_0000 + 256 * thread as u32).to_le_bytes());
    text(out, &format!("work{thread:02}"));
}

/// `named_event`: a 20 byte name and two u32.
fn mark(out: &mut Vec<u8>, ns: u64, name: &str, value: u32) {
    event(out, ns, NAMED_EVENT);
    text(out, name);
    out.extend(value.to_le_bytes());
    out.extend(0u32.to_le_bytes());
}

struct Random(u64);

impl Random {
    fn next(&mut self, below: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % below
    }
}

fn peak_memory_mb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmHWM"))?;
    Some(line.split_whitespace().nth(1)?.parse::<u64>().ok()? / 1024)
}

#[test]
fn ten_million_events() {
    if cfg!(debug_assertions) {
        eprintln!("skipped: only a release build can be measured");
        return;
    }
    let metadata = include_str!("../../../tests/acceptance/trace/data/metadata-v4.5.0");
    let mut viewer = Viewer::new(Metadata::parse(metadata).expect("metadata"));
    let mut random = Random(42);
    let (mut now, mut thread, mut spent) = (0u64, 0u64, Duration::ZERO);
    let mut bytes = Vec::new();
    for part in 0..EVENTS / 10 / 1000 {
        bytes.clear();
        for n in 0..1000u32 {
            now += [900, 3_000, 20_000, 400_000][random.next(4) as usize];
            switch(&mut bytes, now, 0x10, thread);
            thread = (thread + 1 + random.next(THREADS - 1)) % THREADS;
            switch(&mut bytes, now, 0x11, thread);
            mark(
                &mut bytes,
                now + 100,
                ["B:read", "B:filter", "B:send"][n as usize % 3],
                0,
            );
            event(&mut bytes, now + 200, ISR_ENTER);
            event(&mut bytes, now + 300, ISR_EXIT);
            mark(&mut bytes, now + 400, "V:level", n);
            mark(&mut bytes, now + 500, "I:tick", n);
            mark(
                &mut bytes,
                now + 600,
                ["E:read", "E:filter", "E:send"][n as usize % 3],
                0,
            );
            event(&mut bytes, now + 700, ISR_ENTER);
            event(&mut bytes, now + 800, ISR_EXIT);
        }
        if part == 0 {
            // A main loop in every thread: its span never ends.
            let mut start = Vec::new();
            for thread in 0..THREADS {
                switch(&mut start, 0, 0x11, thread);
                mark(&mut start, 0, "B:loop", 0);
                switch(&mut start, 0, 0x10, thread);
            }
            viewer.push(&start, &[]).expect("push");
        }
        let start = Instant::now();
        viewer.push(&bytes, &[]).expect("push");
        spent += start.elapsed();
    }
    let lanes: serde_json::Value =
        serde_json::from_str(&viewer.query(r#"{"get":"lanes"}"#)).unwrap();
    assert_eq!(lanes["events"], EVENTS + 3 * THREADS);
    println!("import {spent:?}");
    assert!(spent < Duration::from_secs(60), "import took {spent:?}");

    for (kind, limit) in [("window", 50), ("stats", 100)] {
        let mut times = Vec::new();
        for n in 0..200 {
            let width = (now >> random.next(18)).max(1000);
            let from = random.next(now - width + 1);
            let to = from + width;
            let question = format!(r#"{{"get":"{kind}","from":{from},"to":{to},"px":1600}}"#);
            let start = Instant::now();
            let answer = viewer.query(&question);
            times.push(start.elapsed());
            assert!(!answer.contains("\"error\""), "{n}: {answer:.200}");
        }
        times.sort();
        println!(
            "{kind}: median {:?}, 95% {:?}, worst {:?}",
            times[100], times[190], times[199]
        );
        assert!(
            times[190] < Duration::from_millis(limit),
            "{kind} took {:?}",
            times[190]
        );
    }
    if let Some(peak) = peak_memory_mb() {
        println!("memory {peak} MB");
        assert!(peak < 1000, "{peak} MB");
    }
}

/// `count` short spans, one after the other.
fn spans(ns: &mut u64, count: u64) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..count {
        mark(&mut out, *ns, "B:work", 0);
        mark(&mut out, *ns + 500, "E:work", 0);
        *ns += 1000;
    }
    out
}

/// The fastest of three times for 1000 small pushes: another program may take the CPU meanwhile.
fn small_pushes(viewer: &mut Viewer, ns: &mut u64) -> Duration {
    let once = |viewer: &mut Viewer, ns: &mut u64| {
        let parts: Vec<Vec<u8>> = (0..1000).map(|_| spans(ns, 1)).collect();
        let start = Instant::now();
        for part in &parts {
            viewer.push(part, &[]).unwrap();
        }
        start.elapsed()
    };
    (0..3).map(|_| once(viewer, ns)).min().unwrap()
}

/// A device can record for hours: a few more events must not take longer the more spans there are already.
#[test]
fn a_long_recording_grows_as_fast_as_a_short_one() {
    let metadata = include_str!("../../../tests/acceptance/trace/data/metadata-v4.5.0");
    let mut viewer = Viewer::new(Metadata::parse(metadata).expect("metadata"));
    let mut ns = 0;
    let short = small_pushes(&mut viewer, &mut ns);
    viewer.push(&spans(&mut ns, 300_000), &[]).unwrap();
    let long = small_pushes(&mut viewer, &mut ns);
    assert!(
        long < short * 10 + Duration::from_millis(20),
        "{short:?} at first, {long:?} later"
    );
}
