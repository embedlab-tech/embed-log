//! Decodes and analyses Zephyr CTF traces. No I/O, no async, no panic on any input.
//!
//! The wire format and every derived fact are defined in `docs/trace-contract.md`. The public names below are used by
//! `examples/probe.rs`, which the acceptance tests drive; add to them, but keep them.

mod analysis;
mod frame;
mod metadata;
mod swo;
mod viewer;

pub use analysis::{
    Blocked, BlockedReason, Change, Interval, MarkKind, RuleError, RuleResult, Span, SpanStats,
    State, States, Summary, ThreadTimes, Trace, ValueMark, Verdict,
};
pub use frame::{FrameDecoder, Gap, GapReason, Info, Item};
pub use metadata::{DecodeError, Event, Metadata, MetadataError, Value};
pub use swo::SwoFilter;
pub use viewer::Viewer;
