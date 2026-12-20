//! Error types for SDR source operations.

use std::path::PathBuf;

/// Errors that can occur when reading IQ sample data.
#[derive(Debug, thiserror::Error)]
pub enum SdrError {
    /// Failed to open an IQ sample file.
    #[error("failed to open IQ file {path}: {source}")]
    OpenFile {
        /// Path to the file that could not be opened.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },

    /// Failed to read from an IQ sample file.
    #[error("read error on IQ file: {0}")]
    Read(#[from] std::io::Error),

    /// A WAV IQ file has a header trunker cannot read.
    #[error("WAV IQ file {path}: {source}")]
    Wav {
        /// Path to the WAV file.
        path: PathBuf,
        /// What is wrong with the header.
        source: WavError,
    },

    /// Failed to open a SoapySDR device.
    #[error("failed to open SoapySDR device with args '{args}': {detail}")]
    DeviceOpen {
        /// Device arguments string (e.g. "driver=rtlsdr").
        args: String,
        /// Description of the failure.
        detail: String,
    },

    /// Failed to configure a SoapySDR device parameter.
    #[error("failed to configure SoapySDR {parameter}: {detail}")]
    Configure {
        /// Name of the parameter that failed (e.g. "center_frequency").
        parameter: String,
        /// Description of the failure.
        detail: String,
    },

    /// Failed to create an RX stream on a SoapySDR device.
    #[error("failed to create SoapySDR RX stream: {0}")]
    StreamCreate(String),

    /// Failed to activate an RX stream on a SoapySDR device.
    #[error("failed to activate SoapySDR RX stream: {0}")]
    StreamActivate(String),

    /// Error reading samples from a SoapySDR RX stream.
    #[error("SoapySDR stream read error: {0}")]
    StreamRead(String),

    /// SDR hardware was requested from a build without SoapySDR support.
    #[error(
        "this p25 build has no SDR hardware support; use --input with an IQ file, \
         or rebuild with the `soapy` feature (requires the SoapySDR library)"
    )]
    SdrSupportNotBuilt,

    /// Native SDRplay support was requested from a build without it.
    #[error(
        "this p25 build has no native SDRplay support; rebuild with `--features sdrplay` \
         (requires the SDRplay API 3.15)"
    )]
    SdrplaySupportNotBuilt,

    /// The SDRplay API service did not answer `sdrplay_api_Open`.
    #[error(
        "SDRplay API service not running: start the SDRplay API service \
         (Windows: services.msc, Linux: sdrplay_apiService) and try again"
    )]
    SdrplayServiceNotRunning,

    /// An SDRplay API call returned an error code.
    #[error("SDRplay API call {call} failed with code {code} ({name}): {detail}")]
    SdrplayApi {
        /// Name of the API function, e.g. `sdrplay_api_Init`.
        call: &'static str,
        /// Raw `sdrplay_api_ErrT` code.
        code: i32,
        /// Text from `sdrplay_api_GetErrorString`.
        name: String,
        /// Message from `sdrplay_api_GetLastError`, plus any hint.
        detail: String,
    },

    /// The installed SDRplay API library has the wrong version.
    #[error(
        "SDRplay API version mismatch: library reports {found:.2}, trunker needs {expected:.2}"
    )]
    SdrplayVersionMismatch {
        /// Version reported by `sdrplay_api_ApiVersion`.
        found: f32,
        /// Version these bindings were written for.
        expected: f32,
    },

    /// No SDRplay device matched the request.
    #[error(
        "no SDRplay device found{wanted}; available: [{available}]. Check the USB cable, \
         and close SDRconnect or any other SDRplay app (the device is exclusive)"
    )]
    SdrplayDeviceNotFound {
        /// `" with serial X"`, or empty when any device would do.
        wanted: String,
        /// Serial numbers of the devices that were found, comma-separated.
        available: String,
    },

    /// The chosen SDRplay device is a model trunker does not drive yet.
    #[error(
        "SDRplay device {serial} has hwVer {hardware_version}; only the RSPdx (4) \
         and RSPdx-R2 (7) are supported"
    )]
    SdrplayUnsupportedModel {
        /// Device serial number.
        serial: String,
        /// `hwVer` reported by `sdrplay_api_GetDevices`.
        hardware_version: u8,
    },

    /// An SDRplay setting is out of range or used with the wrong input.
    #[error("invalid SDRplay setting {setting}: {detail}")]
    SdrplaySetting {
        /// The CLI flag or parameter, e.g. `--lna-state`.
        setting: &'static str,
        /// What was wrong and what is allowed.
        detail: String,
    },

    /// The SDR reported that the device was unplugged.
    #[error("SDR device removed (USB disconnected?)")]
    DeviceRemoved,

    /// The SDR reported a hardware failure.
    #[error("SDR device failure reported by the driver")]
    DeviceFailure,

    /// No samples arrived from the SDR for too long.
    #[error("SDR stream stalled: no samples for {milliseconds} ms")]
    StreamStalled {
        /// How long the stream had been silent, in milliseconds.
        milliseconds: u128,
    },

    /// The sidecar next to an IQ file cannot be read.
    #[error("IQ sidecar {path}: {source}; fix or remove it, or give --center-freq")]
    Sidecar {
        /// Path to the sidecar.
        path: PathBuf,
        /// What is wrong with it.
        source: SidecarError,
    },

    /// An IQ file's name and its sidecar give different centre frequencies.
    #[error(
        "centre frequency conflict for {path}: the file name says {file_name_hz} Hz but \
         its sidecar says {sidecar_hz} Hz; rename the file or give --center-freq"
    )]
    CenterFrequencyConflict {
        /// Path to the IQ file.
        path: PathBuf,
        /// Centre frequency from the `_<digits>HZ` file name, in hertz.
        file_name_hz: u64,
        /// Centre frequency from the sidecar, in hertz.
        sidecar_hz: u64,
    },
}

/// Errors reading the JSON sidecar of an IQ recording.
#[derive(Debug, thiserror::Error)]
pub enum SidecarError {
    /// The sidecar exists but cannot be read.
    #[error("read error: {0}")]
    Read(std::io::Error),

    /// The sidecar is not valid JSON.
    #[error("not valid JSON: {0}")]
    Json(#[from] serde_json::Error),

    /// A trunker sidecar without a usable centre frequency.
    #[error("center_frequency_hz is {found}; expected a positive whole number of hertz")]
    BadCenterFrequency {
        /// The field's JSON text, or "nothing" when it is missing.
        found: String,
    },
}

/// Errors starting or finishing an IQ recording (`--record-iq`).
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// The recording's file already exists; recordings are never overwritten.
    #[error("IQ recording {path} already exists; choose a new file name")]
    Exists {
        /// Path of the existing file.
        path: PathBuf,
    },

    /// The recording or its sidecar cannot be created or written.
    #[error("cannot write IQ recording {path}: {source}")]
    Io {
        /// Path of the file that failed.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },

    /// The writer thread could not be started.
    #[error("cannot start the IQ recording writer thread: {0}")]
    Spawn(std::io::Error),

    /// The writer thread panicked; the file may be unfinished.
    #[error("the IQ recording writer thread panicked; the file may be unfinished")]
    WriterPanicked,

    /// Only a live radio can be recorded.
    #[error("--record-iq records a live radio, and this input is a file")]
    NotLive,
}

/// Errors in the header of a WAV IQ file.
#[derive(Debug, thiserror::Error)]
pub enum WavError {
    /// The file does not start with `RIFF`/`RF64`/`BW64` .. `WAVE`.
    #[error(
        "not a WAV file: header is \"{found}\", expected RIFF, RF64 or BW64 then WAVE; \
         use --format cf32 or u8 for raw IQ"
    )]
    BadMagic {
        /// The first 12 bytes of the file, escaped.
        found: String,
    },

    /// The file ends inside the header, before a complete `data` chunk header.
    #[error("WAV header truncated at byte {offset}: the file ends before the data chunk")]
    Truncated {
        /// Byte offset of the read that ran past the end of the file.
        offset: u64,
    },

    /// A chunk is shorter than its format requires.
    #[error("WAV chunk \"{id}\" is {size} bytes; at least {min} are required")]
    ChunkTooShort {
        /// Chunk id, escaped.
        id: String,
        /// Size the chunk header declares, in bytes.
        size: u32,
        /// Minimum size, in bytes.
        min: u32,
    },

    /// The `data` chunk comes before any `fmt ` chunk.
    #[error("WAV data chunk at byte {offset} comes before the fmt chunk; the format is unknown")]
    DataBeforeFormat {
        /// Byte offset of the `data` chunk header.
        offset: u64,
    },

    /// An RF64/BW64 data size of `0xFFFFFFFF` with no `ds64` chunk.
    #[error("RF64 data size is 0xFFFFFFFF but the file has no ds64 chunk with the real size")]
    MissingDs64,

    /// The samples are not 16-bit stereo integer PCM.
    #[error(
        "unsupported WAV format: tag {tag:#06x}, {channels} channels, {bits} bits, \
         {sample_rate} Hz; only 16-bit stereo PCM IQ is supported"
    )]
    UnsupportedFormat {
        /// `wFormatTag` (1 = PCM, 3 = float, 0xFFFE = extensible).
        tag: u16,
        /// Number of channels.
        channels: u16,
        /// Bits per sample.
        bits: u16,
        /// Sample rate, in hertz.
        sample_rate: u32,
    },

    /// An I/O error other than end of file while reading the header.
    #[error("read error in WAV header: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_error_display_names_path_and_values() {
        let err = SdrError::Wav {
            path: PathBuf::from("/tmp/rush.wav"),
            source: WavError::UnsupportedFormat {
                tag: 3,
                channels: 2,
                bits: 32,
                sample_rate: 6_000_000,
            },
        };
        let msg = err.to_string();
        assert!(
            msg.contains("/tmp/rush.wav") && msg.contains("0x0003"),
            "{msg}"
        );
        assert!(
            msg.contains("32 bits") && msg.contains("16-bit stereo PCM"),
            "{msg}"
        );
        let msg = WavError::Truncated { offset: 44 }.to_string();
        assert!(msg.contains("byte 44"), "{msg}");
    }

    #[test]
    fn open_file_error_display() {
        let err = SdrError::OpenFile {
            path: PathBuf::from("/tmp/test.iq"),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "not found"),
        };
        let msg = format!("{err}");
        assert!(msg.contains("/tmp/test.iq"));
        assert!(msg.contains("not found"));
    }

    #[test]
    fn device_open_error_display() {
        let err = SdrError::DeviceOpen {
            args: "driver=rtlsdr".to_string(),
            detail: "no matching device".to_string(),
        };
        let msg = format!("{err}");
        assert!(msg.contains("driver=rtlsdr"));
        assert!(msg.contains("no matching device"));
    }

    #[test]
    fn configure_error_display() {
        let err = SdrError::Configure {
            parameter: "center_frequency".to_string(),
            detail: "value out of range".to_string(),
        };
        let msg = format!("{err}");
        assert!(msg.contains("center_frequency"));
        assert!(msg.contains("value out of range"));
    }

    #[test]
    fn stream_create_error_display() {
        let err = SdrError::StreamCreate("format not supported".to_string());
        let msg = format!("{err}");
        assert!(msg.contains("create"));
        assert!(msg.contains("format not supported"));
    }

    #[test]
    fn stream_activate_error_display() {
        let err = SdrError::StreamActivate("device busy".to_string());
        let msg = format!("{err}");
        assert!(msg.contains("activate"));
        assert!(msg.contains("device busy"));
    }

    #[test]
    fn sdrplay_api_error_display() {
        let err = SdrError::SdrplayApi {
            call: "sdrplay_api_SelectDevice",
            code: 1,
            name: "sdrplay_api_Fail".to_string(),
            detail: "device busy".to_string(),
        };
        let msg = err.to_string();
        assert!(msg.contains("sdrplay_api_SelectDevice") && msg.contains("code 1"));
        assert!(msg.contains("sdrplay_api_Fail") && msg.contains("device busy"));
    }

    #[test]
    fn sdrplay_service_and_version_display() {
        assert!(
            SdrError::SdrplayServiceNotRunning
                .to_string()
                .contains("service not running")
        );
        let msg = SdrError::SdrplayVersionMismatch {
            found: 3.08,
            expected: 3.15,
        }
        .to_string();
        assert!(msg.contains("3.08") && msg.contains("3.15"));
    }

    #[test]
    fn sdr_stream_end_errors_display() {
        assert!(SdrError::DeviceRemoved.to_string().contains("removed"));
        assert!(SdrError::DeviceFailure.to_string().contains("failure"));
        let msg = SdrError::StreamStalled { milliseconds: 2000 }.to_string();
        assert!(msg.contains("2000 ms"));
        assert!(
            SdrError::SdrplaySupportNotBuilt
                .to_string()
                .contains("--features sdrplay")
        );
    }

    #[test]
    fn stream_read_error_display() {
        let err = SdrError::StreamRead("timeout".to_string());
        let msg = format!("{err}");
        assert!(msg.contains("read error"));
        assert!(msg.contains("timeout"));
    }
}
