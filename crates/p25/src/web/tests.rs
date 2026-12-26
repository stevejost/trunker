//! End-to-end tests of the web server's HTTP side over loopback, and the
//! investigate buffer `wire_tests` saves from.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;

use trunker::call_stream::CallEvent;
use trunker::investigate::bundle::RunSettings;
use trunker::investigate::{InvestigateConfig, InvestigateHandle, Investigation};
use trunker::p25::types::Frequency;

use super::*;
use crate::serve::{FeedSettings, WireSink};

const FREQUENCY_HZ: u64 = 851_062_500;
const READ_TIMEOUT: Duration = Duration::from_secs(5);

fn start_server() -> (WireSink, WebServer, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let wire = crate::serve::feed(FeedSettings::named("srrcs")).unwrap();
    let web = serve(listener, wire.endpoint()).unwrap();
    (wire, web, address)
}

/// Send a raw HTTP request and return the whole response.
fn http_get(address: SocketAddr, head: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    stream.write_all(head.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[test]
fn the_root_answers_and_anything_else_is_not_found() {
    let (wire, web, address) = start_server();
    let root = http_get(address, "GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    if cfg!(feature = "web-ui") {
        assert!(root.starts_with("HTTP/1.1 302 Found\r\n"), "{root}");
        assert!(root.contains("Location: /app/\r\n"), "{root}");
        let app = http_get(address, "GET /app/ HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(app.starts_with("HTTP/1.1 200 OK\r\n"), "{app}");
        assert!(app.contains("Cache-Control: no-cache\r\n"), "{app}");
        assert!(app.contains("frame-ancestors 'none'"), "{app}");
    } else {
        assert!(root.starts_with("HTTP/1.1 200 OK\r\n"), "{root}");
    }
    let missing = http_get(address, "GET /nope HTTP/1.1\r\n\r\n");
    for response in [&root, &missing] {
        for header in [
            "Content-Security-Policy: default-src 'self'; ",
            "frame-ancestors 'none'; connect-src 'self'\r\n",
            "X-Frame-Options: DENY\r\n",
            "Referrer-Policy: no-referrer\r\n",
            "X-Content-Type-Options: nosniff\r\n",
        ] {
            assert!(response.contains(header), "{header:?}: {response}");
        }
    }
    assert!(
        missing.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "{missing}"
    );
    wire.shutdown();
    web.shutdown();
}

#[test]
fn cross_site_upgrade_is_refused() {
    let (wire, web, address) = start_server();
    let head = "GET /wire HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://evil.example\r\n\
                Upgrade: websocket\r\nConnection: Upgrade\r\n\
                Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
    let response = http_get(address, head);
    assert!(
        response.starts_with("HTTP/1.1 403 Forbidden\r\n"),
        "{response}"
    );
    assert_eq!(lock(&wire.endpoint().hub).client_count(), 0);
    wire.shutdown();
    web.shutdown();
}

#[test]
fn bind_failure_is_actionable() {
    let wire = crate::serve::feed(FeedSettings::named("srrcs")).unwrap();
    let error = super::start("not-an-address", wire.endpoint())
        .err()
        .unwrap();
    assert!(format!("{error}").contains("HOST:PORT"), "{error}");
}

/// Wideband rate of the investigate tests' synthetic decoder.
const INVESTIGATE_RATE: u32 = 96_000;
/// The investigate tests' window, seconds.
const INVESTIGATE_WINDOW: u32 = 10;

/// An investigate buffer saving under `dir`.
pub(super) fn start_investigation(dir: &Path) -> Investigation {
    let settings = RunSettings {
        sample_rate: INVESTIGATE_RATE,
        center_frequency_hz: FREQUENCY_HZ,
        modulation: trunker::pipeline::Modulation::Cqpsk,
        nid_integrity: trunker::p25::nid::NidIntegrityPolicy::Strict,
        cqpsk_rx_filter: trunker::dsp::cqpsk_rx_filter::CqpskRxFilter::Spec,
        call_timeout_s: 3.0,
        window_s: INVESTIGATE_WINDOW,
        binary_version: "test".into(),
        git_sha: None,
    };
    let config = InvestigateConfig::new(INVESTIGATE_WINDOW, dir.to_path_buf(), settings);
    Investigation::start(config).unwrap()
}

/// Make the call `call` in `investigate`'s window: noted, with a voice
/// channel recording 100 blocks of signal from it. Returns the sample
/// clock after them.
pub(super) fn record_call(investigate: &InvestigateHandle, call: &CallEvent) -> u64 {
    let frequency = Frequency::from_hz(FREQUENCY_HZ);
    let mut recorder = investigate.voice_recorder(frequency, 1, None);
    let block: Vec<num_complex::Complex<f32>> = (0..100)
        .map(|n| num_complex::Complex::from_polar(0.2, n as f32))
        .collect();
    investigate.note_call(call, 0);
    let mut now = 0;
    for _ in 0..100 {
        recorder.record_block(now + 1, &block);
        now += 400;
        investigate.set_now(now);
    }
    now
}
