//! Clip sets: the IF clips a sweep tunes on, and where they come from
//! (#172).
//!
//! A clip set is a JSON file naming recordings and the channels to cut
//! from them as 24 kHz IF clips. Each clip is tagged `tune` (a sweep
//! optimises on it) or `holdout` (a sweep only checks that it does not
//! regress), and has a role, `control` or `voice`. Clips live in the set's
//! `clip_dir` as `<name>.cf32` with a sidecar `<name>.json`;
//! [`ensure`] cuts the ones that are missing or stale. See docs/TUNING.md.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

use super::IqFormat;
use super::filter::{self, ClipRequest};
use crate::params::ReceiverParams;

/// A recording clips are cut from.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recording {
    /// The recording; relative to the clip set file.
    pub path: PathBuf,
    /// Sample format (a WAV is recognised by its header).
    #[serde(default)]
    pub format: IqFormat,
    /// Sample rate in hertz; a WAV header gives its own.
    #[serde(default)]
    pub sample_rate_hz: Option<u32>,
    /// Centre frequency in hertz; an SDRconnect WAV name gives its own.
    #[serde(default)]
    pub center_frequency_hz: Option<u64>,
    /// Free text for the reader.
    #[serde(default)]
    pub note: Option<String>,
}

/// What a clip carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ClipRole {
    /// A control channel: scored on TSBKs.
    Control,
    /// A voice channel: scored on voice frames.
    Voice,
}

/// How a sweep uses a clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClipTag {
    /// The sweep's objective is measured on it.
    Tune,
    /// Never optimised on; a point that regresses it is rejected.
    Holdout,
}

impl ClipTag {
    /// The tag's name in JSON.
    pub fn name(self) -> &'static str {
        match self {
            Self::Tune => "tune",
            Self::Holdout => "holdout",
        }
    }
}

impl ClipRole {
    /// The role's name in JSON.
    pub fn name(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Voice => "voice",
        }
    }

    /// The parameters production decodes a channel of this role with: a
    /// voice channel's tracking loops are slower (#201).
    pub fn production_params(self) -> ReceiverParams {
        match self {
            Self::Control => ReceiverParams::production(),
            Self::Voice => ReceiverParams::production_voice(),
        }
    }
}

/// One clip of a set.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipEntry {
    /// Name, unique in the set; the clip's file name without `.cf32`.
    pub name: String,
    /// Key of its recording in the set's `recordings`.
    pub recording: String,
    /// RF frequency of the channel, in hertz.
    pub frequency_hz: u64,
    /// Control or voice.
    pub role: ClipRole,
    /// Tune or holdout.
    pub tag: ClipTag,
    /// Seconds of the recording skipped before the clip.
    #[serde(default)]
    pub start_seconds: f64,
    /// Length of the clip in seconds; the rest of the recording if absent.
    #[serde(default)]
    pub seconds: Option<f64>,
    /// Free text for the reader.
    #[serde(default)]
    pub note: Option<String>,
}

/// A clip set file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipSet {
    /// Where the clips are kept; relative to the clip set file.
    pub clip_dir: PathBuf,
    /// The recordings, by key.
    pub recordings: BTreeMap<String, Recording>,
    /// The clips.
    pub clips: Vec<ClipEntry>,
    /// Free text for the reader.
    #[serde(default)]
    pub note: Option<String>,
}

/// Errors loading a clip set or choosing clips from it.
#[derive(Debug, Error)]
pub enum ClipSetError {
    /// The file could not be read.
    #[error("cannot read clip set {path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The I/O error.
        source: std::io::Error,
    },
    /// The file is not a clip set.
    #[error("clip set {path} is not valid: {message}")]
    Json {
        /// The file.
        path: PathBuf,
        /// What serde reported.
        message: String,
    },
    /// A clip's name is not a plain file name.
    #[error("clip name '{0}' must be letters, digits, '_', '-' or '.' and not start with '.'")]
    BadName(String),
    /// Two clips share a name.
    #[error("clip name '{0}' is used twice")]
    DuplicateName(String),
    /// A clip names a recording the set does not have.
    #[error("clip '{clip}' names recording '{recording}'; the set has: {known}")]
    UnknownRecording {
        /// The clip.
        clip: String,
        /// The recording key it gave.
        recording: String,
        /// The keys the set has, comma-separated.
        known: String,
    },
    /// A clip's time range is not a range.
    #[error(
        "clip '{clip}': start_seconds {start_seconds} must be >= 0 and seconds {seconds:?} > 0"
    )]
    BadRange {
        /// The clip.
        clip: String,
        /// Its start, in seconds.
        start_seconds: f64,
        /// Its length, in seconds.
        seconds: Option<f64>,
    },
    /// A clip asked for is not in the set.
    #[error("no clip '{name}' in the clip set; it has: {known}")]
    UnknownClip {
        /// The name asked for.
        name: String,
        /// The names the set has, comma-separated.
        known: String,
    },
}

impl ClipSet {
    /// Read and check the clip set at `path`; relative paths in it are
    /// made relative to the file's directory.
    pub fn load(path: &Path) -> Result<Self, ClipSetError> {
        let text = std::fs::read_to_string(path).map_err(|source| ClipSetError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&text, path)
    }

    /// Parse and check the text of the clip set file at `path`; relative
    /// paths in it are joined to the file's directory.
    pub fn parse(text: &str, path: &Path) -> Result<Self, ClipSetError> {
        let mut set: Self = serde_json::from_str(text).map_err(|error| ClipSetError::Json {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
        let base = path.parent().unwrap_or(Path::new(""));
        set.clip_dir = base.join(&set.clip_dir);
        for recording in set.recordings.values_mut() {
            recording.path = base.join(&recording.path);
        }
        set.check()?;
        Ok(set)
    }

    /// Names, recordings and ranges.
    fn check(&self) -> Result<(), ClipSetError> {
        let mut names = std::collections::BTreeSet::new();
        for clip in &self.clips {
            if !is_plain_name(&clip.name) {
                return Err(ClipSetError::BadName(clip.name.clone()));
            }
            if !names.insert(clip.name.as_str()) {
                return Err(ClipSetError::DuplicateName(clip.name.clone()));
            }
            if !self.recordings.contains_key(&clip.recording) {
                return Err(ClipSetError::UnknownRecording {
                    clip: clip.name.clone(),
                    recording: clip.recording.clone(),
                    known: join(self.recordings.keys()),
                });
            }
            let start_ok = clip.start_seconds.is_finite() && clip.start_seconds >= 0.0;
            let length_ok = clip.seconds.is_none_or(|s| s.is_finite() && s > 0.0);
            if !start_ok || !length_ok {
                return Err(ClipSetError::BadRange {
                    clip: clip.name.clone(),
                    start_seconds: clip.start_seconds,
                    seconds: clip.seconds,
                });
            }
        }
        Ok(())
    }

    /// The clips named, in that order; every clip if `names` is empty.
    pub fn select(&self, names: &[String]) -> Result<Vec<ClipEntry>, ClipSetError> {
        if names.is_empty() {
            return Ok(self.clips.clone());
        }
        names
            .iter()
            .map(|name| {
                self.clips
                    .iter()
                    .find(|clip| &clip.name == name)
                    .cloned()
                    .ok_or_else(|| ClipSetError::UnknownClip {
                        name: name.clone(),
                        known: join(self.clips.iter().map(|clip| &clip.name)),
                    })
            })
            .collect()
    }

    /// Where the clip `entry` is kept.
    pub fn clip_path(&self, entry: &ClipEntry) -> PathBuf {
        self.clip_dir.join(format!("{}.cf32", entry.name))
    }
}

/// Whether `name` is safe as a file name: letters, digits, `_`, `-`,
/// `.`, not empty and not starting with `.`.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// `items` joined with ", ".
fn join<T: AsRef<str>>(items: impl Iterator<Item = T>) -> String {
    items
        .map(|item| item.as_ref().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Cut every clip of `clips` that is missing or stale (see
/// [`super::probe::clip::is_fresh`]), or all of them with `force`, with
/// the decimator of `params`. Each recording is read once for all its
/// clips. Says what it does on `report`.
pub fn ensure(
    set: &ClipSet,
    clips: &[ClipEntry],
    params: &ReceiverParams,
    force: bool,
    report: &mut impl Write,
) -> anyhow::Result<()> {
    let mut by_recording: BTreeMap<&str, Vec<&ClipEntry>> = BTreeMap::new();
    for clip in clips {
        by_recording.entry(&clip.recording).or_default().push(clip);
    }
    for (key, entries) in by_recording {
        let Some(recording) = set.recordings.get(key) else {
            continue; // `check` proved every clip's recording exists.
        };
        let requests: Vec<ClipRequest> = entries
            .iter()
            .map(|entry| ClipRequest {
                path: set.clip_path(entry),
                frequency_hz: entry.frequency_hz,
                start_seconds: entry.start_seconds,
                seconds: entry.seconds,
            })
            .collect();
        filter::cut_stale(recording, &requests, params, force, report)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SET: &str = r#"{
        "clip_dir": "clips",
        "recordings": {
            "rush": {"path": "/data/rush.wav"},
            "old": {"path": "old.iq", "format": "cf32", "sample_rate_hz": 2400000,
                    "center_frequency_hz": 852350000}
        },
        "clips": [
            {"name": "rush_cc", "recording": "rush", "frequency_hz": 853450000,
             "role": "control", "tag": "tune"},
            {"name": "old_851850", "recording": "old", "frequency_hz": 851850000,
             "role": "voice", "tag": "holdout", "start_seconds": 10, "seconds": 20}
        ]
    }"#;

    #[test]
    fn a_clip_set_parses_with_paths_relative_to_its_file() {
        let set = ClipSet::parse(SET, Path::new("/sets/set.json")).unwrap();
        assert_eq!(set.clip_dir, Path::new("/sets/clips"));
        assert_eq!(set.recordings["rush"].path, Path::new("/data/rush.wav"));
        assert_eq!(set.recordings["old"].path, Path::new("/sets/old.iq"));
        assert_eq!(set.recordings["rush"].format, IqFormat::Cf32);
        let old = &set.clips[1];
        assert_eq!((old.role, old.tag), (ClipRole::Voice, ClipTag::Holdout));
        assert_eq!((old.start_seconds, old.seconds), (10.0, Some(20.0)));
        assert_eq!(set.clip_path(old), Path::new("/sets/clips/old_851850.cf32"));
    }

    #[test]
    fn select_keeps_the_order_asked_and_names_unknown_clips() {
        let set = ClipSet::parse(SET, Path::new("/set.json")).unwrap();
        let picked = set
            .select(&["old_851850".to_string(), "rush_cc".to_string()])
            .unwrap();
        assert_eq!(picked[0].name, "old_851850");
        assert_eq!(set.select(&[]).unwrap().len(), 2);
        let error = set.select(&["rush_c".to_string()]).unwrap_err().to_string();
        assert!(
            error.contains("rush_c") && error.contains("rush_cc"),
            "{error}"
        );
    }

    /// `SET` with `from` replaced by `to`, parsed.
    fn parse_changed(from: &str, to: &str) -> Result<ClipSet, ClipSetError> {
        assert!(SET.contains(from), "{from}");
        ClipSet::parse(&SET.replacen(from, to, 1), Path::new("/set.json"))
    }

    #[test]
    fn bad_clip_sets_are_refused_with_the_reason() {
        let cases = [
            ("\"rush_cc\"", "\"../x\"", "must be letters"),
            ("\"old_851850\"", "\"rush_cc\"", "used twice"),
            (
                "\"recording\": \"rush\"",
                "\"recording\": \"rsh\"",
                "has: old, rush",
            ),
            ("\"seconds\": 20", "\"seconds\": 0", "seconds Some(0.0)"),
            ("\"tag\": \"tune\"", "\"tag\": \"train\"", "unknown variant"),
            (
                "\"role\": \"control\"",
                "\"role\": \"control\", \"gain\": 1",
                "unknown field",
            ),
        ];
        for (from, to, expected) in cases {
            let error = parse_changed(from, to).unwrap_err().to_string();
            assert!(error.contains(expected), "{to}: {error}");
        }
    }

    #[test]
    fn invalid_json_names_the_clip_set_file() {
        let error = ClipSet::parse("{", Path::new("/sets/set.json"))
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("clip set /sets/set.json is not valid"),
            "{error}"
        );
    }

    #[test]
    fn role_and_tag_names_are_the_json_names() {
        for role in [ClipRole::Control, ClipRole::Voice] {
            let parsed: ClipRole = serde_json::from_value(serde_json::json!(role.name())).unwrap();
            assert_eq!(parsed, role);
        }
        for tag in [ClipTag::Tune, ClipTag::Holdout] {
            let parsed: ClipTag = serde_json::from_value(serde_json::json!(tag.name())).unwrap();
            assert_eq!(parsed, tag);
        }
    }

    #[test]
    fn a_missing_clip_set_names_its_path() {
        let error = ClipSet::load(Path::new("/nonexistent/set.json")).unwrap_err();
        assert!(
            error.to_string().contains("/nonexistent/set.json"),
            "{error}"
        );
    }
}
