//! The HTTP side of `p25 trunk --web`: one request per connection.
//!
//! Requests are parsed with `httparse` (already built for tungstenite's
//! handshake). `GET /` and the page's four assets are answered from files
//! compiled into the binary; `GET /ws` (web protocol v1) or `GET /wire`
//! (trunker-wire) with a valid WebSocket upgrade is answered with
//! `101 Switching Protocols`; anything else is `404`. Every response closes
//! the connection, except the upgrade.

use std::io::{self, Read, Write};

use thiserror::Error;
use tungstenite::handshake::derive_accept_key;

/// Largest request head accepted, in bytes. The page's requests are a few
/// hundred bytes; this leaves room for cookies set by other LAN services.
const MAX_REQUEST_BYTES: usize = 16 * 1024;

/// Most request headers accepted.
const MAX_HEADERS: usize = 64;

/// Bytes read from the socket at a time while reading the request head.
const READ_CHUNK_BYTES: usize = 1024;

/// The WebSocket endpoint of web protocol v1.
const WEBSOCKET_PATH: &str = "/ws";

/// The WebSocket endpoint of trunker-wire.
const WIRE_PATH: &str = "/wire";

/// The only WebSocket version there is (RFC 6455 §4.1).
const WEBSOCKET_VERSION: &str = "13";

/// Content type of the page.
const HTML: &str = "text/html; charset=utf-8";
/// Content type of the page's scripts.
const JAVASCRIPT: &str = "text/javascript; charset=utf-8";
/// Content type of the page's style sheet.
const CSS: &str = "text/css; charset=utf-8";
/// Content type of error bodies.
const PLAIN_TEXT: &str = "text/plain; charset=utf-8";

/// A file of the scanner page, compiled into the binary.
#[derive(Debug, PartialEq, Eq)]
pub struct StaticFile {
    /// Request path that serves it.
    pub path: &'static str,
    /// Its `Content-Type`.
    pub content_type: &'static str,
    /// Its bytes.
    pub body: &'static [u8],
}

/// The scanner page and its assets, from `crates/p25/web/`.
pub const STATIC_FILES: [StaticFile; 5] = [
    StaticFile {
        path: "/",
        content_type: HTML,
        body: include_bytes!("../../web/index.html"),
    },
    StaticFile {
        path: "/app.js",
        content_type: JAVASCRIPT,
        body: include_bytes!("../../web/app.js"),
    },
    StaticFile {
        path: "/scanner.js",
        content_type: JAVASCRIPT,
        body: include_bytes!("../../web/scanner.js"),
    },
    StaticFile {
        path: "/audio.js",
        content_type: JAVASCRIPT,
        body: include_bytes!("../../web/audio.js"),
    },
    StaticFile {
        path: "/style.css",
        content_type: CSS,
        body: include_bytes!("../../web/style.css"),
    },
];

/// An HTTP status this server answers with, besides `200` and `101`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The request or its WebSocket upgrade is malformed.
    BadRequest,
    /// A cross-site page tried to open the feed.
    Forbidden,
    /// Nothing is served at that path or with that method.
    NotFound,
    /// The request head is too large.
    HeadersTooLarge,
}

impl Status {
    /// The status line's code and reason.
    fn line(self) -> &'static str {
        match self {
            Self::BadRequest => "400 Bad Request",
            Self::Forbidden => "403 Forbidden",
            Self::NotFound => "404 Not Found",
            Self::HeadersTooLarge => "431 Request Header Fields Too Large",
        }
    }
}

/// Why a request could not be read.
#[derive(Debug, Error)]
pub enum RequestError {
    /// The socket failed or timed out.
    #[error("reading the request failed: {0}")]
    Io(#[from] io::Error),
    /// The peer closed before sending a whole request head.
    #[error("connection closed after {received} bytes, before the request head ended")]
    Closed {
        /// Bytes received.
        received: usize,
    },
    /// The request head is not valid HTTP/1.x.
    #[error("malformed request: {0}")]
    Malformed(httparse::Error),
    /// The request head exceeds [`MAX_REQUEST_BYTES`].
    #[error("request head exceeds {MAX_REQUEST_BYTES} bytes")]
    TooLarge,
}

impl RequestError {
    /// The status to answer with, if the peer can still be answered.
    pub fn status(&self) -> Option<Status> {
        match self {
            Self::Io(_) | Self::Closed { .. } => None,
            Self::Malformed(_) => Some(Status::BadRequest),
            Self::TooLarge => Some(Status::HeadersTooLarge),
        }
    }
}

/// A parsed request head.
#[derive(Debug)]
pub struct Request {
    /// Method, such as `GET`.
    pub method: String,
    /// Path, without any query string.
    pub path: String,
    /// Headers as `(name, value)`; values that are not UTF-8 are dropped.
    headers: Vec<(String, String)>,
    /// Bytes received after the head (the start of WebSocket frames).
    pub rest: Vec<u8>,
}

impl Request {
    /// The value of the first header named `name`, ignoring case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    }

    /// Whether header `name` lists `token` (comma-separated, any case).
    fn header_has_token(&self, name: &str, token: &str) -> bool {
        self.header(name).is_some_and(|value| {
            value
                .split(',')
                .any(|item| item.trim().eq_ignore_ascii_case(token))
        })
    }
}

/// Which protocol an upgraded connection speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endpoint {
    /// Web protocol v1, for the vanilla page (`/ws`).
    WebV1,
    /// trunker-wire, one frame per binary message (`/wire`).
    Wire,
}

/// What to answer a request with.
#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    /// `200` with a page file.
    File(&'static StaticFile),
    /// `101`, then the WebSocket feed.
    Upgrade {
        /// The protocol the connection speaks.
        endpoint: Endpoint,
        /// The `Sec-WebSocket-Accept` value.
        accept_key: String,
    },
    /// An error status.
    Reject(Status),
}

/// Read one request head from `stream`.
pub fn read_request(stream: &mut impl Read) -> Result<Request, RequestError> {
    let mut buffer = Vec::with_capacity(READ_CHUNK_BYTES);
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    loop {
        if let Some(request) = parse_head(&buffer)? {
            return Ok(request);
        }
        if buffer.len() >= MAX_REQUEST_BYTES {
            return Err(RequestError::TooLarge);
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(RequestError::Closed {
                received: buffer.len(),
            });
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// Parse a request head from the start of `buffer`; `None` until it is
/// complete.
fn parse_head(buffer: &[u8]) -> Result<Option<Request>, RequestError> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut parsed = httparse::Request::new(&mut headers);
    let length = match parsed.parse(buffer).map_err(RequestError::Malformed)? {
        httparse::Status::Complete(length) => length,
        httparse::Status::Partial => return Ok(None),
    };
    let target = parsed.path.unwrap_or_default();
    let path = target.split(['?', '#']).next().unwrap_or_default();
    let headers = parsed
        .headers
        .iter()
        .filter_map(|header| {
            let value = std::str::from_utf8(header.value).ok()?;
            Some((header.name.to_string(), value.to_string()))
        })
        .collect();
    Ok(Some(Request {
        method: parsed.method.unwrap_or_default().to_string(),
        path: path.to_string(),
        headers,
        rest: buffer[length..].to_vec(),
    }))
}

/// Decide how to answer a request.
pub fn route(request: &Request) -> Route {
    if request.method != "GET" {
        return Route::Reject(Status::NotFound);
    }
    match request.path.as_str() {
        WEBSOCKET_PATH => return upgrade_route(request, Endpoint::WebV1),
        WIRE_PATH => return upgrade_route(request, Endpoint::Wire),
        _ => {}
    }
    STATIC_FILES
        .iter()
        .find(|file| file.path == request.path)
        .map_or(Route::Reject(Status::NotFound), Route::File)
}

/// Check a WebSocket upgrade request (RFC 6455 §4.2.1) and its origin.
///
/// The feed has no authentication, so a page from another site must not
/// read it through the user's browser: a request with an `Origin` header
/// is accepted only when the origin's host is the `Host` it was sent to.
/// Clients that send no `Origin` (not browsers) are accepted.
fn upgrade_route(request: &Request, endpoint: Endpoint) -> Route {
    let valid = request.header_has_token("Upgrade", "websocket")
        && request.header_has_token("Connection", "upgrade")
        && request.header("Sec-WebSocket-Version") == Some(WEBSOCKET_VERSION);
    let Some(key) = request.header("Sec-WebSocket-Key").filter(|_| valid) else {
        return Route::Reject(Status::BadRequest);
    };
    if let Some(origin) = request.header("Origin")
        && !same_host(origin, request.header("Host"))
    {
        return Route::Reject(Status::Forbidden);
    }
    Route::Upgrade {
        endpoint,
        accept_key: derive_accept_key(key.as_bytes()),
    }
}

/// Whether an `Origin` (`scheme://host[:port]`) names the `Host` header's
/// host and port, ignoring case.
fn same_host(origin: &str, host: Option<&str>) -> bool {
    let origin_host = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    host.is_some_and(|host| origin_host.eq_ignore_ascii_case(host))
}

/// Answer `200` with a page file and close.
pub fn write_file(stream: &mut impl Write, file: &StaticFile) -> io::Result<()> {
    write_response(stream, "200 OK", file.content_type, file.body)
}

/// Answer with an error status and close.
pub fn write_status(stream: &mut impl Write, status: Status) -> io::Result<()> {
    let line = status.line();
    write_response(stream, line, PLAIN_TEXT, format!("{line}\n").as_bytes())
}

/// Accept a WebSocket upgrade.
pub fn write_upgrade(stream: &mut impl Write, accept_key: &str) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept_key}\r\n\r\n"
    )?;
    stream.flush()
}

/// Write a complete response that closes the connection. The page must
/// never run from a stale cache after an upgrade, hence `no-cache`.
fn write_response(
    stream: &mut impl Write,
    status_line: &str,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-cache\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// The RFC 6455 §1.3 example key and its accept value.
    const SAMPLE_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
    const SAMPLE_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

    fn request(text: &str) -> Request {
        read_request(&mut text.as_bytes()).unwrap()
    }

    fn upgrade_request(extra: &str) -> String {
        upgrade_request_to("/ws", extra)
    }

    fn upgrade_request_to(path: &str, extra: &str) -> String {
        format!(
            "GET {path} HTTP/1.1\r\nHost: scanner.lan:8080\r\nUpgrade: websocket\r\n\
             Connection: keep-alive, Upgrade\r\nSec-WebSocket-Key: {SAMPLE_KEY}\r\n\
             Sec-WebSocket-Version: 13\r\n{extra}\r\n"
        )
    }

    #[test]
    fn page_and_assets_are_served_with_their_types() {
        let cases = [
            ("/", HTML),
            ("/app.js", JAVASCRIPT),
            ("/scanner.js", JAVASCRIPT),
            ("/audio.js", JAVASCRIPT),
            ("/style.css", CSS),
            ("/?reload=1", HTML),
        ];
        for (path, content_type) in cases {
            let routed = route(&request(&format!("GET {path} HTTP/1.1\r\n\r\n")));
            let Route::File(file) = routed else {
                panic!("{path}: {routed:?}");
            };
            assert_eq!(file.content_type, content_type, "{path}");
            assert!(!file.body.is_empty(), "{path}");
        }
    }

    /// Paths a page file loads: `src="/…"` and `href="/…"` in HTML, and
    /// `from './…'` module imports in scripts.
    fn loaded_paths(text: &str) -> Vec<String> {
        let mut paths = Vec::new();
        for (opener, quote) in [("src=\"", '"'), ("href=\"", '"'), ("from './", '\'')] {
            for (start, _) in text.match_indices(opener) {
                let rest = &text[start + opener.len()..];
                let target = &rest[..rest.find(quote).unwrap()];
                if opener.starts_with("from") {
                    paths.push(format!("/{target}"));
                } else if target.starts_with('/') {
                    paths.push(target.to_owned());
                }
            }
        }
        paths
    }

    #[test]
    fn every_file_the_page_loads_is_served() {
        let served: Vec<&str> = STATIC_FILES.iter().map(|file| file.path).collect();
        let mut checked = 0;
        for file in &STATIC_FILES {
            for path in loaded_paths(std::str::from_utf8(file.body).unwrap()) {
                assert!(
                    served.contains(&path.as_str()),
                    "{} loads {path}",
                    file.path
                );
                checked += 1;
            }
        }
        // index.html loads the style sheet and app.js; app.js imports the
        // other two scripts; audio.js imports scanner.js.
        assert!(checked >= 5, "only {checked} references found");
    }

    #[test]
    fn every_page_file_in_the_web_directory_is_embedded() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("web");
        for entry in std::fs::read_dir(&directory).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            // Node's module marker and the unit tests are not part of the page.
            if name == "package.json" || name == "test" {
                continue;
            }
            let path = if name == "index.html" {
                "/".to_owned()
            } else {
                format!("/{name}")
            };
            assert!(
                STATIC_FILES.iter().any(|file| file.path == path),
                "{name} is in crates/p25/web/ but not served"
            );
        }
    }

    #[test]
    fn anything_else_is_not_found() {
        for head in [
            "GET /index.html HTTP/1.1\r\n\r\n",
            "GET /../Cargo.toml HTTP/1.1\r\n\r\n",
            "POST / HTTP/1.1\r\nContent-Length: 0\r\n\r\n",
            "HEAD /app.js HTTP/1.1\r\n\r\n",
        ] {
            assert_eq!(
                route(&request(head)),
                Route::Reject(Status::NotFound),
                "{head}"
            );
        }
    }

    #[test]
    fn valid_upgrade_gets_the_rfc_accept_key() {
        assert_eq!(
            route(&request(&upgrade_request(""))),
            Route::Upgrade {
                endpoint: Endpoint::WebV1,
                accept_key: SAMPLE_ACCEPT.into()
            }
        );
    }

    #[test]
    fn wire_path_upgrades_to_the_wire_protocol_under_the_same_origin_rule() {
        assert_eq!(
            route(&request(&upgrade_request_to("/wire", ""))),
            Route::Upgrade {
                endpoint: Endpoint::Wire,
                accept_key: SAMPLE_ACCEPT.into()
            }
        );
        let cross = upgrade_request_to("/wire", "Origin: http://evil.example\r\n");
        assert_eq!(route(&request(&cross)), Route::Reject(Status::Forbidden));
        let plain = "GET /wire HTTP/1.1\r\nHost: scanner.lan\r\n\r\n";
        assert_eq!(route(&request(plain)), Route::Reject(Status::BadRequest));
    }

    #[test]
    fn same_origin_upgrade_is_accepted_and_cross_site_refused() {
        let same = upgrade_request("Origin: http://SCANNER.lan:8080\r\n");
        assert!(matches!(route(&request(&same)), Route::Upgrade { .. }));
        for origin in ["http://evil.example", "http://scanner.lan:9999", "null"] {
            let cross = upgrade_request(&format!("Origin: {origin}\r\n"));
            assert_eq!(
                route(&request(&cross)),
                Route::Reject(Status::Forbidden),
                "{origin}"
            );
        }
    }

    #[test]
    fn incomplete_upgrade_is_a_bad_request() {
        let plain = "GET /ws HTTP/1.1\r\nHost: scanner.lan\r\n\r\n";
        assert_eq!(route(&request(plain)), Route::Reject(Status::BadRequest));
        let old_version = upgrade_request("").replace("Version: 13", "Version: 8");
        assert_eq!(
            route(&request(&old_version)),
            Route::Reject(Status::BadRequest)
        );
    }

    #[test]
    fn bytes_after_the_head_are_kept() {
        let parsed = request("GET /ws HTTP/1.1\r\n\r\n\u{1}\u{2}");
        assert_eq!(parsed.rest, [1, 2]);
    }

    /// A reader that returns at most `step` bytes per read, like a slow
    /// peer whose request arrives in pieces.
    struct Trickle<'a> {
        bytes: &'a [u8],
        step: usize,
    }

    impl io::Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let count = self.step.min(buf.len()).min(self.bytes.len());
            buf[..count].copy_from_slice(&self.bytes[..count]);
            self.bytes = &self.bytes[count..];
            Ok(count)
        }
    }

    #[test]
    fn head_split_across_reads_is_reassembled() {
        let text = upgrade_request("");
        let mut reader = Trickle {
            bytes: text.as_bytes(),
            step: 7,
        };
        let parsed = read_request(&mut reader).unwrap();
        assert_eq!(parsed.path, "/ws");
        assert_eq!(parsed.header("sec-websocket-key"), Some(SAMPLE_KEY));
    }

    #[test]
    fn unreadable_requests_are_errors_with_the_right_status() {
        let closed = read_request(&mut &b"GET / HTTP/1.1\r\n"[..]).unwrap_err();
        assert!(matches!(closed, RequestError::Closed { received: 16 }));
        assert_eq!(closed.status(), None);

        let garbage = read_request(&mut &b"\x00\x01\x02 nonsense\r\n\r\n"[..]).unwrap_err();
        assert_eq!(garbage.status(), Some(Status::BadRequest), "{garbage}");

        let huge = format!("GET / HTTP/1.1\r\nX: {}\r\n", "a".repeat(MAX_REQUEST_BYTES));
        let too_large = read_request(&mut huge.as_bytes()).unwrap_err();
        assert_eq!(too_large.status(), Some(Status::HeadersTooLarge));
    }

    #[test]
    fn responses_carry_length_type_and_no_cache() {
        let mut out = Vec::new();
        write_file(&mut out, &STATIC_FILES[1]).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
        assert!(text.contains("Content-Type: text/javascript; charset=utf-8\r\n"));
        assert!(text.contains(&format!(
            "Content-Length: {}\r\n",
            STATIC_FILES[1].body.len()
        )));
        assert!(text.contains("Cache-Control: no-cache\r\n"));

        let mut out = Vec::new();
        write_status(&mut out, Status::NotFound).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 404 Not Found\r\n"), "{text}");
        assert!(text.ends_with("\r\n\r\n404 Not Found\n"), "{text}");
    }
}
