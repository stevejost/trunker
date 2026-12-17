//! SDR source layer for reading IQ samples from files and hardware.

pub mod cf32_reader;
pub mod error;
pub mod pacer;
pub mod sample_source;
#[cfg(feature = "soapy")]
pub mod soapy_source;
#[cfg(not(feature = "soapy"))]
#[path = "soapy_stub.rs"]
pub mod soapy_source;
pub mod u8_reader;
