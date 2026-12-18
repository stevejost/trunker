//! IF clips: one channel's 24 kHz IF as CF32, with a JSON sidecar.
//!
//! A clip `x.cf32` has its sidecar at `x.json`. The probe's TP1 writes
//! exactly this pair, so any TP1 output can be probed again with `--clip`
//! without the wideband file or the decimator.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::pipeline::CHANNEL_RATE;

/// The only clip sample format: interleaved little-endian f32 I/Q.
pub const CLIP_FORMAT: &str = "cf32";

/// What a clip holds and where it came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipSidecar {
    /// Sample format; always [`CLIP_FORMAT`].
    pub format: String,
    /// Sample rate, in hertz; always the 24 kHz IF.
    pub sample_rate_hz: u32,
    /// RF frequency of the channel, in hertz, if known.
    #[serde(default)]
    pub frequency_hz: Option<u64>,
    /// Modulation the clip was decoded with (`c4fm` or `cqpsk`).
    #[serde(default)]
    pub modulation: Option<String>,
    /// Fingerprint of the decimation parameters that cut the clip (see
    /// [`crate::params::registry::fingerprint`]).
    pub decimation_fingerprint: String,
    /// The wideband recording the clip was cut from, if any.
    #[serde(default)]
    pub source: Option<ClipSource>,
}

/// The recording a clip was cut from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipSource {
    /// Path of the recording, as given.
    pub path: String,
    /// Centre frequency of the recording, in hertz, if known.
    pub center_frequency_hz: Option<u64>,
    /// Sample rate of the recording, in hertz.
    pub sample_rate_hz: u32,
    /// Recording samples skipped before the clip's first sample's input.
    pub start_sample: u64,
}

/// Errors reading or writing a clip sidecar.
#[derive(Debug, Error)]
pub enum ClipError {
    /// The sidecar could not be read or written.
    #[error("cannot access clip sidecar {path}: {source}")]
    Io {
        /// Sidecar path.
        path: PathBuf,
        /// The I/O error.
        source: std::io::Error,
    },
    /// The sidecar is not valid JSON of the expected shape.
    #[error("clip sidecar {path} is not valid: {message}")]
    Json {
        /// Sidecar path.
        path: PathBuf,
        /// What serde reported.
        message: String,
    },
    /// The clip is not CF32 at the 24 kHz IF.
    #[error(
        "clip sidecar {path} describes {format} at {sample_rate_hz} Hz; \
         a clip must be cf32 at {CHANNEL_RATE} Hz"
    )]
    NotAnIfClip {
        /// Sidecar path.
        path: PathBuf,
        /// Format found.
        format: String,
        /// Sample rate found, in hertz.
        sample_rate_hz: u32,
    },
}

/// Where the sidecar of `clip` lives: the same path with `.json`.
pub fn sidecar_path(clip: &Path) -> PathBuf {
    clip.with_extension("json")
}

/// Read and check the sidecar of `clip`.
pub fn read_sidecar(clip: &Path) -> Result<ClipSidecar, ClipError> {
    let path = sidecar_path(clip);
    let text = std::fs::read_to_string(&path).map_err(|source| ClipError::Io {
        path: path.clone(),
        source,
    })?;
    let sidecar: ClipSidecar = serde_json::from_str(&text).map_err(|error| ClipError::Json {
        path: path.clone(),
        message: error.to_string(),
    })?;
    if sidecar.format != CLIP_FORMAT || sidecar.sample_rate_hz != CHANNEL_RATE {
        return Err(ClipError::NotAnIfClip {
            path,
            format: sidecar.format,
            sample_rate_hz: sidecar.sample_rate_hz,
        });
    }
    Ok(sidecar)
}

/// Write `sidecar` next to `clip`.
pub fn write_sidecar(clip: &Path, sidecar: &ClipSidecar) -> Result<(), ClipError> {
    let path = sidecar_path(clip);
    let text = serde_json::to_string_pretty(sidecar).map_err(|error| ClipError::Json {
        path: path.clone(),
        message: error.to_string(),
    })?;
    std::fs::write(&path, text + "\n").map_err(|source| ClipError::Io { path, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sidecar() -> ClipSidecar {
        ClipSidecar {
            format: CLIP_FORMAT.to_string(),
            sample_rate_hz: CHANNEL_RATE,
            frequency_hz: Some(851_625_000),
            modulation: Some("cqpsk".to_string()),
            decimation_fingerprint: "0123456789abcdef".to_string(),
            source: Some(ClipSource {
                path: "wideband.iq".to_string(),
                center_frequency_hz: Some(852_350_000),
                sample_rate_hz: 2_400_000,
                start_sample: 0,
            }),
        }
    }

    #[test]
    fn sidecar_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("channel.cf32");
        write_sidecar(&clip, &sidecar()).unwrap();
        assert!(dir.path().join("channel.json").exists());
        assert_eq!(read_sidecar(&clip).unwrap(), sidecar());
    }

    #[test]
    fn sidecar_ignores_extra_fields() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("tp1_if.cf32");
        let mut value = serde_json::to_value(sidecar()).unwrap();
        value["records"] = serde_json::json!(24_000);
        std::fs::write(sidecar_path(&clip), value.to_string()).unwrap();
        assert_eq!(read_sidecar(&clip).unwrap(), sidecar());
    }

    #[test]
    fn a_clip_at_another_rate_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("wide.cf32");
        let mut wide = sidecar();
        wide.sample_rate_hz = 48_000;
        write_sidecar(&clip, &wide).unwrap();
        let error = read_sidecar(&clip).unwrap_err().to_string();
        assert!(
            error.contains("48000 Hz") && error.contains("24000 Hz"),
            "{error}"
        );
    }

    #[test]
    fn a_missing_sidecar_names_its_path() {
        let error = read_sidecar(Path::new("/nonexistent/clip.cf32")).unwrap_err();
        assert!(
            error.to_string().contains("/nonexistent/clip.json"),
            "{error}"
        );
    }

    #[test]
    fn a_malformed_sidecar_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("bad.cf32");
        std::fs::write(sidecar_path(&clip), "{\"format\": 1}").unwrap();
        assert!(matches!(read_sidecar(&clip), Err(ClipError::Json { .. })));
    }
}
