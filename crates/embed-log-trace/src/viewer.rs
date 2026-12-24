//! Answers the timeline's questions (`docs/trace-viewer.md`).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{json, Map, Value};

use crate::analysis::{nearest_rank, worst_five, Analysis, RawInterval, SpanCtx, SpanSlot};
use crate::{DecodeError, Gap, GapReason, MarkKind, Metadata, State};

const FANOUT: usize = 64;
const NO_INDEX: u32 = u32::MAX;
fn state_index(state: State) -> usize {
    match state {
        State::Running => 0,
        State::Ready => 1,
        State::Blocked => 2,
        State::Sleeping => 3,
        State::Idle => 4,
        State::Ended => 5,
        State::Unknown => 6,
    }
}

fn state_name(index: usize) -> &'static str {
    match index {
        0 => "running",
        1 => "ready",
        2 => "blocked",
        3 => "sleeping",
        4 => "idle",
        5 => "ended",
        _ => "unknown",
    }
}

/// One interval as the questions see it, copied out of the compact analysis storage.
#[derive(Debug, Clone, Copy)]
struct Row {
    start: u64,
    end: u64,
    event: Option<u64>,
    reason: u32,
    object: Option<u32>,
    holder: Option<u32>,
    state: Option<State>,
    label: Option<u32>,
    /// False for a span slot reserved at `B:` whose `E:` has not arrived.
    closed: bool,
}

fn row_from_raw(ri: &RawInterval) -> Row {
    Row {
        start: ri.start,
        end: ri.end,
        event: ri.event(),
        reason: ri.reason,
        object: ri.object(),
        holder: ri.holder(),
        state: Some(ri.state),
        label: None,
        closed: true,
    }
}

fn duration(row: &Row) -> u64 {
    row.end.saturating_sub(row.start)
}

/// A precomputed summary of a contiguous group of intervals.
#[derive(Debug, Clone, Copy, Default)]
struct Summary {
    count: u64,
    start: u64,
    end: u64,
    max_end: u64,
    max_dur: u64,
    /// The longest time between two neighbours in which no interval was open.
    max_gap: u64,
    durations: [u64; 7],
    best: [u32; 7],
    best_dur: [u64; 7],
    best_long: u32,
    best_long_dur: u64,
}

fn summary_of(row: Row, index: usize) -> Summary {
    if !row.closed {
        return Summary::default();
    }
    let len = duration(&row);
    let idx = u32::try_from(index).unwrap_or(NO_INDEX);
    let mut s = Summary {
        count: 1,
        start: row.start,
        end: row.end,
        max_end: row.end,
        max_dur: len,
        best: [NO_INDEX; 7],
        best_long: idx,
        best_long_dur: len,
        ..Summary::default()
    };
    if let Some(state) = row.state {
        let si = state_index(state);
        s.durations[si] = len;
        s.best[si] = idx;
        s.best_dur[si] = len;
    }
    s
}

fn combine(a: &Summary, b: &Summary) -> Summary {
    if a.count == 0 {
        return *b;
    }
    if b.count == 0 {
        return *a;
    }
    let mut out = Summary {
        count: a.count.saturating_add(b.count),
        start: a.start,
        end: a.max_end.max(b.max_end),
        max_end: a.max_end.max(b.max_end),
        max_dur: a.max_dur.max(b.max_dur),
        max_gap: a
            .max_gap
            .max(b.max_gap)
            .max(b.start.saturating_sub(a.max_end)),
        ..Summary::default()
    };
    for si in 0..7 {
        out.durations[si] = a.durations[si].saturating_add(b.durations[si]);
        let a_ok = a.best[si] != NO_INDEX;
        let b_ok = b.best[si] != NO_INDEX;
        let take_a = a_ok && (!b_ok || a.best_dur[si] >= b.best_dur[si]);
        let (best, dur) = if take_a {
            (a.best[si], a.best_dur[si])
        } else {
            (b.best[si], b.best_dur[si])
        };
        out.best[si] = best;
        out.best_dur[si] = dur;
    }
    if a.best_long == NO_INDEX {
        out.best_long = b.best_long;
        out.best_long_dur = b.best_long_dur;
    } else if b.best_long == NO_INDEX || a.best_long_dur >= b.best_long_dur {
        out.best_long = a.best_long;
        out.best_long_dur = a.best_long_dur;
    } else {
        out.best_long = b.best_long;
        out.best_long_dur = b.best_long_dur;
    }
    out
}

/// A compact multi-level block index over append-only rows. Level 0 summarises blocks of 64 rows,
/// level 1 blocks of 64 level-0 summaries, and so on; no row bytes are copied.
#[derive(Debug, Default)]
struct BlockIndex {
    levels: Vec<Vec<Summary>>,
}

fn block_span(level: usize) -> usize {
    FANOUT
        .checked_pow(u32::try_from(level + 1).unwrap_or(u32::MAX))
        .unwrap_or(usize::MAX)
}

impl BlockIndex {
    fn block_summary<F: Fn(usize) -> Row>(&self, level: usize, idx: usize, row: &F) -> Summary {
        let base = idx * FANOUT;
        if level == 0 {
            (0..FANOUT).fold(Summary::default(), |acc, j| {
                combine(&acc, &summary_of(row(base + j), base + j))
            })
        } else {
            let children = &self.levels[level - 1];
            (0..FANOUT).fold(Summary::default(), |acc, j| match children.get(base + j) {
                Some(child) => combine(&acc, child),
                None => acc,
            })
        }
    }

    fn extend<F: Fn(usize) -> Row>(&mut self, raw_len: usize, row: &F) {
        let mut want = raw_len / FANOUT;
        let mut level = 0;
        while want > 0 {
            if self.levels.len() <= level {
                self.levels.push(Vec::new());
            }
            while self.levels[level].len() < want {
                let idx = self.levels[level].len();
                let summary = self.block_summary(level, idx, row);
                self.levels[level].push(summary);
            }
            want = self.levels[level].len() / FANOUT;
            level += 1;
        }
    }

    /// Recompute the summaries of a row that changed, and those above it.
    fn update_row<F: Fn(usize) -> Row>(&mut self, row: &F, index: usize) {
        let mut idx = index / FANOUT;
        for level in 0..self.levels.len() {
            if idx >= self.levels[level].len() {
                break;
            }
            let summary = self.block_summary(level, idx, row);
            self.levels[level][idx] = summary;
            idx /= FANOUT;
        }
    }

    /// Sum of full-row durations of `state` over rows `[0, n)`.
    fn prefix_state(
        &self,
        raw_len: usize,
        n: usize,
        state: State,
        row: &dyn Fn(usize) -> Row,
    ) -> u64 {
        let n = n.min(raw_len);
        let si = state_index(state);
        let mut pos = 0usize;
        let mut sum = 0u64;
        while pos < n {
            let mut chosen = None;
            for level in (0..self.levels.len()).rev() {
                let span = block_span(level);
                if span == usize::MAX || pos % span != 0 {
                    continue;
                }
                let idx = pos / span;
                if pos
                    .checked_add(span)
                    .is_some_and(|end| end <= n && self.levels[level].get(idx).is_some())
                {
                    chosen = Some((level, idx, span));
                    break;
                }
            }
            if let Some((level, idx, span)) = chosen {
                sum = sum.saturating_add(self.levels[level][idx].durations[si]);
                pos += span;
            } else {
                let r = row(pos);
                if r.state == Some(state) {
                    sum = sum.saturating_add(duration(&r));
                }
                pos += 1;
            }
        }
        sum
    }

    /// Overlapping intervals in start order, merged only where no interval and no gap between two is 3 pixels wide.
    fn query<F: Fn(usize) -> Row>(
        &self,
        raw_len: usize,
        row: &F,
        tail: Option<Row>,
        from: u64,
        to: u64,
        px: u64,
    ) -> Vec<Summary> {
        let row_at = |i: usize| -> Row {
            if i < raw_len {
                row(i)
            } else {
                tail.unwrap_or(Row {
                    start: 0,
                    end: 0,
                    event: None,
                    reason: 0,
                    object: None,
                    holder: None,
                    state: None,
                    label: None,
                    closed: true,
                })
            }
        };
        let mut lo = 0usize;
        let mut hi = raw_len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if row_at(mid).start < to {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let q = lo;
        let mut query = Query {
            index: self,
            row: &row_at,
            from,
            to,
            px,
            out: Vec::new(),
            run: None,
        };
        let mut pos = 0usize;
        while pos < q {
            let mut chosen = None;
            for level in (0..self.levels.len()).rev() {
                let span = block_span(level);
                if span == usize::MAX || pos % span != 0 {
                    continue;
                }
                let idx = pos / span;
                if pos
                    .checked_add(span)
                    .is_some_and(|end| end <= q && self.levels[level].get(idx).is_some())
                {
                    chosen = Some((level, idx, span));
                    break;
                }
            }
            if let Some((level, idx, span)) = chosen {
                query.process_node(level, idx);
                pos += span;
            } else {
                query.process_row(pos, row_at(pos));
                pos += 1;
            }
        }
        if let Some(r) = tail {
            if r.start < to && r.end > from {
                query.process_row(raw_len, r);
            }
        }
        query.flush();
        query.out
    }

    /// Overlap length of intervals in `state` with `[from, to)` for non-overlapping, contiguous rows.
    fn overlap_state<F: Fn(usize) -> Row>(
        &self,
        raw_len: usize,
        row: &F,
        tail: Option<Row>,
        from: u64,
        to: u64,
        state: State,
    ) -> u64 {
        let total = raw_len + usize::from(tail.is_some());
        let at = |i: usize| -> Row {
            if i < raw_len {
                row(i)
            } else {
                tail.expect("tail index")
            }
        };
        let mut lo = 0usize;
        let mut hi = total;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if at(mid).end <= from {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let l = lo;
        let mut lo2 = l;
        let mut hi = total;
        while lo2 < hi {
            let mid = lo2 + (hi - lo2) / 2;
            if at(mid).start < to {
                lo2 = mid + 1;
            } else {
                hi = mid;
            }
        }
        let r = lo2;
        if l >= r {
            return 0;
        }
        let boundary = |i: usize, at: &dyn Fn(usize) -> Row| -> u64 {
            let r = at(i);
            if r.state == Some(state) {
                let a = r.start.max(from);
                let b = r.end.min(to);
                b.saturating_sub(a)
            } else {
                0
            }
        };
        if r == l + 1 {
            return boundary(l, &at);
        }
        let mut sum = boundary(l, &at).saturating_add(boundary(r - 1, &at));
        if r > l + 2 {
            let closed = |i: usize| row(i);
            let hi = self.prefix_state(raw_len, r - 1, state, &closed);
            let lo = self.prefix_state(raw_len, l + 1, state, &closed);
            sum = sum.saturating_add(hi.saturating_sub(lo));
        }
        sum
    }
}

struct Query<'a> {
    index: &'a BlockIndex,
    row: &'a dyn Fn(usize) -> Row,
    from: u64,
    to: u64,
    px: u64,
    out: Vec<Summary>,
    run: Option<Summary>,
}

impl Query<'_> {
    fn wide(&self, dur: u64) -> bool {
        let width = self.to.saturating_sub(self.from);
        (dur as u128) * (self.px as u128) >= 3u128 * (width as u128)
    }

    fn flush(&mut self) {
        if let Some(s) = self.run.take() {
            self.out.push(s);
        }
    }

    fn add(&mut self, s: Summary) {
        self.run = Some(match self.run.take() {
            Some(run) if self.wide(s.start.saturating_sub(run.max_end)) => {
                self.out.push(run);
                s
            }
            Some(run) => combine(&run, &s),
            None => s,
        });
    }

    fn process_row(&mut self, i: usize, r: Row) {
        if !r.closed || r.end <= self.from || r.start >= self.to {
            return;
        }
        if self.wide(duration(&r)) {
            self.flush();
            self.out.push(summary_of(r, i));
        } else {
            self.add(summary_of(r, i));
        }
    }

    fn process_node(&mut self, level: usize, idx: usize) {
        let s = self.index.levels[level][idx];
        if s.count == 0 || s.max_end <= self.from || s.start >= self.to {
            return;
        }
        if s.start > self.from && !self.wide(s.max_dur) && !self.wide(s.max_gap) {
            self.add(s);
            return;
        }
        if level == 0 {
            let base = idx * FANOUT;
            for i in base..base + FANOUT {
                let r = (self.row)(i);
                self.process_row(i, r);
            }
        } else {
            let base = idx * FANOUT;
            let child = level - 1;
            let count = self.index.levels[child].len();
            for c in base..base + FANOUT {
                if c >= count {
                    break;
                }
                self.process_node(child, c);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct GapRecord {
    at: Option<u64>,
    reason: GapReason,
    events: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
struct MarkRow {
    at: u64,
    event: u64,
    value: i32,
    label: u32,
    context: SpanCtx,
}

#[derive(Debug, Clone, Copy, Default)]
struct RangeSummary {
    count: u64,
    min: i32,
    max: i32,
}

fn combine_range(a: RangeSummary, b: RangeSummary) -> RangeSummary {
    if a.count == 0 {
        return b;
    }
    if b.count == 0 {
        return a;
    }
    RangeSummary {
        count: a.count.saturating_add(b.count),
        min: a.min.min(b.min),
        max: a.max.max(b.max),
    }
}

/// A compact multi-level block index for mark values: min and max over any range.
#[derive(Debug, Default)]
struct MarkIndex {
    levels: Vec<Vec<RangeSummary>>,
}

impl MarkIndex {
    fn block_summary(&self, level: usize, idx: usize, rows: &[MarkRow]) -> RangeSummary {
        let base = idx * FANOUT;
        if level == 0 {
            (0..FANOUT).fold(RangeSummary::default(), |acc, j| {
                combine_range(
                    acc,
                    RangeSummary {
                        count: 1,
                        min: rows[base + j].value,
                        max: rows[base + j].value,
                    },
                )
            })
        } else {
            let children = &self.levels[level - 1];
            (0..FANOUT).fold(RangeSummary::default(), |acc, j| {
                match children.get(base + j) {
                    Some(child) => combine_range(acc, *child),
                    None => acc,
                }
            })
        }
    }

    fn extend(&mut self, rows: &[MarkRow]) {
        let mut want = rows.len() / FANOUT;
        let mut level = 0;
        while want > 0 {
            if self.levels.len() <= level {
                self.levels.push(Vec::new());
            }
            while self.levels[level].len() < want {
                let idx = self.levels[level].len();
                let summary = self.block_summary(level, idx, rows);
                self.levels[level].push(summary);
            }
            want = self.levels[level].len() / FANOUT;
            level += 1;
        }
    }

    fn range(&self, rows: &[MarkRow], lo: usize, hi: usize) -> (i32, i32) {
        let mut min = i32::MAX;
        let mut max = i32::MIN;
        let mut pos = lo;
        while pos < hi {
            let mut chosen = None;
            for level in (0..self.levels.len()).rev() {
                let span = block_span(level);
                if span == usize::MAX || pos % span != 0 {
                    continue;
                }
                let idx = pos / span;
                if pos.checked_add(span).is_some_and(|end| end <= hi)
                    && self.levels[level].get(idx).is_some()
                {
                    chosen = Some((level, idx, span));
                    break;
                }
            }
            if let Some((level, idx, span)) = chosen {
                let s = self.levels[level][idx];
                min = min.min(s.min);
                max = max.max(s.max);
                pos += span;
            } else {
                let v = rows[pos].value;
                min = min.min(v);
                max = max.max(v);
                pos += 1;
            }
        }
        (min, max)
    }
}

#[derive(Debug, Clone, Copy)]
struct WaitRow {
    thread: u32,
    start: u64,
    end: u64,
    object: Option<u32>,
    event: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct SpanRowInfo {
    start: u64,
    end: u64,
    event: u64,
    label: u32,
    context: SpanCtx,
}

/// Total ISR time before `t` from closed rows (with prefix sums) and the open tail.
fn isr_time_before(rows: &[Row], prefix: &[u64], tail: Option<(u64, u64)>, t: u64) -> u64 {
    let k = rows.partition_point(|r| r.end <= t);
    let mut sum = prefix.get(k).copied().unwrap_or(0);
    if let Some(r) = rows.get(k) {
        if r.start < t {
            sum = sum.saturating_add(t.min(r.end) - r.start);
        }
    }
    if let Some((start, end)) = tail {
        if start < t {
            sum = sum.saturating_add(t.min(end).saturating_sub(start));
        }
    }
    sum
}

/// A trace that can grow, prepared for drawing.
#[derive(Debug)]
pub struct Viewer {
    metadata: Metadata,
    analysis: Analysis,
    ticks: Option<u32>,
    clocks: Vec<(u64, f64)>,
    gaps: Vec<GapRecord>,
    pending_gaps: Vec<Gap>,
    bytes: u64,
    thread_index: BTreeMap<u32, BlockIndex>,
    thread_synced: BTreeMap<u32, usize>,
    thread_isr_prefix: BTreeMap<u32, Vec<u64>>,
    isr_rows: Vec<Row>,
    isr_index: BlockIndex,
    isr_prefix: Vec<u64>,
    isr_synced: usize,
    span_rows: BTreeMap<SpanCtx, Vec<Row>>,
    span_index: BTreeMap<SpanCtx, BlockIndex>,
    span_info: Vec<SpanRowInfo>,
    event_marks: Vec<MarkRow>,
    event_index: MarkIndex,
    value_marks: BTreeMap<u32, Vec<MarkRow>>,
    value_index: BTreeMap<u32, MarkIndex>,
    values_synced: usize,
    waits: Vec<WaitRow>,
    gap_event_prefix: Vec<u64>,
    gap_known_prefix: Vec<u64>,
}

fn apply_gap(analysis: &mut Analysis, gaps: &mut Vec<GapRecord>, gap: &Gap) {
    let at = analysis.last;
    analysis.gap(gap);
    gaps.push(GapRecord {
        at,
        reason: gap.reason,
        events: gap.events,
    });
}

impl Viewer {
    pub fn new(metadata: Metadata) -> Self {
        Self {
            metadata,
            analysis: Analysis::default(),
            ticks: None,
            clocks: Vec::new(),
            gaps: Vec::new(),
            pending_gaps: Vec::new(),
            bytes: 0,
            thread_index: BTreeMap::new(),
            thread_synced: BTreeMap::new(),
            thread_isr_prefix: BTreeMap::new(),
            isr_rows: Vec::new(),
            isr_index: BlockIndex::default(),
            isr_prefix: vec![0],
            isr_synced: 0,
            span_rows: BTreeMap::new(),
            span_index: BTreeMap::new(),
            span_info: Vec::new(),
            event_marks: Vec::new(),
            event_index: MarkIndex::default(),
            value_marks: BTreeMap::new(),
            value_index: BTreeMap::new(),
            values_synced: 0,
            waits: Vec::new(),
            gap_event_prefix: vec![0],
            gap_known_prefix: vec![0],
        }
    }

    /// Whole events that follow the earlier ones; gap offsets count from the start of the trace.
    /// A gap beyond the bytes received so far is held back until a later push reaches it.
    pub fn push(&mut self, bytes: &[u8], gaps: &[Gap]) -> Result<(), DecodeError> {
        let base = self.bytes;
        let mut available = std::mem::take(&mut self.pending_gaps);
        available.extend_from_slice(gaps);
        available.sort_by_key(|gap| gap.offset);
        let mut gi = 0usize;
        let mut error = None;
        {
            let metadata = &self.metadata;
            let analysis = &mut self.analysis;
            let records = &mut self.gaps;
            for event in metadata.events(bytes) {
                match event {
                    Ok(ev) => {
                        let global = base.saturating_add(ev.offset as u64);
                        while gi < available.len() && available[gi].offset <= global {
                            apply_gap(analysis, records, &available[gi]);
                            gi += 1;
                        }
                        analysis.event(&ev);
                    }
                    Err(e) => {
                        error = Some(e);
                        break;
                    }
                }
            }
            let received = match &error {
                Some(e) => base.saturating_add(e.offset as u64),
                None => base.saturating_add(bytes.len() as u64),
            };
            while gi < available.len() && available[gi].offset <= received {
                apply_gap(analysis, records, &available[gi]);
                gi += 1;
            }
            self.bytes = received;
        }
        self.pending_gaps = available.split_off(gi);
        self.sync();
        match error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn sync(&mut self) {
        let new_isr = self.analysis.isr[self.isr_synced.min(self.analysis.isr.len())..].to_vec();
        let mut prefix = self.isr_prefix.last().copied().unwrap_or(0);
        for (start, end) in new_isr {
            prefix = prefix.saturating_add(end.saturating_sub(start));
            self.isr_prefix.push(prefix);
            self.isr_rows.push(Row {
                start,
                end,
                event: None,
                reason: 0,
                object: None,
                holder: None,
                state: Some(State::Unknown),
                label: None,
                closed: true,
            });
        }
        self.isr_synced = self.analysis.isr.len();
        {
            let rows = &self.isr_rows;
            self.isr_index.extend(rows.len(), &|i| rows[i]);
        }

        let tids: Vec<u32> = self.analysis.threads.keys().copied().collect();
        let isr_tail = (self.analysis.isr_depth > 0)
            .then_some((self.analysis.isr_start, self.analysis.last.unwrap_or(0)));
        for tid in tids {
            let raw: &[RawInterval] = self
                .analysis
                .intervals
                .get(&tid)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let old = self.thread_synced.get(&tid).copied().unwrap_or(0);
            let mut overlaps = Vec::new();
            for ri in raw.get(old..).unwrap_or(&[]) {
                if ri.state == State::Blocked
                    && self.analysis.reason_str(ri.reason) == Some("mutex")
                {
                    self.waits.push(WaitRow {
                        thread: tid,
                        start: ri.start,
                        end: ri.end,
                        object: ri.object(),
                        event: ri.event(),
                    });
                }
                let overlap = if ri.state == State::Running {
                    let rows = &self.isr_rows;
                    let prefix = &self.isr_prefix;
                    isr_time_before(rows, prefix, isr_tail, ri.end)
                        .saturating_sub(isr_time_before(rows, prefix, isr_tail, ri.start))
                } else {
                    0
                };
                overlaps.push(overlap);
            }
            self.thread_synced.insert(tid, raw.len());
            let prefix = self.thread_isr_prefix.entry(tid).or_insert_with(|| vec![0]);
            let mut sum = prefix.last().copied().unwrap_or(0);
            for overlap in overlaps {
                sum = sum.saturating_add(overlap);
                prefix.push(sum);
            }
            let index = self.thread_index.entry(tid).or_default();
            index.extend(raw.len(), &|i| row_from_raw(&raw[i]));
        }

        let mut closed: BTreeMap<SpanCtx, Vec<usize>> = BTreeMap::new();
        for (ctx, idx) in std::mem::take(&mut self.analysis.closed_slots) {
            closed.entry(ctx).or_default().push(idx);
        }
        let contexts: Vec<SpanCtx> = self.analysis.span_slots.keys().copied().collect();
        for ctx in contexts {
            let slots = &self.analysis.span_slots[&ctx];
            let rows = self.span_rows.entry(ctx).or_default();
            let mut changed = Vec::new();
            let info = |slot: &SpanSlot| SpanRowInfo {
                start: slot.span.start,
                end: slot.span.end,
                event: slot.span.event,
                label: slot.span.label,
                context: ctx,
            };
            let known = rows.len();
            let mut finished = closed.remove(&ctx).unwrap_or_default();
            finished.retain(|&idx| idx < known);
            finished.sort_unstable();
            for idx in finished {
                rows[idx].end = slots[idx].span.end;
                rows[idx].closed = true;
                changed.push(idx);
                self.span_info.push(info(&slots[idx]));
            }
            for slot in &slots[known..] {
                rows.push(Row {
                    start: slot.span.start,
                    end: if slot.closed {
                        slot.span.end
                    } else {
                        slot.span.start
                    },
                    event: Some(slot.span.event),
                    reason: 0,
                    object: None,
                    holder: None,
                    state: None,
                    label: Some(slot.span.label),
                    closed: slot.closed,
                });
                if slot.closed {
                    self.span_info.push(info(slot));
                }
            }
            {
                let rows = &self.span_rows[&ctx];
                let index = self.span_index.entry(ctx).or_default();
                index.extend(rows.len(), &|i| rows[i]);
                for &idx in &changed {
                    index.update_row(&|i| rows[i], idx);
                }
            }
        }

        let new_marks =
            self.analysis.values[self.values_synced.min(self.analysis.values.len())..].to_vec();
        let mut touched_values = BTreeSet::new();
        for m in new_marks {
            let row = MarkRow {
                at: m.start,
                event: m.event,
                value: m.value,
                label: m.label,
                context: m.context,
            };
            match m.kind {
                MarkKind::Event => self.event_marks.push(row),
                MarkKind::Value => {
                    self.value_marks.entry(m.label).or_default().push(row);
                    touched_values.insert(m.label);
                }
            }
        }
        self.event_index.extend(&self.event_marks);
        for label in touched_values {
            let rows = &self.value_marks[&label];
            self.value_index.entry(label).or_default().extend(rows);
        }
        self.values_synced = self.analysis.values.len();

        let old = self.gap_event_prefix.len().saturating_sub(1);
        let mut last_events = self.gap_event_prefix.last().copied().unwrap_or(0);
        let mut known = self.gap_known_prefix.last().copied().unwrap_or(0);
        for idx in old..self.gaps.len() {
            let gap = self.gaps[idx];
            if let Some(events) = gap.events {
                last_events = last_events.saturating_add(u64::from(events));
                known += 1;
            }
            self.gap_event_prefix.push(last_events);
            self.gap_known_prefix.push(known);
        }
    }

    pub fn ticks_per_sec(&mut self, ticks: u32) {
        self.ticks = Some(ticks);
    }

    /// The host received an INFO frame with trace time `time_ns` at `host_ms` (since 1970).
    pub fn clock(&mut self, time_ns: u64, host_ms: f64) {
        if host_ms.is_finite() {
            self.clocks.push((time_ns, host_ms));
        }
    }

    /// JSON in, JSON out.
    pub fn query(&self, question: &str) -> String {
        let value = match serde_json::from_str::<Value>(question) {
            Ok(v) => v,
            Err(e) => return error_json(&format!("bad question: {e}")),
        };
        match self.answer(&value) {
            Ok(answer) => answer.to_string(),
            Err(reason) => error_json(&reason),
        }
    }

    fn answer(&self, question: &Value) -> Result<Value, String> {
        let obj = question
            .as_object()
            .ok_or_else(|| "question must be a JSON object".to_owned())?;
        let get = obj
            .get("get")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing get".to_owned())?;
        match get {
            "lanes" => Ok(self.lanes()),
            "window" => {
                let from = field_u64(obj, "from")?;
                let to = field_u64(obj, "to")?;
                let px = field_u64(obj, "px")?;
                if from >= to {
                    return Err("from must be smaller than to".into());
                }
                if !(16..=4096).contains(&px) {
                    return Err("px must be between 16 and 4096".into());
                }
                Ok(self.window(from, to, px))
            }
            "stats" => {
                let from = field_u64(obj, "from")?;
                let to = field_u64(obj, "to")?;
                if from >= to {
                    return Err("from must be smaller than to".into());
                }
                Ok(self.stats(from, to))
            }
            "details" => {
                let thread = obj
                    .get("thread")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing thread".to_owned())?;
                let at = field_u64(obj, "at")?;
                self.details(thread, at)
            }
            "search" => {
                let text = obj
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing text".to_owned())?;
                let after = match obj.get("after") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(value_u64(v, "after")?),
                };
                let limit = match obj.get("limit") {
                    None | Some(Value::Null) => 50,
                    Some(v) => value_u64(v, "limit")?,
                };
                Ok(self.search(text, after, limit))
            }
            "link" => {
                let time = obj.get("time");
                let host = obj.get("host_ms");
                match (time, host) {
                    (Some(t), None) => {
                        let t = value_u64(t, "time")?;
                        self.link_time(t)
                    }
                    (None, Some(h)) => {
                        let h = h
                            .as_f64()
                            .filter(|v| v.is_finite() && *v >= 0.0)
                            .ok_or_else(|| "host_ms must be a non-negative number".to_owned())?;
                        self.link_host(h)
                    }
                    _ => Err("link needs one of time or host_ms".into()),
                }
            }
            other => Err(format!("unknown get {other:?}")),
        }
    }

    fn shown(&self) -> HashMap<u32, String> {
        self.analysis.shown_names()
    }

    fn context_key(&self, shown: &HashMap<u32, String>, ctx: SpanCtx) -> String {
        match ctx {
            SpanCtx::Free => "?".to_owned(),
            SpanCtx::Isr => "ISR".to_owned(),
            SpanCtx::Thread(id) => shown
                .get(&id)
                .cloned()
                .unwrap_or_else(|| format!("0x{id:x}")),
        }
    }

    fn context_opt(&self, shown: &HashMap<u32, String>, ctx: SpanCtx) -> Option<String> {
        match ctx {
            SpanCtx::Free => None,
            SpanCtx::Isr => Some("ISR".to_owned()),
            SpanCtx::Thread(id) => Some(
                shown
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| format!("0x{id:x}")),
            ),
        }
    }

    fn lanes(&self) -> Value {
        let shown = self.shown();
        let start = self.analysis.first.unwrap_or(0);
        let end = self.analysis.last.unwrap_or(0);
        let mut threads: Vec<(String, Option<i32>, bool)> = self
            .analysis
            .threads
            .iter()
            .map(|(id, th)| {
                let name = shown
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| format!("0x{id:x}"));
                let idle =
                    self.analysis.names.get(id).is_some_and(|n| n == "idle") || name == "idle";
                (name, th.priority, idle)
            })
            .collect();
        threads.sort_by(|a, b| {
            (a.2, a.1.is_none(), a.1.unwrap_or(0), &a.0).cmp(&(
                b.2,
                b.1.is_none(),
                b.1.unwrap_or(0),
                &b.0,
            ))
        });
        let threads_json: Vec<Value> = threads
            .iter()
            .map(|(name, prio, _)| json!({"name": name, "priority": prio}))
            .collect();
        let mut contexts: BTreeSet<String> = BTreeSet::new();
        for (ctx, rows) in &self.span_rows {
            if rows.iter().any(|row| row.closed) {
                contexts.insert(self.context_key(&shown, *ctx));
            }
        }
        let mut values: BTreeSet<String> = BTreeSet::new();
        for &label in self.value_marks.keys() {
            if let Some(name) = self.analysis.label_str(label) {
                values.insert(name.to_owned());
            }
        }
        json!({
            "start": start,
            "end": end,
            "events": self.analysis.events,
            "ticks_per_sec": self.ticks,
            "gaps": self.analysis.gaps,
            "threads": threads_json,
            "contexts": contexts,
            "values": values,
        })
    }

    fn thread_tail(&self, tid: u32) -> Option<Row> {
        let end = self.analysis.last.unwrap_or(0);
        self.analysis
            .threads
            .get(&tid)
            .and_then(|th| th.raw_until(end))
            .map(|ri| row_from_raw(&ri))
    }

    fn thread_lane_query(&self, tid: u32, from: u64, to: u64, px: u64) -> Vec<Summary> {
        let raw: &[RawInterval] = self
            .analysis
            .intervals
            .get(&tid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let tail = self.thread_tail(tid);
        let row = |i: usize| row_from_raw(&raw[i]);
        let empty = BlockIndex::default();
        let index = self.thread_index.get(&tid).unwrap_or(&empty);
        index.query(raw.len(), &row, tail, from, to, px)
    }

    fn thread_row_at(&self, tid: u32, index: usize) -> Option<Row> {
        let raw: &[RawInterval] = self
            .analysis
            .intervals
            .get(&tid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if index < raw.len() {
            Some(row_from_raw(&raw[index]))
        } else {
            self.thread_tail(tid)
        }
    }

    fn thread_item(&self, tid: u32, s: &Summary, shown: &HashMap<u32, String>) -> Value {
        let mut order: Vec<(u64, usize)> = (0..7)
            .filter(|&si| s.durations[si] > 0)
            .map(|si| (s.durations[si], si))
            .collect();
        order.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let winner = order.first().map(|x| x.1).unwrap_or(6);
        let mut states: Vec<&str> = (0..7)
            .filter(|&si| s.durations[si] > 0)
            .map(state_name)
            .collect();
        states.sort_unstable();
        let best = s.best[winner];
        let row = if best == NO_INDEX {
            None
        } else {
            self.thread_row_at(tid, best as usize)
        };
        let reason = row.and_then(|r| self.analysis.reason_str(r.reason).map(str::to_owned));
        let object = row.and_then(|r| r.object);
        let event = row.and_then(|r| r.event);
        let _ = shown;
        json!({
            "start": s.start,
            "end": s.end,
            "count": s.count,
            "state": state_name(winner),
            "states": states,
            "reason": reason,
            "object": object,
            "event": event,
            "label": null,
        })
    }

    fn window(&self, from: u64, to: u64, px: u64) -> Value {
        let shown = self.shown();
        let mut threads = Map::new();
        let tids: Vec<u32> = self.analysis.threads.keys().copied().collect();
        for tid in tids {
            let name = shown
                .get(&tid)
                .cloned()
                .unwrap_or_else(|| format!("0x{tid:x}"));
            let items: Vec<Value> = self
                .thread_lane_query(tid, from, to, px)
                .iter()
                .map(|s| self.thread_item(tid, s, &shown))
                .collect();
            threads.insert(name, Value::Array(items));
        }

        let end = self.analysis.last.unwrap_or(0);
        let isr_tail = if self.analysis.isr_depth > 0 {
            Some(Row {
                start: self.analysis.isr_start,
                end,
                event: None,
                reason: 0,
                object: None,
                holder: None,
                state: Some(State::Unknown),
                label: None,
                closed: true,
            })
        } else {
            None
        };
        let isr_rows = &self.isr_rows;
        let isr_row = |i: usize| isr_rows[i];
        let isr: Vec<Value> = self
            .isr_index
            .query(isr_rows.len(), &isr_row, isr_tail, from, to, px)
            .iter()
            .map(|s| {
                json!({
                    "start": s.start,
                    "end": s.end,
                    "count": s.count,
                    "busy_ns": s.durations[state_index(State::Unknown)],
                    "state": null,
                    "states": [],
                    "reason": null,
                    "object": null,
                    "event": null,
                    "label": null,
                })
            })
            .collect();

        let mut spans = Map::new();
        let span_contexts: Vec<(SpanCtx, String)> = self
            .span_rows
            .iter()
            .filter(|(_, rows)| rows.iter().any(|row| row.closed))
            .map(|(ctx, _)| (*ctx, self.context_key(&shown, *ctx)))
            .collect();
        for (ctx, name) in span_contexts {
            let rows = &self.span_rows[&ctx];
            let row = |i: usize| rows[i];
            let empty = BlockIndex::default();
            let index = self.span_index.get(&ctx).unwrap_or(&empty);
            let items: Vec<Value> = index
                .query(rows.len(), &row, None, from, to, px)
                .iter()
                .map(|s| {
                    let best = if s.best_long == NO_INDEX {
                        None
                    } else {
                        rows.get(s.best_long as usize).copied()
                    };
                    let label = best
                        .and_then(|r| r.label)
                        .and_then(|l| self.analysis.label_str(l))
                        .map(str::to_owned);
                    let event = best.and_then(|r| r.event);
                    json!({
                        "start": s.start,
                        "end": s.end,
                        "count": s.count,
                        "state": null,
                        "states": [],
                        "reason": null,
                        "object": null,
                        "event": event,
                        "label": label,
                    })
                })
                .collect();
            spans.insert(name, Value::Array(items));
        }

        let events = self.window_marks(&self.event_marks, &self.event_index, &shown, from, to, px);
        let mut values = Map::new();
        let labels: Vec<u32> = self.value_marks.keys().copied().collect();
        for label_id in labels {
            if let Some(label) = self.analysis.label_str(label_id) {
                let rows = &self.value_marks[&label_id];
                let empty = MarkIndex::default();
                let index = self.value_index.get(&label_id).unwrap_or(&empty);
                let marks = self.window_marks(rows, index, &shown, from, to, px);
                values.insert(label.to_owned(), Value::Array(marks));
            }
        }

        let gaps = self.window_gaps(from, to, px);
        json!({
            "from": from,
            "to": to,
            "px": px,
            "threads": threads,
            "isr": isr,
            "spans": spans,
            "events": events,
            "values": values,
            "gaps": gaps,
        })
    }

    fn mark_json(
        &self,
        first: &MarkRow,
        count: u64,
        min: i32,
        max: i32,
        shown: &HashMap<u32, String>,
    ) -> Value {
        json!({
            "at": first.at,
            "count": count,
            "label": self.analysis.label_str(first.label),
            "value": first.value,
            "min": min,
            "max": max,
            "event": first.event,
            "context": self.context_opt(shown, first.context),
        })
    }

    fn window_marks(
        &self,
        rows: &[MarkRow],
        index: &MarkIndex,
        shown: &HashMap<u32, String>,
        from: u64,
        to: u64,
        px: u64,
    ) -> Vec<Value> {
        let lo = rows.partition_point(|m| m.at < from);
        let hi = rows.partition_point(|m| m.at < to);
        let width = to.saturating_sub(from);
        let pixel_of = |at: u64| ((at - from) as u128 * px as u128 / width.max(1) as u128) as u64;
        let mut out = Vec::new();
        let mut pos = lo;
        while pos < hi {
            let pixel = pixel_of(rows[pos].at);
            let end = pos + rows[pos..hi].partition_point(|m| pixel_of(m.at) <= pixel);
            let (min, max) = index.range(rows, pos, end);
            out.push(self.mark_json(&rows[pos], (end - pos) as u64, min, max, shown));
            pos = end;
        }
        out
    }

    fn window_gaps(&self, from: u64, to: u64, px: u64) -> Vec<Value> {
        let start = self.analysis.first.unwrap_or(0);
        let width = to.saturating_sub(from);
        let gap_at = |gap: &GapRecord| gap.at.unwrap_or(start);
        let lo = self.gaps.partition_point(|gap| gap_at(gap) < from);
        let hi = self.gaps.partition_point(|gap| gap_at(gap) < to);
        let pixel_of = |at: u64| ((at - from) as u128 * px as u128 / width.max(1) as u128) as u64;
        let mut out = Vec::new();
        let mut pos = lo;
        while pos < hi {
            let at = gap_at(&self.gaps[pos]);
            let pixel = pixel_of(at);
            let end =
                pos + self.gaps[pos..hi].partition_point(|gap| pixel_of(gap_at(gap)) <= pixel);
            let count = (end - pos) as u64;
            let known = self.gap_known_prefix[end].saturating_sub(self.gap_known_prefix[pos]);
            let events = (known > 0)
                .then(|| self.gap_event_prefix[end].saturating_sub(self.gap_event_prefix[pos]));
            out.push(gap_json(at, count, self.gaps[pos].reason, events));
            pos = end;
        }
        out
    }

    fn running_in_state(&self, tid: u32, from: u64, to: u64, state: State) -> u64 {
        if from >= to {
            return 0;
        }
        let raw: &[RawInterval] = self
            .analysis
            .intervals
            .get(&tid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let tail = self.thread_tail(tid);
        let row = |i: usize| row_from_raw(&raw[i]);
        let empty = BlockIndex::default();
        let index = self.thread_index.get(&tid).unwrap_or(&empty);
        index.overlap_state(raw.len(), &row, tail, from, to, state)
    }

    fn isr_overlap_in(&self, tid: u32, from: u64, to: u64) -> u64 {
        if from >= to {
            return 0;
        }
        let raw: &[RawInterval] = self
            .analysis
            .intervals
            .get(&tid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let tail = self.thread_tail(tid);
        let total = raw.len() + usize::from(tail.is_some());
        if total == 0 {
            return 0;
        }
        let row_at = |i: usize| -> Row {
            if i < raw.len() {
                row_from_raw(&raw[i])
            } else {
                tail.expect("tail")
            }
        };
        let mut lo = 0usize;
        let mut hi = total;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if row_at(mid).end <= from {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let l = lo;
        let mut lo2 = l;
        let mut hi = total;
        while lo2 < hi {
            let mid = lo2 + (hi - lo2) / 2;
            if row_at(mid).start < to {
                lo2 = mid + 1;
            } else {
                hi = mid;
            }
        }
        let r = lo2;
        if l >= r {
            return 0;
        }
        let isr_rows = &self.isr_rows;
        let isr_prefix = &self.isr_prefix;
        let isr_tail = (self.analysis.isr_depth > 0)
            .then_some((self.analysis.isr_start, self.analysis.last.unwrap_or(0)));
        let boundary = |i: usize| -> u64 {
            let row = row_at(i);
            if row.state != Some(State::Running) {
                return 0;
            }
            let a = row.start.max(from);
            let b = row.end.min(to);
            if b <= a {
                return 0;
            }
            isr_time_before(isr_rows, isr_prefix, isr_tail, b)
                .saturating_sub(isr_time_before(isr_rows, isr_prefix, isr_tail, a))
        };
        if r == l + 1 {
            return boundary(l);
        }
        let mut sum = boundary(l).saturating_add(boundary(r - 1));
        if r > l + 2 {
            let prefix = self.thread_isr_prefix.get(&tid);
            let hi = prefix.and_then(|p| p.get(r - 1)).copied().unwrap_or(0);
            let lo = prefix.and_then(|p| p.get(l + 1)).copied().unwrap_or(0);
            sum = sum.saturating_add(hi.saturating_sub(lo));
        }
        sum
    }

    fn thread_running_ns(&self, tid: u32, from: u64, to: u64) -> u64 {
        let total = self.running_in_state(tid, from, to, State::Running);
        total.saturating_sub(self.isr_overlap_in(tid, from, to))
    }

    fn isr_ns(&self, from: u64, to: u64) -> u64 {
        if from >= to {
            return 0;
        }
        let rows = &self.isr_rows;
        let row = |i: usize| rows[i];
        let end = self.analysis.last.unwrap_or(0);
        let tail = (self.analysis.isr_depth > 0).then_some(Row {
            start: self.analysis.isr_start,
            end,
            event: None,
            reason: 0,
            object: None,
            holder: None,
            state: Some(State::Unknown),
            label: None,
            closed: true,
        });
        self.isr_index
            .overlap_state(rows.len(), &row, tail, from, to, State::Unknown)
    }

    fn incomplete_counts(&self) -> BTreeMap<u32, u64> {
        let mut counts: BTreeMap<u32, u64> = self
            .analysis
            .incomplete
            .iter()
            .map(|(&k, &v)| (k, v))
            .collect();
        for stack in self.analysis.open.values() {
            for span in stack {
                *counts.entry(span.label).or_default() += 1;
            }
        }
        counts
    }

    fn stats(&self, from: u64, to: u64) -> Value {
        let shown = self.shown();
        let start = self.analysis.first.unwrap_or(0);
        let gap_at = |gap: &GapRecord| gap.at.unwrap_or(start);
        let lo = self.gaps.partition_point(|gap| gap_at(gap) < from);
        let hi = self.gaps.partition_point(|gap| gap_at(gap) < to);
        let complete = lo == hi;
        let mut threads = Map::new();
        let tids: Vec<u32> = self.analysis.threads.keys().copied().collect();
        for tid in &tids {
            let name = shown
                .get(tid)
                .cloned()
                .unwrap_or_else(|| format!("0x{tid:x}"));
            let running = self.thread_running_ns(*tid, from, to);
            let cpu = if to > from {
                running as f64 * 100.0 / (to - from) as f64
            } else {
                0.0
            };
            threads.insert(name, json!({"running_ns": running, "cpu_percent": cpu}));
        }

        let incomplete = self.incomplete_counts();
        struct LabelAgg {
            lengths: Vec<u64>,
            spans: Vec<(u64, u64, u64, u64, SpanCtx)>, // len, event, start, end, context
        }
        let mut by_label: BTreeMap<u32, LabelAgg> = BTreeMap::new();
        for (ctx, rows) in &self.span_rows {
            let mut idx = rows.partition_point(|r| r.start < from);
            while idx < rows.len() {
                let r = rows[idx];
                if r.start > to {
                    break;
                }
                if !r.closed {
                    idx += 1;
                    continue;
                }
                if r.end <= to {
                    if let Some(label) = r.label {
                        let len = r.end.saturating_sub(r.start);
                        let event = r.event.unwrap_or(0);
                        let agg = by_label.entry(label).or_insert(LabelAgg {
                            lengths: Vec::new(),
                            spans: Vec::new(),
                        });
                        agg.lengths.push(len);
                        agg.spans.push((len, event, r.start, r.end, *ctx));
                    }
                }
                idx += 1;
            }
        }
        let mut spans = Map::new();
        for (label_id, mut agg) in by_label {
            let Some(label) = self.analysis.label_str(label_id) else {
                continue;
            };
            if agg.lengths.is_empty() {
                continue;
            }
            agg.lengths.sort_unstable();
            let worst = worst_five(&mut agg.spans, |s| s.0, |s| s.1);
            let longest = &agg.spans[0];
            let context = self.context_opt(&shown, longest.4);
            spans.insert(
                label.to_owned(),
                json!({
                    "count": agg.lengths.len(),
                    "incomplete": incomplete.get(&label_id).copied().unwrap_or(0),
                    "min_ns": agg.lengths.first().copied().unwrap_or(0),
                    "p50_ns": nearest_rank(&agg.lengths, 50),
                    "p99_ns": nearest_rank(&agg.lengths, 99),
                    "max_ns": agg.lengths.last().copied().unwrap_or(0),
                    "worst": worst,
                    "worst_at": {
                        "start": longest.2,
                        "end": longest.3,
                        "context": context,
                    },
                }),
            );
        }

        let mut waits: Vec<WaitRow> = self
            .waits
            .iter()
            .copied()
            .filter(|w| from <= w.start && w.start < to)
            .collect();
        let end = self.analysis.last.unwrap_or(0);
        for (&tid, th) in &self.analysis.threads {
            if th.state == State::Blocked
                && th.start < end
                && self.analysis.reason_str(th.reason.unwrap_or(0)) == Some("mutex")
                && from <= th.start
                && th.start < to
            {
                waits.push(WaitRow {
                    thread: tid,
                    start: th.start,
                    end,
                    object: th.object,
                    event: th.event,
                });
            }
        }
        waits.sort_by(|a, b| {
            b.end
                .saturating_sub(b.start)
                .cmp(&a.end.saturating_sub(a.start))
                .then(a.start.cmp(&b.start))
        });
        let waits_json: Vec<Value> = waits
            .iter()
            .take(5)
            .map(|w| {
                let name = shown
                    .get(&w.thread)
                    .cloned()
                    .unwrap_or_else(|| format!("0x{:x}", w.thread));
                json!({
                    "thread": name,
                    "start": w.start,
                    "end": w.end,
                    "object": w.object,
                    "event": w.event,
                })
            })
            .collect();

        json!({
            "from": from,
            "to": to,
            "complete": complete,
            "isr_ns": self.isr_ns(from, to),
            "threads": threads,
            "spans": spans,
            "waits": waits_json,
        })
    }

    fn find_interval(&self, tid: u32, at: u64) -> Option<Row> {
        let raw: &[RawInterval] = self
            .analysis
            .intervals
            .get(&tid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let tail = self.thread_tail(tid);
        let total = raw.len() + usize::from(tail.is_some());
        let at_row = |i: usize| -> Row {
            if i < raw.len() {
                row_from_raw(&raw[i])
            } else {
                tail.expect("tail")
            }
        };
        let mut lo = 0usize;
        let mut hi = total;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if at_row(mid).end <= at {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo < total {
            let r = at_row(lo);
            if r.start <= at && at < r.end {
                return Some(r);
            }
        }
        None
    }

    fn details(&self, thread: &str, at: u64) -> Result<Value, String> {
        let shown = self.shown();
        let tid = shown
            .iter()
            .find(|(_, name)| name.as_str() == thread)
            .map(|(id, _)| *id)
            .ok_or_else(|| format!("unknown thread {thread:?}"))?;
        let row = self
            .find_interval(tid, at)
            .ok_or_else(|| "no interval at that time".to_owned())?;
        let mut ran: Vec<(String, u64)> = Vec::new();
        if row.state != Some(State::Running) {
            for (other_id, other_name) in &shown {
                if *other_id == tid {
                    continue;
                }
                let idle = self
                    .analysis
                    .names
                    .get(other_id)
                    .is_some_and(|n| n == "idle")
                    || other_name == "idle";
                if idle {
                    continue;
                }
                let ns = self.thread_running_ns(*other_id, row.start, row.end);
                if ns > 0 {
                    ran.push((other_name.clone(), ns));
                }
            }
            ran.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        }
        let holder = row.holder.map(|id| {
            shown
                .get(&id)
                .cloned()
                .unwrap_or_else(|| format!("0x{id:x}"))
        });
        let mut spans: Vec<(u64, u64, u64, String)> = Vec::new();
        if let Some(rows) = self.span_rows.get(&SpanCtx::Thread(tid)) {
            for r in rows {
                if r.closed && r.start <= at && at < r.end {
                    if let Some(label) = r.label.and_then(|l| self.analysis.label_str(l)) {
                        spans.push((r.start, r.end, r.event.unwrap_or(0), label.to_owned()));
                    }
                }
            }
        }
        spans.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
        let spans_json: Vec<Value> = spans
            .iter()
            .map(|(start, end, event, label)| {
                json!({"label": label, "start": start, "end": end, "event": event})
            })
            .collect();
        let ran_json: Vec<Value> = ran.iter().map(|(name, ns)| json!([name, ns])).collect();
        Ok(json!({
            "thread": thread,
            "start": row.start,
            "end": row.end,
            "state": row.state.map(|s| state_name(state_index(s))),
            "reason": self.analysis.reason_str(row.reason),
            "object": row.object,
            "event": row.event,
            "ran": ran_json,
            "holder": holder,
            "spans": spans_json,
        }))
    }

    fn search(&self, text: &str, after: Option<u64>, limit: u64) -> Value {
        if text.is_empty() {
            return json!({"threads": [], "total": 0, "hits": []});
        }
        let needle = text.to_lowercase();
        let shown = self.shown();
        let mut threads: Vec<String> = shown
            .values()
            .filter(|name| name.to_lowercase().contains(&needle))
            .cloned()
            .collect();
        threads.sort();
        threads.dedup();

        #[derive(Clone)]
        struct Hit {
            start: u64,
            event: u64,
            kind: &'static str,
            label: String,
            context: Option<String>,
            end: u64,
        }
        let mut hits: Vec<Hit> = Vec::new();
        let mut total = 0u64;
        let mut push = |start: u64,
                        end: u64,
                        event: u64,
                        kind: &'static str,
                        label: String,
                        context: Option<String>| {
            if after.is_some_and(|a| start <= a) {
                return;
            }
            total += 1;
            if hits.len() < limit as usize {
                hits.push(Hit {
                    start,
                    event,
                    kind,
                    label,
                    context,
                    end,
                });
            } else {
                // Keep the smallest hits in (start, event) order without storing everything.
                if let Some(worst) = hits
                    .iter()
                    .enumerate()
                    .max_by(|a, b| (a.1.start, a.1.event).cmp(&(b.1.start, b.1.event)))
                    .map(|(i, _)| i)
                {
                    let w = &hits[worst];
                    if (start, event) < (w.start, w.event) {
                        hits[worst] = Hit {
                            start,
                            event,
                            kind,
                            label,
                            context,
                            end,
                        };
                    }
                }
            }
        };
        for info in &self.span_info {
            if let Some(label) = self.analysis.label_str(info.label) {
                if label.to_lowercase().contains(&needle) {
                    push(
                        info.start,
                        info.end,
                        info.event,
                        "span",
                        label.to_owned(),
                        self.context_opt(&shown, info.context),
                    );
                }
            }
        }
        for label_id in self.value_marks.keys() {
            if let Some(label) = self.analysis.label_str(*label_id) {
                if label.to_lowercase().contains(&needle) {
                    for m in &self.value_marks[label_id] {
                        push(
                            m.at,
                            m.at,
                            m.event,
                            "value",
                            label.to_owned(),
                            self.context_opt(&shown, m.context),
                        );
                    }
                }
            }
        }
        for m in &self.event_marks {
            if let Some(label) = self.analysis.label_str(m.label) {
                if label.to_lowercase().contains(&needle) {
                    push(
                        m.at,
                        m.at,
                        m.event,
                        "event",
                        label.to_owned(),
                        self.context_opt(&shown, m.context),
                    );
                }
            }
        }
        hits.sort_by(|a, b| a.start.cmp(&b.start).then(a.event.cmp(&b.event)));
        if limit == 0 {
            hits.clear();
        }
        let hits_json: Vec<Value> = hits
            .iter()
            .map(|h| {
                json!({
                    "kind": h.kind,
                    "label": h.label,
                    "context": h.context,
                    "start": h.start,
                    "end": h.end,
                    "event": h.event,
                })
            })
            .collect();
        json!({"threads": threads, "total": total, "hits": hits_json})
    }

    fn clock_fit(&self) -> Result<ClockFit, String> {
        let pairs = &self.clocks;
        if pairs.is_empty() {
            return Err("no clock pair is known".into());
        }
        let nominal = 1.0e-6_f64;
        let min_b = nominal / 1.000_200;
        let max_b = nominal / 0.999_800;
        if pairs.len() == 1 {
            let (x, y) = pairs[0];
            return Ok(ClockFit {
                a: y - nominal * x as f64,
                b: nominal,
                xmin: x,
                xmax: x,
                spread_ms: 0.0,
            });
        }
        let n = pairs.len();
        let sample_idx: Vec<usize> = if n <= 256 {
            (0..n).collect()
        } else {
            let mut v: Vec<usize> = (0..256).map(|k| k * (n - 1) / 255).collect();
            v.sort_unstable();
            v.dedup();
            v
        };
        let mut slopes = Vec::new();
        for (ii, &i) in sample_idx.iter().enumerate() {
            for &j in &sample_idx[ii + 1..] {
                let (x1, y1) = pairs[i];
                let (x2, y2) = pairs[j];
                if x2 > x1 {
                    slopes.push((y2 - y1) / (x2 - x1) as f64);
                }
            }
        }
        let mut b = if slopes.is_empty() {
            nominal
        } else {
            slopes.sort_by(|a, b| a.total_cmp(b));
            slopes[slopes.len() / 2]
        };
        b = b.clamp(min_b, max_b);
        let offsets: Vec<f64> = pairs.iter().map(|&(x, y)| y - b * x as f64).collect();
        let min_offset = offsets.iter().copied().fold(f64::INFINITY, f64::min);
        // A frame is never early: the pairs with the smallest delay are the good ones.
        // Take their tolerance from the lower quarter instead of a median that a late
        // pair can inflate when there are only a few pairs.
        let mut diffs: Vec<f64> = offsets.iter().map(|r| r - min_offset).collect();
        diffs.sort_by(|a, b| a.total_cmp(b));
        let tol = (3.0 * diffs[diffs.len() / 4]).max(1.0) + 1.0e-3;
        let inliers: Vec<usize> = (0..n).filter(|&i| offsets[i] - min_offset <= tol).collect();
        let inliers = if inliers.len() >= 2 {
            inliers
        } else {
            // One trusted pair cannot measure a slope: take the clocks as equally fast.
            let best = offsets
                .iter()
                .enumerate()
                .min_by(|a, b| a.1.total_cmp(b.1))
                .map(|(i, _)| i)
                .unwrap_or(0);
            b = nominal;
            vec![best]
        };
        let m = inliers.len() as f64;
        let mean_x = inliers.iter().map(|&i| pairs[i].0 as f64).sum::<f64>() / m;
        let mean_y = inliers.iter().map(|&i| pairs[i].1).sum::<f64>() / m;
        let mut cov = 0.0;
        let mut var = 0.0;
        for &i in &inliers {
            let dx = pairs[i].0 as f64 - mean_x;
            cov += dx * (pairs[i].1 - mean_y);
            var += dx * dx;
        }
        if var > 0.0 {
            b = (cov / var).clamp(min_b, max_b);
        }
        let a = mean_y - b * mean_x;
        let mut rmin = f64::INFINITY;
        let mut rmax = f64::NEG_INFINITY;
        for &i in &inliers {
            let r = pairs[i].1 - (a + b * pairs[i].0 as f64);
            rmin = rmin.min(r);
            rmax = rmax.max(r);
        }
        let spread_ms = if rmin.is_finite() && rmax.is_finite() {
            (rmax - rmin).max(0.0)
        } else {
            0.0
        };
        let xmin = pairs.iter().map(|&(x, _)| x).min().unwrap_or(0);
        let xmax = pairs.iter().map(|&(x, _)| x).max().unwrap_or(0);
        Ok(ClockFit {
            a,
            b,
            xmin,
            xmax,
            spread_ms,
        })
    }

    fn link_time(&self, time: u64) -> Result<Value, String> {
        let fit = self.clock_fit()?;
        let start = self.analysis.first.unwrap_or(0);
        let end = self.analysis.last.unwrap_or(0);
        let host_ms = fit.a + fit.b * time as f64;
        let uncertainty = fit.uncertainty(time);
        let cut = time < start || time > end;
        let answer_time = time.clamp(start, end);
        let mut out = json!({
            "time": answer_time,
            "host_ms": host_ms,
            "uncertainty_ns": uncertainty,
        });
        if cut {
            out["outside"] = Value::Bool(true);
        }
        Ok(out)
    }

    fn link_host(&self, host_ms: f64) -> Result<Value, String> {
        let fit = self.clock_fit()?;
        let start = self.analysis.first.unwrap_or(0);
        let end = self.analysis.last.unwrap_or(0);
        let raw_ns = (host_ms - fit.a) / fit.b;
        if !raw_ns.is_finite() {
            return Err("host_ms is out of range".into());
        }
        let rounded = raw_ns.round();
        let uncertainty = fit.uncertainty(rounded.max(0.0) as u64);
        let outside = rounded < start as f64 || rounded > end as f64;
        let answer_time = if outside {
            if rounded < start as f64 {
                start
            } else {
                end
            }
        } else {
            rounded as u64
        };
        let mut out = json!({
            "time": answer_time,
            "host_ms": host_ms,
            "uncertainty_ns": uncertainty,
        });
        if outside {
            out["outside"] = Value::Bool(true);
        }
        Ok(out)
    }
}

struct ClockFit {
    a: f64,
    b: f64,
    xmin: u64,
    xmax: u64,
    spread_ms: f64,
}

impl ClockFit {
    fn uncertainty(&self, time_ns: u64) -> u64 {
        let outside = if time_ns < self.xmin {
            self.xmin - time_ns
        } else {
            time_ns.saturating_sub(self.xmax)
        };
        let value = self.spread_ms * 1.0e6 + outside as f64 * 2.0e-4;
        value.max(0.0).ceil() as u64
    }
}

fn gap_json(at: u64, count: u64, reason: GapReason, events: Option<u64>) -> Value {
    let reason = match reason {
        GapReason::Link => "link",
        GapReason::Device => "device",
    };
    json!({
        "at": at,
        "count": count,
        "reason": reason,
        "events": events,
    })
}

fn error_json(reason: &str) -> String {
    json!({"error": reason}).to_string()
}

fn value_u64(value: &Value, name: &str) -> Result<u64, String> {
    value
        .as_u64()
        .ok_or_else(|| format!("{name} must be a non-negative integer"))
}

fn field_u64(obj: &Map<String, Value>, name: &str) -> Result<u64, String> {
    let value = obj.get(name).ok_or_else(|| format!("missing {name}"))?;
    value_u64(value, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MD: &str = "\
event { stream_id = 0; name = first; id = 1; fields := struct { uint32_t x; }; };
event { stream_id = 0; name = second; id = 2; fields := struct { uint32_t x; }; };
";

    fn event(ts: u64, id: u16, x: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&ts.to_le_bytes());
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(&x.to_le_bytes());
        bytes
    }

    #[test]
    fn push_holds_back_a_gap_beyond_the_bytes_received() {
        let md = Metadata::parse(MD).expect("metadata");
        let mut bytes = event(100, 1, 7);
        bytes.extend_from_slice(&event(200, 2, 8));
        let gap = Gap {
            offset: 28,
            reason: GapReason::Device,
            events: Some(3),
        };
        let mut chunked = Viewer::new(md.clone());
        chunked.push(&bytes[..14], &[gap]).expect("push");
        let lanes: Value = serde_json::from_str(&chunked.query(r#"{"get":"lanes"}"#)).unwrap();
        assert_eq!(lanes["gaps"], 0, "the gap is not reached yet");
        chunked.push(&bytes[14..], &[]).expect("push");
        let answer = chunked.query(r#"{"get":"lanes"}"#);
        let mut one_call = Viewer::new(md);
        one_call.push(&bytes, &[gap]).expect("push");
        assert_eq!(answer, one_call.query(r#"{"get":"lanes"}"#));
        let lanes: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(lanes["gaps"], 1);
        assert_eq!(lanes["events"], 2);
    }
}
