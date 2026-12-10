//! Pure decision layer for VMM lifecycle, specification validation, and exit-fact aggregation.
//!
//! Modules under `decision/` contain zero `unsafe`, zero I/O, zero locks or atomics, and zero
//! system-clock reads. Every transition operates on immutable data and returns a new value so the
//! core logic can be exhaustively checked with property tests and future formal tools.

pub(crate) mod exit_facts;
pub(crate) mod lifecycle;
pub(crate) mod spec;
