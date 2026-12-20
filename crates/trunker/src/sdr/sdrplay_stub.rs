//! Stand-in for [`sdrplay_source`](self) in builds without the `sdrplay`
//! feature.
//!
//! Mirrors the real module's public API so callers need no conditional
//! compilation. [`SdrplaySource`] has no variants, so it can never be
//! constructed: [`SdrplaySource::open`] always returns
//! [`SdrError::SdrplaySupportNotBuilt`], and every method on an instance
//! is statically unreachable.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};

use num_complex::Complex;

use super::error::SdrError;
use super::iq_recorder::IqTap;
use super::iq_sidecar::RadioDescription;
use super::passband::Passband;
use super::sdrplay_config::{DeviceInfo, SdrplayConfig};
use super::sdrplay_stream::SharedState;

/// A native SDRplay stream; uninhabited in builds without the feature.
#[derive(Debug)]
pub enum SdrplaySource {}

impl SdrplaySource {
    /// Always fails: this build has no native SDRplay support.
    pub fn open(_config: &SdrplayConfig, _running: Arc<AtomicBool>) -> Result<Self, SdrError> {
        Err(SdrError::SdrplaySupportNotBuilt)
    }

    /// Counters shared with the callbacks (unreachable).
    pub fn shared(&self) -> &SharedState {
        match *self {}
    }

    /// Shared stream-callback counter (unreachable).
    pub fn chunk_count_handle(&self) -> Arc<AtomicU64> {
        match *self {}
    }

    /// Shared overflow counter (unreachable).
    pub fn overflow_count_handle(&self) -> Arc<AtomicU64> {
        match *self {}
    }

    /// Shared ADC power overload counter (unreachable).
    pub fn overload_count_handle(&self) -> Arc<AtomicU64> {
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

impl Iterator for SdrplaySource {
    type Item = Complex<f32>;

    fn next(&mut self) -> Option<Self::Item> {
        match *self {}
    }
}

/// Always fails: this build has no native SDRplay support.
pub fn enumerate_devices() -> Result<Vec<DeviceInfo>, SdrError> {
    Err(SdrError::SdrplaySupportNotBuilt)
}

/// Lists nothing: without the feature, SDRplay devices show up through
/// SoapySDR (if built) instead.
pub fn list_devices() {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdr::sdrplay_config::SdrplayOptions;

    #[test]
    fn open_reports_missing_sdrplay_support() {
        let config = SdrplayOptions {
            center_frequency_hz: 852_453_125,
            sample_rate_hz: 6_000_000,
            buffer_ms: 500,
            ..SdrplayOptions::default()
        }
        .validate()
        .unwrap();
        let result = SdrplaySource::open(&config, Arc::new(AtomicBool::new(true)));
        assert!(matches!(result, Err(SdrError::SdrplaySupportNotBuilt)));
        assert!(matches!(
            enumerate_devices(),
            Err(SdrError::SdrplaySupportNotBuilt)
        ));
        list_devices();
    }
}
