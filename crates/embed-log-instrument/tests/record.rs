//! I2.
use embed_log_instrument::record::{decode, encode, Levels, Reducer};
use std::time::Instant;

const MS: u64 = 1_000_000;

#[test]
fn average_minimum_maximum() {
    let mut r = Reducer::new(100_000, MS, 1);
    for n in 0..250 {
        let amps = match n {
            150 => 0.5,
            160 => 0.0001,
            _ => 0.001,
        };
        r.push(&[amps], 0);
    }
    assert_eq!(r.now(), 2_500_000);
    let got = r.take_intervals();
    assert_eq!(got.len(), 2, "the third interval is not complete");
    assert!((got[0][0] - 0.001).abs() < 1e-8 && got[0][1] == 0.001 && got[0][2] == 0.001);
    assert!(
        (got[1][0] - (0.5 + 0.0001 + 98.0 * 0.001) / 100.0).abs() < 1e-7,
        "every sample counts: {:?}",
        got[1]
    );
    assert_eq!((got[1][1], got[1][2]), (0.0001, 0.5));
    assert!(r.take_intervals().is_empty(), "taken once");
}

#[test]
fn small_currents_keep_their_precision() {
    // 1 second of 1 uA with one sample of 0.8 A per ms: nothing may be lost in the sum.
    let mut r = Reducer::new(100_000, 1000 * MS, 1);
    for n in 0..100_000 {
        r.push(&[if n % 100 == 0 { 0.8 } else { 1e-6 }], 0);
    }
    let avg = r.take_intervals()[0][0] as f64;
    let want = (0.8f32 as f64 + 99.0 * 1e-6f32 as f64) / 100.0;
    assert!((avg - want).abs() < want * 1e-6, "{avg} not {want}");
}

#[test]
fn lost_samples_keep_their_time() {
    let mut r = Reducer::new(100_000, MS, 1);
    (0..50).for_each(|_| r.push(&[0.002], 0));
    r.lose(300); // to 3.5 ms
    (0..50).for_each(|_| r.push(&[0.004], 0));
    let got = r.take_intervals();
    assert_eq!(got.len(), 4);
    assert!(
        (got[0][0] - 0.002).abs() < 1e-8,
        "from the samples that are there"
    );
    assert!(got[1].iter().chain(&got[2]).all(|v| v.is_nan()));
    assert!((got[3][0] - 0.004).abs() < 1e-8);
}

#[test]
fn a_slow_device_and_three_channels() {
    let mut r = Reducer::new(1000, MS, 3);
    (0..5).for_each(|n| r.push(&[n as f32, 10.0, -1.0], 0));
    let got = r.take_intervals();
    assert_eq!(got.len(), 15);
    assert_eq!((got[6], got[7], got[8]), ([2.0; 3], [10.0; 3], [-1.0; 3]));
}

#[test]
fn levels_are_stored_as_changes() {
    let mut r = Reducer::new(100_000, MS, 1);
    for n in 0..1000 {
        r.push(
            &[0.0],
            if (250..260).contains(&n) {
                0b101
            } else {
                0b100
            },
        ); // D0 high for 0.1 ms in interval 2
    }
    let got = r.take_levels();
    let quiet = |interval| Levels {
        interval,
        seen_high: 0b100,
        seen_low: 0b1111_1011,
        end: 0b100,
    };
    assert_eq!(
        got,
        [
            quiet(0),
            Levels {
                interval: 2,
                seen_high: 0b101,
                seen_low: 0b1111_1011,
                end: 0b100
            },
            quiet(3)
        ]
    );
    assert_eq!(
        got[1].to_bytes(),
        [2, 0, 0, 0, 0b101, 0b1111_1011, 0b100, 0]
    );
    assert_eq!(Levels::from_bytes(got[1].to_bytes()), got[1]);
}

#[test]
fn file_content() {
    let bytes = encode(&[[1.0, 0.5, 2.0], [f32::NAN; 3]]);
    assert_eq!(bytes.len(), 24);
    assert_eq!(bytes[..12], [0, 0, 128, 63, 0, 0, 0, 63, 0, 0, 0, 64]);
    let back = decode(&bytes[..23], 1);
    assert_eq!(back, [[1.0, 0.5, 2.0]], "the cut record is left out");
    assert_eq!(
        decode(&encode(&[[1.0; 3], [2.0; 3], [3.0; 3]]), 2).len(),
        2,
        "two channels: only whole records"
    );
}

/// 100 s of samples in at most 2 s.
#[test]
fn fast_enough() {
    let mut r = Reducer::new(100_000, MS, 1);
    let (start, mut count) = (Instant::now(), 0);
    for n in 0..10_000_000u32 {
        r.push(&[(n & 1023) as f32 * 1e-6], (n >> 12) as u8 & 1);
        if n % 10_000 == 0 {
            count += r.take_intervals().len();
            r.take_levels();
        }
    }
    assert!(count > 99_000);
    assert!(
        start.elapsed().as_secs_f64() < 2.0,
        "{:?} for 100 s of samples",
        start.elapsed()
    );
}
