//! The web app the gateway serves (`--app-dir`): scanner-web's build,
//! `clients/apps/scanner-web/dist`, read into memory at start-up and
//! served under [`APP_INDEX`], as `p25 --web` serves it with its `web-ui`
//! feature. The app opens `/wire` on its own origin, so served from here
//! it talks to the gateway.
//!
//! Only the files found at start-up are served, by exact path, so no
//! request can reach outside the directory.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Where the app's `index.html` is served: Vite's `base` in the app's
/// config.
pub const APP_INDEX: &str = "/app/";

/// The app's root without its slash, answered like [`APP_INDEX`].
const APP_ROOT: &str = "/app";

/// The app's entry page within its build directory.
const INDEX_FILE: &str = "index.html";

/// Why the app could not be read.
#[derive(Debug, Error)]
pub enum AppError {
    /// The directory or a file in it could not be read.
    #[error("cannot read the web app at {path}: {source}")]
    Read {
        /// What could not be read.
        path: PathBuf,
        /// Why.
        source: io::Error,
    },
    /// The directory has no `index.html`: not a built app.
    #[error(
        "{0} has no index.html; build the app first with \
         `pnpm -C clients install --frozen-lockfile && pnpm -C clients --filter @trunker/scanner-web build`"
    )]
    NoIndex(PathBuf),
}

/// One file of the app.
#[derive(Debug, PartialEq, Eq)]
pub struct AppFile {
    /// Its `Content-Type`.
    pub content_type: &'static str,
    /// Its bytes.
    pub body: Vec<u8>,
}

/// The app's files by request path; none without `--app-dir`.
#[derive(Debug, Default)]
pub struct AppFiles {
    files: BTreeMap<String, AppFile>,
}

impl AppFiles {
    /// Read every file of the built app in `directory`.
    pub fn load(directory: &Path) -> Result<Self, AppError> {
        if !directory.join(INDEX_FILE).is_file() {
            return Err(AppError::NoIndex(directory.to_owned()));
        }
        let mut found = Vec::new();
        collect(directory, directory, &mut found)?;
        let mut files = BTreeMap::new();
        for (relative, path) in found {
            let body = fs::read(&path).map_err(|source| AppError::Read { path, source })?;
            let served = if relative == INDEX_FILE {
                APP_INDEX.to_owned()
            } else {
                format!("{APP_INDEX}{relative}")
            };
            let content_type = content_type(&relative);
            files.insert(served, AppFile { content_type, body });
        }
        Ok(Self { files })
    }

    /// The file served at request path `path`.
    pub fn get(&self, path: &str) -> Option<&AppFile> {
        let path = if path == APP_ROOT { APP_INDEX } else { path };
        self.files.get(path)
    }

    /// Number of files.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether there is no app.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Every file under `directory`, as (path relative to `root` with `/`,
/// path).
fn collect(
    root: &Path,
    directory: &Path,
    files: &mut Vec<(String, PathBuf)>,
) -> Result<(), AppError> {
    let read_error = |source| AppError::Read {
        path: directory.to_owned(),
        source,
    };
    for entry in fs::read_dir(directory).map_err(read_error)? {
        let path = entry.map_err(read_error)?.path();
        if path.is_dir() {
            collect(root, &path, files)?;
        } else if let Ok(relative) = path.strip_prefix(root) {
            let relative = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            files.push((relative, path));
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
        Some("wasm") => "application/wasm",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_app(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("trunker-gateway-app-{name}-{}", std::process::id()));
        fs::create_dir_all(directory.join("assets")).unwrap();
        directory
    }

    #[test]
    fn a_built_app_is_served_under_app() {
        let directory = temporary_app("built");
        fs::write(directory.join("index.html"), "<html>").unwrap();
        fs::write(directory.join("assets/index-1.js"), "x").unwrap();
        let app = AppFiles::load(&directory).unwrap();
        fs::remove_dir_all(&directory).unwrap();
        assert_eq!(app.len(), 2);
        let index = app.get("/app/").unwrap();
        assert_eq!(index.content_type, "text/html; charset=utf-8");
        assert_eq!(app.get("/app"), Some(index));
        let script = app.get("/app/assets/index-1.js").unwrap();
        assert_eq!(script.body, b"x");
        assert!(app.get("/app/../index.html").is_none());
        assert!(app.get("/index.html").is_none());
    }

    #[test]
    fn a_directory_without_index_is_refused() {
        let directory = temporary_app("empty");
        let error = AppFiles::load(&directory).unwrap_err();
        fs::remove_dir_all(&directory).unwrap();
        assert!(matches!(error, AppError::NoIndex(_)), "{error}");
    }
}
