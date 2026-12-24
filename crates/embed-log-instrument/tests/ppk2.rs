//! I1. The metadata and the idle samples come from a real PPK2; expected values from tests/data/make.py.
use embed_log_instrument::ppk2::{Command, Decoder, Metadata, MetadataError, Sample};
use std::time::Instant;

const METADATA: &str = include_str!("data/metadata.txt");
const WIRE: &[u8] = include_bytes!("data/wire.bin");
const EXPECTED: &str = include_str!("data/expected.json");

fn decode(bytes: &[u8], voltage: u32, cut: usize) -> Vec<Sample> {
    let mut d = Decoder::new(Metadata::parse(METADATA).unwrap().calibration, voltage);
    let mut out = Vec::new();
    for part in bytes.chunks(cut) {
        d.push(part, &mut out);
    }
    out
}

#[test]
fn metadata_in_the_form_of_the_device() {
    let m = Metadata::parse(METADATA).unwrap();
    assert_eq!((m.voltage_mv, m.mode), (800, 2));
    assert_eq!(m.calibration.r[4], 0.056);
    assert_eq!(m.calibration.i[0], 0.00000018);
    assert_eq!(
        Metadata::parse(&METADATA.replace("END", "")),
        Err(MetadataError::Incomplete)
    );
    assert!(
        matches!(Metadata::parse(&METADATA.replace("GS3:", "XX:")), Err(MetadataError::Field(f)) if f.contains("GS3"))
    );
}

#[test]
fn commands() {
    let bytes = |c: Command| c.encode();
    assert_eq!(bytes(Command::ReadMetadata), Some(vec![0x19]));
    assert_eq!(bytes(Command::Start), Some(vec![0x06]));
    assert_eq!(bytes(Command::Stop), Some(vec![0x07]));
    assert_eq!(bytes(Command::Output(true)), Some(vec![0x0C, 1]));
    assert_eq!(bytes(Command::Output(false)), Some(vec![0x0C, 0]));
    assert_eq!(bytes(Command::AmpereMode), Some(vec![0x11, 1]));
    assert_eq!(bytes(Command::SourceMode), Some(vec![0x11, 2]));
    for (mv, hi, lo) in [(800, 3, 32), (1800, 7, 8), (3300, 12, 228), (5000, 19, 136)] {
        assert_eq!(
            bytes(Command::Voltage(mv)),
            Some(vec![0x0D, hi, lo]),
            "{mv} mV"
        );
    }
    assert_eq!(bytes(Command::Voltage(799)), None);
    assert_eq!(bytes(Command::Voltage(5001)), None);
}

#[test]
fn values_in_every_range_and_at_5_volts() {
    let expected: serde_json::Value = serde_json::from_str(EXPECTED).unwrap();
    for case in expected.as_array().unwrap() {
        let voltage = case["voltage_mv"].as_u64().unwrap() as u32;
        let got = decode(WIRE, voltage, WIRE.len());
        let want = case["samples"].as_array().unwrap();
        assert_eq!(got.len(), want.len());
        for (n, (g, w)) in got.iter().zip(want).enumerate() {
            let amps = w[0].as_f64().unwrap();
            assert!(
                (g.amps as f64 - amps).abs() <= amps.abs() * 1e-5 + 1e-12,
                "sample {n} at {voltage} mV: {} not {amps}",
                g.amps
            );
            assert_eq!(
                (g.levels as u64, g.lost as u64),
                (w[1].as_u64().unwrap(), w[2].as_u64().unwrap()),
                "sample {n}"
            );
        }
    }
}

#[test]
fn the_stream_may_be_cut_anywhere() {
    let whole = decode(WIRE, 5000, WIRE.len());
    for cut in [1, 2, 3, 5, 7, 64, 1021] {
        assert!(decode(WIRE, 5000, cut) == whole, "cut into {cut} bytes");
    }
}

/// 100,000 samples/s may use at most 5% of a core: 20 s of samples in 1 s. Only meaningful with --release.
#[test]
fn fast_enough() {
    let bytes: Vec<u8> = WIRE.iter().copied().cycle().take(20 * 400_000).collect();
    let mut d = Decoder::new(Metadata::parse(METADATA).unwrap().calibration, 5000);
    let mut out = Vec::with_capacity(4096);
    let (start, mut count) = (Instant::now(), 0);
    for part in bytes.chunks(4096) {
        out.clear();
        d.push(part, &mut out);
        count += out.len();
    }
    let took = start.elapsed();
    assert_eq!(count, 2_000_000);
    assert!(took.as_secs_f64() < 1.0, "{took:?} for 20 s of samples");
}
