//! End-to-end tests of the web server over loopback, with a tungstenite
//! client playing the page.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use trunker::call_processor::ClearTheAirChange;
use trunker::call_stream::{CallAudio, CallEnd, CallStart, CallUpdate};
use trunker::call_tracker::{CallId as EngineCallId, EndReason};
use trunker::p25::types::{Frequency, SourceId, TalkgroupId};
use trunker::patch::PatchChange;
use tungstenite::Message;

use trunker::investigate::bundle::RunSettings;
use trunker::investigate::{InvestigateConfig, Investigation};

use super::*;

const SYSTEM: &str = "srrcs";
const FREQUENCY_HZ: u64 = 851_062_500;
const STARTED_MS: u64 = 1_700_000_000_000;
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// A synthetic RadioReference export.
const TALKGROUPS_CSV: &str = "\
Decimal,Hex,Alpha Tag,Mode,Description,Tag,Category
4101,1005,Sheriff Dispatch,D,Sheriff Dispatch North,Law Dispatch,Sheriff
";

type Client = tungstenite::WebSocket<TcpStream>;

/// A wire feed for the web server's `/wire`, which these tests leave idle.
fn idle_wire() -> crate::serve::WireEndpoint {
    crate::serve::feed(crate::serve::FeedSettings::named(SYSTEM))
        .unwrap()
        .endpoint()
}

fn start_server() -> (WebSink, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let table = TalkgroupTable::parse(TALKGROUPS_CSV, Path::new("test.csv")).unwrap();
    (
        serve(listener, SYSTEM.into(), &table, None, idle_wire()).unwrap(),
        address,
    )
}

/// Open the feed as a client that sends no `Origin`.
fn connect(address: SocketAddr) -> Client {
    let stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    let (socket, _) = tungstenite::client(format!("ws://{address}/ws"), stream).unwrap();
    socket
}

/// The next data message, skipping the server's pings.
fn next_message(client: &mut Client) -> Message {
    loop {
        match client.read().unwrap() {
            Message::Ping(_) | Message::Pong(_) => {}
            message => return message,
        }
    }
}

/// The next message, which must be JSON text.
fn next_json(client: &mut Client) -> Value {
    match next_message(client) {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected a text message, got {other:?}"),
    }
}

/// The next message, which must be audio: (call id, sequence, samples).
fn next_audio(client: &mut Client) -> (u64, u32, Vec<i16>) {
    let Message::Binary(bytes) = next_message(client) else {
        panic!("expected an audio message");
    };
    assert_eq!(bytes.len(), AUDIO_MESSAGE_BYTES);
    let call_id = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    let sequence = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let samples = bytes[12..]
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    (call_id, sequence, samples)
}

/// Read the hello and talkgroup table every connection starts with.
fn expect_greeting(client: &mut Client) {
    assert_eq!(
        next_json(client),
        json!({
            "type": "hello", "protocol": "trunker-web", "version": 1, "system": SYSTEM,
            "audio": {"codec": "pcm_s16le", "sample_rate": 8000, "channels": 1, "frame_ms": 20},
            "investigate": {"enabled": false, "window_s": 0}
        })
    );
    assert_eq!(
        next_json(client),
        json!({"type": "talkgroups", "talkgroups": [{
            "talkgroup": 4101, "alpha_tag": "Sheriff Dispatch",
            "description": "Sheriff Dispatch North", "tag": "Law Dispatch",
            "category": "Sheriff", "mode": "D"
        }]})
    );
}

fn start(id: u64, encrypted: bool) -> CallEvent {
    CallEvent::Started(CallStart {
        id: EngineCallId::new(id),
        talkgroup: TalkgroupId::new(4101),
        source: Some(SourceId::new(1001)),
        frequency: Frequency::from_hz(FREQUENCY_HZ),
        timestamp: SystemTime::UNIX_EPOCH + Duration::from_millis(STARTED_MS),
        encrypted,
        emergency: false,
        priority: Some(4),
        patched_talkgroups: Vec::new(),
    })
}

/// A 20 ms block whose sample `i` is `i` (raw vocoder scale).
fn audio(id: u64, sequence: u32) -> CallEvent {
    CallEvent::Audio(CallAudio {
        id: EngineCallId::new(id),
        sequence,
        samples: (0..AUDIO_FRAME_SAMPLES).map(|i| i as f32).collect(),
    })
}

fn end(id: u64) -> CallEvent {
    CallEvent::Ended(CallEnd {
        id: EngineCallId::new(id),
        reason: EndReason::LcTerminator,
        frame_count: 2,
        timestamp: SystemTime::UNIX_EPOCH + Duration::from_millis(STARTED_MS + 1000),
        encrypted: false,
    })
}

/// Wait until the hub has `expected` clients registered.
fn wait_for_clients(sink: &WebSink, expected: usize) {
    let deadline = Instant::now() + READ_TIMEOUT;
    while lock(&sink.hub).client_count() != expected {
        assert!(
            Instant::now() < deadline,
            "client count never reached {expected}"
        );
        thread::sleep(Duration::from_millis(2));
    }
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
fn feed_sends_hello_talkgroups_snapshot_then_live_events_and_audio() {
    let (mut sink, address) = start_server();
    sink.handle_call(&start(1, false));
    sink.handle_call(&CallEvent::Updated(CallUpdate {
        emergency: Some(true),
        ..CallUpdate::new(EngineCallId::new(1))
    }));

    let mut client = connect(address);
    expect_greeting(&mut client);
    assert_eq!(
        next_json(&mut client),
        json!({
            "type": "call_start", "call_id": 1, "system": SYSTEM, "talkgroup": 4101,
            "source": 1001, "frequency_hz": FREQUENCY_HZ, "slot": null,
            "timestamp_ms": STARTED_MS, "encrypted": false, "emergency": true, "priority": 4
        }),
        "the snapshot carries the update"
    );
    wait_for_clients(&sink, 1);

    sink.handle_call(&audio(1, 0));
    sink.handle_call(&CallEvent::Updated(CallUpdate {
        source: Some(SourceId::new(1002)),
        ..CallUpdate::new(EngineCallId::new(1))
    }));
    sink.handle_call(&audio(1, 1));
    sink.handle_call(&end(1));

    // Audio is levelled one block behind: block 0 is sent when block 1
    // arrives, after the update, and block 1 just before the call's end.
    assert_eq!(
        next_json(&mut client),
        json!({"type": "call_update", "call_id": 1, "source": 1002})
    );
    let (call_id, sequence, samples) = next_audio(&mut client);
    assert_eq!((call_id, sequence), (1, 0));
    let levelled: Vec<i16> = (0..160).map(|i| i * 8).collect();
    assert_eq!(samples, levelled, "the fixed vocoder gain, as on the wire");
    assert_eq!(next_audio(&mut client).1, 1);
    assert_eq!(
        next_json(&mut client),
        json!({"type": "call_end", "call_id": 1, "reason": "terminator",
               "frame_count": 2, "timestamp_ms": STARTED_MS + 1000})
    );
    sink.shutdown();
}

/// The next message, which must be `patch_started` of 4101 with 4101 and
/// 4102; its `timestamp_ms` is the server's clock.
fn expect_patch_started(client: &mut Client) {
    let mut patch = next_json(client);
    assert!(patch["timestamp_ms"].is_u64(), "{patch}");
    patch.as_object_mut().unwrap().remove("timestamp_ms");
    assert_eq!(
        patch,
        json!({"type": "patch_started", "system": SYSTEM, "supergroup": 4101,
               "members": [4101, 4102]})
    );
}

#[test]
fn patches_go_live_and_are_replayed_before_calls_to_late_joiners() {
    let (mut sink, address) = start_server();
    let mut live = connect(address);
    expect_greeting(&mut live);
    wait_for_clients(&sink, 1);

    let members = vec![TalkgroupId::new(4101), TalkgroupId::new(4102)];
    sink.handle_patch(&PatchEvent::Started(PatchChange {
        supergroup: TalkgroupId::new(4101),
        members: members.clone(),
        stream_time: Duration::from_secs(1),
    }));
    let CallEvent::Started(mut patched) = start(1, false) else {
        unreachable!("start() is a call start")
    };
    patched.patched_talkgroups = members;
    sink.handle_call(&CallEvent::Started(patched));

    let call_start = json!({
        "type": "call_start", "call_id": 1, "system": SYSTEM, "talkgroup": 4101,
        "source": 1001, "frequency_hz": FREQUENCY_HZ, "slot": null,
        "timestamp_ms": STARTED_MS, "encrypted": false, "emergency": false, "priority": 4,
        "patched_talkgroups": [4101, 4102]
    });
    expect_patch_started(&mut live);
    assert_eq!(next_json(&mut live), call_start);

    let mut late = connect(address);
    expect_greeting(&mut late);
    expect_patch_started(&mut late);
    assert_eq!(next_json(&mut late), call_start, "the patch comes first");
    sink.shutdown();
}

#[test]
fn clear_the_air_goes_live_and_is_replayed_to_late_joiners() {
    let (mut sink, address) = start_server();
    let mut live = connect(address);
    expect_greeting(&mut live);
    wait_for_clients(&sink, 1);

    let change = |beeps| ClearTheAirChange {
        talkgroup: TalkgroupId::new(4101),
        beeps,
        stream_time: Duration::from_secs(1),
    };
    sink.handle_clear_the_air(&ClearTheAirEvent::Started(change(1)));
    let without_time = |mut message: Value| {
        assert!(message["timestamp_ms"].is_u64(), "{message}");
        message.as_object_mut().unwrap().remove("timestamp_ms");
        message
    };
    let started = json!({"type": "clear_the_air_started", "system": SYSTEM,
                         "talkgroup": 4101, "beeps": 1});
    assert_eq!(without_time(next_json(&mut live)), started);

    let mut late = connect(address);
    expect_greeting(&mut late);
    assert_eq!(without_time(next_json(&mut late)), started, "replayed");

    sink.handle_clear_the_air(&ClearTheAirEvent::Ended(change(2)));
    let ended = json!({"type": "clear_the_air_ended", "system": SYSTEM,
                       "talkgroup": 4101, "beeps": 2});
    assert_eq!(without_time(next_json(&mut live)), ended);
    assert_eq!(without_time(next_json(&mut late)), ended);
    sink.shutdown();
}

#[test]
fn encrypted_calls_carry_no_audio() {
    let (mut sink, address) = start_server();
    let mut client = connect(address);
    expect_greeting(&mut client);
    wait_for_clients(&sink, 1);

    sink.handle_call(&start(1, true));
    sink.handle_call(&audio(1, 0));
    sink.handle_call(&start(2, false));
    sink.handle_call(&audio(2, 0));
    sink.handle_call(&audio(2, 1));
    sink.handle_call(&CallEvent::Updated(CallUpdate {
        encrypted: Some(true),
        ..CallUpdate::new(EngineCallId::new(2))
    }));
    sink.handle_call(&audio(2, 2));
    sink.handle_call(&end(1));
    sink.handle_call(&end(2));

    let first = next_json(&mut client);
    assert_eq!(
        (&first["call_id"], &first["encrypted"]),
        (&json!(1), &json!(true))
    );
    assert_eq!(next_json(&mut client)["call_id"], 2);
    let (call_id, sequence, _) = next_audio(&mut client);
    assert_eq!((call_id, sequence), (2, 0), "clear until labelled");
    assert_eq!(
        next_json(&mut client),
        json!({"type": "call_update", "call_id": 2, "encrypted": true})
    );
    assert_eq!(next_json(&mut client)["type"], "call_end");
    assert_eq!(
        next_json(&mut client)["type"],
        "call_end",
        "no audio between: block 1, held when the label came, is dropped"
    );
    sink.shutdown();
}

#[test]
fn page_files_are_served_and_anything_else_is_not_found() {
    let (sink, address) = start_server();
    let page = http_get(address, "GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
    assert!(page.contains("Content-Type: text/html; charset=utf-8\r\n"));
    assert!(page.contains("Cache-Control: no-cache\r\n"));
    let index = std::str::from_utf8(http::STATIC_FILES[0].body).unwrap();
    assert!(page.ends_with(index), "{page}");

    let script = http_get(address, "GET /audio.js HTTP/1.1\r\n\r\n");
    assert!(script.contains("Content-Type: text/javascript; charset=utf-8\r\n"));

    let missing = http_get(address, "GET /nope HTTP/1.1\r\n\r\n");
    assert!(
        missing.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "{missing}"
    );
    sink.shutdown();
}

#[test]
fn cross_site_upgrade_is_refused() {
    let (sink, address) = start_server();
    let head = "GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://evil.example\r\n\
                Upgrade: websocket\r\nConnection: Upgrade\r\n\
                Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
    let response = http_get(address, head);
    assert!(
        response.starts_with("HTTP/1.1 403 Forbidden\r\n"),
        "{response}"
    );
    assert_eq!(lock(&sink.hub).client_count(), 0);
    sink.shutdown();
}

#[test]
fn a_client_that_never_reads_is_dropped_without_blocking_the_decoder() {
    /// Far more audio than the queue and the loopback socket buffers hold.
    const MAX_BLOCKS: u32 = 500_000;
    /// The longest one event may take to hand over; a blocked decoder
    /// would wait for the socket write timeout (seconds).
    const MAX_HANDLE: Duration = Duration::from_millis(500);
    let (mut sink, address) = start_server();
    let stalled = connect(address);
    wait_for_clients(&sink, 1);
    sink.handle_call(&start(1, false));

    let mut slowest = Duration::ZERO;
    let mut sequence = 0;
    while sequence < MAX_BLOCKS && lock(&sink.hub).client_count() == 1 {
        let started = Instant::now();
        sink.handle_call(&audio(1, sequence));
        slowest = slowest.max(started.elapsed());
        sequence += 1;
    }
    assert!(
        sequence < MAX_BLOCKS,
        "the stalled client was never dropped"
    );
    assert!(
        slowest < MAX_HANDLE,
        "an event took {slowest:?} to hand over"
    );

    // The server still serves a new client, with the call in progress.
    let mut fresh = connect(address);
    expect_greeting(&mut fresh);
    assert_eq!(next_json(&mut fresh)["type"], "call_start");
    drop(stalled);
    sink.shutdown();
}

#[test]
fn shutdown_flushes_then_closes_clients() {
    let (mut sink, address) = start_server();
    let mut client = connect(address);
    expect_greeting(&mut client);
    wait_for_clients(&sink, 1);
    sink.handle_call(&start(1, false));
    sink.shutdown();

    assert_eq!(next_json(&mut client)["type"], "call_start");
    assert!(matches!(next_message(&mut client), Message::Close(_)));
}

#[test]
fn bind_failure_is_actionable() {
    let error = super::start(
        "not-an-address",
        SYSTEM.into(),
        &TalkgroupTable::default(),
        None,
        idle_wire(),
    )
    .err()
    .unwrap();
    assert!(format!("{error}").contains("HOST:PORT"), "{error}");
}

#[test]
fn audio_message_layout_is_little_endian() {
    let Message::Binary(bytes) =
        audio_message(CallId(0x0102_0304_0506_0708), 0x0A0B_0C0D, &[-2; 160])
    else {
        unreachable!()
    };
    assert_eq!(&bytes[..8], &[8, 7, 6, 5, 4, 3, 2, 1]);
    assert_eq!(&bytes[8..12], &[0x0D, 0x0C, 0x0B, 0x0A]);
    assert_eq!(&bytes[12..14], &(-2_i16).to_le_bytes());
    assert_eq!(bytes.len(), 12 + 320);
}

// ---------------------------------------------------------------------------
// Investigate requests (#236)
// ---------------------------------------------------------------------------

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

/// An investigate buffer saving under `dir`, and a server whose page can
/// use it.
fn start_investigating_server(dir: &Path) -> (WebSink, SocketAddr, Investigation) {
    let investigation = start_investigation(dir);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let table = TalkgroupTable::parse(TALKGROUPS_CSV, Path::new("test.csv")).unwrap();
    let sink = serve(
        listener,
        SYSTEM.into(),
        &table,
        Some(investigation.handle()),
        idle_wire(),
    )
    .unwrap();
    (sink, address, investigation)
}

/// Ask for a save of `call_id` and return the reply, skipping any feed
/// messages before it.
fn request_investigation(client: &mut Client, call_id: u64) -> Value {
    let request = json!({"type": "investigate", "call_id": call_id}).to_string();
    client.send(Message::text(request)).unwrap();
    loop {
        if let Message::Text(text) = next_message(client) {
            let message: Value = serde_json::from_str(&text).unwrap();
            if message["type"] == "investigate_reply" {
                return message;
            }
        }
    }
}

#[test]
fn hello_says_the_buffer_is_off_and_requests_are_refused() {
    let (sink, address) = start_server();
    let mut client = connect(address);
    expect_greeting(&mut client);
    assert_eq!(
        request_investigation(&mut client, 1),
        json!({"type": "investigate_reply", "call_id": 1, "accepted": false,
               "reason": "the investigate buffer is off"})
    );
    // Other text, and malformed requests, get no answer.
    client.send(Message::text("not json")).unwrap();
    client
        .send(Message::text(r#"{"type":"subscribe"}"#))
        .unwrap();
    assert_eq!(request_investigation(&mut client, 2)["call_id"], json!(2));
    sink.shutdown();
}

#[test]
fn a_save_asked_for_over_the_socket_writes_a_bundle() {
    let root = tempfile::tempdir().unwrap();
    let (mut sink, address, investigation) = start_investigating_server(root.path());
    let investigate = investigation.handle();
    let mut asker = connect(address);
    let hello = next_json(&mut asker);
    assert_eq!(
        hello["investigate"],
        json!({"enabled": true, "window_s": 10})
    );
    let mut other = connect(address);
    wait_for_clients(&sink, 2);

    // The decoder: a voice channel recording blocks, and a call on it
    // whose audio the page receives.
    let frequency = Frequency::from_hz(FREQUENCY_HZ);
    let mut recorder = investigate.voice_recorder(frequency, 1, None);
    let block: Vec<num_complex::Complex<f32>> = (0..100)
        .map(|n| num_complex::Complex::from_polar(0.2, n as f32))
        .collect();
    let mut now = 0;
    let mut run = |blocks: u64, now: &mut u64| {
        for _ in 0..blocks {
            recorder.record_block(*now + 1, &block);
            *now += 400;
            investigate.set_now(*now);
        }
    };
    let call = start(7, false);
    investigate.note_call(&call, now);
    sink.handle_call(&call);
    run(100, &mut now);
    for sequence in 0..3 {
        sink.handle_call(&audio(7, sequence));
    }

    let reply = request_investigation(&mut asker, 7);
    assert_eq!(reply["accepted"], json!(true), "{reply}");
    assert_eq!(reply["talkgroup"], json!(4101));
    let bundle = reply["bundle"].as_str().unwrap().to_string();
    assert!(bundle.starts_with("investigation-") && bundle.ends_with("-tg4101"));
    // One save per talkgroup at a time.
    let again = request_investigation(&mut asker, 7);
    assert_eq!(again["accepted"], json!(false));
    assert_eq!(
        again["reason"],
        json!("a save of talkgroup 4101 is already in progress")
    );
    assert_eq!(
        request_investigation(&mut asker, 99)["reason"],
        json!("call 99 is not in the investigate buffer")
    );

    run(50, &mut now);
    let ended = end(7);
    investigate.note_call(&ended, now);
    sink.handle_call(&ended);
    investigation.finish();

    let manifest = trunker::investigate::bundle::read_manifest(&root.path().join(&bundle)).unwrap();
    assert_eq!(manifest.status, "complete");
    assert_eq!(manifest.talkgroup, 4101);
    assert_eq!(manifest.requested_call_id, 7);
    // Three blocks went in; the page has received all three, the last at
    // the call's end.
    assert_eq!(manifest.heard_samples, 3 * AUDIO_FRAME_SAMPLES as u64);
    assert_eq!(manifest.channels.len(), 1);
    assert_eq!(manifest.channels[0].blocks, 150);
    let text = std::fs::read_to_string(root.path().join(&bundle).join("manifest.json")).unwrap();
    assert!(!text.contains("1001"), "a unit ID in the manifest: {text}");

    // The reply went to the asker alone: the other page saw only the feed.
    other
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    while let Ok(message) = other.read() {
        if let Message::Text(text) = message {
            assert!(!text.contains("investigate_reply"), "{text}");
        }
    }
    sink.shutdown();
}
