//! End-to-end tests of trunker-wire over WebSocket (`/wire`) on loopback,
//! with tungstenite playing the client and `--serve`'s TCP server as the
//! reference transport.

use std::io::Read;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use trunker::call_processor::{ClearTheAirChange, ClearTheAirEvent};
use trunker::call_stream::{CallAudio, CallEnd, CallEvent, CallStart, CallUpdate};
use trunker::call_tracker::{CallId as EngineCallId, EndReason};
use trunker::p25::types::{Frequency, SourceId, TalkgroupId};
use trunker::patch::{PatchChange, PatchEvent};
use trunker_wire::{
    AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE_HZ, AudioFormat, AudioPacket, CallId, Command, Event,
    Frame, FrameKind, Hello, InvestigateInfo, PROTOCOL_NAME, PROTOCOL_VERSION, SystemInfo, Target,
    write_frame,
};
use tungstenite::Message;
use tungstenite::protocol::frame::coding::CloseCode;

use super::serve;
use crate::hub::{AudioFilter, SharedFrame};
use crate::lock;
use crate::serve::{FeedSettings, WireEndpoint, WireSink};
use crate::talkgroups::TalkgroupTable;

const SYSTEM: &str = "srrcs";
const FREQUENCY_HZ: u64 = 851_062_500;
const STARTED_MS: u64 = 1_700_000_000_000;
const READ_TIMEOUT: Duration = Duration::from_secs(5);

type Client = tungstenite::WebSocket<TcpStream>;

/// The wire feed and a web server whose `/wire` serves it. With `tcp`, the
/// feed also has `--serve`'s TCP server.
fn start_servers(tcp: bool) -> (WireSink, super::WebServer, SocketAddr) {
    let wire = if tcp {
        crate::serve::start("127.0.0.1:0", FeedSettings::named(SYSTEM)).unwrap()
    } else {
        crate::serve::feed(FeedSettings::named(SYSTEM)).unwrap()
    };
    start_web(wire)
}

/// A web server whose `/wire` serves `wire`.
fn start_web(wire: WireSink) -> (WireSink, super::WebServer, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let web = serve(listener, wire.endpoint()).unwrap();
    (wire, web, address)
}

/// Open `/wire` and read the hello, after which the client is registered.
fn connect(address: SocketAddr) -> Client {
    connect_to(address, "/wire")
}

/// Open `path` and read the hello, after which the client is registered.
fn connect_to(address: SocketAddr, path: &str) -> Client {
    let mut client = connect_raw_to(address, path);
    let hello: Hello = next_frame(&mut client).json(FrameKind::Hello).unwrap();
    assert_eq!(
        hello,
        Hello {
            protocol: PROTOCOL_NAME.into(),
            version: PROTOCOL_VERSION,
            audio: AudioFormat::v1(),
            systems: vec![SystemInfo {
                name: SYSTEM.into(),
                investigate: None,
            }],
        }
    );
    client
}

/// Open `/wire` without reading anything.
fn connect_raw(address: SocketAddr) -> Client {
    connect_raw_to(address, "/wire")
}

/// Open `path` without reading anything.
fn connect_raw_to(address: SocketAddr, path: &str) -> Client {
    let stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    let (client, _) = tungstenite::client(format!("ws://{address}{path}"), stream).unwrap();
    client
}

/// The next message that is not a ping or pong.
fn next_message(client: &mut Client) -> Message {
    loop {
        match client.read().unwrap() {
            Message::Ping(_) | Message::Pong(_) => {}
            message => return message,
        }
    }
}

/// The next binary message's bytes: one whole wire frame.
fn next_frame_bytes(client: &mut Client) -> Vec<u8> {
    match next_message(client) {
        Message::Binary(bytes) => bytes.to_vec(),
        other => panic!("expected a binary message, got {other:?}"),
    }
}

fn next_frame(client: &mut Client) -> Frame {
    Frame::from_message(&next_frame_bytes(client)).unwrap()
}

fn next_event(client: &mut Client) -> Event {
    next_frame(client).json(FrameKind::Event).unwrap()
}

fn next_audio(client: &mut Client) -> AudioPacket {
    let frame = next_frame(client);
    assert_eq!(frame.kind, FrameKind::Audio);
    AudioPacket::from_payload(&frame.payload).unwrap()
}

/// The next frame's bytes on a TCP wire connection, length prefix and all.
fn next_tcp_frame_bytes(stream: &mut TcpStream) -> Vec<u8> {
    let mut bytes = vec![0; 4];
    stream.read_exact(&mut bytes).unwrap();
    let length = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    bytes.resize(4 + length, 0);
    stream.read_exact(&mut bytes[4..]).unwrap();
    bytes
}

fn send_command(client: &mut Client, command: &Command) {
    let mut bytes = Vec::new();
    write_frame(
        &mut bytes,
        FrameKind::Command,
        &serde_json::to_vec(command).unwrap(),
    )
    .unwrap();
    client.send(Message::binary(bytes)).unwrap();
}

/// Wait until the wire hub has `expected` clients registered.
fn wait_for_clients(wire: &WireEndpoint, expected: usize) {
    let deadline = Instant::now() + READ_TIMEOUT;
    while lock(&wire.hub).client_count() != expected {
        assert!(
            Instant::now() < deadline,
            "client count never reached {expected}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Wait until some wire client's filter is `expected`.
fn wait_for_filter(wire: &WireEndpoint, expected: &AudioFilter) {
    let deadline = Instant::now() + READ_TIMEOUT;
    while !lock(&wire.hub).filters().contains(expected) {
        assert!(Instant::now() < deadline, "filter never applied");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn target(talkgroup: u32) -> Target {
    Target {
        system: SYSTEM.into(),
        talkgroup,
    }
}

fn start(id: u64, talkgroup: u16) -> CallEvent {
    CallEvent::Started(CallStart {
        id: EngineCallId::new(id),
        talkgroup: TalkgroupId::new(talkgroup),
        source: Some(SourceId::new(1001)),
        frequency: Frequency::from_hz(FREQUENCY_HZ),
        timestamp: SystemTime::UNIX_EPOCH + Duration::from_millis(STARTED_MS),
        encrypted: false,
        emergency: false,
        priority: Some(4),
        patched_talkgroups: Vec::new(),
    })
}

/// A 20 ms block of a 400 Hz tone.
fn audio(id: u64, sequence: u32) -> CallEvent {
    CallEvent::Audio(CallAudio {
        id: EngineCallId::new(id),
        sequence,
        samples: (0..AUDIO_FRAME_SAMPLES)
            .map(|i| (i as f32 * std::f32::consts::TAU * 400.0 / 8000.0).sin() * 1000.0)
            .collect(),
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

fn expect_call_start(client: &mut Client, id: u64) {
    let event = next_event(client);
    assert!(
        matches!(event, Event::CallStart { call_id: CallId(actual), .. } if actual == id),
        "expected call_start {id}, got {event:?}"
    );
}

fn expect_call_end(client: &mut Client, id: u64) {
    let event = next_event(client);
    assert!(
        matches!(event, Event::CallEnd { call_id: CallId(actual), .. } if actual == id),
        "expected call_end {id}, got {event:?}"
    );
}

/// Decode an Opus packet and return its peak sample.
fn decoded_peak(decoder: &mut opus::Decoder, packet: &AudioPacket) -> u16 {
    let mut pcm = [0_i16; AUDIO_FRAME_SAMPLES];
    let samples = decoder.decode(&packet.data, &mut pcm, false).unwrap();
    assert_eq!(samples, AUDIO_FRAME_SAMPLES, "one packet is 20 ms");
    pcm.iter()
        .map(|sample| sample.unsigned_abs())
        .max()
        .unwrap()
}

#[test]
fn a_wire_client_gets_events_for_every_call_and_audio_for_its_subscription() {
    let (mut wire, web, address) = start_servers(false);
    let endpoint = wire.endpoint();
    let mut everything = connect(address);
    let mut only_200 = connect(address);
    send_command(
        &mut only_200,
        &Command::Subscribe {
            targets: vec![target(200)],
        },
    );
    wait_for_filter(&endpoint, &AudioFilter::Targets(vec![target(200)]));

    wire.handle_call(&start(1, 100));
    wire.handle_call(&start(2, 200));
    for sequence in 0..3 {
        wire.handle_call(&audio(1, sequence));
        wire.handle_call(&audio(2, sequence));
    }
    wire.handle_call(&end(1));
    wire.handle_call(&end(2));

    // Subscribed to everything: both calls' audio, leveled one block
    // behind, and real Opus.
    expect_call_start(&mut everything, 1);
    expect_call_start(&mut everything, 2);
    let mut decoders =
        [1, 2].map(|_| opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Mono).unwrap());
    for sequence in 0..2 {
        for call in [1_u64, 2] {
            let packet = next_audio(&mut everything);
            assert_eq!((packet.call_id, packet.sequence), (CallId(call), sequence));
            let decoder = &mut decoders[usize::try_from(call - 1).unwrap()];
            decoded_peak(decoder, &packet);
        }
    }
    assert_eq!(next_audio(&mut everything).call_id, CallId(1), "last block");
    expect_call_end(&mut everything, 1);
    assert_eq!(next_audio(&mut everything).call_id, CallId(2), "last block");
    expect_call_end(&mut everything, 2);

    // Subscribed to 200: every event, but call 1 carries no audio.
    expect_call_start(&mut only_200, 1);
    expect_call_start(&mut only_200, 2);
    let mut decoder = opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Mono).unwrap();
    let mut peak = 0;
    for sequence in 0..2 {
        let packet = next_audio(&mut only_200);
        assert_eq!((packet.call_id, packet.sequence), (CallId(2), sequence));
        peak = peak.max(decoded_peak(&mut decoder, &packet));
    }
    // The tone's raw peak is 1000; the fixed vocoder gain puts it near 8000.
    assert!(peak > 4_000, "decoded peak {peak}");
    expect_call_end(&mut only_200, 1);
    assert_eq!(next_audio(&mut only_200).sequence, 2);
    expect_call_end(&mut only_200, 2);

    // Shutdown flushes, then closes with Going Away.
    wire.handle_call(&start(3, 100));
    wire.shutdown();
    expect_call_start(&mut everything, 3);
    let Message::Close(Some(close)) = next_message(&mut everything) else {
        panic!("expected a close frame");
    };
    assert_eq!(close.code, CloseCode::Away);
    web.shutdown();
}

/// Patch and clear-the-air changes, made now.
fn patch(started: bool) -> PatchEvent {
    let change = PatchChange {
        supergroup: TalkgroupId::new(3571),
        members: vec![TalkgroupId::new(3565), TalkgroupId::new(3571)],
        stream_time: Duration::ZERO,
    };
    if started {
        PatchEvent::Started(change)
    } else {
        PatchEvent::Ended(change)
    }
}

fn clear_the_air(started: bool) -> ClearTheAirEvent {
    let change = ClearTheAirChange {
        talkgroup: TalkgroupId::new(4101),
        beeps: 1,
        stream_time: Duration::ZERO,
    };
    if started {
        ClearTheAirEvent::Started(change)
    } else {
        ClearTheAirEvent::Ended(change)
    }
}

#[test]
fn websocket_and_tcp_clients_get_byte_identical_frames() {
    let (mut wire, web, address) = start_servers(true);
    let endpoint = wire.endpoint();
    let tcp_address = wire.tcp_address().unwrap();
    let mut tcp = TcpStream::connect(tcp_address).unwrap();
    tcp.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    let mut websocket = connect_raw(address);
    wait_for_clients(&endpoint, 2);

    // Everything a feed sends: a patch, an alert, calls with an update and
    // audio, and their ends.
    wire.handle_patch(&patch(true));
    wire.handle_clear_the_air(&clear_the_air(true));
    wire.handle_call(&start(1, 3571));
    wire.handle_call(&audio(1, 0));
    wire.handle_call(&CallEvent::Updated(CallUpdate {
        emergency: Some(true),
        ..CallUpdate::new(EngineCallId::new(1))
    }));
    wire.handle_call(&audio(1, 1));
    // A late joiner on each transport gets the same replay.
    let mut late_tcp = TcpStream::connect(tcp_address).unwrap();
    late_tcp.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    let mut late_websocket = connect_raw(address);
    wait_for_clients(&endpoint, 4);
    wire.handle_call(&audio(1, 2));
    wire.handle_call(&end(1));
    wire.handle_clear_the_air(&clear_the_air(false));
    wire.handle_patch(&patch(false));

    // Hello, patch, alert, start, audio 0, update, audio 1, audio 2,
    // end, alert end, patch end.
    const FRAMES: usize = 11;
    let tcp_frames: Vec<Vec<u8>> = (0..FRAMES)
        .map(|_| next_tcp_frame_bytes(&mut tcp))
        .collect();
    let websocket_frames: Vec<Vec<u8>> = (0..FRAMES)
        .map(|_| next_frame_bytes(&mut websocket))
        .collect();
    assert_eq!(websocket_frames, tcp_frames);
    let kinds: Vec<FrameKind> = tcp_frames
        .iter()
        .map(|bytes| Frame::from_message(bytes).unwrap().kind)
        .collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| **kind == FrameKind::Audio)
            .count(),
        3
    );

    // Hello, the patch, the alert and the updated call start, then audio 1
    // and 2, the end, the alert's end and the patch's end.
    const LATE_FRAMES: usize = 9;
    let late_tcp_frames: Vec<Vec<u8>> = (0..LATE_FRAMES)
        .map(|_| next_tcp_frame_bytes(&mut late_tcp))
        .collect();
    let late_websocket_frames: Vec<Vec<u8>> = (0..LATE_FRAMES)
        .map(|_| next_frame_bytes(&mut late_websocket))
        .collect();
    assert_eq!(late_websocket_frames, late_tcp_frames);
    assert_eq!(late_tcp_frames[0], tcp_frames[0], "the same hello");
    wire.shutdown();
    web.shutdown();
}

#[test]
fn a_lagging_wire_client_is_dropped_without_stalling_the_others() {
    /// Frames far larger than audio, so a client that never reads fills
    /// the loopback socket buffers and then its queue quickly.
    const BIG_FRAME_BYTES: usize = 32 * 1024;
    /// Far more than the queue and the socket buffers hold.
    const MAX_FRAMES: u64 = 20_000;
    /// The longest one frame may take to hand over; a blocked feed would
    /// wait for the socket write timeout (seconds).
    const MAX_HANDLE: Duration = Duration::from_millis(500);
    let (wire, web, address) = start_servers(false);
    let endpoint = wire.endpoint();
    let stalled = connect(address);
    let mut healthy = connect(address);
    wait_for_clients(&endpoint, 2);
    let reader = std::thread::spawn(move || {
        let mut received = 0_u64;
        while let Message::Binary(bytes) = next_message(&mut healthy) {
            assert_eq!(bytes.len(), BIG_FRAME_BYTES);
            received += 1;
        }
        received
    });

    let big: SharedFrame = Arc::from(vec![7_u8; BIG_FRAME_BYTES]);
    let mut slowest = Duration::ZERO;
    let mut sent = 0;
    while sent < MAX_FRAMES && lock(&endpoint.hub).client_count() == 2 {
        let started = Instant::now();
        lock(&endpoint.hub).call_started(CallId(sent), Arc::clone(&big));
        slowest = slowest.max(started.elapsed());
        sent += 1;
        // Let the healthy client keep up: it is not the one under test.
        if sent % 16 == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert!(sent < MAX_FRAMES, "the stalled client was never dropped");
    assert!(
        slowest < MAX_HANDLE,
        "a frame took {slowest:?} to hand over"
    );
    assert_eq!(
        lock(&endpoint.hub).client_count(),
        1,
        "the healthy one stays"
    );

    // Shutdown closes the healthy client after it has every frame.
    wire.shutdown();
    assert_eq!(reader.join().unwrap(), sent, "no frame lost or stalled");
    drop(stalled);
    web.shutdown();
}

#[test]
fn a_text_message_closes_the_wire_connection_and_not_the_others() {
    let (mut wire, web, address) = start_servers(false);
    let endpoint = wire.endpoint();
    let mut good = connect(address);
    let mut bad = connect(address);
    wait_for_clients(&endpoint, 2);
    bad.send(Message::text(r#"{"type":"subscribe_all"}"#))
        .unwrap();
    let Message::Close(Some(close)) = next_message(&mut bad) else {
        panic!("expected a close frame");
    };
    assert_eq!(close.code, CloseCode::Protocol);
    wait_for_clients(&endpoint, 1);

    wire.handle_call(&start(1, 100));
    expect_call_start(&mut good, 1);
    wire.shutdown();
    web.shutdown();
}

#[test]
fn the_largest_wire_frame_fits_a_message_and_a_larger_one_is_too_big() {
    let (wire, web, address) = start_servers(false);
    let endpoint = wire.endpoint();
    let mut client = connect(address);
    wait_for_clients(&endpoint, 1);
    // A frame of a kind from a later revision, as long as frames go: it
    // is skipped, and the connection stays up.
    let longest_payload = trunker_wire::MAX_FRAME_LENGTH as usize - 1;
    let mut largest = Vec::new();
    write_frame(
        &mut largest,
        FrameKind::Unknown(0x7F),
        &vec![0; longest_payload],
    )
    .unwrap();
    client.send(Message::binary(largest.clone())).unwrap();
    send_command(&mut client, &Command::Subscribe { targets: vec![] });
    wait_for_filter(&endpoint, &AudioFilter::Targets(vec![]));

    largest.push(0);
    client.send(Message::binary(largest)).unwrap();
    let Message::Close(Some(close)) = next_message(&mut client) else {
        panic!("expected a close frame");
    };
    assert_eq!(close.code, CloseCode::Size);
    wait_for_clients(&endpoint, 0);
    wire.shutdown();
    web.shutdown();
}

/// `/wire/signal` (#280): the hello, then the signal feed it subscribes
/// to and nothing else. A call open when it connects is not replayed, and
/// the events, audio, patches and alerts after are not sent, whatever it
/// asks; a `/wire` client beside it gets them all.
#[test]
fn a_signal_only_wire_client_gets_the_feed_and_no_events_or_audio() {
    use trunker::signal::{SignalControl, SignalOutput, SignalSetup};
    use trunker_wire::{SignalData, SignalEvent, SignalWindow, SpectrumRow};

    let feed = SignalControl::new(SignalSetup {
        system: SYSTEM.into(),
        device: "file".into(),
        sample_rate: 96_000,
        center: Frequency::from_hz(FREQUENCY_HZ),
        passband: trunker::sdr::passband::Passband::Flat,
        modulation: trunker::pipeline::Modulation::Cqpsk,
    })
    .unwrap();
    let wire = crate::serve::feed(FeedSettings {
        signal: Some(Arc::new(feed)),
        ..FeedSettings::named(SYSTEM)
    })
    .unwrap();
    let (mut wire, web, address) = start_web(wire);
    let endpoint = wire.endpoint();
    wire.handle_call(&start(1, 100));
    let mut signal = connect_to(address, "/wire/signal");
    let mut plain = connect(address);
    expect_call_start(&mut plain, 1);
    wait_for_clients(&endpoint, 2);

    send_command(&mut signal, &Command::SubscribeAll);
    send_command(
        &mut signal,
        &Command::SignalSubscribe {
            window: SignalWindow::ThirtySeconds,
            inspect_hz: None,
        },
    );
    let signal_event = |client: &mut Client| -> SignalEvent {
        next_frame(client).json(FrameKind::SignalEvent).unwrap()
    };
    let SignalEvent::Info(info) = signal_event(&mut signal) else {
        panic!("expected info");
    };
    assert_eq!(info.system, SYSTEM);
    assert!(matches!(signal_event(&mut signal), SignalEvent::Log { .. }));

    wire.handle_patch(&patch(true));
    wire.handle_clear_the_air(&clear_the_air(true));
    wire.handle_call(&start(2, 200));
    for sequence in 0..3 {
        wire.handle_call(&audio(1, sequence));
    }
    wire.handle_call(&end(1));
    wire.handle_call(&end(2));
    let rows: Vec<SpectrumRow> = (0..2)
        .map(|index| SpectrumRow {
            stream_ms: 200 * index,
            levels: vec![7, 8, 9],
        })
        .collect();
    for row in &rows {
        wire.handle_signal(&SignalOutput::Spectrum(row.clone()));
    }

    for row in rows {
        let frame = next_frame(&mut signal);
        assert_eq!(frame.kind, FrameKind::SignalData, "nothing before the feed");
        assert_eq!(
            SignalData::from_payload(&frame.payload).unwrap(),
            SignalData::Spectrum(row)
        );
    }
    let kinds: Vec<FrameKind> = (0..8).map(|_| next_frame(&mut plain).kind).collect();
    assert_eq!(
        kinds,
        [
            FrameKind::Event, // patch_started
            FrameKind::Event, // clear_the_air_started
            FrameKind::Event, // call_start 2
            FrameKind::Audio,
            FrameKind::Audio,
            FrameKind::Audio, // the last block, before its end
            FrameKind::Event, // call_end 1
            FrameKind::Event, // call_end 2
        ],
        "the /wire client gets everything"
    );
    wire.shutdown();
    let Message::Close(Some(close)) = next_message(&mut signal) else {
        panic!("expected a close frame: nothing else was queued");
    };
    assert_eq!(close.code, CloseCode::Away);
    web.shutdown();
}

/// Wait until no client is subscribed to any call's audio.
fn wait_for_no_audio(endpoint: &WireEndpoint) {
    let deadline = Instant::now() + READ_TIMEOUT;
    while lock(&endpoint.hub).wants_audio(SYSTEM, &[4101]) {
        assert!(Instant::now() < deadline, "still subscribed");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A `/wire` client gets the system and its investigate buffer in the
/// hello, then the talkgroup table (#251); its `investigate` is answered to
/// it alone, and the bundle keeps the audio the feed sent, whoever
/// subscribed. A `/wire/signal` client gets the hello alone.
#[test]
fn a_wire_client_gets_the_table_and_can_investigate() {
    let root = tempfile::tempdir().unwrap();
    let investigation = super::tests::start_investigation(root.path());
    let investigate = investigation.handle();
    let csv = "Decimal,Alpha Tag,Category\n4101,Sheriff Dispatch,Sheriff\n";
    let wire = crate::serve::feed(FeedSettings {
        investigate: Some(investigate.clone()),
        talkgroups: TalkgroupTable::parse(csv, std::path::Path::new("test.csv")).unwrap(),
        ..FeedSettings::named(SYSTEM)
    })
    .unwrap();
    let (mut wire, web, address) = start_web(wire);
    let endpoint = wire.endpoint();

    let mut asker = connect_raw(address);
    let hello: Hello = next_frame(&mut asker).json(FrameKind::Hello).unwrap();
    assert_eq!(
        hello.systems,
        [SystemInfo {
            name: SYSTEM.into(),
            investigate: Some(InvestigateInfo { window_s: 10 }),
        }]
    );
    let Event::Talkgroups(table) = next_event(&mut asker) else {
        panic!("expected the talkgroup table");
    };
    assert_eq!((table.part, table.parts), (0, 1));
    assert_eq!(table.talkgroups[0].talkgroup, 4101);
    assert_eq!(table.talkgroups[0].alpha_tag, "Sheriff Dispatch");
    let mut signal = connect_raw_to(address, "/wire/signal");
    assert_eq!(
        next_frame(&mut signal)
            .json::<Hello>(FrameKind::Hello)
            .unwrap(),
        hello
    );
    let mut other = connect_raw(address);
    next_frame(&mut other);
    assert!(matches!(next_event(&mut other), Event::Talkgroups(_)));
    wait_for_clients(&endpoint, 3);

    let call = start(7, 4101);
    let now = super::tests::record_call(&investigate, &call);
    wire.handle_call(&call);
    expect_call_start(&mut asker, 7);
    expect_call_start(&mut other, 7);
    let investigate_reply = |client: &mut Client, call_id| {
        send_command(
            client,
            &Command::Investigate {
                call_id: CallId(call_id),
            },
        );
        match next_event(client) {
            Event::InvestigateReply(reply) => reply,
            other => panic!("expected an investigate reply, got {other:?}"),
        }
    };
    let reply = investigate_reply(&mut asker, 7);
    assert!(reply.accepted, "{reply:?}");
    assert_eq!(reply.talkgroup, Some(4101));
    let bundle = reply.bundle.unwrap();
    assert!(bundle.ends_with("-tg4101"), "{bundle}");
    let again = investigate_reply(&mut asker, 7);
    assert_eq!(
        again.reason.as_deref(),
        Some("a save of talkgroup 4101 is already in progress")
    );
    assert_eq!(
        investigate_reply(&mut asker, 99).reason.as_deref(),
        Some("call 99 is not in the investigate buffer")
    );

    // The replies went to the asker alone, and the signal-only client
    // got nothing but its hello, not even the table.
    for client in [&mut asker, &mut other] {
        send_command(client, &Command::Subscribe { targets: vec![] });
    }
    wait_for_no_audio(&endpoint);
    for sequence in 0..3 {
        wire.handle_call(&audio(7, sequence));
    }
    let ended = end(7);
    investigate.note_call(&ended, now);
    wire.handle_call(&ended);
    expect_call_end(&mut other, 7);
    send_command(&mut signal, &Command::Investigate { call_id: CallId(7) });
    wire.shutdown();
    let Message::Close(Some(close)) = next_message(&mut signal) else {
        panic!("expected a close frame: nothing else was queued");
    };
    assert_eq!(close.code, CloseCode::Away);
    investigation.finish();
    let manifest = trunker::investigate::bundle::read_manifest(&root.path().join(&bundle)).unwrap();
    // All three blocks, the last at the call's end, with nobody subscribed.
    assert_eq!(manifest.heard_samples, 3 * AUDIO_FRAME_SAMPLES as u64);
    web.shutdown();
}
