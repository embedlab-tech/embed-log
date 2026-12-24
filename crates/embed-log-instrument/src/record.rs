//! Reduction of samples to intervals. Contract, sections 2 and 3.

/// Average, minimum and maximum of one channel in one interval; all NaN without a sample.
pub type Triple = [f32; 3];

/// One record of `.levels`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Levels {
    pub interval: u32,
    pub seen_high: u8,
    pub seen_low: u8,
    pub end: u8,
}

impl Levels {
    pub fn to_bytes(self) -> [u8; 8] {
        [
            self.interval.to_le_bytes()[0],
            self.interval.to_le_bytes()[1],
            self.interval.to_le_bytes()[2],
            self.interval.to_le_bytes()[3],
            self.seen_high,
            self.seen_low,
            self.end,
            0,
        ]
    }

    pub fn from_bytes(bytes: [u8; 8]) -> Self {
        Self {
            interval: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            seen_high: bytes[4],
            seen_low: bytes[5],
            end: bytes[6],
        }
    }
}

/// Collects samples into intervals. Memory does not grow when the results are taken regularly.
pub struct Reducer {
    rate: u64,
    interval_ns: u64,
    channels: usize,
    ticks: u128,
    acc_idx: u64,
    count: u64,
    sums: Vec<f64>,
    mins: Vec<f32>,
    maxs: Vec<f32>,
    pending_intervals: Vec<Triple>,
    seen_high: u8,
    seen_low: u8,
    end_level: u8,
    level_samples: bool,
    last_level: Option<(u8, u8, u8)>,
    pending_levels: Vec<Levels>,
}

impl Reducer {
    /// `rate`: samples per second of the device. `channels`: number of analog channels.
    pub fn new(rate: u32, interval_ns: u64, channels: usize) -> Self {
        Self {
            rate: rate as u64,
            interval_ns,
            channels,
            ticks: 0,
            acc_idx: 0,
            count: 0,
            sums: vec![0.0; channels],
            mins: vec![0.0; channels],
            maxs: vec![0.0; channels],
            pending_intervals: Vec::new(),
            seen_high: 0,
            seen_low: 0,
            end_level: 0,
            level_samples: false,
            last_level: None,
            pending_levels: Vec::new(),
        }
    }

    /// One sample: a value per analog channel, and the digital levels.
    pub fn push(&mut self, values: &[f32], levels: u8) {
        let time = self.ticks / self.rate as u128;
        let idx = time as u64 / self.interval_ns;
        self.settle_to(idx);

        if self.count == 0 {
            for ch in 0..self.channels {
                let v = values.get(ch).copied().unwrap_or(f32::NAN);
                self.sums[ch] = v as f64;
                self.mins[ch] = v;
                self.maxs[ch] = v;
            }
        } else {
            for ch in 0..self.channels {
                let v = values.get(ch).copied().unwrap_or(f32::NAN);
                self.sums[ch] += v as f64;
                if v < self.mins[ch] {
                    self.mins[ch] = v;
                }
                if v > self.maxs[ch] {
                    self.maxs[ch] = v;
                }
            }
        }
        self.count += 1;

        self.seen_high |= levels;
        self.seen_low |= !levels;
        self.end_level = levels;
        self.level_samples = true;

        self.ticks += 1_000_000_000;
        let completed = (self.ticks / self.rate as u128) as u64 / self.interval_ns;
        self.settle_to(completed);
    }

    /// `samples` samples are missing here; time goes on.
    pub fn lose(&mut self, samples: u64) {
        self.ticks += samples as u128 * 1_000_000_000;
        let completed = (self.ticks / self.rate as u128) as u64 / self.interval_ns;
        self.settle_to(completed);
    }

    /// Time of the next sample in nanoseconds.
    pub fn now(&self) -> u64 {
        (self.ticks / self.rate as u128) as u64
    }

    fn settle_to(&mut self, target: u64) {
        while self.acc_idx < target {
            if self.count == 0 {
                for _ in 0..self.channels {
                    self.pending_intervals.push([f32::NAN; 3]);
                }
            } else {
                let count = self.count as f64;
                for ch in 0..self.channels {
                    self.pending_intervals.push([
                        (self.sums[ch] / count) as f32,
                        self.mins[ch],
                        self.maxs[ch],
                    ]);
                }
            }

            let summary = if self.level_samples {
                (self.seen_high, self.seen_low, self.end_level)
            } else {
                (0, 0, 0)
            };
            if self.acc_idx == 0 || self.last_level != Some(summary) {
                self.pending_levels.push(Levels {
                    interval: self.acc_idx as u32,
                    seen_high: summary.0,
                    seen_low: summary.1,
                    end: summary.2,
                });
                self.last_level = Some(summary);
            }

            self.acc_idx += 1;
            self.count = 0;
            self.seen_high = 0;
            self.seen_low = 0;
            self.end_level = 0;
            self.level_samples = false;
            for ch in 0..self.channels {
                self.sums[ch] = 0.0;
            }
        }
    }

    /// The intervals completed since the last call, one Triple per channel and interval.
    pub fn take_intervals(&mut self) -> Vec<Triple> {
        std::mem::take(&mut self.pending_intervals)
    }

    /// The level records completed since the last call.
    pub fn take_levels(&mut self) -> Vec<Levels> {
        std::mem::take(&mut self.pending_levels)
    }
}

/// `.samples` content of these intervals.
pub fn encode(intervals: &[Triple]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(intervals.len() * 12);
    for triple in intervals {
        for value in triple {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    bytes
}

/// Reads `.samples` content. Ignores an incomplete record at the end.
pub fn decode(bytes: &[u8], channels: usize) -> Vec<Triple> {
    if channels == 0 {
        return Vec::new();
    }
    let record_bytes = channels * 12;
    let triples = (bytes.len() / record_bytes) * channels;
    let mut out = Vec::with_capacity(triples);
    for chunk in bytes.chunks_exact(record_bytes) {
        for triple_bytes in chunk.chunks_exact(12) {
            let mut triple = [0.0f32; 3];
            for (i, value) in triple.iter_mut().enumerate() {
                let start = i * 4;
                *value = f32::from_le_bytes([
                    triple_bytes[start],
                    triple_bytes[start + 1],
                    triple_bytes[start + 2],
                    triple_bytes[start + 3],
                ]);
            }
            out.push(triple);
        }
    }
    out
}
