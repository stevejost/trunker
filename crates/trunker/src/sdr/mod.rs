//! SDR source layer for reading IQ samples from files and hardware.

pub mod cf32_reader;
pub mod error;
pub mod iq_recorder;
pub mod iq_sidecar;
pub mod pacer;
pub mod passband;
pub mod sample_source;
pub mod sdrplay_config;
#[cfg(feature = "sdrplay")]
mod sdrplay_ffi;
#[cfg(feature = "sdrplay")]
pub mod sdrplay_source;
#[cfg(not(feature = "sdrplay"))]
#[path = "sdrplay_stub.rs"]
pub mod sdrplay_source;
pub mod sdrplay_stream;
#[cfg(feature = "soapy")]
pub mod soapy_source;
#[cfg(not(feature = "soapy"))]
#[path = "soapy_stub.rs"]
pub mod soapy_source;
pub mod u8_reader;
pub mod wav_reader;
pub mod wav_writer;

/// Whether this build has the native SDRplay source (feature `sdrplay`).
pub const SDRPLAY_BUILT: bool = cfg!(feature = "sdrplay");

/// Whether this build has SoapySDR support (feature `soapy`).
pub const SOAPY_BUILT: bool = cfg!(feature = "soapy");
