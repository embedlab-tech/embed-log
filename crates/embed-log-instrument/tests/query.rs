//! I3. The recordings are calculated, so that a day of data needs no file.
use embed_log_instrument::query::{History, Intervals, Range};
use embed_log_instrument::record::Triple;
use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

const MS: u64 = 1_000_000;
const S: u64 = 1000 * MS;

/// 1 mA, a spike of 0.5 A in the maximum of every `spike`-th interval, no data in `hole`.
#[derive(Clone)]
struct Made {
    spike: u64,
    hole: std::ops::Range<u64>,
    read: Rc<Cell<u64>>,
}

impl Made {
    fn at(&self, n: u64) -> Triple {
        if self.hole.contains(&n) {
            return [f32::NAN; 3];
        }
        [
            0.001,
            0.0005,
            if n % self.spike == self.spike / 2 {
                0.5
            } else {
                0.002
            },
        ]
    }
}

impl Intervals for Made {
    fn read(&self, first: u64, out: &mut [Triple]) {
        self.read.set(self.read.get() + out.len() as u64);
        out.iter_mut()
            .zip(first..)
            .for_each(|(o, n)| *o = self.at(n));
    }
}

fn history(intervals: u64, spike: u64, hole: std::ops::Range<u64>) -> (History<Made>, Made) {
    let made = Made {
        spike,
        hole,
        read: Rc::default(),
    };
    let mut h = History::new(made.clone(), MS, 1);
    let mut n = 0;
    while n < intervals {
        // Uneven parts, as they arrive while recording.
        let part: Vec<Triple> = (n..(n + 9973).min(intervals)).map(|n| made.at(n)).collect();
        n += part.len() as u64;
        h.append(&part);
    }
    (h, made)
}

fn near(a: Option<f64>, b: f64) {
    let a = a.expect("a value");
    assert!((a - b).abs() <= b.abs() * 1e-5, "{a} not {b}");
}

#[test]
fn columns_have_fixed_edges() {
    let (h, _) = history(60_000, 1000, 0..0);
    let w = h
        .window(
            0,
            Range {
                from: 10 * S + 7 * MS,
                to: 40 * S + 7 * MS,
            },
            1000,
        )
        .unwrap();
    // 30 s / 999 is a little more than 30 ms.
    assert_eq!(
        (w.from, w.column_ns),
        (10 * S + 7 * MS - (10 * S + 7 * MS) % (31 * MS), 31 * MS)
    );
    assert!(
        w.columns.len() <= 1000 && w.from + w.column_ns * w.columns.len() as u64 >= 40 * S + 7 * MS
    );
    let later = h
        .window(
            0,
            Range {
                from: 10 * S + 50 * MS,
                to: 40 * S + 50 * MS,
            },
            1000,
        )
        .unwrap();
    assert_eq!(
        (later.column_ns, (later.from - w.from) % w.column_ns),
        (w.column_ns, 0)
    );
    let shift = ((later.from - w.from) / w.column_ns) as usize;
    assert_eq!(
        later.columns[..900],
        w.columns[shift..shift + 900],
        "the same moment is in the same column"
    );
}

#[test]
fn a_peak_is_visible_at_every_zoom() {
    let (h, _) = history(3_600_000, 1_000_000, 0..0);
    for length in [S, 10 * S, 100 * S, 1000 * S, 3600 * S] {
        let from = if length == 3600 * S {
            0
        } else {
            500 * S - length / 3
        };
        let w = h
            .window(
                0,
                Range {
                    from,
                    to: from + length,
                },
                1000,
            )
            .unwrap();
        let column = ((500 * S - w.from) / w.column_ns) as usize;
        assert_eq!(w.columns[column][2], 0.5, "{} s", length / S);
        assert!((w.columns[column][0] - 0.001).abs() < 1e-8);
        assert_eq!(w.columns[column][1], 0.0005);
    }
}

#[test]
fn a_hole_stays_a_hole() {
    let (h, _) = history(60_000, 1000, 20_000..30_000);
    let w = h
        .window(
            0,
            Range {
                from: 0,
                to: 60 * S,
            },
            601,
        )
        .unwrap();
    assert_eq!(w.column_ns, 100 * MS);
    assert!(w.columns[200..300].iter().flatten().all(|v| v.is_nan()));
    assert!(w.columns[..200]
        .iter()
        .chain(&w.columns[300..])
        .flatten()
        .all(|v| v.is_finite()));
}

#[test]
fn statistics() {
    let (mut h, _) = history(60_000, 1000, 20_000..30_000);
    h.voltage(0, 5000);
    h.voltage(40 * S, 3000);
    h.voltage(50 * S, 0);
    h.gap(Range {
        from: 20 * S,
        to: 30 * S,
    });
    let a = h
        .stats(
            0,
            Range {
                from: 0,
                to: 10 * S,
            },
        )
        .unwrap();
    near(a.avg, 0.001);
    near(a.min, 0.0005);
    near(a.max, 0.5);
    near(a.charge_c, 0.01);
    near(a.energy_j, 0.05); // 5 V x 1 mA x 10 s
    assert_eq!(
        (a.measured_ns, a.lost_ns, a.settling_ns, a.complete),
        (10 * S, 0, 0, true)
    );

    let b = h
        .stats(
            0,
            Range {
                from: 0,
                to: 60 * S,
            },
        )
        .unwrap();
    near(b.avg, 0.001);
    near(b.charge_c, 0.05);
    near(b.energy_j, (30.0 * 5.0 + 10.0 * 3.0) * 0.001);
    assert_eq!(
        (b.measured_ns, b.lost_ns, b.complete),
        (50 * S, 10 * S, false)
    );

    let c = h
        .stats(
            0,
            Range {
                from: 21 * S,
                to: 22 * S,
            },
        )
        .unwrap();
    assert_eq!(
        (c.avg, c.charge_c, c.energy_j, c.complete),
        (None, None, None, false)
    );
}

#[test]
fn settling_is_left_out() {
    let (mut h, _) = history(10_000, 1000, 0..0);
    h.voltage(0, 5000);
    h.settling(Range {
        from: 2 * S,
        to: 2 * S + 400 * MS,
    });
    let s = h
        .stats(
            0,
            Range {
                from: 0,
                to: 10 * S,
            },
        )
        .unwrap();
    assert_eq!(
        (s.measured_ns, s.settling_ns, s.complete),
        (9600 * MS, 400 * MS, true)
    );
    near(s.charge_c, 0.0096);
    near(s.energy_j, 0.048);
}

#[test]
fn wrong_questions() {
    let (h, _) = history(1000, 100, 0..0);
    let ok = Range { from: 0, to: S };
    assert!(h.window(0, ok, 16).is_some() && h.window(0, ok, 4096).is_some());
    assert!(
        h.window(0, ok, 15).is_none()
            && h.window(0, ok, 4097).is_none()
            && h.window(1, ok, 100).is_none()
    );
    assert!(
        h.window(0, Range { from: S, to: S }, 100).is_none()
            && h.stats(0, Range { from: S, to: 0 }).is_none()
    );
    assert!(h.stats(1, ok).is_none());
}

/// A day at 1 ms: any window and any statistics within 50 ms, reading only a small part of the recording.
#[test]
fn a_day_answers_fast() {
    let (mut h, made) = history(86_400_000, 100_000, 0..0);
    (0..100).for_each(|n| h.voltage(n * 800 * S, 1800 + n as u32));
    let mut times = Vec::new();
    for n in 0..100u64 {
        let length = (S / 2) << (n % 18).min(17);
        let from = n * 7_919_003 * MS % (86_400 * S - length.min(86_000 * S));
        let range = Range {
            from,
            to: (from + length).min(86_400 * S),
        };
        made.read.set(0);
        let start = Instant::now();
        let w = h.window(0, range, 1500).unwrap();
        let s = h.stats(0, range).unwrap();
        times.push(start.elapsed().as_secs_f64() * 1000.0);
        assert!(w.columns.len() <= 1500);
        near(s.avg, 0.001);
        assert!(
            made.read.get() < 200_000,
            "read {} intervals for {length} ns",
            made.read.get()
        );
    }
    times.sort_by(f64::total_cmp);
    assert!(times[94] < 50.0, "95th percentile {:.1} ms", times[94]);
}
