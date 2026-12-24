//! Thread states, spans, statistics and rules (contract sections 3, 4 and 6).
//!
//! Every `event` is the number of an event in the stream, counted from 0. Times are nanoseconds of the trace clock.

use std::collections::{hash_map, BTreeMap, BTreeSet, HashMap, HashSet};

use serde::Serialize;

use crate::{DecodeError, Event, Gap, Metadata, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Running,
    Ready,
    Blocked,
    Sleeping,
    /// The idle thread while another thread runs.
    Idle,
    /// Aborted, or returned from its entry function.
    Ended,
    /// Before the first sign of the thread, and after a gap until the next one.
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Interval {
    pub start: u64,
    pub end: u64,
    pub state: State,
    /// What a blocked thread waits for: `mutex`, `semaphore`, `msgq`, `condvar`...; none if the trace does not say.
    pub reason: Option<String>,
    pub object: Option<u32>,
    /// The event that started this state; none for `Unknown`.
    pub event: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Span {
    pub label: String,
    /// Thread name, `ISR`, or none when the trace does not say (a mark with no thread on the CPU).
    pub context: Option<String>,
    pub start: u64,
    pub end: u64,
    pub event: u64,
}

/// Who wrote a mark: `QA_VALUE` or `QA_EVENT` (contract section 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkKind {
    Value,
    Event,
}

/// One `V:` or `I:` application mark with its value.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ValueMark {
    pub label: String,
    /// Thread name, `ISR`, or none when the trace does not say (after a gap).
    pub context: Option<String>,
    pub kind: MarkKind,
    pub start: u64,
    pub event: u64,
    /// `arg0` as written by the firmware, signed.
    pub value: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct States {
    /// Per thread name, without holes from the first to the last event of the trace. Intervals of no length are left
    /// out, so two waits can follow each other.
    pub threads: BTreeMap<String, Vec<Interval>>,
    /// Start and end of each interrupt; nested ones count as one.
    pub isr: Vec<(u64, u64)>,
    pub spans: Vec<Span>,
    /// `QA_VALUE` and `QA_EVENT` marks, in stream order.
    pub values: Vec<ValueMark>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ThreadTimes {
    /// Without the time spent in interrupts.
    pub running_ns: u64,
    pub ready_ns: u64,
    pub blocked_ns: u64,
    pub sleeping_ns: u64,
    pub unknown_ns: u64,
    /// `running_ns` of the trace's duration, in percent.
    pub cpu_percent: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Summary {
    pub duration_ns: u64,
    pub events: u64,
    pub gaps: u64,
    /// Events the device counted as dropped.
    pub drops: u64,
    pub isr_ns: u64,
    pub threads: BTreeMap<String, ThreadTimes>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SpanStats {
    pub count: u64,
    pub incomplete: u64,
    pub min_ns: u64,
    pub p50_ns: u64,
    pub p99_ns: u64,
    pub max_ns: u64,
    /// Start events of the five longest, longest first.
    pub worst: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BlockedReason {
    pub reason: Option<String>,
    pub object: Option<u32>,
    pub count: u64,
    pub total_ns: u64,
    pub max_ns: u64,
    /// The event that started the longest wait.
    pub max_event: u64,
    /// Who ran during the longest wait, and for how long; most first, without interrupts.
    pub ran: Vec<(String, u64)>,
    /// The thread that held the mutex when the longest wait began.
    pub holder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Blocked {
    pub thread: String,
    /// Longest total first.
    pub reasons: Vec<BlockedReason>,
}

/// One quantity in two traces, named as in a rule. `None`: not in that trace.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Change {
    pub name: String,
    pub before: Option<f64>,
    /// Where `before` comes from; none when the quantity has no single event (counts, `gaps`).
    pub before_event: Option<u64>,
    pub after: Option<f64>,
    /// Where `after` comes from.
    pub after_event: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    Undecided,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RuleResult {
    pub rule: String,
    pub verdict: Verdict,
    /// In ns, percent or a plain count; none if unknown.
    pub value: Option<f64>,
    /// The event to look at: the start of the longest span or block the value comes from.
    pub event: Option<u64>,
    /// Why it is undecided.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("bad rule {rule:?}: {reason}")]
pub struct RuleError {
    pub rule: String,
    pub reason: String,
}

/// An analysed trace.
#[derive(Debug, Clone, Default)]
pub struct Trace {
    states: States,
    summary: Summary,
    span_stats: BTreeMap<String, SpanStats>,
    /// Per label, `(length, start event)` of every complete span in stream order: the evidence behind a statistic.
    span_evidence: BTreeMap<String, Vec<(u64, u64)>>,
    /// Per shown thread name, from its closed blocked intervals.
    blocked: BTreeMap<String, Blocked>,
}

impl Trace {
    /// `gaps` in the order of their offsets into `bytes`.
    pub fn build(metadata: &Metadata, bytes: &[u8], gaps: &[Gap]) -> Result<Self, DecodeError> {
        let mut a = Analysis::default();
        let mut next = gaps.iter().peekable();
        for event in metadata.events(bytes) {
            // A bad event ends decoding (contract section 1): say so, never report half a trace as a whole one.
            let event = event?;
            while next.peek().is_some_and(|g| g.offset <= event.offset as u64) {
                a.gap(next.next().expect("peeked above"));
            }
            a.event(&event);
        }
        for gap in next {
            a.gap(gap);
        }
        Ok(a.finish())
    }

    pub fn states(&self) -> States {
        self.states.clone()
    }

    pub fn summary(&self) -> Summary {
        self.summary.clone()
    }

    /// Per label.
    pub fn spans(&self) -> BTreeMap<String, SpanStats> {
        self.span_stats.clone()
    }

    /// Reasons the thread was blocked, longest total first. A thread the trace knows that never
    /// blocked has an empty report; only a name the trace never saw gives none.
    pub fn blocked(&self, thread: &str) -> Option<Blocked> {
        self.blocked.get(thread).cloned()
    }

    /// Everything a rule can name that differs, sorted by name.
    pub fn diff(&self, after: &Trace) -> Vec<Change> {
        let mut names: BTreeSet<String> = BTreeSet::new();
        names.insert("gaps".into());
        names.insert("drops".into());
        for trace in [self, after] {
            for name in trace.summary.threads.keys() {
                names.insert(format!("thread.{name}.cpu"));
                names.insert(format!("thread.{name}.blocked.max"));
            }
            for label in trace.span_stats.keys() {
                for stat in ["min", "p50", "p99", "max", "count"] {
                    names.insert(format!("span.{label}.{stat}"));
                }
            }
        }
        names
            .into_iter()
            .filter_map(|name| {
                let (before, after) = (
                    self.value_and_event_of(&name),
                    after.value_and_event_of(&name),
                );
                let (before_value, after_value) = (before.map(|(v, _)| v), after.map(|(v, _)| v));
                (before_value != after_value).then(|| Change {
                    before_event: before.and_then(|(_, event)| event),
                    after_event: after.and_then(|(_, event)| event),
                    before: before_value,
                    after: after_value,
                    name,
                })
            })
            .collect()
    }

    /// `pass`, `fail`, or `undecided` with the reason; a bad rule is an error, not a verdict.
    pub fn check(&self, rule: &str) -> Result<RuleResult, RuleError> {
        let bad = |reason: String| RuleError {
            rule: rule.into(),
            reason,
        };
        let (name, op, number, unit) = split_rule(rule).map_err(bad)?;
        let (metric, expected) = parse_name(&name).map_err(bad)?;
        // The power of ten of the unit, applied to the number's digits, never to a float product:
        // `1.001us` is 1001 ns exactly, not 1000.9999999999999.
        let power = match (expected, unit.as_str()) {
            (Unit::Time, "ns") => 0,
            (Unit::Time, "us") => 3,
            (Unit::Time, "ms") => 6,
            (Unit::Time, "s") => 9,
            (Unit::Percent, "%") => 0,
            (Unit::Count, "") => 0,
            (Unit::Time, other) => {
                return Err(bad(format!(
                    "unit {other:?}: a time compares with ns, us, ms or s"
                )))
            }
            (Unit::Percent, other) => {
                return Err(bad(format!(
                    "unit {other:?}: a thread's cpu compares with a percentage, like 5%"
                )))
            }
            (Unit::Count, other) => {
                return Err(bad(format!("unit {other:?}: a count is a plain number")))
            }
        };
        let threshold = number.scaled(power);
        let undecided = |reason: String| RuleResult {
            rule: rule.into(),
            verdict: Verdict::Undecided,
            value: None,
            event: None,
            reason: Some(reason),
        };
        // A rule over a range that contains a gap can never pass (contract section 6); rules on the
        // gap and drop counts themselves are what a gappy trace is still allowed to say.
        if !matches!(metric, Metric::Gaps | Metric::Drops) && self.summary.gaps > 0 {
            return Ok(undecided(format!(
                "the trace holds {} gap(s): a rule over a range with a gap can never pass",
                self.summary.gaps
            )));
        }
        let (value, event) = match self.value_and_event(&metric) {
            Some(v) => v,
            None => return Ok(undecided(unknown_reason(&metric))),
        };
        let holds = match op {
            Op::Lt => value < threshold,
            Op::Le => value <= threshold,
            Op::Eq => value == threshold,
            Op::Ge => value >= threshold,
            Op::Gt => value > threshold,
        };
        Ok(RuleResult {
            rule: rule.into(),
            verdict: if holds { Verdict::Pass } else { Verdict::Fail },
            value: Some(value),
            event,
            reason: None,
        })
    }

    /// The number behind a rule name, and the event it comes from; none if this trace cannot say.
    fn value_and_event(&self, metric: &Metric) -> Option<(f64, Option<u64>)> {
        match metric {
            Metric::Gaps => Some((self.summary.gaps as f64, None)),
            Metric::Drops => Some((self.summary.drops as f64, None)),
            Metric::Span(label, stat) => {
                let stats = self.span_stats.get(label)?;
                let evidence = self.span_evidence.get(label).cloned().unwrap_or_default();
                match stat {
                    Stat::Count => Some((
                        stats.count as f64,
                        evidence.iter().map(|&(_, event)| event).min(),
                    )),
                    // A statistic over incomplete spans is no statistic at all.
                    _ if stats.count == 0 => None,
                    Stat::Min => evidence
                        .iter()
                        .min_by_key(|(length, event)| (*length, *event))
                        .map(|(length, event)| (*length as f64, Some(*event))),
                    Stat::Max => evidence
                        .iter()
                        .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
                        .map(|(length, event)| (*length as f64, Some(*event))),
                    Stat::P50 | Stat::P99 => {
                        let q = if *stat == Stat::P50 { 50 } else { 99 };
                        let mut sorted = evidence;
                        sorted.sort_unstable();
                        let rank = nearest_rank_index(sorted.len(), q);
                        sorted
                            .get(rank)
                            .map(|(length, event)| (*length as f64, Some(*event)))
                    }
                }
            }
            Metric::ThreadCpu(name) => {
                let times = self.summary.threads.get(name)?;
                let event = self.longest_state_event(name, State::Running);
                Some((times.cpu_percent, event))
            }
            Metric::ThreadBlockedMax(name) => {
                if !self.summary.threads.contains_key(name) {
                    return None;
                }
                let longest = self
                    .states
                    .threads
                    .get(name)?
                    .iter()
                    .filter(|i| i.state == State::Blocked)
                    .max_by(|a, b| {
                        a.end
                            .saturating_sub(a.start)
                            .cmp(&b.end.saturating_sub(b.start))
                            .then(a.start.cmp(&b.start))
                    });
                Some(match longest {
                    Some(i) => (i.end.saturating_sub(i.start) as f64, i.event),
                    None => (0.0, None),
                })
            }
        }
    }

    /// The event that started the longest interval of `state` of a thread.
    fn longest_state_event(&self, name: &str, state: State) -> Option<u64> {
        self.states
            .threads
            .get(name)?
            .iter()
            .filter(|i| i.state == state)
            .max_by(|a, b| {
                a.end
                    .saturating_sub(a.start)
                    .cmp(&b.end.saturating_sub(b.start))
                    .then(a.start.cmp(&b.start))
            })?
            .event
    }

    fn value_and_event_of(&self, name: &str) -> Option<(f64, Option<u64>)> {
        let (metric, _) = parse_name(name).ok()?;
        self.value_and_event(&metric)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stat {
    Min,
    P50,
    P99,
    Max,
    Count,
}

/// What a rule names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Metric {
    Span(String, Stat),
    ThreadCpu(String),
    ThreadBlockedMax(String),
    Gaps,
    Drops,
}

#[derive(Debug, Clone, Copy)]
enum Op {
    Lt,
    Le,
    Eq,
    Ge,
    Gt,
}

/// The unit a quantity of this kind compares with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    Time,
    Percent,
    Count,
}

/// The number of a rule as exact decimal digits: `digits` times ten to the minus `scale`. Kept as
/// digits and a scale so a threshold in ns is the integer the person wrote, not a float product.
#[derive(Debug, Clone, Copy)]
struct Decimal {
    digits: u128,
    scale: u32,
}

impl Decimal {
    /// Times ten to the `power` of the unit (`us` is 10^3 ns): the digits are written once as a
    /// decimal with the point moved and parsed once, which gives the nearest float to what the
    /// person wrote. Scaling by `* 10.0` and `/ 10.0` does not: `0.07` as `7 / 10 / 10` is one ulp
    /// below the nearest float to 0.07, so `<= 0.07%` would fail on a thread at exactly 0.07%.
    fn scaled(self, power: u32) -> f64 {
        let shift = power as i64 - i64::from(self.scale);
        format!("{}e{}", self.digits, shift)
            .parse()
            .unwrap_or(f64::INFINITY)
    }
}

/// `name op number unit`, as `span.frame.p99 <= 5ms`. The number is scanned as digits and dots so
/// that `nanus` is a bad number and `5us extra` a bad unit, never a silent verdict.
fn split_rule(rule: &str) -> Result<(String, Op, Decimal, String), String> {
    let at = rule
        .find(['<', '>', '='])
        .ok_or_else(|| "expected a comparison with <, <=, ==, >= or >".to_owned())?;
    let name = rule[..at].trim().to_owned();
    let rhs = rule[at..].trim_start();
    let (op, rest) = if let Some(r) = rhs.strip_prefix("<=") {
        (Op::Le, r)
    } else if let Some(r) = rhs.strip_prefix(">=") {
        (Op::Ge, r)
    } else if let Some(r) = rhs.strip_prefix("==") {
        (Op::Eq, r)
    } else if let Some(r) = rhs.strip_prefix('<') {
        (Op::Lt, r)
    } else if let Some(r) = rhs.strip_prefix('>') {
        (Op::Gt, r)
    } else {
        return Err("expected one of <, <=, ==, >= or >".to_owned());
    };
    let rest = rest.trim_start();
    let digits_end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let (number, unit) = rest.split_at(digits_end);
    if number.is_empty() {
        return Err(format!("{rule:?} compares with no number"));
    }
    let (whole, fraction) = match number.split_once('.') {
        Some((whole, fraction)) => (whole, fraction),
        None => (number, ""),
    };
    if whole.len() + fraction.len() > 30 {
        return Err(format!("{number:?} is too long a number"));
    }
    let digits: u128 = format!("{whole}{fraction}")
        .parse()
        .map_err(|_| format!("{number:?} is not a number"))?;
    Ok((
        name,
        op,
        Decimal {
            digits,
            scale: fraction.len() as u32,
        },
        unit.trim().to_owned(),
    ))
}

/// A rule name. The statistic is taken from the right, so a span label or a thread name may
/// contain dots: `span.net.rx.p99` is the p99 of the span `net.rx`, not of a span `net`.
fn parse_name(name: &str) -> Result<(Metric, Unit), String> {
    let not_a_name = || format!("{name:?} is not a quantity a rule can name");
    if let Some(rest) = name.strip_prefix("span.") {
        let (label, stat) = rest.rsplit_once('.').ok_or_else(not_a_name)?;
        if label.is_empty() {
            return Err(not_a_name());
        }
        let (stat, unit) = match stat {
            "min" => (Stat::Min, Unit::Time),
            "p50" => (Stat::P50, Unit::Time),
            "p99" => (Stat::P99, Unit::Time),
            "max" => (Stat::Max, Unit::Time),
            "count" => (Stat::Count, Unit::Count),
            other => {
                return Err(format!(
                    "unknown span statistic {other:?}, expected min, p50, p99, max or count"
                ))
            }
        };
        return Ok((Metric::Span(label.to_owned(), stat), unit));
    }
    if let Some(rest) = name.strip_prefix("thread.") {
        if let Some(thread) = rest.strip_suffix(".cpu") {
            if !thread.is_empty() {
                return Ok((Metric::ThreadCpu(thread.to_owned()), Unit::Percent));
            }
        }
        if let Some(thread) = rest.strip_suffix(".blocked.max") {
            if !thread.is_empty() {
                return Ok((Metric::ThreadBlockedMax(thread.to_owned()), Unit::Time));
            }
        }
        return Err(not_a_name());
    }
    match name {
        "gaps" => Ok((Metric::Gaps, Unit::Count)),
        "drops" => Ok((Metric::Drops, Unit::Count)),
        _ => Err(not_a_name()),
    }
}

fn unknown_reason(metric: &Metric) -> String {
    match metric {
        Metric::Span(label, _) => format!("no complete span is named {label:?}"),
        Metric::ThreadCpu(name) | Metric::ThreadBlockedMax(name) => {
            format!("no thread is named {name:?}")
        }
        Metric::Gaps | Metric::Drops => String::new(),
    }
}

// ---------------------------------------------------------------- the one pass --

/// What a thread is doing right now, with the reason a block would report.
#[derive(Debug, Default)]
pub(crate) struct Thread {
    pub(crate) state: State,
    /// Start of the current state; the interval is closed when the state changes.
    pub(crate) start: u64,
    pub(crate) event: Option<u64>,
    pub(crate) reason: Option<u32>,
    pub(crate) object: Option<u32>,
    pub(crate) priority: Option<i32>,
    /// `thread_sched_pend` since the thread was switched in.
    pend: bool,
    /// A sleep announced since the thread was switched in.
    slept: bool,
    ended: bool,
    /// For a mutex block: the thread that held it when this block began.
    pub(crate) holder: Option<u32>,
}

/// A closed interval, compact enough for ten million events: its strings are interned ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawInterval {
    pub(crate) start: u64,
    pub(crate) end: u64,
    /// The event that started the state; `u64::MAX` when there is none.
    pub(crate) event: u64,
    pub(crate) state: State,
    /// Reason id from `reasons`, 0 when it has none.
    pub(crate) reason: u32,
    /// Object address; `NO_ID` when there is none.
    pub(crate) object: u32,
    /// Holder thread id; `NO_ID` when there is none.
    pub(crate) holder: u32,
}

pub(crate) const NO_ID: u32 = u32::MAX;

impl Thread {
    /// The interval of the current state, closed at `end`, if it has a length.
    pub(crate) fn raw_until(&self, end: u64) -> Option<RawInterval> {
        (self.start < end).then(|| RawInterval {
            start: self.start,
            end,
            state: self.state,
            reason: if self.state == State::Blocked {
                self.reason.unwrap_or(0)
            } else {
                0
            },
            object: if self.state == State::Blocked {
                self.object.unwrap_or(NO_ID)
            } else {
                NO_ID
            },
            event: self.event.unwrap_or(u64::MAX),
            holder: self.holder.unwrap_or(NO_ID),
        })
    }
}

impl RawInterval {
    pub(crate) fn event(&self) -> Option<u64> {
        (self.event != u64::MAX).then_some(self.event)
    }
    pub(crate) fn object(&self) -> Option<u32> {
        (self.object != NO_ID).then_some(self.object)
    }
    pub(crate) fn holder(&self) -> Option<u32> {
        (self.holder != NO_ID).then_some(self.holder)
    }
}

/// Where a span lives: a thread, the ISR lane, or nowhere (after a gap).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SpanCtx {
    Free,
    Thread(u32),
    Isr,
}

/// A span still waiting for its `E:`.
#[derive(Debug)]
pub(crate) struct OpenSpan {
    pub(crate) label: u32,
    slot: usize,
}

/// A completed span between `B:` and `E:`; its context is a name only once the trace is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawSpan {
    pub(crate) label: u32,
    pub(crate) context: SpanCtx,
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) event: u64,
}

/// A span slot reserved at `B:` and filled with its end at `E:`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SpanSlot {
    pub(crate) span: RawSpan,
    pub(crate) closed: bool,
}

/// A `V:` or `I:` mark, with the same late context as a span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawMark {
    pub(crate) label: u32,
    pub(crate) context: SpanCtx,
    pub(crate) kind: MarkKind,
    pub(crate) start: u64,
    pub(crate) event: u64,
    pub(crate) value: i32,
}

/// Blocked intervals grouped by thread, reason and object.
type Waits = BTreeMap<(u32, u32, Option<u32>), Vec<RawInterval>>;

#[derive(Debug, Default)]
pub(crate) struct Analysis {
    pub(crate) threads: BTreeMap<u32, Thread>,
    pub(crate) intervals: BTreeMap<u32, Vec<RawInterval>>,
    /// Last name seen per thread id.
    pub(crate) names: BTreeMap<u32, String>,
    pub(crate) first: Option<u64>,
    pub(crate) last: Option<u64>,
    pub(crate) events: u64,
    pub(crate) gaps: u64,
    pub(crate) drops: u64,
    /// Thread on the CPU, if known.
    current: Option<u32>,
    pub(crate) isr_depth: u32,
    pub(crate) isr_start: u64,
    pub(crate) isr: Vec<(u64, u64)>,
    pub(crate) open: BTreeMap<SpanCtx, Vec<OpenSpan>>,
    /// One span slot per context in start order, reserved at `B:` and closed at `E:`.
    pub(crate) span_slots: BTreeMap<SpanCtx, Vec<SpanSlot>>,
    /// Slots closed since the viewer last took this list, so that it need not look through all of them.
    pub(crate) closed_slots: Vec<(SpanCtx, usize)>,
    pub(crate) values: Vec<RawMark>,
    pub(crate) labels: Vec<String>,
    label_ids: HashMap<String, u32>,
    pub(crate) reasons: Vec<String>,
    reason_ids: HashMap<String, u32>,
    pub(crate) incomplete: HashMap<u32, u64>,
    /// Which thread holds which mutex, by object address, with how deeply it has locked it.
    mutex_holders: HashMap<u32, (u32, u32)>,
    /// Per mutex, the threads blocked on it in the order they blocked; the order `k_mutex_unlock`
    /// hands it out in.
    mutex_waiters: HashMap<u32, Vec<u32>>,
    /// `(unlocking thread, mutex)` of the `k_mutex_unlock` call between its enter and exit event.
    unlocking: Option<(u32, u32)>,
    /// `(thread, mutex)` a thread was given inside another thread's `k_mutex_unlock`: the
    /// `mutex_lock_exit` that completes its own lock must not deepen the hold it was handed.
    handed_off: HashSet<(u32, u32)>,
}

fn field_u32(ev: &Event, key: &str) -> Option<u32> {
    ev.fields
        .iter()
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| match v {
            Value::Unsigned(n) => u32::try_from(*n).ok(),
            Value::Signed(n) => u32::try_from(*n).ok(),
            Value::Text(_) => None,
        })
}

fn field_str<'e>(ev: &'e Event, key: &str) -> Option<&'e str> {
    ev.fields
        .iter()
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| {
            if let Value::Text(s) = v {
                Some(*s)
            } else {
                None
            }
        })
}

/// The 32-bit pattern of a field, read as signed whichever way the metadata declared it.
/// `QA_VALUE` and `QA_EVENT` write a signed value (contract section 3) into a field Zephyr may
/// declare `uint32_t` or `int32_t`; the bits are what counts, never the sign of the declaration.
fn field_i32(ev: &Event, key: &str) -> Option<i32> {
    ev.fields
        .iter()
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| match v {
            Value::Unsigned(n) => u32::try_from(*n).ok().map(|n| n as i32),
            Value::Signed(n) => Some(*n as i32),
            Value::Text(_) => None,
        })
}

/// Why a `*_blocking` event (or `condvar_wait_enter`) blocks, and where the address of the object
/// it blocks on is. v4.5.0 does not name that field the same way everywhere, so the exceptions are
/// spelled out here and everything else is expected to carry `id`.
fn blocking(name: &str) -> Option<(&str, &'static str)> {
    if !name.ends_with("_blocking") && name != "condvar_wait_enter" {
        return None;
    }
    let head = name.split('_').next().unwrap_or(name);
    Some(if name.starts_with("mem_slab") {
        ("mem_slab", "id")
    } else if name.starts_with("mbox") {
        (head, "mbox_id")
    } else if name.starts_with("event") {
        ("event", "event_id")
    } else if name.starts_with("work_poll_submit") {
        ("work_queue", "work_q_id")
    } else if name.starts_with("work_queue") {
        ("work_queue", "queue_id")
    } else if name.starts_with("work") {
        ("work", "work_id")
    } else if name.starts_with("thread_join") {
        ("thread", "thread_id")
    } else {
        (head, "id")
    })
}

/// The zero-based nearest-rank position of percentile `q` among `len` sorted values.
pub(crate) fn nearest_rank_index(len: usize, q: u64) -> usize {
    if len == 0 {
        return 0;
    }
    let rank = (len as u64 * q).div_ceil(100);
    usize::try_from(rank.saturating_sub(1))
        .unwrap_or(0)
        .min(len - 1)
}

/// The nearest-rank percentile `q` of sorted lengths.
pub(crate) fn nearest_rank(lengths: &[u64], q: u64) -> u64 {
    if lengths.is_empty() {
        return 0;
    }
    lengths[nearest_rank_index(lengths.len(), q)]
}

/// Orders spans longest first, then by start event, and returns the start events of the worst five.
pub(crate) fn worst_five<T>(
    items: &mut [T],
    length: impl Fn(&T) -> u64,
    event: impl Fn(&T) -> u64,
) -> Vec<u64> {
    items.sort_unstable_by(|a, b| length(b).cmp(&length(a)).then(event(a).cmp(&event(b))));
    items.iter().take(5).map(event).collect()
}

/// ns of [start, end) that fall inside the (merged, sorted, non-overlapping) ISR intervals.
fn isr_overlap(isr: &[(u64, u64)], start: u64, end: u64) -> u64 {
    // Sorted by start: skip everything that ended before `start`, stop at the first one that starts
    // at or after `end`, so the scan is over the few interrupts that can overlap this interval.
    let first = isr.partition_point(|(_, i_end)| *i_end <= start);
    isr[first..]
        .iter()
        .take_while(|(i_start, _)| *i_start < end)
        .map(|(i_start, i_end)| end.min(*i_end).saturating_sub(start.max(*i_start)))
        .sum()
}

impl Analysis {
    fn intern_label(&mut self, label: &str) -> u32 {
        match self.label_ids.get(label) {
            Some(&id) => id,
            None => {
                let id = self.labels.len() as u32;
                self.labels.push(label.to_owned());
                self.label_ids.insert(label.to_owned(), id);
                id
            }
        }
    }

    fn intern_reason(&mut self, reason: &str) -> u32 {
        match self.reason_ids.get(reason) {
            Some(&id) => id,
            None => {
                let id = self.reasons.len() as u32 + 1;
                self.reasons.push(reason.to_owned());
                self.reason_ids.insert(reason.to_owned(), id);
                id
            }
        }
    }

    fn mutex_reason(&self) -> Option<u32> {
        self.reason_ids.get("mutex").copied()
    }

    pub(crate) fn reason_str(&self, id: u32) -> Option<&str> {
        if id == 0 {
            None
        } else {
            self.reasons.get((id - 1) as usize).map(String::as_str)
        }
    }

    pub(crate) fn label_str(&self, id: u32) -> Option<&str> {
        self.labels.get(id as usize).map(String::as_str)
    }

    /// The shown name of every thread id, after last names and duplicate renames.
    pub(crate) fn shown_names(&self) -> HashMap<u32, String> {
        let mut repeats: HashMap<String, usize> = HashMap::new();
        for name in self.names.values() {
            *repeats.entry(name.clone()).or_default() += 1;
        }
        self.threads
            .keys()
            .map(|id| {
                let shown = match self.names.get(id) {
                    Some(name) if repeats[name] > 1 => format!("{name}@0x{id:x}"),
                    Some(name) => name.clone(),
                    None => format!("0x{id:x}"),
                };
                (*id, shown)
            })
            .collect()
    }

    fn thread(&mut self, id: u32) -> &mut Thread {
        let start = self.first.unwrap_or(0);
        self.threads.entry(id).or_insert_with(|| Thread {
            start,
            ..Thread::default()
        })
    }

    /// Close the open interval of a thread and start `state` at `t`. Same state keeps the interval,
    /// a zero-length one is left out.
    fn set(&mut self, id: u32, state: State, t: u64, event: Option<u64>) {
        let Some(before) = self.threads.get(&id) else {
            return;
        };
        let mutex = self.mutex_reason();
        // The mutex this thread waits for, once its `*_blocking` event has named it.
        let waiting = |th: &Thread| {
            (th.reason.is_some() && th.reason == mutex)
                .then_some(th.object)
                .flatten()
        };
        // Who holds the mutex this thread is about to block on, captured when the block starts.
        let holder = if state == State::Blocked {
            waiting(before)
                .and_then(|object| self.mutex_holders.get(&object).map(|(owner, _)| *owner))
        } else {
            None
        };
        let left = (before.state == State::Blocked)
            .then(|| waiting(before))
            .flatten();
        let enters = (state == State::Blocked).then(|| waiting(before)).flatten();
        let Some(th) = self.threads.get_mut(&id) else {
            return;
        };
        if th.state == state {
            return;
        }
        let pending = th.raw_until(t);
        th.state = state;
        th.start = t;
        th.event = event;
        th.holder = holder;
        if state != State::Blocked {
            th.reason = None;
            th.object = None;
        }
        if let Some(interval) = pending {
            self.intervals.entry(id).or_default().push(interval);
        }
        // A thread waits for a mutex from the moment it is blocked on it until it stops being blocked.
        if let Some(object) = left {
            self.set_waiting(id, object, false);
        }
        if let Some(object) = enters {
            self.set_waiting(id, object, true);
        }
    }

    /// Add or remove `waiter` from the threads waiting for `object`, in the order they blocked.
    fn set_waiting(&mut self, waiter: u32, object: u32, waits: bool) {
        match self.mutex_waiters.entry(object) {
            hash_map::Entry::Occupied(mut entry) => {
                entry.get_mut().retain(|other| *other != waiter);
                if waits {
                    entry.get_mut().push(waiter);
                } else if entry.get().is_empty() {
                    entry.remove();
                }
            }
            hash_map::Entry::Vacant(entry) => {
                if waits {
                    entry.insert(vec![waiter]);
                }
            }
        }
    }

    /// `waiter` owns `object` from now on: the `mutex_lock_exit` that completes its own lock does
    /// not deepen the hold it was given. It stops waiting when it stops being blocked.
    fn hand_mutex_to(&mut self, waiter: u32, object: u32) {
        self.mutex_holders.insert(object, (waiter, 1));
        self.handed_off.insert((waiter, object));
    }

    /// `k_mutex_unlock` names the new owner and readies it before its own exit event. When that
    /// thread is not of a higher priority it does not preempt the unlocking thread, so the
    /// `mutex_unlock_exit` that follows arrives while the mutex is still recorded as the old
    /// owner's and would forget the handoff: record it at the `thread_sched_ready` inside the call.
    fn hand_off_mutex(&mut self, waiter: u32) {
        if self.isr_depth > 0 {
            // A ready from an interrupt is not the unlocking thread handing its mutex over.
            return;
        }
        let Some((owner, object)) = self.unlocking else {
            return;
        };
        if owner == waiter {
            return;
        }
        let mutex = self.mutex_reason();
        let waiting = self.threads.get(&waiter).is_some_and(|th| {
            th.state == State::Blocked
                && th.reason.is_some()
                && th.reason == mutex
                && th.object == Some(object)
        });
        // Only the last unlock lets go of the mutex, and so hands it to a waiter.
        let holds = self
            .mutex_holders
            .get(&object)
            .is_some_and(|(held, depth)| *held == owner && *depth == 1);
        if waiting && holds {
            self.hand_mutex_to(waiter, object);
        }
    }

    /// Nothing continues across a gap: every state, the ISR lane, open spans and the reasons
    /// collected so far end here; what follows starts unknown.
    pub(crate) fn gap(&mut self, gap: &Gap) {
        self.gaps += 1;
        self.drops += u64::from(gap.events.unwrap_or(0));
        // Who held what before the gap is not known after it.
        self.mutex_holders.clear();
        self.mutex_waiters.clear();
        self.unlocking = None;
        self.handed_off.clear();
        let Some(t) = self.last else { return };
        self.current = None;
        if self.isr_depth > 0 {
            self.isr.push((self.isr_start, t));
            self.isr_depth = 0;
        }
        for id in self.threads.keys().copied().collect::<Vec<u32>>() {
            self.set(id, State::Unknown, t, None);
        }
        for th in self.threads.values_mut() {
            th.pend = false;
            th.slept = false;
            th.ended = false;
        }
        for (_, stack) in std::mem::take(&mut self.open) {
            for span in stack {
                *self.incomplete.entry(span.label).or_default() += 1;
            }
        }
    }

    pub(crate) fn event(&mut self, ev: &Event) {
        let t = ev.timestamp_ns;
        self.first.get_or_insert(t);
        self.last = Some(t);
        let n = self.events;
        self.events += 1;

        let tid = field_u32(ev, "thread_id");
        if let Some(id) = tid {
            self.thread(id);
        }
        if let (Some(id), Some(name)) = (tid, field_str(ev, "name").filter(|s| !s.is_empty())) {
            self.names.insert(id, name.to_owned());
        }

        match ev.name {
            "thread_switched_in" => {
                if let Some(id) = tid {
                    if !self.threads[&id].ended {
                        self.set(id, State::Running, t, Some(n));
                        if let Some(th) = self.threads.get_mut(&id) {
                            th.pend = false;
                            th.slept = false;
                        }
                        self.current = Some(id);
                    }
                }
            }
            "thread_switched_out" => {
                if let Some(id) = tid {
                    if self.current == Some(id) {
                        self.current = None;
                    }
                    if self.threads[&id].state == State::Running {
                        let idle = self.names.get(&id).is_some_and(|n| n == "idle");
                        let th = &self.threads[&id];
                        let state = if idle {
                            State::Idle
                        } else if th.slept {
                            State::Sleeping
                        } else if th.pend {
                            State::Blocked
                        } else {
                            State::Ready
                        };
                        self.set(id, state, t, Some(n));
                        if let Some(th) = self.threads.get_mut(&id) {
                            th.pend = false;
                            th.slept = false;
                        }
                    }
                }
            }
            "thread_sched_ready" | "thread_ready" => {
                if let Some(id) = tid {
                    if self.threads[&id].state != State::Ended {
                        let from = matches!(
                            self.threads[&id].state,
                            State::Blocked | State::Sleeping | State::Unknown
                        );
                        if from {
                            self.hand_off_mutex(id);
                            self.set(id, State::Ready, t, Some(n));
                        }
                    }
                }
            }
            "thread_sched_pend" | "thread_pending" => {
                if let Some(id) = tid {
                    if self.threads[&id].state == State::Running {
                        if let Some(th) = self.threads.get_mut(&id) {
                            th.pend = true;
                        }
                    }
                }
            }
            "thread_abort" | "thread_sched_abort" => {
                if let Some(id) = tid {
                    if !self.threads[&id].ended {
                        self.set(id, State::Ended, t, Some(n));
                        if let Some(th) = self.threads.get_mut(&id) {
                            th.ended = true;
                            th.pend = false;
                            th.slept = false;
                        }
                        if self.current == Some(id) {
                            self.current = None;
                        }
                    }
                }
            }
            "thread_create" => {
                if let Some(id) = tid {
                    if self.threads[&id].ended {
                        self.set(id, State::Unknown, t, None);
                        if let Some(th) = self.threads.get_mut(&id) {
                            th.ended = false;
                        }
                    }
                }
            }
            "thread_sleep_ticks_enter"
            | "k_sleep_enter"
            | "thread_msleep_enter"
            | "thread_usleep_enter" => {
                let running = self.current.filter(|id| {
                    self.threads
                        .get(id)
                        .is_some_and(|th| th.state == State::Running)
                });
                if let Some(id) = running {
                    if let Some(th) = self.threads.get_mut(&id) {
                        th.slept = true;
                    }
                }
            }
            "k_sleep_exit"
            | "thread_sleep_ticks_exit"
            | "thread_msleep_exit"
            | "thread_usleep_exit"
            | "thread_yield" => {
                // The sleep came back without leaving the CPU, or the thread yielded instead of
                // sleeping: a later switch-out is a preemption, so it is `ready`, not `sleeping`.
                let running = self.current.filter(|id| {
                    self.threads
                        .get(id)
                        .is_some_and(|th| th.state == State::Running)
                });
                if let Some(id) = running {
                    if let Some(th) = self.threads.get_mut(&id) {
                        th.slept = false;
                    }
                }
            }
            "isr_enter" => {
                self.isr_depth += 1;
                if self.isr_depth == 1 {
                    self.isr_start = t;
                }
            }
            "isr_exit" | "isr_exit_to_scheduler" => {
                if self.isr_depth > 0 {
                    self.isr_depth -= 1;
                    if self.isr_depth == 0 {
                        self.isr.push((self.isr_start, t));
                    }
                }
            }
            "thread_priority_set" => {
                if let (Some(id), Some(prio)) = (
                    tid,
                    field_i32(ev, "prio").or_else(|| field_i32(ev, "priority")),
                ) {
                    if let Some(th) = self.threads.get_mut(&id) {
                        th.priority = Some(prio);
                    }
                }
            }
            "named_event" => self.mark(ev, n, t),
            "mutex_lock_exit" => {
                // A successful lock gives the mutex to the thread that was running: the same thread
                // locking again only deepens its hold, another thread takes the mutex over. A thread
                // that was already handed the mutex inside `k_mutex_unlock` only reports here that
                // its own `k_mutex_lock` returned, which neither deepens nor takes anything.
                if let (Some(object), Some(thread), Some(0)) =
                    (field_u32(ev, "id"), self.current, field_i32(ev, "ret"))
                {
                    if self.handed_off.remove(&(thread, object)) {
                        // Handed the mutex already: this only says its own lock call returned.
                    } else {
                        match self.mutex_holders.get_mut(&object) {
                            Some((owner, depth)) if *owner == thread => *depth += 1,
                            _ => {
                                self.mutex_holders.insert(object, (thread, 1));
                            }
                        }
                    }
                }
            }
            "mutex_unlock_enter" => {
                // The only window in which `k_mutex_unlock` hands its mutex to a waiter.
                self.unlocking = match (field_u32(ev, "id"), self.current) {
                    (Some(object), Some(thread)) => self
                        .mutex_holders
                        .get(&object)
                        .filter(|(owner, _)| *owner == thread)
                        .map(|_| (thread, object)),
                    _ => None,
                };
            }
            "mutex_unlock_exit" => {
                // Only the owner releases a mutex. `k_mutex_unlock` reschedules before it returns,
                // so the thread running at this event can be the waiter that has just been given
                // the mutex, and a thread that locked recursively still holds it below depth 0.
                if let (Some(object), Some(thread), Some(0)) =
                    (field_u32(ev, "id"), self.current, field_i32(ev, "ret"))
                {
                    let in_unlock = self
                        .unlocking
                        .take()
                        .is_some_and(|(owner, obj)| owner == thread && obj == object);
                    // The first thread still blocked at this moment is the one the unlock gave the
                    // mutex to, even when it has not been readied, run or reported yet.
                    let waiter = in_unlock
                        .then(|| {
                            self.mutex_waiters
                                .get(&object)
                                .and_then(|waiting| waiting.first().copied())
                        })
                        .flatten();
                    if let hash_map::Entry::Occupied(mut entry) = self.mutex_holders.entry(object) {
                        if entry.get().0 == thread {
                            let depth = {
                                let held = entry.get_mut();
                                held.1 = held.1.saturating_sub(1);
                                held.1
                            };
                            if depth == 0 {
                                match waiter {
                                    Some(waiter) => {
                                        entry.insert((waiter, 1));
                                        self.handed_off.insert((waiter, object));
                                        self.set_waiting(waiter, object, false);
                                    }
                                    None => {
                                        entry.remove();
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {
                // The reason of a block is the last `*_blocking` or `condvar_wait_enter` of the
                // running thread since it was switched in; `set` clears it on the next state.
                if let Some((reason, field)) = blocking(ev.name) {
                    let running = self.current.filter(|id| {
                        self.threads
                            .get(id)
                            .is_some_and(|th| th.state == State::Running)
                    });
                    if let Some(id) = running {
                        let rid = self.intern_reason(reason);
                        if let Some(th) = self.threads.get_mut(&id) {
                            th.reason = Some(rid);
                            th.object = field_u32(ev, field);
                        }
                    }
                }
            }
        }
    }

    fn mark(&mut self, ev: &Event, n: u64, t: u64) {
        let Some(full) = field_str(ev, "name") else {
            return;
        };
        let Some((kind, label)) = full.split_once(':') else {
            return;
        };
        let ctx = if self.isr_depth > 0 {
            SpanCtx::Isr
        } else {
            match self.current.filter(|id| {
                self.threads
                    .get(id)
                    .is_some_and(|th| th.state == State::Running)
            }) {
                Some(id) => SpanCtx::Thread(id),
                None => SpanCtx::Free,
            }
        };
        // The context stays a thread id until the end: a thread is shown under the name it ends up
        // with, which a mark written before a `thread_name_set` must not pre-empt.
        match kind {
            "B" => {
                let label = self.intern_label(label);
                let slots = self.span_slots.entry(ctx).or_default();
                let slot = slots.len();
                slots.push(SpanSlot {
                    span: RawSpan {
                        label,
                        context: ctx,
                        start: t,
                        end: t,
                        event: n,
                    },
                    closed: false,
                });
                self.open
                    .entry(ctx)
                    .or_default()
                    .push(OpenSpan { label, slot });
            }
            "E" => {
                match self.open.get_mut(&ctx).and_then(Vec::pop) {
                    Some(s) => {
                        if let Some(slot) = self
                            .span_slots
                            .get_mut(&ctx)
                            .and_then(|slots| slots.get_mut(s.slot))
                        {
                            slot.span.end = t;
                            slot.closed = true;
                            self.closed_slots.push((ctx, s.slot));
                        }
                    }
                    // An `E:` without a `B:` is incomplete and never enters the statistics.
                    None => {
                        let label = self.intern_label(label);
                        *self.incomplete.entry(label).or_default() += 1;
                    }
                }
            }
            "V" | "I" => {
                let label = self.intern_label(label);
                self.values.push(RawMark {
                    label,
                    context: ctx,
                    kind: if kind == "V" {
                        MarkKind::Value
                    } else {
                        MarkKind::Event
                    },
                    start: t,
                    event: n,
                    value: field_i32(ev, "arg0").unwrap_or(0),
                });
            }
            _ => {}
        }
    }

    fn finish(mut self) -> Trace {
        let end = self.last.unwrap_or(0);
        if self.isr_depth > 0 {
            self.isr.push((self.isr_start, end));
            self.isr_depth = 0;
        }
        // A span still open at the end of the trace never enters the statistics.
        for stack in self.open.values() {
            for span in stack.iter() {
                *self.incomplete.entry(span.label).or_default() += 1;
            }
        }
        // Close every open interval at the end of the trace.
        for id in self.threads.keys().copied().collect::<Vec<u32>>() {
            let pending = self.threads.get(&id).and_then(|th| th.raw_until(end));
            if let Some(interval) = pending {
                self.intervals.entry(id).or_default().push(interval);
            }
        }

        // A thread is shown under its last name; two threads with the same last name are shown as `name@0x<id>`.
        let shown_map = self.shown_names();
        let shown_id = |id: u32| {
            shown_map
                .get(&id)
                .cloned()
                .unwrap_or_else(|| format!("0x{id:x}"))
        };
        let context = |ctx| match ctx {
            SpanCtx::Isr => Some("ISR".to_owned()),
            SpanCtx::Thread(id) => Some(shown_id(id)),
            // After a gap the trace does not say who wrote the mark: say so instead of guessing.
            SpanCtx::Free => None,
        };
        let mut threads: BTreeMap<String, Vec<Interval>> = BTreeMap::new();
        for id in self.threads.keys() {
            let intervals = self.intervals.get(id).cloned().unwrap_or_default();
            threads
                .entry(shown_id(*id))
                .or_default()
                .extend(intervals.into_iter().map(|ri| Interval {
                    start: ri.start,
                    end: ri.end,
                    state: ri.state,
                    reason: self.reason_str(ri.reason).map(str::to_owned),
                    object: ri.object(),
                    event: ri.event(),
                }));
        }

        let duration_ns = end.saturating_sub(self.first.unwrap_or(0));
        let isr_ns = isr_overlap(&self.isr, self.first.unwrap_or(0), end);
        let mut times = BTreeMap::new();
        for (name, intervals) in &threads {
            let mut t = ThreadTimes::default();
            for i in intervals {
                let span = i.end.saturating_sub(i.start);
                match i.state {
                    State::Running => t.running_ns += span - isr_overlap(&self.isr, i.start, i.end),
                    State::Ready => t.ready_ns += span,
                    State::Blocked => t.blocked_ns += span,
                    State::Sleeping => t.sleeping_ns += span,
                    State::Unknown => t.unknown_ns += span,
                    State::Idle | State::Ended => {}
                }
            }
            t.cpu_percent = if duration_ns > 0 {
                t.running_ns as f64 * 100.0 / duration_ns as f64
            } else {
                0.0
            };
            times.insert(name.clone(), t);
        }
        let summary = Summary {
            duration_ns,
            events: self.events,
            gaps: self.gaps,
            drops: self.drops,
            isr_ns,
            threads: times,
        };

        let labels = self.labels.clone();
        // Complete spans by label, and the incomplete counts of the whole trace.
        type SpanLabelAgg = (Vec<u64>, Vec<(u64, u64)>);
        let mut by_label: HashMap<u32, SpanLabelAgg> = HashMap::new();
        for slots in self.span_slots.values() {
            for slot in slots.iter().filter(|slot| slot.closed) {
                let span = &slot.span;
                let length = span.end.saturating_sub(span.start);
                let agg = by_label.entry(span.label).or_default();
                agg.0.push(length);
                agg.1.push((length, span.event));
            }
        }
        let mut label_ids: HashSet<u32> = by_label.keys().copied().collect();
        label_ids.extend(self.incomplete.keys().copied());
        let mut span_stats: BTreeMap<String, SpanStats> = BTreeMap::new();
        let mut span_evidence: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
        for label_id in label_ids {
            let label = labels[label_id as usize].clone();
            let (mut lengths, worst) = by_label.remove(&label_id).unwrap_or_default();
            lengths.sort_unstable();
            let mut ordered = worst.clone();
            let worst_events = worst_five(&mut ordered, |x| x.0, |x| x.1);
            span_stats.insert(
                label.clone(),
                SpanStats {
                    count: lengths.len() as u64,
                    incomplete: self.incomplete.get(&label_id).copied().unwrap_or(0),
                    min_ns: lengths.first().copied().unwrap_or(0),
                    p50_ns: nearest_rank(&lengths, 50),
                    p99_ns: nearest_rank(&lengths, 99),
                    max_ns: lengths.last().copied().unwrap_or(0),
                    worst: worst_events,
                },
            );
            span_evidence.insert(label, worst);
        }

        // Blocked report: per thread, the reasons grouped by (reason, object); the longest wait of
        // each group says who ran meanwhile and who held the mutex when it began.
        let mut waits: Waits = BTreeMap::new();
        for (thread, intervals) in &self.intervals {
            for interval in intervals.iter().filter(|i| i.state == State::Blocked) {
                waits
                    .entry((*thread, interval.reason, interval.object()))
                    .or_default()
                    .push(*interval);
            }
        }
        // Every thread the trace knows gets a report, even one that never blocked: the caller can
        // tell that from a name the trace has never seen, which has no report at all.
        let mut blocked: BTreeMap<String, Blocked> = threads
            .keys()
            .map(|name| {
                (
                    name.clone(),
                    Blocked {
                        thread: name.clone(),
                        reasons: Vec::new(),
                    },
                )
            })
            .collect();
        for ((thread, reason_id, object), waits) in waits {
            let count = waits.len() as u64;
            let total_ns: u64 = waits.iter().map(|w| w.end.saturating_sub(w.start)).sum();
            let longest = waits
                .iter()
                .max_by(|a, b| {
                    a.end
                        .saturating_sub(a.start)
                        .cmp(&b.end.saturating_sub(b.start))
                        .then(a.start.cmp(&b.start))
                })
                .expect("a group holds its first wait");
            let mut ran: Vec<(String, u64)> = self
                .intervals
                .iter()
                .filter(|(other, _)| **other != thread)
                .map(|(other, intervals)| {
                    let ns = intervals
                        .iter()
                        .filter(|i| i.state == State::Running)
                        .map(|i| {
                            let (from, to) = (i.start.max(longest.start), i.end.min(longest.end));
                            if to <= from {
                                0
                            } else {
                                (to - from) - isr_overlap(&self.isr, from, to)
                            }
                        })
                        .sum();
                    (shown_id(*other), ns)
                })
                .filter(|(_, ns)| *ns > 0)
                .collect();
            ran.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            let name = shown_id(thread);
            blocked
                .entry(name.clone())
                .or_insert_with(|| Blocked {
                    thread: name,
                    reasons: Vec::new(),
                })
                .reasons
                .push(BlockedReason {
                    reason: self.reason_str(reason_id).map(str::to_owned),
                    object,
                    count,
                    total_ns,
                    max_ns: longest.end.saturating_sub(longest.start),
                    max_event: longest.event().unwrap_or(0),
                    ran,
                    holder: longest.holder().map(shown_id),
                });
        }
        for report in blocked.values_mut() {
            report.reasons.sort_by(|a, b| {
                b.total_ns
                    .cmp(&a.total_ns)
                    .then_with(|| a.reason.cmp(&b.reason))
                    .then_with(|| a.object.cmp(&b.object))
            });
        }

        Trace {
            states: States {
                threads,
                isr: self.isr,
                // A mark is shown under the name its thread ends up with, the same rule as the
                // intervals; a mark the trace cannot place in any thread has no context.
                spans: self
                    .span_slots
                    .values()
                    .flat_map(|slots| slots.iter().filter(|slot| slot.closed))
                    .map(|slot| {
                        let s = &slot.span;
                        Span {
                            label: labels[s.label as usize].clone(),
                            context: context(s.context),
                            start: s.start,
                            end: s.end,
                            event: s.event,
                        }
                    })
                    .collect(),
                values: self
                    .values
                    .iter()
                    .map(|m| ValueMark {
                        label: labels[m.label as usize].clone(),
                        context: context(m.context),
                        kind: m.kind,
                        start: m.start,
                        event: m.event,
                        value: m.value,
                    })
                    .collect(),
            },
            summary,
            span_stats,
            span_evidence,
            blocked,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GapReason;

    const ON: u16 = 1;
    const OFF: u16 = 2;
    const READY: u16 = 3;
    const PEND: u16 = 4;
    const NAMED: u16 = 5;
    const ISR_ENTER: u16 = 6;
    const ISR_EXIT: u16 = 7;
    const MEM_SLAB: u16 = 8;
    const EVENT_WAIT: u16 = 9;
    const MBOX: u16 = 10;
    const WORK_FLUSH: u16 = 11;
    const MSLEEP_ENTER: u16 = 12;
    const MSLEEP_EXIT: u16 = 13;
    const YIELD: u16 = 14;
    const NAME_SET: u16 = 15;
    const NAMED_SIGNED: u16 = 16;
    const LOCK_BLOCKING: u16 = 17;
    const LOCK_EXIT: u16 = 18;
    const UNLOCK_EXIT: u16 = 19;
    const UNLOCK_ENTER: u16 = 20;

    /// v4.5.0 shaped: `u64 ns, u16 id`, then the fields. Names and fields follow the real metadata.
    const MD: &str = "\
event { name = thread_switched_in; id = 1; fields := struct { uint32_t thread_id; ctf_bounded_string_t name[20]; }; };
event { name = thread_switched_out; id = 2; fields := struct { uint32_t thread_id; ctf_bounded_string_t name[20]; }; };
event { name = thread_sched_ready; id = 3; fields := struct { uint32_t thread_id; }; };
event { name = thread_sched_pend; id = 4; fields := struct { uint32_t thread_id; }; };
event { name = named_event; id = 5; fields := struct { ctf_bounded_string_t name[20]; uint32_t arg0; uint32_t arg1; }; };
event { name = isr_enter; id = 6; };
event { name = isr_exit; id = 7; };
event { name = mem_slab_alloc_blocking; id = 8; fields := struct { uint32_t id; uint32_t timeout; }; };
event { name = event_wait_blocking; id = 9; fields := struct { uint32_t event_id; uint32_t events; uint32_t timeout; }; };
event { name = mbox_get_blocking; id = 10; fields := struct { uint32_t mbox_id; uint32_t timeout; }; };
event { name = work_flush_blocking; id = 11; fields := struct { uint32_t work_id; uint32_t timeout; }; };
event { name = thread_msleep_enter; id = 12; fields := struct { uint32_t ms; }; };
event { name = thread_msleep_exit; id = 13; fields := struct { uint32_t ms; uint32_t ret; }; };
event { name = thread_yield; id = 14; };
event { name = thread_name_set; id = 15; fields := struct { uint32_t thread_id; ctf_bounded_string_t name[20]; }; };
event { name = named_event; id = 16; fields := struct { ctf_bounded_string_t name[20]; int32_t arg0; uint32_t arg1; }; };
event { name = mutex_lock_blocking; id = 17; fields := struct { uint32_t id; uint32_t timeout; }; };
event { name = mutex_lock_exit; id = 18; fields := struct { uint32_t id; uint32_t timeout; int32_t ret; }; };
event { name = mutex_unlock_exit; id = 19; fields := struct { uint32_t id; int32_t ret; }; };
event { name = mutex_unlock_enter; id = 20; fields := struct { uint32_t id; }; };
";

    fn metadata() -> Metadata {
        Metadata::parse(MD).expect("test metadata")
    }

    /// Writes a trace by hand; times in microseconds, event numbers counted from 0.
    #[derive(Default)]
    struct Story {
        bytes: Vec<u8>,
        gaps: Vec<Gap>,
        count: u64,
    }

    impl Story {
        fn push(&mut self, us: u64, id: u16, fields: &[u8]) -> u64 {
            self.push_ns(us * 1000, id, fields)
        }

        /// The same event with its time in nanoseconds, for a length no whole microsecond gives.
        fn push_ns(&mut self, ns: u64, id: u16, fields: &[u8]) -> u64 {
            self.bytes.extend_from_slice(&ns.to_le_bytes());
            self.bytes.extend_from_slice(&id.to_le_bytes());
            self.bytes.extend_from_slice(fields);
            self.count += 1;
            self.count - 1
        }

        fn u32s(v: &[u32]) -> Vec<u8> {
            v.iter().flat_map(|n| n.to_le_bytes()).collect()
        }

        fn text(s: &str) -> Vec<u8> {
            let mut t = vec![0u8; 20];
            t[..s.len()].copy_from_slice(s.as_bytes());
            t
        }

        fn thread(&mut self, us: u64, id: u16, tid: u32, name: &str) -> u64 {
            let fields = [&Self::u32s(&[tid])[..], &Self::text(name)].concat();
            self.push(us, id, &fields)
        }

        fn on(&mut self, us: u64, tid: u32, name: &str) -> u64 {
            self.thread(us, ON, tid, name)
        }

        fn off(&mut self, us: u64, tid: u32, name: &str) -> u64 {
            self.thread(us, OFF, tid, name)
        }

        /// The same switch with its time in an exact nanosecond.
        fn on_ns(&mut self, ns: u64, tid: u32, name: &str) -> u64 {
            self.thread_ns(ns, ON, tid, name)
        }

        fn off_ns(&mut self, ns: u64, tid: u32, name: &str) -> u64 {
            self.thread_ns(ns, OFF, tid, name)
        }

        fn thread_ns(&mut self, ns: u64, id: u16, tid: u32, name: &str) -> u64 {
            let fields = [&Self::u32s(&[tid])[..], &Self::text(name)].concat();
            self.push_ns(ns, id, &fields)
        }

        fn ready(&mut self, us: u64, tid: u32) -> u64 {
            self.push(us, READY, &Self::u32s(&[tid]))
        }

        fn pend(&mut self, us: u64, tid: u32) -> u64 {
            self.push(us, PEND, &Self::u32s(&[tid]))
        }

        fn named(&mut self, us: u64, name: &str, arg0: u32) -> u64 {
            self.push_named(us, NAMED, name, arg0)
        }

        /// A `named_event` at an exact nanosecond time.
        fn named_ns(&mut self, ns: u64, name: &str, arg0: u32) -> u64 {
            let fields = [&Self::text(name)[..], &Self::u32s(&[arg0, 0])].concat();
            self.push_ns(ns, NAMED, &fields)
        }

        /// The same `named_event` with an `int32_t arg0`, as other Zephyr builds declare it.
        fn named_signed(&mut self, us: u64, name: &str, arg0: u32) -> u64 {
            self.push_named(us, NAMED_SIGNED, name, arg0)
        }

        fn push_named(&mut self, us: u64, id: u16, name: &str, arg0: u32) -> u64 {
            let fields = [&Self::text(name)[..], &Self::u32s(&[arg0, 0])].concat();
            self.push(us, id, &fields)
        }

        fn gap(&mut self) {
            self.gaps.push(Gap {
                offset: self.bytes.len() as u64,
                reason: GapReason::Link,
                events: None,
            });
        }

        fn trace(&self) -> Result<Trace, DecodeError> {
            Trace::build(&metadata(), &self.bytes, &self.gaps)
        }

        fn states(&self) -> States {
            self.trace().expect("trace").states()
        }
    }

    fn times(states: &States, name: &str) -> Vec<(u64, u64, State)> {
        states
            .threads
            .get(name)
            .map(|v| v.iter().map(|i| (i.start, i.end, i.state)).collect())
            .unwrap_or_default()
    }

    #[test]
    fn marks_keep_their_kind_value_and_context() {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        let value = s.named(1, "V:level", (-5i32) as u32);
        let signed = s.named_signed(1, "I:again", (-9i32) as u32);
        s.push(2, ISR_ENTER, &[]);
        let event = s.named(3, "I:hit", 7);
        s.push(4, ISR_EXIT, &[]);
        s.off(5, 0x10, "a");
        s.gap();
        let after = s.named(6, "V:lost", 1);
        let states = s.states();
        let got: Vec<(&str, MarkKind, Option<&str>, u64, i32)> = states
            .values
            .iter()
            .map(|m| {
                (
                    m.label.as_str(),
                    m.kind,
                    m.context.as_deref(),
                    m.event,
                    m.value,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("level", MarkKind::Value, Some("a"), value, -5),
                ("again", MarkKind::Event, Some("a"), signed, -9),
                ("hit", MarkKind::Event, Some("ISR"), event, 7),
                ("lost", MarkKind::Value, None, after, 1),
            ]
        );
        assert_eq!(states.values[0].start, 1_000);
    }

    #[test]
    fn a_span_is_shown_under_the_name_its_thread_ends_with() {
        let mut s = Story::default();
        s.on(0, 0x2000, "worker_thread");
        let start = s.named(1, "B:job", 0);
        s.thread(2, NAME_SET, 0x2000, "worker");
        s.named(3, "E:job", 0);
        let states = s.states();
        assert_eq!(times(&states, "worker"), [(0, 3_000, State::Running)]);
        assert_eq!(states.spans.len(), 1);
        assert_eq!(
            (
                states.spans[0].label.as_str(),
                states.spans[0].context.as_deref(),
                states.spans[0].event
            ),
            ("job", Some("worker"), start)
        );
    }

    #[test]
    fn two_threads_of_the_same_name_keep_their_marks_apart() {
        let mut s = Story::default();
        for (us, tid) in [(0u64, 0x2000u32), (2, 0x3000)] {
            s.on(us, tid, "pool");
            s.named(us + 1, "B:job", 0);
            s.named(us + 1, "V:seen", 1);
            s.named(us + 1, "E:job", 0);
            s.off(us + 2, tid, "pool");
        }
        let states = s.states();
        let got: Vec<(&str, Option<&str>)> = states
            .spans
            .iter()
            .map(|p| (p.label.as_str(), p.context.as_deref()))
            .chain(
                states
                    .values
                    .iter()
                    .map(|m| (m.label.as_str(), m.context.as_deref())),
            )
            .collect();
        assert_eq!(
            got,
            vec![
                ("job", Some("pool@0x2000")),
                ("job", Some("pool@0x3000")),
                ("seen", Some("pool@0x2000")),
                ("seen", Some("pool@0x3000")),
            ]
        );
    }

    #[test]
    fn a_mark_of_no_known_thread_has_no_context() {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        s.off(1, 0x10, "a");
        s.gap();
        s.named(2, "B:job", 0);
        s.named(3, "E:job", 0);
        s.named(4, "V:none", 0);
        let states = s.states();
        assert_eq!(states.spans.len(), 1);
        assert_eq!(states.spans[0].context, None);
        assert_eq!(states.values[0].context, None);
    }

    #[test]
    fn every_blocking_event_names_its_object() {
        // (event, fields, reason, object): v4.5.0 does not call the object `id` everywhere.
        let cases = [
            (MEM_SLAB, "mem_slab", 0xB0, &[0xB0u32, 0xFFFF][..]),
            (EVENT_WAIT, "event", 0xB1, &[0xB1, 0, 0xFFFF]),
            (MBOX, "mbox", 0xB2, &[0xB2, 0xFFFF]),
            (WORK_FLUSH, "work", 0xB3, &[0xB3, 0xFFFF]),
        ];
        for (id, reason, object, fields) in cases {
            let mut s = Story::default();
            s.on(0, 0x10, "a");
            s.push(1, id, &Story::u32s(fields));
            s.pend(1, 0x10);
            s.off(1, 0x10, "a");
            s.ready(5, 0x10);
            let blocked = s.states().threads["a"][1].clone();
            assert_eq!(
                (blocked.state, blocked.reason.as_deref(), blocked.object),
                (State::Blocked, Some(reason), Some(object)),
                "event id {id}"
            );
        }
    }

    #[test]
    fn a_sleep_that_returned_without_leaving_the_cpu_is_ready() {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        s.push(1, MSLEEP_ENTER, &Story::u32s(&[10]));
        s.push(1, MSLEEP_EXIT, &Story::u32s(&[10, 0]));
        s.ready(4, 0x20);
        s.off(4, 0x10, "a");
        s.on(4, 0x20, "b");
        s.named(6, "I:end", 0);
        assert_eq!(
            times(&s.states(), "a"),
            [(0, 4_000, State::Running), (4_000, 6_000, State::Ready)]
        );
    }

    #[test]
    fn a_yield_after_a_sleep_enter_is_ready() {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        s.push(1, MSLEEP_ENTER, &Story::u32s(&[0]));
        s.push(1, YIELD, &[]);
        s.off(3, 0x10, "a");
        s.on(3, 0x20, "b");
        s.named(5, "I:end", 0);
        assert_eq!(
            times(&s.states(), "a"),
            [(0, 3_000, State::Running), (3_000, 5_000, State::Ready)]
        );
    }

    #[test]
    fn a_sleep_that_never_returned_is_still_sleeping() {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        s.push(1, MSLEEP_ENTER, &Story::u32s(&[10]));
        s.off(1, 0x10, "a");
        s.on(1, 0x20, "b");
        s.named(5, "I:end", 0);
        assert_eq!(
            times(&s.states(), "a"),
            [(0, 1_000, State::Running), (1_000, 5_000, State::Sleeping)]
        );
    }

    #[test]
    fn running_time_excludes_only_the_interrupts_that_touch_it() {
        // Sorted and non-overlapping, as the ISR lane always is.
        let isr = [
            (0u64, 10u64),
            (100, 150),
            (200, 250),
            (300, 400),
            (500, 600),
        ];
        assert_eq!(isr_overlap(&isr, 120, 320), 30 + 50 + 20);
        assert_eq!(
            isr_overlap(&isr, 10, 100),
            0,
            "an interrupt that only touches the ends"
        );
        assert_eq!(isr_overlap(&isr, 0, 600), 310);
        assert_eq!(
            isr_overlap(&isr, 700, 800),
            0,
            "everything behind the interval"
        );
        assert_eq!(isr_overlap(&[], 0, 10), 0);
    }

    #[test]
    fn a_rule_passes_fails_or_cannot_be_decided() {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        let start = s.named(10, "B:job", 0);
        s.named(30, "E:job", 0);
        s.named(100, "I:end", 0);
        let t = s.trace().expect("trace");
        let ok = t.check("span.job.max < 50us").expect("rule");
        assert_eq!(
            (ok.verdict, ok.value, ok.event),
            (Verdict::Pass, Some(20_000.0), Some(start))
        );
        assert_eq!(
            t.check("span.job.max < 10us").unwrap().verdict,
            Verdict::Fail
        );
        assert_eq!(
            t.check("span.job.count == 1").unwrap().verdict,
            Verdict::Pass
        );
        assert_eq!(
            t.check("thread.a.cpu >= 100%").unwrap().verdict,
            Verdict::Pass
        );
        assert_eq!(t.check("gaps == 0").unwrap().verdict, Verdict::Pass);
        // Unknown names are undecided, bad rules are errors.
        let unknown = t.check("span.nope.max < 1ms").unwrap();
        assert_eq!(
            (unknown.verdict, unknown.value, unknown.event),
            (Verdict::Undecided, None, None)
        );
        assert!(unknown.reason.unwrap().contains("nope"));
        for bad in [
            "",
            "span.job.max",
            "span.job.p42 < 5us",
            "thread.a.cpu < 5ms",
            "gaps == 0us",
            "span.job.max < nanus",
            "span.job.max < -1us",
        ] {
            assert!(t.check(bad).is_err(), "{bad:?} must be an error");
        }
    }

    #[test]
    fn a_rule_over_a_gap_is_undecided_but_gaps_and_drops_are_not() {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        s.named(10, "B:job", 0);
        s.named(20, "E:job", 0);
        s.gap();
        s.named(30, "I:end", 0);
        let t = s.trace().expect("trace");
        let got = t.check("span.job.max < 1s").unwrap();
        assert_eq!(got.verdict, Verdict::Undecided);
        assert!(got.reason.unwrap().contains("gap"));
        assert_eq!(
            t.check("thread.a.cpu < 99%").unwrap().verdict,
            Verdict::Undecided
        );
        assert_eq!(t.check("gaps == 1").unwrap().verdict, Verdict::Pass);
        assert_eq!(t.check("drops == 0").unwrap().verdict, Verdict::Pass);
    }

    #[test]
    fn diff_lists_only_what_a_rule_can_name_and_what_differs() {
        let mut before = Story::default();
        before.on(0, 0x10, "a");
        before.named(10, "B:job", 0);
        before.named(30, "E:job", 0);
        before.named(100, "I:end", 0);
        let mut after = Story::default();
        after.on(0, 0x10, "a");
        after.named(10, "B:job", 0);
        after.named(40, "E:job", 0);
        after.named(100, "I:end", 0);
        let (before, after) = (before.trace().unwrap(), after.trace().unwrap());
        let changes = before.diff(&after);
        assert_eq!(
            changes,
            [
                "span.job.max",
                "span.job.min",
                "span.job.p50",
                "span.job.p99"
            ]
            .map(|name| Change {
                name: name.into(),
                before: Some(20_000.0),
                // Both traces opened the span with their second event.
                before_event: Some(1),
                after: Some(30_000.0),
                after_event: Some(1),
            })
        );
        assert!(before.diff(&before).is_empty());
    }

    #[test]
    fn diff_carries_the_events_of_a_thread_quantity() {
        let one = |blocked_until: u64| {
            let mut s = Story::default();
            s.on(0, 0x10, "a");
            s.push(1, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
            s.pend(1, 0x10);
            let blocked = s.off(1, 0x10, "a");
            s.ready(blocked_until, 0x10);
            s.named(blocked_until + 1, "I:end", 0);
            (s, blocked)
        };
        let (before, before_blocked) = one(5);
        let (after, after_blocked) = one(9);
        let changes = before.trace().unwrap().diff(&after.trace().unwrap());
        let blocked = changes
            .iter()
            .find(|c| c.name == "thread.a.blocked.max")
            .expect("the block changed");
        assert_eq!(
            (
                blocked.before,
                blocked.before_event,
                blocked.after,
                blocked.after_event
            ),
            (
                Some(4_000.0),
                Some(before_blocked),
                Some(8_000.0),
                Some(after_blocked)
            )
        );
        // A quantity that comes from no single event says so instead of pointing somewhere.
        let story = |gap: bool| {
            let mut s = Story::default();
            s.on(0, 0x10, "a");
            s.named(10, "I:end", 0);
            if gap {
                s.gap();
                s.named(20, "I:end", 0);
            }
            s
        };
        let gaps = story(false)
            .trace()
            .unwrap()
            .diff(&story(true).trace().unwrap())
            .into_iter()
            .find(|c| c.name == "gaps")
            .expect("the gap count changed");
        assert_eq!(
            (gaps.before, gaps.before_event, gaps.after, gaps.after_event),
            (Some(0.0), None, Some(1.0), None)
        );
    }

    #[test]
    fn a_dotted_label_and_a_dotted_thread_name_are_named() {
        let story = |blocked_until: u64| {
            let mut s = Story::default();
            s.on(0, 0x10, "net.rx");
            s.named(10, "B:net.rx", 0);
            s.named(30, "E:net.rx", 0);
            s.push(40, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
            s.pend(40, 0x10);
            s.off(40, 0x10, "net.rx");
            s.on(40, 0x20, "b");
            s.ready(blocked_until, 0x10);
            s.off(blocked_until, 0x20, "b");
            s.on(blocked_until, 0x10, "net.rx");
            s.named(100, "I:end", 0);
            s
        };
        let t = story(50).trace().expect("trace");
        for (rule, verdict) in [
            ("span.net.rx.max == 20us", Verdict::Pass),
            ("span.net.rx.count == 1", Verdict::Pass),
            ("thread.net.rx.blocked.max == 10us", Verdict::Pass),
            ("thread.net.rx.blocked.max < 10us", Verdict::Fail),
            ("thread.net.rx.cpu == 90%", Verdict::Pass),
        ] {
            assert_eq!(t.check(rule).unwrap().verdict, verdict, "{rule:?}");
        }
        // A statistic that does not exist is still an error, and so is a name without one.
        assert!(t.check("span.net.rx.p42 < 5us").is_err());
        assert!(t.check("span.net.rx < 5us").is_err());
        assert!(t.check("thread.net.rx.blocked < 5us").is_err());
        // The other half of the name is the label: a thread `net` is another thread than `net.rx`,
        // one this trace has never seen.
        assert_eq!(
            t.check("thread.net.cpu < 5%").unwrap().verdict,
            Verdict::Undecided
        );
        // The other half of the name is the label: a thread `net` is not the thread `net.rx`.
        assert_eq!(
            t.check("thread.net.blocked.max < 1s").unwrap().verdict,
            Verdict::Undecided
        );
        // A diff of the same trace with a longer block names the dotted thread instead of dropping it.
        let changes = story(50).trace().unwrap().diff(&story(60).trace().unwrap());
        assert!(
            changes
                .iter()
                .any(|c| c.name == "thread.net.rx.blocked.max" && c.before == Some(10_000.0)),
            "{changes:?}"
        );
    }

    #[test]
    fn a_threshold_is_exact_at_the_unit_boundary() {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        s.named_ns(10_000, "B:job", 0);
        s.named_ns(11_001, "E:job", 0); // exactly 1001 ns
        s.named(100, "I:end", 0);
        let t = s.trace().expect("trace");
        for (rule, verdict) in [
            ("span.job.max == 1.001us", Verdict::Pass),
            ("span.job.max <= 1.001us", Verdict::Pass),
            ("span.job.max > 1.001us", Verdict::Fail),
            ("span.job.max < 1.001us", Verdict::Fail),
            ("span.job.max >= 1.001us", Verdict::Pass),
            ("span.job.max == 0.001001ms", Verdict::Pass),
            ("span.job.max <= 1001ns", Verdict::Pass),
            ("span.job.max > 1us", Verdict::Pass),
            ("span.job.max <= 1000ns", Verdict::Fail),
        ] {
            assert_eq!(t.check(rule).unwrap().verdict, verdict, "{rule:?}");
        }
    }

    #[test]
    fn blocked_names_the_holder_and_who_ran() {
        let mut s = Story::default();
        s.on(0, 0x30, "c");
        s.push(0, LOCK_EXIT, &Story::u32s(&[0xB0, 0, 0]));
        s.off(1, 0x30, "c");
        s.on(1, 0x10, "a");
        s.push(2, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
        s.pend(2, 0x10);
        let blocked_off = s.off(2, 0x10, "a");
        s.on(2, 0x20, "b");
        s.ready(6, 0x10);
        s.off(6, 0x20, "b");
        s.on(6, 0x10, "a");
        s.push(7, UNLOCK_EXIT, &Story::u32s(&[0xB0, 0]));
        s.named(9, "I:end", 0);
        let t = s.trace().expect("trace");
        assert_eq!(t.blocked("nobody"), None);
        let report = t.blocked("a").expect("a blocked");
        assert_eq!(report.thread, "a");
        assert_eq!(report.reasons.len(), 1);
        let why = &report.reasons[0];
        assert_eq!(
            (
                why.reason.as_deref(),
                why.object,
                why.count,
                why.total_ns,
                why.max_ns,
                why.max_event,
                why.holder.as_deref()
            ),
            (
                Some("mutex"),
                Some(0xB0),
                1,
                4_000,
                4_000,
                blocked_off,
                Some("c")
            )
        );
        assert_eq!(why.ran, vec![("b".to_owned(), 4_000)]);
        // A thread the trace knows but that never blocked has an empty report; a name it never saw
        // has no report at all.
        assert_eq!(
            t.blocked("b"),
            Some(Blocked {
                thread: "b".into(),
                reasons: vec![]
            })
        );
        assert_eq!(t.blocked("nobody"), None);
    }

    /// `k_mutex_unlock` reschedules before it returns: the waiter is already the owner when the
    /// old owner's `mutex_unlock_exit` arrives, and must not be forgotten by it.
    #[test]
    fn a_handoff_keeps_the_new_holder() {
        let mut s = Story::default();
        s.on(0, 0x30, "c");
        s.push(0, LOCK_EXIT, &Story::u32s(&[0xB0, 0, 0]));
        s.off(1, 0x30, "c");
        s.on(1, 0x10, "a");
        s.push(2, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
        s.pend(2, 0x10);
        s.off(2, 0x10, "a"); // a waits for c, 4 us
        s.on(2, 0x20, "b");
        s.push(3, LOCK_EXIT, &Story::u32s(&[0xB0, 0, 0])); // b takes it over in c's unlock
        s.off(4, 0x20, "b");
        s.on(4, 0x30, "c");
        s.push(5, UNLOCK_EXIT, &Story::u32s(&[0xB0, 0])); // the old owner releases, too late
        s.off(5, 0x30, "c");
        s.ready(6, 0x10);
        s.on(6, 0x10, "a");
        s.push(8, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
        s.pend(8, 0x10);
        s.off(8, 0x10, "a"); // a waits for b, 6 us: the longest wait
        s.on(8, 0x20, "b");
        s.ready(14, 0x10);
        s.off(15, 0x20, "b");
        s.on(15, 0x10, "a");
        s.named(16, "I:end", 0);
        let report = s.trace().expect("trace").blocked("a").expect("a blocked");
        assert_eq!(report.reasons.len(), 1, "both waits are for the same mutex");
        let why = &report.reasons[0];
        assert_eq!((why.count, why.max_ns), (2, 6_000));
        assert_eq!(
            why.holder.as_deref(),
            Some("b"),
            "b held the mutex when the longest wait began"
        );
    }

    /// A thread that locks a mutex twice still holds it after one unlock.
    #[test]
    fn a_recursive_unlock_keeps_the_holder() {
        let report = lock_then_release(2);
        assert_eq!(report.reasons[0].holder.as_deref(), Some("a"));
    }

    /// The other side of the same rule: a mutex really released has no holder to blame.
    #[test]
    fn a_released_mutex_has_no_holder() {
        let report = lock_then_release(1);
        assert_eq!(report.reasons[0].holder, None);
    }

    /// `k_mutex_unlock` names the new owner and readies it before its own exit event. When that
    /// thread does not preempt the unlocking one, the `mutex_unlock_exit` that follows is still
    /// written by the old owner and must not forget the thread the mutex was just given to.
    #[test]
    fn an_unlock_that_does_not_preempt_keeps_the_new_holder() {
        let mut s = handoff_without_preemption();
        s.ready(6, 0x10); // b is done with the mutex and lets a have it back
        s.off(6, 0x20, "b");
        s.on(6, 0x10, "a");
        s.push(7, LOCK_EXIT, &Story::u32s(&[0xB0, 0, 0])); // a finally gets the mutex back
        s.named(9, "I:end", 0);
        let t = s.trace().expect("trace");
        let report = t.blocked("a").expect("a blocked");
        assert_eq!(report.reasons.len(), 1);
        let why = &report.reasons[0];
        assert_eq!((why.count, why.max_ns), (1, 4_000));
        assert_eq!(
            why.holder.as_deref(),
            Some("b"),
            "b holds the mutex since a handed it over in its unlock"
        );
        assert_eq!(why.ran, vec![("b".to_owned(), 4_000)]);
    }

    /// A thread handed the mutex inside another thread's `k_mutex_unlock` reports its own
    /// `mutex_lock_exit` later: that completes the lock it was given, it is not a second, recursive
    /// one, or its own unlock would leave it owning a mutex it has released.
    #[test]
    fn a_handed_threads_lock_exit_does_not_deepen_its_hold() {
        let mut s = handoff_without_preemption();
        s.push(3, LOCK_EXIT, &Story::u32s(&[0xB0, 0, 0])); // b's own lock call returns
        s.push(4, UNLOCK_ENTER, &Story::u32s(&[0xB0])); // b gives the mutex to a, the waiter
        s.ready(4, 0x10);
        s.push(4, UNLOCK_EXIT, &Story::u32s(&[0xB0, 0]));
        s.off(4, 0x20, "b");
        s.on(4, 0x30, "c");
        s.push(4, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
        s.pend(4, 0x30);
        s.off(4, 0x30, "c"); // c waits for the mutex a was just given
        s.named(9, "I:end", 0);
        let report = s.trace().expect("trace").blocked("c").expect("c blocked");
        assert_eq!(
            report.reasons[0].holder.as_deref(),
            Some("a"),
            "b released the mutex it was handed, so it is a that holds it"
        );
    }

    /// `a` holds the mutex, `b` waits for it; `a` hands it to `b` in its unlock and keeps running
    /// itself, then blocks on the mutex again before `b` has had a chance to run.
    fn handoff_without_preemption() -> Story {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        s.push(0, LOCK_EXIT, &Story::u32s(&[0xB0, 0, 0])); // a takes the free mutex
        s.off(1, 0x10, "a");
        s.on(1, 0x20, "b");
        s.push(1, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
        s.pend(1, 0x20);
        s.off(1, 0x20, "b"); // b waits for a
        s.on(2, 0x10, "a");
        s.push(2, UNLOCK_ENTER, &Story::u32s(&[0xB0])); // inside k_mutex_unlock,
        s.ready(2, 0x20); //                             b is made the owner and ready,
        s.push(2, UNLOCK_EXIT, &Story::u32s(&[0xB0, 0])); // and a is still on the CPU
        s.push(2, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
        s.pend(2, 0x10);
        s.off(2, 0x10, "a"); // a wants the mutex back at once
        s.on(2, 0x20, "b"); // b finally runs, holding the mutex it was handed
        s
    }

    /// The same handoff as it looks when the waiter reports nothing yet: the unlock names it while
    /// it is still blocked, so the released mutex must not read as nobody's until it runs.
    #[test]
    fn an_unlock_names_the_waiter_it_hands_the_mutex_to() {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        s.push(0, LOCK_EXIT, &Story::u32s(&[0xB0, 0, 0]));
        s.off(1, 0x10, "a");
        s.on(1, 0x20, "b");
        s.push(1, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
        s.pend(1, 0x20);
        s.off(1, 0x20, "b"); // b waits for a
        s.on(2, 0x10, "a");
        s.push(2, UNLOCK_ENTER, &Story::u32s(&[0xB0]));
        s.push(2, UNLOCK_EXIT, &Story::u32s(&[0xB0, 0])); // a lets go and hands the mutex to b
        s.off(2, 0x10, "a");
        s.on(2, 0x20, "b"); // b runs with it, but has not returned from its lock yet
        s.off(3, 0x20, "b");
        s.on(3, 0x30, "c");
        s.push(3, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
        s.pend(3, 0x30);
        s.off(3, 0x30, "c"); // c finds the mutex taken
        s.named(9, "I:end", 0);
        let report = s.trace().expect("trace").blocked("c").expect("c blocked");
        assert_eq!(
            report.reasons[0].holder.as_deref(),
            Some("b"),
            "b holds the mutex a handed it, though b has not reported its lock"
        );
    }

    /// Two waiters for one mutex: the unlock hands it to the first, and the next unlock to the
    /// second, never back to the thread that has just released it.
    #[test]
    fn successive_waiters_are_handed_the_mutex_one_after_another() {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        s.push(0, LOCK_EXIT, &Story::u32s(&[0xB0, 0, 0]));
        s.off(1, 0x10, "a");
        s.on(1, 0x20, "b");
        s.push(1, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
        s.pend(1, 0x20);
        s.off(1, 0x20, "b"); // b waits first
        s.on(1, 0x10, "a");
        s.off(2, 0x10, "a");
        s.on(2, 0x30, "c");
        s.push(2, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
        s.pend(2, 0x30);
        s.off(2, 0x30, "c"); // then c
        s.on(2, 0x10, "a");
        s.push(3, UNLOCK_ENTER, &Story::u32s(&[0xB0]));
        s.push(3, UNLOCK_EXIT, &Story::u32s(&[0xB0, 0])); // a lets go: b gets it
        s.off(3, 0x10, "a");
        s.on(3, 0x20, "b");
        s.push(4, LOCK_EXIT, &Story::u32s(&[0xB0, 0, 0])); // b's own lock returns
        s.push(4, UNLOCK_ENTER, &Story::u32s(&[0xB0]));
        s.push(4, UNLOCK_EXIT, &Story::u32s(&[0xB0, 0])); // b lets go: c gets it
        s.off(4, 0x20, "b");
        s.on(4, 0x40, "d");
        s.push(4, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
        s.pend(4, 0x40);
        s.off(4, 0x40, "d"); // d finds it taken by c
        s.named(9, "I:end", 0);
        let report = s.trace().expect("trace").blocked("d").expect("d blocked");
        assert_eq!(
            report.reasons[0].holder.as_deref(),
            Some("c"),
            "b released the mutex it was handed, so c holds it now"
        );
    }

    /// A percentage threshold is the nearest float to the number written, not the result of
    /// dividing by ten once per decimal place: a thread that ran 7 ns of a 10000 ns trace sits
    /// exactly on `0.07%`, so `<=` and `==` hold there and `>` does not.
    #[test]
    fn a_percentage_threshold_compares_at_the_boundary() {
        let mut s = Story::default();
        s.on_ns(0, 0x40, "x");
        s.off_ns(7, 0x40, "x");
        s.named_ns(10_000, "I:end", 0); // the trace runs to 10000 ns: x had 7 ns, 0.07%
        let t = s.trace().expect("trace");
        assert_eq!(t.summary().threads["x"].cpu_percent, 0.07);
        for (rule, verdict) in [
            ("thread.x.cpu <= 0.07%", Verdict::Pass),
            ("thread.x.cpu == 0.07%", Verdict::Pass),
            ("thread.x.cpu >= 0.07%", Verdict::Pass),
            ("thread.x.cpu < 0.07%", Verdict::Fail),
            ("thread.x.cpu > 0.07%", Verdict::Fail),
        ] {
            assert_eq!(t.check(rule).unwrap().verdict, verdict, "{rule:?}");
        }
    }

    /// `a` locks the mutex `locks` times, unlocks once and leaves; `b` blocks on it meanwhile.
    fn lock_then_release(locks: u32) -> Blocked {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        for _ in 0..locks {
            s.push(0, LOCK_EXIT, &Story::u32s(&[0xB0, 0, 0]));
        }
        s.push(1, UNLOCK_EXIT, &Story::u32s(&[0xB0, 0]));
        s.off(1, 0x10, "a");
        s.on(1, 0x20, "b");
        s.push(2, LOCK_BLOCKING, &Story::u32s(&[0xB0, 0]));
        s.pend(2, 0x20);
        s.off(2, 0x20, "b");
        s.ready(6, 0x20);
        s.off(6, 0x20, "b");
        s.on(6, 0x20, "b");
        s.named(7, "I:end", 0);
        s.trace().expect("trace").blocked("b").expect("b blocked")
    }

    #[test]
    fn an_unknown_event_id_is_an_error_and_not_a_short_trace() {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        s.push(1, 999, &[]);
        s.off(2, 0x10, "a");
        let error = s
            .trace()
            .expect_err("an id the metadata does not know must be reported");
        assert_eq!(error.reason, "unknown event id");
        assert_eq!(
            error.offset, 34,
            "the offset of the event that cannot be read"
        );
    }

    #[test]
    fn a_truncated_last_event_is_an_error() {
        let mut s = Story::default();
        s.on(0, 0x10, "a");
        s.bytes.truncate(s.bytes.len() - 4);
        assert_eq!(
            s.trace().expect_err("a half event must be reported").reason,
            "truncated event"
        );
    }
}
