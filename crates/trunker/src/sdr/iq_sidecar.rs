//! The JSON sidecar of an IQ recording (`--record-iq`, #144).
//!
//! A recording `capture.wav` gets `capture.wav.json` next to it: what the
//! radio was set to, when the recording ran, and how many samples were
//! written, dropped and clipped. The sidecar is written when recording
//! starts (`complete: false`) and again when it ends, so a recording cut
//! short by a crash still names its centre frequency.
//!
//! It never holds a device serial number.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::error::SidecarError;
use super::passband::Passband;

/// The sidecar's `format` value, which marks a JSON file as one of ours.
pub const SIDECAR_FORMAT: &str = "trunker-iq-recording";

/// The sidecar layout's version.
pub const SIDECAR_VERSION: u32 = 1;

/// Extension appended to the recording's file name for its sidecar.
const SIDECAR_EXTENSION: &str = ".json";

/// The sidecar path for the recording at `recording`: its full file
/// name with `.json` appended (`capture.wav` → `capture.wav.json`).
pub fn sidecar_path(recording: &Path) -> PathBuf {
    let mut name = recording.as_os_str().to_owned();
    name.push(SIDECAR_EXTENSION);
    PathBuf::from(name)
}

/// What a live radio was set to: everything a recording of it needs to
/// be decoded or compared later. No serial number.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RadioDescription {
    /// Tuned centre frequency, in hertz.
    pub center_frequency_hz: u64,
    /// Sample rate, in complex samples per second.
    pub sample_rate_hz: u32,
    /// Driver: `sdrplay_api`, or `soapysdr/<driver key>`.
    pub driver: String,
    /// Device model, such as `RSPdx-R2`, when the driver reports one.
    pub model: Option<String>,
    /// Antenna port, or `None` for the driver's default.
    pub antenna: Option<String>,
    /// Reference oscillator correction in parts per million, where the
    /// driver takes one.
    pub ppm: Option<f64>,
    /// Gain and AGC settings.
    pub gain: GainSettings,
    /// The analog filter in front of the samples, as the live decode
    /// took it; a decode of the recording takes the same.
    pub passband: Passband,
}

/// Gain and AGC settings of a live radio, per driver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GainSettings {
    /// A SoapySDR device.
    Soapy {
        /// Manual gain in dB, or `None` under the driver's AGC.
        gain_db: Option<f64>,
        /// Device settings given with `--setting`, as `key=value`.
        settings: Vec<String>,
    },
    /// The native SDRplay source.
    Sdrplay {
        /// LNA state (0 is the most gain).
        lna_state: u8,
        /// IF gain reduction, in dB.
        if_gain_reduction_db: u8,
        /// Whether the hardware AGC runs.
        agc: bool,
        /// Tuner filter bandwidth, in kHz.
        bandwidth_khz: u32,
    },
}

/// Who made a recording: the trunker build.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildInfo {
    /// The trunker version.
    pub trunker_version: String,
    /// The git commit, when the build knows it.
    pub git_sha: Option<String>,
}

/// The sidecar file's contents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IqSidecar {
    /// Always [`SIDECAR_FORMAT`].
    pub format: String,
    /// Always [`SIDECAR_VERSION`].
    pub version: u32,
    /// The radio's settings.
    #[serde(flatten)]
    pub radio: RadioDescription,
    /// When recording started, `YYYY-MM-DDTHH:MM:SSZ` (UTC).
    pub start_time_utc: String,
    /// When recording ended (UTC), or `None` while it runs.
    pub end_time_utc: Option<String>,
    /// Whether the recording ended and its header was finalised.
    pub complete: bool,
    /// Complex samples in the file.
    pub samples_written: u64,
    /// Batches dropped because the writer fell behind.
    pub dropped_batches: u64,
    /// Complex samples in the dropped batches.
    pub dropped_samples: u64,
    /// Complex samples with a component clipped to the 16-bit range.
    pub clipped_samples: u64,
    /// Overflow events the radio reported (samples lost before trunker
    /// received them), when the source counts them.
    pub source_overflow_events: Option<u64>,
    /// The write error that stopped the recording early, if any.
    pub write_error: Option<String>,
    /// The trunker build that recorded it.
    #[serde(flatten)]
    pub build: BuildInfo,
}

impl IqSidecar {
    /// The sidecar of a recording that has just started at `start_time_utc`.
    pub fn started(radio: RadioDescription, build: BuildInfo, start_time_utc: String) -> Self {
        Self {
            format: SIDECAR_FORMAT.into(),
            version: SIDECAR_VERSION,
            radio,
            start_time_utc,
            end_time_utc: None,
            complete: false,
            samples_written: 0,
            dropped_batches: 0,
            dropped_samples: 0,
            clipped_samples: 0,
            source_overflow_events: None,
            write_error: None,
            build,
        }
    }

    /// Write the sidecar to `path` as pretty JSON.
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        let mut text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        text.push('\n');
        std::fs::write(path, text)
    }
}

/// The sidecar of the recording at `recording` as JSON, or `None` when
/// there is no sidecar or the JSON file there is not a trunker sidecar
/// (no `format` of [`SIDECAR_FORMAT`]).
fn read_sidecar(recording: &Path) -> Result<Option<serde_json::Value>, SidecarError> {
    let path = sidecar_path(recording);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SidecarError::Read(error)),
    };
    let value: serde_json::Value = serde_json::from_str(&text)?;
    if value.get("format").and_then(serde_json::Value::as_str) != Some(SIDECAR_FORMAT) {
        tracing::info!(
            path = %path.display(),
            "ignoring {}: not a trunker IQ sidecar",
            path.display()
        );
        return Ok(None);
    }
    Ok(Some(value))
}

/// The analog passband recorded in the sidecar of the recording at
/// `recording`, or `None` when there is no readable one.
/// [`read_center_frequency`] reports a broken sidecar; this only skips it.
pub fn read_passband(recording: &Path) -> Option<Passband> {
    let value = read_sidecar(recording).ok()??;
    serde_json::from_value(value.get("passband")?.clone()).ok()
}

/// The centre frequency in hertz from the sidecar of the recording at
/// `recording`, or `None` when there is no trunker sidecar there.
pub fn read_center_frequency(recording: &Path) -> Result<Option<u64>, SidecarError> {
    let Some(value) = read_sidecar(recording)? else {
        return Ok(None);
    };
    let field = value.get("center_frequency_hz");
    match field.and_then(serde_json::Value::as_u64) {
        Some(hz) if hz > 0 => Ok(Some(hz)),
        _ => Err(SidecarError::BadCenterFrequency {
            found: field.map_or_else(|| "nothing".into(), ToString::to_string),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn radio() -> RadioDescription {
        RadioDescription {
            center_frequency_hz: 852_453_125,
            sample_rate_hz: 6_000_000,
            driver: "sdrplay_api".into(),
            model: Some("RSPdx-R2".into()),
            antenna: Some("A".into()),
            ppm: Some(0.0),
            gain: GainSettings::Sdrplay {
                lna_state: 5,
                if_gain_reduction_db: 40,
                agc: false,
                bandwidth_khz: 5000,
            },
            passband: Passband::Analog {
                bandwidth_hz: 5_000_000,
            },
        }
    }

    fn build() -> BuildInfo {
        BuildInfo {
            trunker_version: "0.1.0".into(),
            git_sha: None,
        }
    }

    #[test]
    fn sidecar_path_appends_json_to_the_whole_name() {
        assert_eq!(
            sidecar_path(Path::new("/x/capture.wav")),
            Path::new("/x/capture.wav.json")
        );
        assert_eq!(sidecar_path(Path::new("rec")), Path::new("rec.json"));
    }

    #[test]
    fn sidecar_json_is_flat_and_round_trips() {
        let sidecar = IqSidecar::started(radio(), build(), "2026-12-19T10:00:00Z".into());
        let value = serde_json::to_value(&sidecar).unwrap();
        assert_eq!(value["format"], SIDECAR_FORMAT);
        assert_eq!(value["center_frequency_hz"], 852_453_125);
        assert_eq!(value["sample_rate_hz"], 6_000_000);
        assert_eq!(value["gain"]["kind"], "sdrplay");
        assert_eq!(value["gain"]["lna_state"], 5);
        assert_eq!(value["trunker_version"], "0.1.0");
        assert_eq!(value["passband"]["kind"], "analog");
        assert_eq!(value["passband"]["bandwidth_hz"], 5_000_000);
        assert_eq!(value["complete"], false);
        assert!(value.get("serial").is_none());
        let back: IqSidecar = serde_json::from_value(value).unwrap();
        assert_eq!(back, sidecar);
    }

    #[test]
    fn center_frequency_is_read_from_the_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let recording = dir.path().join("capture.wav");
        assert_eq!(read_center_frequency(&recording).unwrap(), None);
        let sidecar = IqSidecar::started(radio(), build(), "2026-12-19T10:00:00Z".into());
        sidecar.write(&sidecar_path(&recording)).unwrap();
        assert_eq!(
            read_center_frequency(&recording).unwrap(),
            Some(852_453_125)
        );
        assert_eq!(
            read_passband(&recording),
            Some(Passband::Analog {
                bandwidth_hz: 5_000_000
            })
        );
    }

    #[test]
    fn foreign_json_is_ignored_and_a_broken_sidecar_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let recording = dir.path().join("capture.wav");
        let path = sidecar_path(&recording);
        std::fs::write(&path, r#"{"tool":"other","center_frequency_hz":1}"#).unwrap();
        assert_eq!(read_center_frequency(&recording).unwrap(), None);
        assert_eq!(read_passband(&recording), None);

        std::fs::write(&path, r#"{"format":"trunker-iq-recording"}"#).unwrap();
        let err = read_center_frequency(&recording).unwrap_err();
        assert!(err.to_string().contains("nothing"), "{err}");

        std::fs::write(
            &path,
            r#"{"format":"trunker-iq-recording","center_frequency_hz":0}"#,
        )
        .unwrap();
        assert!(read_center_frequency(&recording).is_err());

        std::fs::write(&path, "{ not json").unwrap();
        let err = read_center_frequency(&recording).unwrap_err();
        assert!(matches!(err, SidecarError::Json(_)), "{err}");
        assert_eq!(read_passband(&recording), None);
    }
}
