//! Build script: with the `web-ui` feature, embed the React app's build
//! (`clients/apps/scanner-web/dist`) so `p25 trunk --web` serves it under
//! `/app/` (#254). It writes `$OUT_DIR/web_ui_files.rs`, one
//! `include_bytes!` per file; when `dist/` is missing, that file holds a
//! `compile_error!` naming the command that builds it. Without the feature
//! it does nothing, so default, `--no-default-features` and Windows builds
//! never need Node.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The app's build, from this crate's directory.
const DIST: &str = "../../clients/apps/scanner-web/dist";

/// Where `--web` serves the app; Vite's `base` in the app's config.
const BASE: &str = "/app/";

/// The command that builds `dist/`, for the error.
const BUILD_COMMAND: &str = "pnpm -C clients install --frozen-lockfile && pnpm -C clients --filter @trunker/scanner-web build";

fn main() -> io::Result<()> {
    // Without this line Cargo re-runs the script on any change in the crate.
    println!("cargo::rerun-if-changed=build.rs");
    if env::var_os("CARGO_FEATURE_WEB_UI").is_none() {
        return Ok(());
    }
    let manifest = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").ok_or_else(|| missing("CARGO_MANIFEST_DIR"))?,
    );
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or_else(|| missing("OUT_DIR"))?);
    let dist = manifest.join(DIST);
    // A directory is scanned whole, so any rebuilt asset re-runs this.
    println!("cargo::rerun-if-changed={}", dist.display());
    let source = if dist.join("index.html").is_file() {
        embed(&dist)?
    } else {
        format!(
            "compile_error!(\"the web-ui feature embeds clients/apps/scanner-web/dist, which is missing: build it first with `{BUILD_COMMAND}` (Node 22.18+ and pnpm 12)\");\n\
             pub const WEB_UI_FILES: &[StaticFile] = &[];\n"
        )
    };
    fs::write(out.join("web_ui_files.rs"), source)
}

/// The generated `WEB_UI_FILES`, every file of `dist` under [`BASE`];
/// `index.html` is served at the base itself.
fn embed(dist: &Path) -> io::Result<String> {
    let mut files = Vec::new();
    collect(dist, dist, &mut files)?;
    files.sort();
    let mut source = String::from("pub const WEB_UI_FILES: &[StaticFile] = &[\n");
    for (relative, path) in files {
        let served = if relative == "index.html" {
            BASE.to_owned()
        } else {
            format!("{BASE}{relative}")
        };
        let content_type = content_type(&relative);
        let _ = writeln!(
            source,
            "    StaticFile {{ path: {served:?}, content_type: {content_type:?}, body: include_bytes!({:?}) }},",
            path.display().to_string()
        );
    }
    source.push_str("];\n");
    Ok(source)
}

/// Every file under `directory`, as (path relative to `root` with `/`, absolute path).
fn collect(root: &Path, directory: &Path, files: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.is_dir() {
            collect(root, &path, files)?;
        } else if let Ok(relative) = path.strip_prefix(root) {
            let relative = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            files.push((relative, fs::canonicalize(&path)?));
        }
    }
    Ok(())
}

/// The `Content-Type` of a built file, by extension.
fn content_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, extension)| extension) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn missing(name: &str) -> io::Error {
    io::Error::other(format!("cargo did not set {name}"))
}
