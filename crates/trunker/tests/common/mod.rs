//! Shared lookup for the git-ignored sample files used by `#[ignore]` tests.
//!
//! A test that needs a sample asks [`require_sample`] for it. When the file
//! is missing the test fails, naming the path and the environment variable
//! that overrides it, so `cargo test -- --ignored` never reports a pass
//! without checking anything. Set `TRUNKER_ALLOW_MISSING_SAMPLES=1` to turn
//! those failures into visible `SKIPPED:` lines on stderr instead.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Environment variable that turns a missing sample into a skip.
const ALLOW_MISSING_VARIABLE: &str = "TRUNKER_ALLOW_MISSING_SAMPLES";

/// A sample file and the environment variable that overrides its location.
pub struct Sample {
    /// Default location, relative to the workspace root.
    pub path: &'static str,
    /// Environment variable holding an alternative full path.
    pub variable: &'static str,
}

impl Sample {
    /// The override from `variable` if set, else `path` under the workspace root.
    pub fn resolve(&self) -> PathBuf {
        std::env::var_os(self.variable)
            .map_or_else(|| workspace_root().join(self.path), PathBuf::from)
    }
}

/// The workspace root: two levels above this crate's manifest directory.
fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crates/trunker sits two levels below the workspace root")
}

/// Path to `sample`, or `None` (after printing `SKIPPED:`) when it is missing
/// and `TRUNKER_ALLOW_MISSING_SAMPLES=1` is set.
///
/// # Panics
///
/// Panics when the sample is missing and skipping is not allowed.
pub fn require_sample(sample: &Sample) -> Option<PathBuf> {
    let allow_missing = std::env::var(ALLOW_MISSING_VARIABLE).is_ok_and(|value| value == "1");
    check_sample(sample, allow_missing)
}

/// [`require_sample`] with the skip decision passed in, so it can be tested.
fn check_sample(sample: &Sample, allow_missing: bool) -> Option<PathBuf> {
    let path = sample.resolve();
    if path.exists() {
        return Some(path);
    }
    assert!(
        allow_missing,
        "sample file missing: {}. Set {} to its location, \
         or set {ALLOW_MISSING_VARIABLE}=1 to skip.",
        path.display(),
        sample.variable,
    );
    // The test harness names each test's thread after the test.
    let thread = std::thread::current();
    let test_name = thread.name().unwrap_or("unknown test");
    // Write to stderr directly, in one call: the harness captures `eprintln!`
    // output of passing tests, which would hide the skip without `--nocapture`.
    let line = format!("SKIPPED: {test_name}: missing {}\n", path.display());
    let _ = std::io::stderr().write_all(line.as_bytes());
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A variable no one sets, so `resolve` uses the default path.
    const UNSET_VARIABLE: &str = "TRUNKER_TEST_SAMPLE_NEVER_SET";

    const PRESENT: Sample = Sample {
        path: "Cargo.toml",
        variable: UNSET_VARIABLE,
    };

    const MISSING: Sample = Sample {
        path: "samples/iq/no_such_sample.iq",
        variable: UNSET_VARIABLE,
    };

    #[test]
    fn present_sample_resolves_under_workspace_root() {
        let path = check_sample(&PRESENT, false).expect("Cargo.toml exists");
        assert!(path.exists());
        let root = path.parent().expect("Cargo.toml has a parent directory");
        assert!(root.join("crates/trunker/Cargo.toml").exists());
    }

    #[test]
    fn missing_sample_is_skipped_when_allowed() {
        assert_eq!(check_sample(&MISSING, true), None);
    }

    #[test]
    #[should_panic(expected = "no_such_sample.iq. Set TRUNKER_TEST_SAMPLE_NEVER_SET")]
    fn missing_sample_fails_by_default() {
        check_sample(&MISSING, false);
    }
}
