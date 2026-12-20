//! Stand-in for [`soapy_source`](self) in builds without the `soapy` feature.
//!
//! Mirrors the real module's public API so callers need no conditional
//! compilation. [`SoapySource`] has no variants, so it can never be
//! constructed: [`SoapySource::open`] always returns
//! [`SdrError::SdrSupportNotBuilt`], and every method on an instance is
//! statically unreachable.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};

use num_complex::Complex;

use super::error::SdrError;
use super::iq_recorder::IqTap;
use super::iq_sidecar::RadioDescription;
use super::passband::Passband;

/// A SoapySDR device stream; uninhabited in builds without SDR support.
#[derive(Debug)]
pub enum SoapySource {}

impl SoapySource {
    /// Always fails: this build has no SDR hardware support.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        _device_args: &str,
        _frequency_hz: u64,
        _sample_rate_hz: u32,
        _gain: Option<f64>,
        _antenna: Option<&str>,
        _settings: &[(String, String)],
        _buffer_ms: u32,
        _running: Arc<AtomicBool>,
    ) -> Result<Self, SdrError> {
        Err(SdrError::SdrSupportNotBuilt)
    }

    /// Number of chunks read from the device (unreachable).
    pub fn chunk_count(&self) -> u64 {
        match *self {}
    }

    /// Number of overflow events (unreachable).
    pub fn overflow_count(&self) -> u64 {
        match *self {}
    }

    /// Shared chunk counter (unreachable).
    pub fn chunk_count_handle(&self) -> Arc<AtomicU64> {
        match *self {}
    }

    /// Shared overflow counter (unreachable).
    pub fn overflow_count_handle(&self) -> Arc<AtomicU64> {
        match *self {}
    }

    /// Device error that ended the stream (unreachable).
    pub fn device_error(&self) -> Option<&SdrError> {
        match *self {}
    }

    /// The analog passband (unreachable).
    pub fn passband(&self) -> Passband {
        match *self {}
    }

    /// What the radio is set to (unreachable).
    pub fn radio_description(&self) -> &RadioDescription {
        match *self {}
    }

    /// Record every sample from now on (unreachable).
    pub fn record_to(&mut self, _tap: IqTap) {
        match *self {}
    }

    /// Stop recording (unreachable).
    pub fn take_recorder(&mut self) -> Option<IqTap> {
        match *self {}
    }
}

impl Iterator for SoapySource {
    type Item = Complex<f32>;

    fn next(&mut self) -> Option<Self::Item> {
        match *self {}
    }
}

/// Explain that device listing needs a build with SDR support.
pub fn list_devices() {
    eprintln!("{}", SdrError::SdrSupportNotBuilt);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_reports_missing_sdr_support() {
        let result = SoapySource::open(
            "driver=sdrplay",
            852_350_000,
            2_400_000,
            None,
            None,
            &[],
            500,
            Arc::new(AtomicBool::new(true)),
        );
        assert!(matches!(result, Err(SdrError::SdrSupportNotBuilt)));
    }
}
