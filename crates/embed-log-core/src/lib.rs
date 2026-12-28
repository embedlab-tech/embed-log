pub mod clock;
pub mod config;
pub mod frontend_assets;
pub mod instrument;
pub mod levels;
pub mod models;
pub mod naming;
pub mod net;
pub mod parsers;
pub mod postprocess;
pub mod runtime;
/// The serial switch. The ports themselves are Unix-only (a pty has no Windows equivalent) and
/// live behind `#[cfg(unix)]` in the module; what stays portable is the model of the sniff
/// sources, which is read out of the config so a non-Unix run registers the same nothing.
pub mod serial;
pub mod session;
pub mod sources;

pub mod trace_api;
pub mod trace_lib;
pub mod trace_live;

// The included trace modules refer to these items at the crate root.
pub use trace_lib::{DecodeError, Event, Gap, GapReason, Metadata, Value};
pub mod tunnel;
