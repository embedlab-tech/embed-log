//! Instrument samples without I/O: the PPK2 protocol, reduction to intervals, windows and statistics.
//!
//! The public names and signatures are used by the locked tests in `tests/`. Formats: `docs/instrument-contract.md`.

pub mod ppk2;
pub mod query;
pub mod record;
