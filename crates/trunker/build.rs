//! Link the SDRplay API library when the `sdrplay` feature is on.
//!
//! The target is read from `CARGO_CFG_TARGET_*` (not `cfg!`, which would
//! describe the build host). A missing library directory is a warning,
//! not an error, so `cargo check` still works without the API installed.
//!
//! - Windows: `%SDRPLAY_API_DIR%\{x64,arm64}`, default
//!   `C:\Program Files\SDRplay\API`, linking `sdrplay_api.lib`. At run
//!   time `sdrplay_api.dll` must be next to `p25.exe` or on `PATH`.
//! - Other targets: `$SDRPLAY_API_DIR/lib`, default `/usr/local/lib`,
//!   linking `libsdrplay_api.so`.

use std::env;
use std::path::PathBuf;

/// Default SDRplay API install directory on Windows.
const WINDOWS_DEFAULT_DIR: &str = r"C:\Program Files\SDRplay\API";

/// Default SDRplay library directory on Linux and macOS.
const UNIX_DEFAULT_LIB_DIR: &str = "/usr/local/lib";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SDRPLAY_API_DIR");
    if env::var_os("CARGO_FEATURE_SDRPLAY").is_none() {
        return;
    }
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let api_dir = env::var_os("SDRPLAY_API_DIR").map(PathBuf::from);
    let lib_dir = if target_os == "windows" {
        // The bindings are 64-bit only (see sdrplay_ffi.rs), so there is
        // no x86 arm.
        let arch_dir = match target_arch.as_str() {
            "aarch64" => "arm64",
            _ => "x64",
        };
        // Join with a backslash so the path is right even when a Linux
        // host cross-checks the Windows target.
        let base = api_dir.unwrap_or_else(|| PathBuf::from(WINDOWS_DEFAULT_DIR));
        PathBuf::from(format!(r"{}\{arch_dir}", base.display()))
    } else {
        api_dir.map_or_else(
            || PathBuf::from(UNIX_DEFAULT_LIB_DIR),
            |dir| dir.join("lib"),
        )
    };
    if !lib_dir.is_dir() {
        println!(
            "cargo:warning=SDRplay API library directory {} not found; \
             install the SDRplay API 3.15 or set SDRPLAY_API_DIR",
            lib_dir.display()
        );
    }
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=dylib=sdrplay_api");
}
