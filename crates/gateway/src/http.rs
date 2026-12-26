//! The HTTP side of the gateway: one request per connection, as in
//! `p25 --web`.
//!
//! - `GET /engine` with a WebSocket upgrade and the engine credential in
//!   `Authorization` links an engine; without the credential it is `401`.
//! - `GET /wire` with a WebSocket upgrade connects a client.
//! - `GET /auth/config` says how to sign in (#204), when that is needed.
//! - `GET /app/...` serves the web app, when the gateway has one, and
//!   `GET /` redirects there.
//!
//! Anything else is `404`, `/wire/signal` included: the signal debugger's
//! feed does not go through the gateway yet. Every response closes the
//! connection, except an upgrade.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use thiserror::Error;
use trunker_wire::engine_link::{ENGINE_LINK_PATH, EngineCredential};
use tungstenite::handshake::derive_accept_key;

use crate::app::{APP_INDEX, AppFile, AppFiles};
use crate::headers::SecurityHeaders;

/// Longest one write to a peer may block before the peer is dropped,
/// whatever else it is given time for.
pub const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a peer may take to send its whole request head.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a peer may take to receive a whole response: the largest file
/// of the app, about 450 KB, at some 120 kbit/s.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest request head accepted, in bytes.
const MAX_REQUEST_BYTES: usize = 16 * 1024;

/// Most request headers accepted.
const MAX_HEADERS: usize = 64;

/// Bytes read from the socket at a time while reading the request head.
const READ_CHUNK_BYTES: usize = 1024;

/// The clients' WebSocket endpoint: trunker-wire, one frame per message.
const WIRE_PATH: &str = "/wire";

/// How to sign in, for pages of any origin.
const AUTH_CONFIG_PATH: &str = "/auth/config";

/// The only WebSocket version there is (RFC 6455 §4.1).
const WEBSOCKET_VERSION: &str = "13";

/// Content type of error bodies.
const PLAIN_TEXT: &str = "text/plain; charset=utf-8";

/// An HTTP status the gateway answers with, besides `200` and `101`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// `/` points at the app.
    Found,
    /// The request or its WebSocket upgrade is malformed.
    BadRequest,
    /// An engine without the right credential.
    Unauthorized,
    /// A cross-site page tried to open the feed.
    Forbidden,
    /// Nothing is served at that path or with that method.
    NotFound,
    /// The request head is too large.
    HeadersTooLarge,
    /// No engine has connected yet, or the gateway is full or stopping.
    ServiceUnavailable,
}

impl Status {
    /// The status line's code and reason.
    fn line(self) -> &'static str {
        match self {
            Self::Found => "302 Found",
            Self::BadRequest => "400 Bad Request",
            Self::Unauthorized => "401 Unauthorized",
            Self::Forbidden => "403 Forbidden",
            Self::NotFound => "404 Not Found",
            Self::HeadersTooLarge => "431 Request Header Fields Too Large",
            Self::ServiceUnavailable => "503 Service Unavailable",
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

/// Who an upgraded connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Peer {
    /// The engine, authenticated (`/engine`).
    Engine,
    /// A client (`/wire`).
    Client,
}

/// What to answer a request with.
#[derive(Debug, PartialEq, Eq)]
pub enum Route<'a> {
    /// `200` with a file of the app.
    File(&'a AppFile),
    /// `200` with how to sign in, as JSON.
    AuthConfig(&'a str),
    /// `101`, then the WebSocket connection.
    Upgrade {
        /// Who connects.
        peer: Peer,
        /// The `Sec-WebSocket-Accept` value.
        accept_key: String,
    },
    /// An error status, or the redirect to the app.
    Status(Status),
}

/// A socket whose reads and writes all end by one deadline. A socket's own
/// timeouts bound each call, so a peer that moves a byte at a time could
/// hold a thread for hours.
pub struct TimedStream<'a> {
    stream: &'a TcpStream,
    deadline: Instant,
}

impl<'a> TimedStream<'a> {
    /// `stream` until `deadline`. The socket keeps whatever timeouts the
    /// last read and write left it with.
    pub fn new(stream: &'a TcpStream, deadline: Instant) -> Self {
        Self { stream, deadline }
    }

    /// How long the next call may block: until the deadline, and at most
    /// [`SOCKET_TIMEOUT`].
    fn time_left(&self) -> io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(left.min(SOCKET_TIMEOUT))
    }
}

impl Read for TimedStream<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.time_left()?))?;
        self.stream.read(buffer)
    }
}

impl Write for TimedStream<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.time_left()?))?;
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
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

/// Decide how to answer a request: `credential` admits the engine, and
/// `app` holds the web app's files. `auth_config` says how to sign in, as
/// JSON, where clients must.
pub fn route<'a>(
    request: &Request,
    credential: &EngineCredential,
    app: &'a AppFiles,
    auth_config: Option<&'a str>,
) -> Route<'a> {
    if request.method != "GET" {
        return Route::Status(Status::NotFound);
    }
    match request.path.as_str() {
        ENGINE_LINK_PATH => engine_route(request, credential),
        // A client that must sign in does so in a message, not with
        // anything a browser adds by itself, so a page of another origin
        // gains nothing; and the mobile app has its own origin.
        WIRE_PATH if auth_config.is_some() => upgrade_route(request, Peer::Client),
        WIRE_PATH => same_origin_upgrade_route(request, Peer::Client),
        AUTH_CONFIG_PATH => auth_config.map_or(Route::Status(Status::NotFound), Route::AuthConfig),
        "/" if app.get(APP_INDEX).is_some() => Route::Status(Status::Found),
        path => app
            .get(path)
            .map_or(Route::Status(Status::NotFound), Route::File),
    }
}

/// An engine's upgrade: refused unless it carries the credential. The
/// credential is checked first, so a wrong one learns nothing else.
fn engine_route<'a>(request: &Request, credential: &EngineCredential) -> Route<'a> {
    let authorized = request
        .header("Authorization")
        .is_some_and(|value| credential.accepts(value));
    if !authorized {
        return Route::Status(Status::Unauthorized);
    }
    same_origin_upgrade_route(request, Peer::Engine)
}

/// Check a WebSocket upgrade request and its origin.
///
/// Without signing in, a page from another site must not read the feed
/// through the user's browser: a request with an `Origin` header is
/// accepted only when the origin's host is the `Host` it was sent to.
/// Peers that send no `Origin` (not browsers) are accepted.
fn same_origin_upgrade_route<'a>(request: &Request, peer: Peer) -> Route<'a> {
    let route = upgrade_route(request, peer);
    if matches!(route, Route::Upgrade { .. })
        && let Some(origin) = request.header("Origin")
        && !same_host(origin, request.header("Host"))
    {
        return Route::Status(Status::Forbidden);
    }
    route
}

/// Check a WebSocket upgrade request (RFC 6455 §4.2.1).
fn upgrade_route<'a>(request: &Request, peer: Peer) -> Route<'a> {
    let valid = request.header_has_token("Upgrade", "websocket")
        && request.header_has_token("Connection", "upgrade")
        && request.header("Sec-WebSocket-Version") == Some(WEBSOCKET_VERSION);
    let Some(key) = request.header("Sec-WebSocket-Key").filter(|_| valid) else {
        return Route::Status(Status::BadRequest);
    };
    Route::Upgrade {
        peer,
        accept_key: derive_accept_key(key.as_bytes()),
    }
}

/// Whether an `Origin` (`scheme://host[:port]`) names the `Host` header's
/// host and port, ignoring case.
fn same_host(origin: &str, host: Option<&str>) -> bool {
    let origin_host = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    host.is_some_and(|host| origin_host.eq_ignore_ascii_case(host))
}

/// Answer `200` with a file of the app and close.
pub fn write_file(
    stream: &mut impl Write,
    headers: &SecurityHeaders,
    file: &AppFile,
) -> io::Result<()> {
    write_response(stream, headers, "200 OK", file.content_type, "", &file.body)
}

/// Answer `200` with how to sign in, readable from any origin, and close.
pub fn write_auth_config(
    stream: &mut impl Write,
    headers: &SecurityHeaders,
    config: &str,
) -> io::Result<()> {
    write_response(
        stream,
        headers,
        "200 OK",
        "application/json",
        "Access-Control-Allow-Origin: *\r\n",
        config.as_bytes(),
    )
}

/// Answer `200` with `text` of `content_type`, and close.
pub fn write_text(
    stream: &mut impl Write,
    headers: &SecurityHeaders,
    content_type: &str,
    text: &str,
) -> io::Result<()> {
    write_response(stream, headers, "200 OK", content_type, "", text.as_bytes())
}

/// Answer with an error status, or the redirect to the app, and close.
pub fn write_status(
    stream: &mut impl Write,
    headers: &SecurityHeaders,
    status: Status,
) -> io::Result<()> {
    let line = status.line();
    let extra = match status {
        Status::Found => format!("Location: {APP_INDEX}\r\n"),
        Status::Unauthorized => "WWW-Authenticate: Bearer\r\n".to_owned(),
        _ => String::new(),
    };
    write_response(
        stream,
        headers,
        line,
        PLAIN_TEXT,
        &extra,
        format!("{line}\n").as_bytes(),
    )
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

/// Write a complete response that closes the connection, with the
/// security headers and `extra` header lines. The app must never run from
/// a stale cache, hence `no-cache`.
fn write_response(
    stream: &mut impl Write,
    headers: &SecurityHeaders,
    status_line: &str,
    content_type: &str,
    extra: &str,
    body: &[u8],
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         {extra}{headers}Cache-Control: no-cache\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    /// The RFC 6455 §1.3 example key and its accept value.
    const SAMPLE_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
    const SAMPLE_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

    fn credential() -> EngineCredential {
        EngineCredential::new("test-credential-0123456789abcdef0123").unwrap()
    }

    fn request(text: &str) -> Request {
        read_request(&mut text.as_bytes()).unwrap()
    }

    fn upgrade(path: &str, extra: &str) -> Request {
        request(&format!(
            "GET {path} HTTP/1.1\r\nHost: gateway.lan:7360\r\nUpgrade: websocket\r\n\
             Connection: keep-alive, Upgrade\r\nSec-WebSocket-Key: {SAMPLE_KEY}\r\n\
             Sec-WebSocket-Version: 13\r\n{extra}\r\n"
        ))
    }

    fn routed(request: &Request) -> Route<'static> {
        static EMPTY: std::sync::OnceLock<AppFiles> = std::sync::OnceLock::new();
        let app = EMPTY.get_or_init(AppFiles::default);
        route(request, &credential(), app, None)
    }

    #[test]
    fn an_engine_with_the_credential_is_upgraded() {
        let header = format!("Authorization: {}\r\n", credential().authorization());
        let expected = Route::Upgrade {
            peer: Peer::Engine,
            accept_key: SAMPLE_ACCEPT.into(),
        };
        assert_eq!(routed(&upgrade("/engine", &header)), expected);
    }

    #[test]
    fn an_engine_without_the_credential_is_unauthorized() {
        for extra in [
            "",
            "Authorization: Bearer wrong-credential-0123456789abcdef\r\n",
        ] {
            assert_eq!(
                routed(&upgrade("/engine", extra)),
                Route::Status(Status::Unauthorized),
                "{extra:?}"
            );
        }
        let bad_upgrade = request(&format!(
            "GET /engine HTTP/1.1\r\nAuthorization: {}\r\n\r\n",
            credential().authorization()
        ));
        assert_eq!(routed(&bad_upgrade), Route::Status(Status::BadRequest));
    }

    #[test]
    fn a_client_upgrades_at_wire_from_its_own_origin_only() {
        let expected = Route::Upgrade {
            peer: Peer::Client,
            accept_key: SAMPLE_ACCEPT.into(),
        };
        assert_eq!(routed(&upgrade("/wire", "")), expected);
        let same = upgrade("/wire", "Origin: http://gateway.lan:7360\r\n");
        assert_eq!(routed(&same), expected);
        let other = upgrade("/wire", "Origin: http://evil.example\r\n");
        assert_eq!(routed(&other), Route::Status(Status::Forbidden));
    }

    #[test]
    fn with_signing_in_clients_come_from_any_origin_and_engines_do_not() {
        let app = AppFiles::default();
        let route = |request: &Request| match route(request, &credential(), &app, Some("{}")) {
            Route::Upgrade { peer, .. } => Ok(peer),
            Route::Status(status) => Err(status),
            other => panic!("{other:?}"),
        };
        let origin = "Origin: https://app.example\r\n";
        assert_eq!(route(&upgrade("/wire", origin)), Ok(Peer::Client));
        let engine = format!(
            "{origin}Authorization: {}\r\n",
            credential().authorization()
        );
        let engine = upgrade("/engine", &engine);
        assert_eq!(route(&engine), Err(Status::Forbidden));
        let not_an_upgrade = request("GET /wire HTTP/1.1\r\n\r\n");
        assert_eq!(route(&not_an_upgrade), Err(Status::BadRequest));
    }

    #[test]
    fn the_auth_config_is_served_only_with_signing_in() {
        let get = request("GET /auth/config HTTP/1.1\r\n\r\n");
        assert_eq!(routed(&get), Route::Status(Status::NotFound));
        let app = AppFiles::default();
        assert_eq!(
            route(&get, &credential(), &app, Some("{}")),
            Route::AuthConfig("{}")
        );
    }

    #[test]
    fn the_signal_feed_and_unknown_paths_are_not_found() {
        for path in ["/wire/signal", "/ws", "/", "/app/", "/engine/x"] {
            assert_eq!(
                routed(&upgrade(path, "")),
                Route::Status(Status::NotFound),
                "{path}"
            );
        }
        let post = request("POST /wire HTTP/1.1\r\n\r\n");
        assert_eq!(routed(&post), Route::Status(Status::NotFound));
    }

    #[test]
    fn statuses_close_and_say_where_to_go() {
        let headers = SecurityHeaders::new(&[]);
        let mut found = Vec::new();
        write_status(&mut found, &headers, Status::Found).unwrap();
        let found = String::from_utf8(found).unwrap();
        assert!(found.starts_with("HTTP/1.1 302 Found\r\n"), "{found}");
        assert!(found.contains("Location: /app/\r\n"), "{found}");
        let mut unauthorized = Vec::new();
        write_status(&mut unauthorized, &headers, Status::Unauthorized).unwrap();
        let unauthorized = String::from_utf8(unauthorized).unwrap();
        assert!(unauthorized.contains("WWW-Authenticate: Bearer\r\n"));
        assert!(unauthorized.contains("Connection: close\r\n"));
    }

    /// Both ends of a loopback connection.
    fn connection() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (near, listener.accept().unwrap().0)
    }

    /// The deadline the slow peers below are given, much longer than the
    /// pause between their bytes.
    const SHORT_DEADLINE: Duration = Duration::from_millis(300);
    const PAUSE: Duration = Duration::from_millis(20);

    fn assert_timed_out(error: &io::Error, started: Instant) {
        let kinds = [io::ErrorKind::TimedOut, io::ErrorKind::WouldBlock];
        assert!(kinds.contains(&error.kind()), "{error}");
        let took = started.elapsed();
        assert!(took >= SHORT_DEADLINE && took < SOCKET_TIMEOUT, "{took:?}");
    }

    #[test]
    fn a_head_sent_byte_by_byte_ends_at_the_deadline() {
        let (mut peer, stream) = connection();
        let sender = thread::spawn(move || {
            while peer.write_all(b"G").is_ok() {
                thread::sleep(PAUSE);
            }
        });
        let started = Instant::now();
        let mut timed = TimedStream::new(&stream, started + SHORT_DEADLINE);
        let Err(RequestError::Io(error)) = read_request(&mut timed) else {
            panic!("the head was read");
        };
        assert_timed_out(&error, started);
        drop(stream);
        sender.join().unwrap();
    }

    #[test]
    fn a_response_taken_a_little_at_a_time_ends_at_the_deadline() {
        /// More than loopback's socket buffers take.
        const BODY_BYTES: usize = 64 * 1024 * 1024;
        let (mut peer, stream) = connection();
        // Not joined: it would read what the buffers hold for minutes.
        thread::spawn(move || {
            let mut little = [0u8; 64];
            while matches!(peer.read(&mut little), Ok(1..)) {
                thread::sleep(PAUSE);
            }
        });
        let started = Instant::now();
        let mut timed = TimedStream::new(&stream, started + SHORT_DEADLINE);
        let error = timed.write_all(&vec![0; BODY_BYTES]).unwrap_err();
        assert_timed_out(&error, started);
    }

    #[test]
    fn oversized_and_malformed_heads_are_refused() {
        let huge = format!("GET / HTTP/1.1\r\nX: {}\r\n", "a".repeat(MAX_REQUEST_BYTES));
        let error = read_request(&mut huge.as_bytes()).unwrap_err();
        assert_eq!(error.status(), Some(Status::HeadersTooLarge));
        let error = read_request(&mut &b"\x01\x02\r\n\r\n"[..]).unwrap_err();
        assert_eq!(error.status(), Some(Status::BadRequest));
        let error = read_request(&mut &b"GET / HT"[..]).unwrap_err();
        assert_eq!(error.status(), None);
    }
}
