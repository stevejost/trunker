//! IF clips: one channel's 24 kHz IF as CF32, with a JSON sidecar.
//!
//! A clip `x.cf32` has its sidecar at `x.json`. The probe's TP1 writes
//! exactly this pair, so any TP1 output can be probed again with `--clip`
//! without the wideband file or the channelizer.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::debug::DebugModulation;
use crate::dsp::filter::DecimatingFilter;
use crate::params::DecimationParams;
use crate::pipeline::{CHANNEL_RATE, DecimationConfig, DecimationError};

/// The only clip sample format: interleaved little-endian f32 I/Q.
pub const CLIP_FORMAT: &str = "cf32";

/// Bytes per clip sample: two little-endian f32.
pub const CLIP_SAMPLE_BYTES: u64 = 8;

/// Revision of the decimator's code: bump it whenever the channelizer,
/// the filter design or the filtering itself changes in a way the taps
/// do not show, so every clip is cut again. 2: clips are cut by the
/// channelizer, as `p25 trunk` cuts its channels, not by an NCO and the
/// decimation cascade (#194). 3: the channelizer removes the receiver's
/// DC first (#169). 4: the DC estimate starts warm, from the mean of the
/// first samples (#169 review).
pub const DECIMATOR_REVISION: u32 = 4;

/// FNV-1a offset basis and prime (64 bit).
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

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
    /// Modulation the clip was decoded with.
    #[serde(default)]
    pub modulation: Option<DebugModulation>,
    /// Fingerprint of the decimator that cut the clip, as built (see
    /// [`decimator_fingerprint`]).
    pub decimator_fingerprint: String,
    /// The wideband recording the clip was cut from, if any.
    #[serde(default)]
    pub source: Option<ClipSource>,
    /// IF samples in the clip, if known (`p25 debug filter` records it,
    /// so a clip cut short is recognised).
    #[serde(default)]
    pub if_samples: Option<u64>,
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
    /// Recording sample at which the clip ends (exclusive); `None` for
    /// the end of the recording.
    #[serde(default)]
    pub end_sample: Option<u64>,
    /// Size of the recording in bytes, if known: a recording replaced
    /// under the same name is recognised.
    #[serde(default)]
    pub file_bytes: Option<u64>,
    /// Modification time of the recording, in nanoseconds since the Unix
    /// epoch, if known: a recording rewritten at the same size is
    /// recognised.
    #[serde(default)]
    pub modified_ns: Option<u64>,
}

/// A file's modification time, in nanoseconds since the Unix epoch.
pub fn modified_ns(metadata: &std::fs::Metadata) -> Option<u64> {
    let since_epoch = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    u64::try_from(since_epoch.as_nanos()).ok()
}

/// A fingerprint of the decimator from `source_rate` (hertz) to the IF
/// that `params` builds: 16 hex digits of an FNV-1a hash of
/// [`DECIMATOR_REVISION`], each stage's factor and the bits of its taps.
/// A clip records it, so a clip cut by another decimator, from changed
/// parameters or changed code, is recognised.
pub fn decimator_fingerprint(
    source_rate: u32,
    params: &DecimationParams,
) -> Result<String, DecimationError> {
    let decimation = DecimationConfig::compute_with(source_rate, CHANNEL_RATE, params)?;
    Ok(filters_fingerprint(&decimation.filters()))
}

/// The fingerprint of a cascade of `filters` (see
/// [`decimator_fingerprint`]).
fn filters_fingerprint(filters: &[DecimatingFilter]) -> String {
    let mut words = vec![u64::from(DECIMATOR_REVISION)];
    for filter in filters {
        words.push(filter.decimation_factor() as u64);
        words.extend(filter.coefficients().iter().map(|c| u64::from(c.to_bits())));
    }
    let hash = words
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .fold(FNV_OFFSET_BASIS, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
        });
    format!("{hash:016x}")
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

/// The path recorded for a clip's source recording: the canonical
/// absolute path, so one recording reached by a relative path in one plan
/// and an absolute path in another matches. Falls back to the path as
/// given when it cannot be resolved (for example, the file is missing).
pub fn source_path_string(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

/// Whether `clip` holds what `wanted` describes: its sidecar reads, its
/// channel, decimator and source (path, size, modification time, centre,
/// rate and range) match, and its data file has the `if_samples` the
/// sidecar records. A clip that is not fresh is cut again.
pub fn is_fresh(clip: &Path, wanted: &ClipSidecar) -> bool {
    let Ok(found) = read_sidecar(clip) else {
        return false;
    };
    let data_bytes = std::fs::metadata(clip).map(|meta| meta.len()).ok();
    found.frequency_hz == wanted.frequency_hz
        && found.decimator_fingerprint == wanted.decimator_fingerprint
        && found.source == wanted.source
        && matches!(
            (found.if_samples, data_bytes),
            (Some(samples), Some(bytes)) if samples * CLIP_SAMPLE_BYTES == bytes
        )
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
            modulation: Some(DebugModulation::Cqpsk),
            decimator_fingerprint: "0123456789abcdef".to_string(),
            source: Some(ClipSource {
                path: "wideband.iq".to_string(),
                center_frequency_hz: Some(852_350_000),
                sample_rate_hz: 2_400_000,
                start_sample: 0,
                end_sample: Some(4_800_000),
                file_bytes: Some(19_200_000),
                modified_ns: Some(1_766_000_000_000_000_000),
            }),
            if_samples: Some(3),
        }
    }

    #[test]
    fn source_path_is_the_same_for_relative_and_absolute_forms() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rec.iq");
        std::fs::write(&file, b"x").unwrap();
        let roundabout = dir.path().join(".").join("rec.iq");
        assert_eq!(source_path_string(&file), source_path_string(&roundabout));
        let missing = dir.path().join("missing.iq");
        assert_eq!(source_path_string(&missing), missing.display().to_string());
    }

    /// Write `sidecar()` and a data file of `samples` IF samples.
    fn write_clip(dir: &Path, samples: u64) -> PathBuf {
        let clip = dir.join("cut.cf32");
        std::fs::write(&clip, vec![0u8; (samples * CLIP_SAMPLE_BYTES) as usize]).unwrap();
        write_sidecar(&clip, &sidecar()).unwrap();
        clip
    }

    #[test]
    fn a_complete_clip_is_fresh() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_fresh(&write_clip(dir.path(), 3), &sidecar()));
    }

    #[test]
    fn a_clip_cut_by_another_decimator_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let clip = write_clip(dir.path(), 3);
        let mut wanted = sidecar();
        wanted.decimator_fingerprint = "fedcba9876543210".to_string();
        assert!(!is_fresh(&clip, &wanted));
    }

    #[test]
    fn a_clip_of_another_range_channel_or_recording_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let clip = write_clip(dir.path(), 3);
        let changes: [fn(&mut ClipSidecar); 5] = [
            |s| s.frequency_hz = Some(851_825_000),
            |s| s.source.as_mut().unwrap().start_sample = 1,
            |s| s.source.as_mut().unwrap().end_sample = None,
            |s| s.source.as_mut().unwrap().file_bytes = Some(1),
            |s| s.source.as_mut().unwrap().modified_ns = Some(1),
        ];
        for change in changes {
            let mut wanted = sidecar();
            change(&mut wanted);
            assert!(!is_fresh(&clip, &wanted), "{wanted:?}");
        }
    }

    #[test]
    fn the_decimator_fingerprint_follows_the_decimator_as_built() {
        let defaults = DecimationParams::default();
        let base = decimator_fingerprint(2_400_000, &defaults).unwrap();
        assert_eq!(base.len(), 16);
        assert_eq!(decimator_fingerprint(2_400_000, &defaults).unwrap(), base);
        assert_ne!(decimator_fingerprint(6_000_000, &defaults).unwrap(), base);
        let changes: [fn(&mut DecimationParams); 3] = [
            |p| p.cutoff_hz = 6_000.0,
            |p| p.primary_ref_taps = 203.0,
            |p| p.max_stage_factor = 5,
        ];
        for change in changes {
            let mut params = defaults;
            change(&mut params);
            assert_ne!(decimator_fingerprint(2_400_000, &params).unwrap(), base);
        }
        assert!(decimator_fingerprint(2_000_000, &defaults).is_err());
    }

    #[test]
    fn the_fingerprint_hashes_the_taps_themselves() {
        // Same structure, taps a hair apart: as after a change to the
        // filter design code that no parameter shows.
        let cascade = |cutoff_hz| [DecimatingFilter::new(cutoff_hz, 240_000.0, 61, 10)];
        assert_eq!(
            filters_fingerprint(&cascade(6_250.0)),
            filters_fingerprint(&cascade(6_250.0))
        );
        assert_ne!(
            filters_fingerprint(&cascade(6_250.0)),
            filters_fingerprint(&cascade(6_250.5))
        );
    }

    #[test]
    fn modification_time_reads_from_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"x").unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        assert!(modified_ns(&metadata).is_some_and(|ns| ns > 0));
    }

    #[test]
    fn a_truncated_or_missing_clip_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_fresh(&write_clip(dir.path(), 2), &sidecar()));
        assert!(!is_fresh(&dir.path().join("none.cf32"), &sidecar()));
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
