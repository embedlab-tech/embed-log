//! The PPK2's serial protocol. Contract, section 8.

use std::collections::HashMap;

/// What the device says about itself.
#[derive(Debug, Clone, PartialEq)]
pub struct Metadata {
    pub calibration: Calibration,
    pub voltage_mv: u32,
    /// 1: ampere mode, 2: source mode.
    pub mode: u8,
}

/// One value per measuring range.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Calibration {
    pub r: [f64; 5],
    pub gs: [f64; 5],
    pub gi: [f64; 5],
    pub o: [f64; 5],
    pub s: [f64; 5],
    pub i: [f64; 5],
    pub ug: [f64; 5],
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum MetadataError {
    #[error("the PPK2's answer has no end")]
    Incomplete,
    #[error("the PPK2's answer has no valid {0}")]
    Field(String),
}

fn parse_number<T: std::str::FromStr>(
    fields: &HashMap<&str, &str>,
    key: &str,
) -> Result<T, MetadataError> {
    let value = fields
        .get(key)
        .ok_or_else(|| MetadataError::Field(key.to_string()))?;
    value
        .parse::<T>()
        .map_err(|_| MetadataError::Field(key.to_string()))
}

fn parse_range(fields: &HashMap<&str, &str>, prefix: &str) -> Result<[f64; 5], MetadataError> {
    let mut values = [0.0; 5];
    for (r, value) in values.iter_mut().enumerate() {
        let key = format!("{prefix}{r}");
        *value = parse_number(fields, &key)?;
    }
    Ok(values)
}

impl Metadata {
    pub fn parse(text: &str) -> Result<Self, MetadataError> {
        if !text.lines().any(|line| line.trim() == "END") {
            return Err(MetadataError::Incomplete);
        }
        let mut fields = HashMap::new();
        for line in text.lines() {
            if let Some((key, value)) = line.split_once(':') {
                fields.insert(key.trim(), value.trim());
            }
        }
        let calibration = Calibration {
            r: parse_range(&fields, "R")?,
            gs: parse_range(&fields, "GS")?,
            gi: parse_range(&fields, "GI")?,
            o: parse_range(&fields, "O")?,
            s: parse_range(&fields, "S")?,
            i: parse_range(&fields, "I")?,
            ug: parse_range(&fields, "UG")?,
        };
        Ok(Metadata {
            calibration,
            voltage_mv: parse_number(&fields, "VDD")?,
            mode: parse_number(&fields, "mode")?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    ReadMetadata,
    Start,
    Stop,
    Output(bool),
    AmpereMode,
    SourceMode,
    /// 800 to 5000 mV.
    Voltage(u32),
}

impl Command {
    /// The bytes to send; None for a voltage the device cannot do.
    pub fn encode(self) -> Option<Vec<u8>> {
        Some(match self {
            Command::ReadMetadata => vec![0x19],
            Command::Start => vec![0x06],
            Command::Stop => vec![0x07],
            Command::Output(on) => vec![0x0C, u8::from(on)],
            Command::AmpereMode => vec![0x11, 1],
            Command::SourceMode => vec![0x11, 2],
            Command::Voltage(mv) => {
                if !(800..=5000).contains(&mv) {
                    return None;
                }
                let d = mv - 800 + 32;
                vec![0x0D, (3 + d / 256) as u8, (d % 256) as u8]
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub amps: f32,
    /// Bit 0 is D0.
    pub levels: u8,
    /// Samples missing directly before this one, as far as the counter shows (0 to 63).
    pub lost: u8,
}

/// Turns the byte stream into samples. The stream starts with a whole sample and may be cut anywhere.
pub struct Decoder {
    calibration: Calibration,
    voltage_mv: u32,
    inv_r: [f64; 5],
    o: [f64; 5],
    gs: [f64; 5],
    gi: [f64; 5],
    ug: [f64; 5],
    offset: [f64; 5],
    last_counter: u8,
    has_last: bool,
    pending: [u8; 4],
    pending_len: usize,
}

impl Decoder {
    pub fn new(calibration: Calibration, voltage_mv: u32) -> Self {
        let inv_r = calibration.r.map(|r| 1.8 / 163840.0 / r);
        let mut decoder = Decoder {
            calibration,
            voltage_mv,
            inv_r,
            o: calibration.o,
            gs: calibration.gs,
            gi: calibration.gi,
            ug: calibration.ug,
            offset: [0.0; 5],
            last_counter: 0,
            has_last: false,
            pending: [0; 4],
            pending_len: 0,
        };
        decoder.set_voltage(voltage_mv);
        decoder
    }

    /// The voltage that is set now; the calibration needs it.
    pub fn set_voltage(&mut self, voltage_mv: u32) {
        self.voltage_mv = voltage_mv;
        let volts = voltage_mv as f64 / 1000.0;
        for r in 0..5 {
            self.offset[r] = self.calibration.s[r] * volts + self.calibration.i[r];
        }
    }

    #[inline]
    fn decode(&mut self, word: u32, out: &mut Vec<Sample>) {
        let r = (((word >> 14) & 7) as usize).min(4);
        let value = (word & 0x3FFF) as f64;
        let x = (value * 4.0 - self.o[r]) * self.inv_r[r];
        let amps = (self.ug[r] * (x * (self.gs[r] * x + self.gi[r]) + self.offset[r])) as f32;
        let levels = ((word >> 24) & 0xFF) as u8;
        let counter = ((word >> 18) & 0x3F) as u8;
        let lost = if self.has_last {
            counter.wrapping_sub(self.last_counter).wrapping_sub(1) & 0x3F
        } else {
            0
        };
        self.has_last = true;
        self.last_counter = counter;
        out.push(Sample { amps, levels, lost });
    }

    /// Adds the samples in `bytes` to `out`. An incomplete sample waits for the next call.
    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<Sample>) {
        let mut i = 0;
        if self.pending_len > 0 {
            while self.pending_len < 4 && i < bytes.len() {
                self.pending[self.pending_len] = bytes[i];
                self.pending_len += 1;
                i += 1;
            }
            if self.pending_len == 4 {
                let word = u32::from_le_bytes(self.pending);
                self.pending_len = 0;
                self.decode(word, out);
            }
        }
        while i + 4 <= bytes.len() {
            let word = u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
            self.decode(word, out);
            i += 4;
        }
        while i < bytes.len() {
            self.pending[self.pending_len] = bytes[i];
            self.pending_len += 1;
            i += 1;
        }
    }
}
