//! The engine link (#257): how an engine (`p25 trunk --gateway`) connects
//! out to a gateway and proves which engine it is.
//!
//! The engine opens a WebSocket to the gateway's [`ENGINE_LINK_PATH`],
//! with its credential in the upgrade request's `Authorization: Bearer`
//! header. A gateway answers a missing or wrong credential with
//! `401 Unauthorized` and never upgrades. Nothing after the upgrade
//! carries the credential.
//!
//! Past the upgrade the link is trunker-wire over WebSocket with the roles
//! of a `/wire` connection: the engine is the server (hello, the talkgroup
//! table, the replay of what is open, then events, audio and heartbeats)
//! and the gateway is its client (commands such as `investigate`, and
//! heartbeats). So the link adds no message to the protocol.
//!
//! Until gateways have TLS (#259) the link is plain `ws://`, which carries
//! the credential in clear, so both ends keep it to the LAN
//! ([`is_lan_address`]).

use std::net::IpAddr;
use std::path::{Path, PathBuf};

/// The gateway's WebSocket path for engines.
pub const ENGINE_LINK_PATH: &str = "/engine";

/// The environment variable that holds the engine credential, read by both
/// ends when no credential file is given.
pub const ENGINE_CREDENTIAL_ENV: &str = "TRUNKER_ENGINE_CREDENTIAL";

/// Shortest credential accepted, in bytes: 32 bytes of hex from
/// `openssl rand -hex 16` and up. Shorter ones are refused, so a weak one
/// is never configured by accident.
pub const MIN_ENGINE_CREDENTIAL_BYTES: usize = 32;

/// Longest credential accepted, in bytes: far beyond any generated one,
/// and small enough for any HTTP server's header limit.
pub const MAX_ENGINE_CREDENTIAL_BYTES: usize = 1024;

/// The `Authorization` scheme the credential travels in (RFC 6750 §2.1).
const BEARER_SCHEME: &str = "Bearer";

/// Why a credential could not be loaded. No variant carries the
/// credential itself.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// The credential file could not be read.
    #[error("cannot read the engine credential file {path}: {source}")]
    Read {
        /// The file.
        path: PathBuf,
        /// What failed.
        source: std::io::Error,
    },
    /// No file was given and the environment variable is not set.
    #[error(
        "no engine credential: give a credential file or set {ENGINE_CREDENTIAL_ENV} \
         (generate one with `openssl rand -hex 32`)"
    )]
    Missing,
    /// The credential is shorter than [`MIN_ENGINE_CREDENTIAL_BYTES`].
    #[error("the engine credential is {length} bytes; it needs at least {minimum}")]
    TooShort {
        /// Its length in bytes.
        length: usize,
        /// The least accepted.
        minimum: usize,
    },
    /// The credential is longer than [`MAX_ENGINE_CREDENTIAL_BYTES`].
    #[error("the engine credential is {length} bytes; it may have at most {maximum}")]
    TooLong {
        /// Its length in bytes.
        length: usize,
        /// The most accepted.
        maximum: usize,
    },
    /// The credential holds a character an HTTP header cannot carry as a
    /// bearer token: anything but printable ASCII without spaces.
    #[error("the engine credential may hold only printable ASCII without spaces")]
    NotPrintable,
}

/// An engine's shared secret with its gateway. Its `Debug` output never
/// shows the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct EngineCredential(String);

impl std::fmt::Debug for EngineCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("EngineCredential(redacted)")
    }
}

impl EngineCredential {
    /// A credential from `text`, without its surrounding whitespace (a
    /// file's trailing newline).
    pub fn new(text: &str) -> Result<Self, CredentialError> {
        let secret = text.trim();
        if secret.len() < MIN_ENGINE_CREDENTIAL_BYTES {
            return Err(CredentialError::TooShort {
                length: secret.len(),
                minimum: MIN_ENGINE_CREDENTIAL_BYTES,
            });
        }
        if secret.len() > MAX_ENGINE_CREDENTIAL_BYTES {
            return Err(CredentialError::TooLong {
                length: secret.len(),
                maximum: MAX_ENGINE_CREDENTIAL_BYTES,
            });
        }
        if !secret.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(CredentialError::NotPrintable);
        }
        Ok(Self(secret.to_owned()))
    }

    /// The credential in `file` if one is given, else in the
    /// [`ENGINE_CREDENTIAL_ENV`] environment variable.
    pub fn load(file: Option<&Path>) -> Result<Self, CredentialError> {
        match file {
            Some(path) => {
                let text =
                    std::fs::read_to_string(path).map_err(|source| CredentialError::Read {
                        path: path.to_owned(),
                        source,
                    })?;
                Self::new(&text)
            }
            None => match std::env::var(ENGINE_CREDENTIAL_ENV) {
                Ok(text) => Self::new(&text),
                Err(_) => Err(CredentialError::Missing),
            },
        }
    }

    /// The `Authorization` header value an engine sends.
    pub fn authorization(&self) -> String {
        format!("{BEARER_SCHEME} {}", self.0)
    }

    /// Whether an `Authorization` header value carries this credential.
    /// The comparison takes the same time wherever the values differ.
    pub fn accepts(&self, authorization: &str) -> bool {
        let Some((scheme, token)) = authorization.trim().split_once(' ') else {
            return false;
        };
        scheme.eq_ignore_ascii_case(BEARER_SCHEME)
            && constant_time_eq(token.trim().as_bytes(), self.0.as_bytes())
    }
}

/// Whether `a` and `b` are equal, comparing every byte whatever the first
/// difference. Their lengths are not secret.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .fold(0u8, |difference, (x, y)| difference | (x ^ y))
            == 0
}

/// Whether `ip` is on the LAN, where a link or server without TLS may be:
/// loopback, IPv4 private (RFC 1918) or link-local, IPv6 unique local or
/// link-local. Unspecified addresses (`0.0.0.0`, `::`) are not: they
/// include every interface, public ones too.
pub fn is_lan_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => is_lan_address(IpAddr::V4(ip)),
            None => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn a_credential_is_trimmed_and_sent_as_a_bearer_token() {
        let credential = EngineCredential::new(&format!("  {SECRET}\n")).unwrap();
        assert_eq!(credential.authorization(), format!("Bearer {SECRET}"));
        assert!(credential.accepts(&credential.authorization()));
        assert!(credential.accepts(&format!("bearer   {SECRET} ")));
    }

    #[test]
    fn a_wrong_or_malformed_authorization_is_refused() {
        let credential = EngineCredential::new(SECRET).unwrap();
        let other = format!("Bearer {}", SECRET.replace('0', "1"));
        for value in [
            other.as_str(),
            SECRET,
            "Bearer",
            "",
            &format!("Basic {SECRET}"),
            &format!("Bearer {SECRET}x"),
            &format!("Bearer {}", &SECRET[1..]),
        ] {
            assert!(!credential.accepts(value), "{value:?}");
        }
    }

    #[test]
    fn short_long_and_unprintable_credentials_are_refused() {
        assert!(matches!(
            EngineCredential::new("short"),
            Err(CredentialError::TooShort { length: 5, .. })
        ));
        let long = "a".repeat(MAX_ENGINE_CREDENTIAL_BYTES + 1);
        assert!(matches!(
            EngineCredential::new(&long),
            Err(CredentialError::TooLong { .. })
        ));
        let spaced = format!("{SECRET} {SECRET}");
        assert!(matches!(
            EngineCredential::new(&spaced),
            Err(CredentialError::NotPrintable)
        ));
    }

    #[test]
    fn debug_never_shows_the_secret() {
        let credential = EngineCredential::new(SECRET).unwrap();
        assert!(!format!("{credential:?}").contains(SECRET));
        let error = EngineCredential::new("too-short-secret").unwrap_err();
        assert!(!error.to_string().contains("too-short-secret"));
    }

    #[test]
    fn a_credential_file_is_read_and_a_missing_one_named() {
        let path = std::env::temp_dir().join(format!("trunker-credential-{}", std::process::id()));
        std::fs::write(&path, format!("{SECRET}\n")).unwrap();
        let loaded = EngineCredential::load(Some(&path));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(loaded.unwrap(), EngineCredential::new(SECRET).unwrap());
        let missing = EngineCredential::load(Some(&path)).unwrap_err();
        assert!(matches!(missing, CredentialError::Read { .. }), "{missing}");
    }

    #[test]
    fn lan_addresses_are_loopback_private_and_link_local() {
        for lan in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.20",
            "169.254.0.5",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:192.168.1.20",
        ] {
            assert!(is_lan_address(lan.parse().unwrap()), "{lan}");
        }
        for not_lan in [
            "0.0.0.0",
            "::",
            "8.8.8.8",
            "172.32.0.1",
            "100.64.0.1",
            "2001:db8::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_lan_address(not_lan.parse().unwrap()), "{not_lan}");
        }
    }
}
