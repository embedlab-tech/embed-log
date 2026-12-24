//! Windows and statistics over a recording of any length. Contract, section 6.

use crate::record::Triple;

/// Where the recorded intervals are, for example `.samples`. Reading is slow compared with memory.
pub trait Intervals {
    /// Fills `out` with the intervals from `first` on, one Triple per analog channel and interval.
    fn read(&self, first: u64, out: &mut [Triple]);
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Range {
    pub from: u64,
    pub to: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    /// Start of the first column.
    pub from: u64,
    pub column_ns: u64,
    pub columns: Vec<Triple>,
}

/// Amperes, coulombs, joules, nanoseconds. None without measured data.
#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    pub avg: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub charge_c: Option<f64>,
    pub energy_j: Option<f64>,
    pub measured_ns: u64,
    pub lost_ns: u64,
    pub settling_ns: u64,
    pub complete: bool,
}

/// Sum minimum and maximum of the measured intervals in a block.
#[derive(Debug, Clone, Copy)]
struct Summary {
    sum: f64,
    min: f32,
    max: f32,
    count: u64,
}

impl Summary {
    fn empty() -> Self {
        Self {
            sum: 0.0,
            min: f32::INFINITY,
            max: f32::NEG_INFINITY,
            count: 0,
        }
    }

    fn add_triple(&mut self, triple: &Triple) {
        let [avg, min, max] = *triple;
        if avg.is_finite() && min.is_finite() && max.is_finite() {
            self.sum += avg as f64;
            if min < self.min {
                self.min = min;
            }
            if max > self.max {
                self.max = max;
            }
            self.count += 1;
        }
    }

    fn add_summary(&mut self, other: &Summary) {
        if other.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = *other;
            return;
        }
        self.sum += other.sum;
        if other.min < self.min {
            self.min = other.min;
        }
        if other.max > self.max {
            self.max = other.max;
        }
        self.count += other.count;
    }

    fn triple(&self) -> Triple {
        if self.count == 0 {
            [f32::NAN; 3]
        } else {
            [(self.sum / self.count as f64) as f32, self.min, self.max]
        }
    }
}

struct ChannelBlocks {
    level16: Vec<Summary>,
    level256: Vec<Summary>,
    level4096: Vec<Summary>,
    current16: Summary,
    current256: Summary,
    current4096: Summary,
}

impl ChannelBlocks {
    fn new() -> Self {
        Self {
            level16: Vec::new(),
            level256: Vec::new(),
            level4096: Vec::new(),
            current16: Summary::empty(),
            current256: Summary::empty(),
            current4096: Summary::empty(),
        }
    }
}

/// The index over a recording: zoom levels of 16, 256 and 4096 intervals in memory, the rest is read when needed.
pub struct History<S: Intervals> {
    source: S,
    interval_ns: u64,
    channels: usize,
    blocks: Vec<ChannelBlocks>,
    intervals: u64,
    gaps: Vec<Range>,
    settling: Vec<Range>,
    voltages: Vec<(u64, u32)>,
}

impl<S: Intervals> History<S> {
    pub fn new(source: S, interval_ns: u64, channels: usize) -> Self {
        Self {
            source,
            interval_ns,
            channels,
            blocks: (0..channels).map(|_| ChannelBlocks::new()).collect(),
            intervals: 0,
            gaps: Vec::new(),
            settling: Vec::new(),
            voltages: Vec::new(),
        }
    }

    /// New intervals at the end, the same that `source` has.
    pub fn append(&mut self, intervals: &[Triple]) {
        if self.channels == 0 || self.interval_ns == 0 {
            return;
        }
        let count = intervals.len() / self.channels;
        for (i, chunk) in intervals.chunks_exact(self.channels).enumerate() {
            let global = self.intervals + i as u64;
            let block16_end = (global + 1) % 16 == 0;
            let block256_end = (global + 1) % 256 == 0;
            let block4096_end = (global + 1) % 4096 == 0;
            for (ch, triple) in chunk.iter().enumerate() {
                let blocks = &mut self.blocks[ch];
                blocks.current16.add_triple(triple);
                if block16_end {
                    let block = std::mem::replace(&mut blocks.current16, Summary::empty());
                    blocks.level16.push(block);
                    blocks.current256.add_summary(&block);
                    if block256_end {
                        let block = std::mem::replace(&mut blocks.current256, Summary::empty());
                        blocks.level256.push(block);
                        blocks.current4096.add_summary(&block);
                        if block4096_end {
                            let block =
                                std::mem::replace(&mut blocks.current4096, Summary::empty());
                            blocks.level4096.push(block);
                        }
                    }
                }
            }
        }
        self.intervals += count as u64;
    }

    /// Samples are missing in this range.
    pub fn gap(&mut self, range: Range) {
        if range.to > range.from {
            self.gaps.push(range);
        }
    }

    /// Not to be counted in statistics.
    pub fn settling(&mut self, range: Range) {
        if range.to > range.from {
            self.settling.push(range);
        }
    }

    /// Voltage from this time on, in the order of time. 0 while the output is off.
    pub fn voltage(&mut self, at: u64, millivolts: u32) {
        let pos = self.voltages.partition_point(|&(t, _)| t <= at);
        if pos > 0 && self.voltages[pos - 1].0 == at {
            self.voltages[pos - 1].1 = millivolts;
        } else {
            self.voltages.insert(pos, (at, millivolts));
        }
    }

    /// `px`: 16 to 4096. None for a wrong question.
    pub fn window(&self, channel: usize, range: Range, px: usize) -> Option<Window> {
        if !(16..=4096).contains(&px)
            || channel >= self.channels
            || self.interval_ns == 0
            || range.from >= range.to
        {
            return None;
        }
        let length = range.to - range.from;
        let denom = (px as u64 - 1) * self.interval_ns;
        let column_intervals = length.div_ceil(denom);
        let column_ns = column_intervals * self.interval_ns;
        let from = range.from - range.from % column_ns;
        let span = range.to - from;
        let columns_count = span.div_ceil(column_ns) as usize;
        let first_interval = from / self.interval_ns;
        let mut columns = Vec::with_capacity(columns_count);
        for i in 0..columns_count {
            let start = first_interval + i as u64 * column_intervals;
            let end = start + column_intervals;
            let summary = self.aggregate_range(channel, start, end);
            columns.push(summary.triple());
        }
        Some(Window {
            from,
            column_ns,
            columns,
        })
    }

    /// None for a wrong question.
    pub fn stats(&self, channel: usize, range: Range) -> Option<Stats> {
        if channel >= self.channels || self.interval_ns == 0 || range.from >= range.to {
            return None;
        }

        let first = range.from.div_ceil(self.interval_ns);
        let end = (range.to / self.interval_ns).min(self.intervals);

        let lost_ns = union_overlap(&self.gaps, range.from, range.to);
        let settling_ns = union_overlap(&self.settling, range.from, range.to);
        let complete = lost_ns == 0;

        let mut settling_intervals: Vec<(u64, u64)> = self
            .settling
            .iter()
            .filter_map(|r| {
                let lo = r.from / self.interval_ns;
                let hi = r.to.div_ceil(self.interval_ns);
                let lo = lo.max(first);
                let hi = hi.min(end);
                (hi > lo).then_some((lo, hi))
            })
            .collect();
        merge_spans(&mut settling_intervals);

        let mut boundaries: Vec<(u64, u32)> = Vec::new();
        for &(at, mv) in &self.voltages {
            let idx = at.div_ceil(self.interval_ns);
            if let Some(last) = boundaries.last_mut() {
                if last.0 == idx {
                    last.1 = mv;
                    continue;
                }
            }
            boundaries.push((idx, mv));
        }

        let mut total = Summary::empty();
        let mut charge = 0.0;
        let mut energy = 0.0;
        let interval_s = self.interval_ns as f64 / 1_000_000_000.0;

        let mut cursor = first;
        for &(lo, hi) in &settling_intervals {
            if cursor < lo {
                self.add_measured_segment(
                    channel,
                    cursor,
                    lo,
                    &boundaries,
                    interval_s,
                    &mut total,
                    &mut charge,
                    &mut energy,
                );
            }
            cursor = cursor.max(hi);
        }
        if cursor < end {
            self.add_measured_segment(
                channel,
                cursor,
                end,
                &boundaries,
                interval_s,
                &mut total,
                &mut charge,
                &mut energy,
            );
        }

        let measured_ns = total.count * self.interval_ns;
        if total.count == 0 {
            Some(Stats {
                avg: None,
                min: None,
                max: None,
                charge_c: None,
                energy_j: None,
                measured_ns,
                lost_ns,
                settling_ns,
                complete,
            })
        } else {
            Some(Stats {
                avg: Some(total.sum / total.count as f64),
                min: Some(total.min as f64),
                max: Some(total.max as f64),
                charge_c: Some(charge),
                energy_j: Some(energy),
                measured_ns,
                lost_ns,
                settling_ns,
                complete,
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_measured_segment(
        &self,
        channel: usize,
        start: u64,
        end: u64,
        boundaries: &[(u64, u32)],
        interval_s: f64,
        total: &mut Summary,
        charge: &mut f64,
        energy: &mut f64,
    ) {
        let pos = boundaries.partition_point(|&(idx, _)| idx <= start);
        let mut voltage = if pos > 0 { boundaries[pos - 1].1 } else { 0 };
        let mut cursor = start;
        for &(idx, mv) in &boundaries[pos..] {
            if idx >= end {
                break;
            }
            if cursor < idx {
                self.add_voltage_piece(
                    channel, cursor, idx, voltage, interval_s, total, charge, energy,
                );
            }
            cursor = idx;
            voltage = mv;
        }
        if cursor < end {
            self.add_voltage_piece(
                channel, cursor, end, voltage, interval_s, total, charge, energy,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_voltage_piece(
        &self,
        channel: usize,
        start: u64,
        end: u64,
        voltage_mv: u32,
        interval_s: f64,
        total: &mut Summary,
        charge: &mut f64,
        energy: &mut f64,
    ) {
        let summary = self.aggregate_range(channel, start, end);
        if summary.count == 0 {
            return;
        }
        total.add_summary(&summary);
        *charge += summary.sum * interval_s;
        *energy += summary.sum * interval_s * (voltage_mv as f64 / 1000.0);
    }

    fn aggregate_range(&self, channel: usize, start: u64, end: u64) -> Summary {
        let mut agg = Summary::empty();
        let end = end.min(self.intervals);
        if start >= end || channel >= self.channels || self.interval_ns == 0 {
            return agg;
        }
        let mut p = start;
        let aligned16 = p + (16 - p % 16) % 16;
        let prefix_end = aligned16.min(end);
        if prefix_end > p {
            agg.add_summary(&self.read_raw(channel, p, prefix_end));
            p = prefix_end;
        }
        if p >= end {
            return agg;
        }
        let blocks = &self.blocks[channel];

        while p + 16 <= end && p % 256 != 0 {
            agg.add_summary(&blocks.level16[(p / 16) as usize]);
            p += 16;
        }
        while p + 256 <= end && p % 4096 != 0 {
            agg.add_summary(&blocks.level256[(p / 256) as usize]);
            p += 256;
        }
        while p + 4096 <= end && p % 4096 == 0 {
            agg.add_summary(&blocks.level4096[(p / 4096) as usize]);
            p += 4096;
        }
        while p + 256 <= end && p % 256 == 0 {
            agg.add_summary(&blocks.level256[(p / 256) as usize]);
            p += 256;
        }
        while p + 16 <= end && p % 16 == 0 {
            agg.add_summary(&blocks.level16[(p / 16) as usize]);
            p += 16;
        }
        if p < end {
            agg.add_summary(&self.read_raw(channel, p, end));
        }
        agg
    }

    fn read_raw(&self, channel: usize, start: u64, end: u64) -> Summary {
        let len = (end - start) as usize;
        let channels = self.channels;
        let mut out = vec![[f32::NAN; 3]; len * channels];
        self.source.read(start, &mut out);
        let mut agg = Summary::empty();
        for i in 0..len {
            agg.add_triple(&out[i * channels + channel]);
        }
        agg
    }
}

fn merge_spans(spans: &mut Vec<(u64, u64)>) {
    if spans.len() < 2 {
        return;
    }
    spans.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(spans.len());
    for &(lo, hi) in spans.iter() {
        if let Some(last) = merged.last_mut() {
            if lo <= last.1 {
                if hi > last.1 {
                    last.1 = hi;
                }
                continue;
            }
        }
        merged.push((lo, hi));
    }
    *spans = merged;
}

fn union_overlap(ranges: &[Range], from: u64, to: u64) -> u64 {
    let mut spans: Vec<(u64, u64)> = ranges
        .iter()
        .filter_map(|r| {
            let lo = r.from.max(from);
            let hi = r.to.min(to);
            (hi > lo).then_some((lo, hi))
        })
        .collect();
    merge_spans(&mut spans);
    spans.iter().map(|(lo, hi)| hi - lo).sum()
}
