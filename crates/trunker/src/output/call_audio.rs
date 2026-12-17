//! File names for per-call audio recordings.
//!
//! A recording is named `{output_dir}/{talkgroup}_{call_id}.{ext}`. The
//! call id comes from the call stream, so names depend only on the decoded
//! signal: a file decode gives the same names on every run, and no two
//! calls of one run share a name.
//!
//! Call ids restart at 1 with each run, so a file left in the directory by
//! an earlier run is never overwritten: the recording takes the first free
//! `{talkgroup}_{call_id}_{n}.{ext}` instead.
//!
//! The output directory is created on demand. No rotation or cleanup
//! (Unix philosophy: user manages disk).

use std::fs;
use std::path::{Path, PathBuf};

use crate::call_tracker::CallId;
use crate::p25::types::TalkgroupId;

/// Highest numbered suffix tried when a recording name is already taken.
const MAX_NAME_SUFFIX: u32 = 999;

/// Choose an unused path for a call recording, creating `output_dir` if
/// it does not exist.
///
/// The existence check and the later file creation are not atomic: two
/// processes recording into one directory at once can still collide.
///
/// Returns an error if the directory cannot be created or every numbered
/// alternative up to [`MAX_NAME_SUFFIX`] is taken.
pub fn call_audio_path(
    output_dir: &Path,
    talkgroup: TalkgroupId,
    call_id: CallId,
    extension: &str,
) -> std::io::Result<PathBuf> {
    fs::create_dir_all(output_dir)?;
    let stem = format!("{}_{}", talkgroup.value(), call_id.value());
    let first = output_dir.join(format!("{stem}.{extension}"));
    if !first.exists() {
        return Ok(first);
    }
    (1..=MAX_NAME_SUFFIX)
        .map(|n| output_dir.join(format!("{stem}_{n}.{extension}")))
        .find(|path| !path.exists())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "{stem}.{extension} and its {MAX_NAME_SUFFIX} numbered alternatives \
                     already exist in {}",
                    output_dir.display()
                ),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path_in(dir: &Path, talkgroup: u16, call_id: u64, extension: &str) -> PathBuf {
        call_audio_path(
            dir,
            TalkgroupId::new(talkgroup),
            CallId::new(call_id),
            extension,
        )
        .unwrap()
    }

    #[test]
    fn name_is_talkgroup_and_call_id() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            path_in(dir.path(), 100, 7, "wav"),
            dir.path().join("100_7.wav")
        );
        assert_eq!(
            path_in(dir.path(), 65535, 12, "opus"),
            dir.path().join("65535_12.opus")
        );
    }

    #[test]
    fn name_is_the_same_on_every_call() {
        let dir = tempfile::tempdir().unwrap();
        let first = path_in(dir.path(), 100, 7, "wav");
        assert_eq!(
            path_in(dir.path(), 100, 7, "wav"),
            first,
            "nothing written yet"
        );
    }

    #[test]
    fn same_talkgroup_calls_get_distinct_names() {
        let dir = tempfile::tempdir().unwrap();
        assert_ne!(
            path_in(dir.path(), 100, 1, "wav"),
            path_in(dir.path(), 100, 2, "wav")
        );
    }

    #[test]
    fn creates_missing_output_directory() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("recordings").join("site12");
        let path = path_in(&nested, 100, 1, "wav");
        assert!(nested.is_dir());
        assert_eq!(path.parent(), Some(nested.as_path()));
    }

    #[test]
    fn existing_file_is_never_reused() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("100_1.wav"), b"earlier run").unwrap();
        fs::write(dir.path().join("100_1_1.wav"), b"earlier run").unwrap();

        assert_eq!(
            path_in(dir.path(), 100, 1, "wav"),
            dir.path().join("100_1_2.wav")
        );
        assert_eq!(
            path_in(dir.path(), 100, 1, "opus"),
            dir.path().join("100_1.opus"),
            "another extension is another name"
        );
    }

    #[test]
    fn error_when_every_alternative_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("100_1.wav"), b"").unwrap();
        for n in 1..=MAX_NAME_SUFFIX {
            fs::write(dir.path().join(format!("100_1_{n}.wav")), b"").unwrap();
        }

        let error =
            call_audio_path(dir.path(), TalkgroupId::new(100), CallId::new(1), "wav").unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(error.to_string().contains("100_1.wav"), "{error}");
    }

    #[test]
    fn error_when_output_directory_cannot_be_created() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not_a_directory");
        fs::write(&file, b"").unwrap();

        let result = call_audio_path(&file, TalkgroupId::new(100), CallId::new(1), "wav");

        assert!(result.is_err());
    }
}
