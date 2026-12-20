//! The JSON sidecar of an IQ recording (`--record-iq`, #144).
//!
//! A recording `capture.wav` gets `capture.wav.json` next to it: what the
//! radio was set to, when the recording ran, and how many samples were
//! written, dropped (and where) and clipped. The sidecar is created when
//! recording starts (`complete: false`), never replacing a file, and
//! rewritten when it ends, so a recording cut short by a crash still
//! names its centre frequency.
//!
//! It never holds a device serial number.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::error::{SdrError, SidecarError};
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
    /// Centre frequency in hertz as the driver reports it back, which a
    /// PLL may round; `None` when the driver is not asked (`sdrplay_api`).
    pub device_center_frequency_hz: Option<f64>,
    /// Sample rate as the driver reports it back, which some drivers
    /// substitute; `None` when the driver is not asked (`sdrplay_api`).
    pub device_sample_rate_hz: Option<f64>,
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

/// Samples missing from a recording because the writer fell behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingGap {
    /// The file's sample (counted from 0) that the gap comes just before.
    pub file_sample_offset: u64,
    /// Complex samples missing there.
    pub samples: u64,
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
    /// Whether the recording ended and its header was finalised. It says
    /// nothing about losses: see `write_error`, the dropped counts and
    /// `gaps`.
    pub complete: bool,
    /// Complex samples in the file.
    pub samples_written: u64,
    /// Batches dropped because the writer fell behind.
    pub dropped_batches: u64,
    /// Complex samples in the dropped batches.
    pub dropped_samples: u64,
    /// Where the dropped samples are missing: the first
    /// [`super::iq_recorder::MAX_LISTED_GAPS`] places.
    pub gaps: Vec<RecordingGap>,
    /// Complex samples with a component clipped to the 16-bit range.
    pub clipped_samples: u64,
    /// Overflow events the radio reported (samples lost before trunker
    /// received them, so missing from the decode too), when the source
    /// counts them.
    pub source_overflow_events: Option<u64>,
    /// ADC power overload events the radio reported, when it reports
    /// them (the native SDRplay source).
    pub adc_overload_events: Option<u64>,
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
            gaps: Vec::new(),
            clipped_samples: 0,
            source_overflow_events: None,
            adc_overload_events: None,
            write_error: None,
            build,
        }
    }

    /// Create the sidecar at `path` as pretty JSON, failing with
    /// [`ErrorKind::AlreadyExists`] if a file is there. A file it cannot
    /// finish writing is removed.
    pub fn create(&self, path: &Path) -> std::io::Result<()> {
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        self.write_to(file).inspect_err(|_| {
            // Best effort: the write error matters more.
            let _ = std::fs::remove_file(path);
        })
    }

    /// Replace the sidecar at `path` with this one, as pretty JSON.
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        self.write_to(File::create(path)?)
    }

    /// Write the sidecar into `file`.
    fn write_to(&self, mut file: File) -> std::io::Result<()> {
        let mut text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        text.push('\n');
        file.write_all(text.as_bytes())
    }
}

/// What a decode of a recording takes from its sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct RecordingHead {
    /// Tuned centre frequency, in hertz; never 0.
    pub center_frequency_hz: u64,
    /// The analog passband the live decode used.
    pub passband: Passband,
}

/// Read the sidecar of the recording at `recording`: `None` when there
/// is none, or when the JSON file there is not a trunker sidecar (no
/// `format` of [`SIDECAR_FORMAT`]; logged).
///
/// A trunker sidecar that cannot be read, or lacks a usable centre
/// frequency or passband, fails with [`SdrError::Sidecar`].
pub fn read_recording_head(recording: &Path) -> Result<Option<RecordingHead>, SdrError> {
    let path = sidecar_path(recording);
    parse_head(&path).map_err(|source| SdrError::Sidecar { path, source })
}

fn parse_head(path: &Path) -> Result<Option<RecordingHead>, SidecarError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SidecarError::Read(error)),
    };
    let value: serde_json::Value = serde_json::from_str(&text)?;
    if value.get("format").and_then(serde_json::Value::as_str) != Some(SIDECAR_FORMAT) {
        tracing::info!(
            path = %path.display(),
            "ignoring a JSON file that is not a trunker IQ sidecar"
        );
        return Ok(None);
    }
    let head: RecordingHead = serde_json::from_value(value)?;
    if head.center_frequency_hz == 0 {
        return Err(SidecarError::ZeroCenterFrequency);
    }
    Ok(Some(head))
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
            device_center_frequency_hz: None,
            device_sample_rate_hz: None,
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
    fn create_never_replaces_a_file_and_write_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.wav.json");
        let sidecar = IqSidecar::started(radio(), build(), "2026-12-19T10:00:00Z".into());
        sidecar.create(&path).unwrap();
        let err = sidecar.create(&path).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        let mut finished = sidecar.clone();
        finished.complete = true;
        finished.gaps.push(RecordingGap {
            file_sample_offset: 65_536,
            samples: 131_072,
        });
        finished.write(&path).unwrap();
        let back: IqSidecar =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back, finished);
    }

    #[test]
    fn the_head_is_read_from_the_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let recording = dir.path().join("capture.wav");
        assert_eq!(read_recording_head(&recording).unwrap(), None);
        let sidecar = IqSidecar::started(radio(), build(), "2026-12-19T10:00:00Z".into());
        sidecar.create(&sidecar_path(&recording)).unwrap();
        assert_eq!(
            read_recording_head(&recording).unwrap(),
            Some(RecordingHead {
                center_frequency_hz: 852_453_125,
                passband: Passband::Analog {
                    bandwidth_hz: 5_000_000
                },
            })
        );
    }

    /// The error reading a sidecar holding `json`.
    fn head_error(json: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let recording = dir.path().join("capture.wav");
        std::fs::write(sidecar_path(&recording), json).unwrap();
        let err = read_recording_head(&recording).unwrap_err();
        assert!(matches!(err, SdrError::Sidecar { .. }), "{err}");
        let message = err.to_string();
        assert!(message.contains("capture.wav.json"), "{message}");
        message
    }

    #[test]
    fn foreign_json_is_ignored_and_a_broken_sidecar_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let recording = dir.path().join("capture.wav");
        std::fs::write(
            sidecar_path(&recording),
            r#"{"tool":"other","center_frequency_hz":"1"}"#,
        )
        .unwrap();
        assert_eq!(read_recording_head(&recording).unwrap(), None);

        let flat = r#""passband":{"kind":"flat"}"#;
        let message = head_error(&format!(r#"{{"format":"trunker-iq-recording",{flat}}}"#));
        assert!(message.contains("center_frequency_hz"), "{message}");
        let message = head_error(&format!(
            r#"{{"format":"trunker-iq-recording","center_frequency_hz":0,{flat}}}"#
        ));
        assert!(message.contains("is 0"), "{message}");
        let message =
            head_error(r#"{"format":"trunker-iq-recording","center_frequency_hz":852453125}"#);
        assert!(message.contains("passband"), "{message}");
        let message = head_error(
            r#"{"format":"trunker-iq-recording","center_frequency_hz":852453125,
                "passband":{"kind":"comb"}}"#,
        );
        assert!(message.contains("comb"), "{message}");
        let message = head_error("{ not json");
        assert!(message.contains("cannot be parsed"), "{message}");
    }
}
