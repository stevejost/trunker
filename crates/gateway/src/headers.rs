//! The security headers of every response (#327).
//!
//! The Content-Security-Policy is a second line of defence for the refresh
//! token the app keeps in the page: it allows what scanner-web's build
//! uses and nothing else. `p25 --web` serves the same app with a policy of
//! its own (`crates/p25/src/web/http.rs`); a change to one is likely due
//! in the other.

use std::fmt;
use std::str::FromStr;

use thiserror::Error;

/// The policy but for the sources of `connect-src`, which comes last.
///
/// - `'wasm-unsafe-eval'`: the Opus decoder is WebAssembly.
/// - `blob:` in `script-src`: the AudioWorklet's module is a Blob, and
///   browsers check worklets against `script-src`, not `worker-src`.
/// - Styles need no exception: React sets inline styles through the DOM,
///   which the policy does not concern.
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; \
     script-src 'self' 'wasm-unsafe-eval' blob:; object-src 'none'; base-uri 'none'; \
     form-action 'none'; frame-ancestors 'none'; connect-src";

/// Not a source the page may be allowed to connect to.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("{0:?} is not an https origin such as https://errors.example.com")]
pub struct SourceError(String);

/// An `https` origin the page may connect to, besides its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectSource(String);

impl ConnectSource {
    /// The origin of an `https` URL.
    pub fn of_url(url: &str) -> Result<Self, SourceError> {
        let error = || SourceError(url.to_owned());
        let rest = url.strip_prefix("https://").ok_or_else(error)?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        // Only what CSP's host-source allows (CSP Level 3 §2.3.1), and so
        // nothing that could end the source, the directive or the header.
        // No wildcards.
        let valid_host = !host.is_empty()
            && host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'));
        let valid_port = port
            .is_none_or(|port| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()));
        if !valid_host || !valid_port {
            return Err(error());
        }
        Ok(Self(format!("https://{authority}")))
    }
}

impl FromStr for ConnectSource {
    type Err = SourceError;

    /// Read an origin; one with a path is refused, as only the origin
    /// would count.
    fn from_str(text: &str) -> Result<Self, SourceError> {
        let source = Self::of_url(text)?;
        if source.0 != text.strip_suffix('/').unwrap_or(text) {
            return Err(SourceError(text.to_owned()));
        }
        Ok(source)
    }
}

/// Where a page may connect: its own origin and `extra`, as `connect-src`
/// lists them.
pub fn connect_src(extra: &[ConnectSource]) -> String {
    let extra: String = extra
        .iter()
        .map(|ConnectSource(origin)| format!(" {origin}"))
        .collect();
    format!("'self'{extra}")
}

/// The header lines every response carries, each ending in CRLF.
#[derive(Debug, Clone)]
pub struct SecurityHeaders(String);

impl SecurityHeaders {
    /// The headers, for a page that may connect to its own origin and to
    /// `connect`.
    pub fn new(connect: &[ConnectSource]) -> Self {
        let sources = connect_src(connect);
        Self(format!(
            "Content-Security-Policy: {CONTENT_SECURITY_POLICY} {sources}\r\n\
             X-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\
             X-Content-Type-Options: nosniff\r\n"
        ))
    }
}

impl fmt::Display for SecurityHeaders {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_allows_its_origin_and_an_option_takes_origins_only() {
        let origin = |text: &str| Ok(ConnectSource(text.to_owned()));
        let issuer = ConnectSource::of_url("https://id.example:8443/realms/one/");
        assert_eq!(issuer, origin("https://id.example:8443"));
        assert_eq!("https://o1.example".parse(), origin("https://o1.example"));
        assert_eq!("https://o1.example/".parse(), origin("https://o1.example"));
        assert!("https://o1.example/path".parse::<ConnectSource>().is_err());
    }

    #[test]
    fn nothing_that_could_widen_the_policy_is_a_source() {
        for text in [
            "",
            "https://",
            "https:///path",
            "http://id.example",
            "https://*",
            "https://*.example",
            "https://id.example; script-src *",
            "https://id.example\r\nX: y",
            "https://id.example *",
            "https://user@id.example",
            "https://id.example:port",
            "https://id.example:",
        ] {
            assert!(ConnectSource::of_url(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn the_sources_extend_connect_src_alone() {
        let own = SecurityHeaders::new(&[]).to_string();
        assert!(own.contains("; connect-src 'self'\r\n"), "{own}");
        let sources = ["https://id.example", "https://o1.example"].map(|it| it.parse().unwrap());
        let more = SecurityHeaders::new(&sources).to_string();
        let expected = "; connect-src 'self' https://id.example https://o1.example\r\n";
        assert!(more.contains(expected), "{more}");
    }
}
