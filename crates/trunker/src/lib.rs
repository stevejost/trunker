//! P25 trunked radio decoder library.
//!
//! Processes IQ samples from software-defined radios and decodes
//! APCO Project 25 control channel messages into structured data.

pub mod call_processor;
pub mod call_stream;
pub mod call_tracker;
pub mod channel_manager;
pub mod debug;
pub mod decode;
pub mod dsp;
pub mod investigate;
pub mod monitor;
pub mod output;
pub mod p25;
pub mod params;
pub mod patch;
pub mod pipeline;
pub mod sdr;
pub mod signal;
pub mod study;
pub mod vocoder;

/// The integration tests' missing-sample helper, shared with unit tests so
/// both fail (or print `SKIPPED:`) the same way when a sample is missing.
///
/// Kept deliberately: one copy of the skip/fail rule cannot drift, and the
/// `debug` unit tests that use it call private items (`decode_voice`, the
/// private `filter` module), so they cannot move to `tests/`.
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_samples;
