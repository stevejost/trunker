//! Golden wire frames for the TypeScript client (`clients/packages/protocol`).
//!
//! Writes one `.bin` file per frame (exactly the bytes a server sends: one
//! WebSocket binary message, or one stretch of a TCP stream), `stream.bin`
//! with all of them back to back as a TCP stream carries them, and
//! `fixtures.json` describing each frame: its kind and its decoded message.
//!
//! The test fails when the checked-in files differ from a fresh
//! generation, so a protocol change cannot land without updating the
//! TypeScript side's fixtures. Regenerate with:
//!
//! ```text
//! TRUNKER_REGENERATE=1 cargo test -p trunker-wire --test fixtures
//! ```
//!
//! Unit IDs and talkgroups here are synthetic.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};
use trunker_wire::{
    AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE_HZ, AudioFormat, AudioPacket, CallEndReason, CallId,
    ClearTheAir, Command, Event, FrameKind, HEARTBEAT_INTERVAL_MS, Hello, PROTOCOL_NAME,
    PROTOCOL_VERSION, Patch, Target, write_frame,
};

/// Set to regenerate the fixtures instead of checking them.
const REGENERATE: &str = "TRUNKER_REGENERATE";

/// The fixtures' system name.
const SYSTEM: &str = "demo";

/// A fixed wall-clock time, milliseconds since the Unix epoch.
const TIMESTAMP_MS: u64 = 1_700_000_000_000;

/// One Opus packet as `p25 trunk` encodes it (8 kHz mono, narrowband
/// voice, 12 kbit/s, complexity 10, no FEC or DTX): the first 20 ms of a
/// 400 Hz tone at amplitude 8000, from a fresh encoder.
///
/// Opus encoders are not bit-exact across builds and platforms, so the
/// packet is kept here rather than encoded at test time; the test checks
/// that it decodes to 20 ms of tone.
const TONE_OPUS_PACKET: [u8; 31] = [
    0x08, 0x83, 0x3e, 0xa4, 0x88, 0xb9, 0x4d, 0x68, 0x0c, 0xf2, 0x50, 0x32, 0x57, 0x05, 0x0d, 0x31,
    0x3b, 0xd3, 0x7b, 0xc7, 0xd9, 0x32, 0x01, 0x66, 0x23, 0xf5, 0xd5, 0xef, 0x5e, 0x57, 0x80,
];

/// The TOC byte of a SILK-only, narrowband, 20 ms, mono, one-frame Opus
/// packet (RFC 6716 §3.1: configuration 1).
const SILK_NARROWBAND_20_MS_TOC: u8 = 0x08;

/// A kind byte no protocol revision uses, for testing that receivers skip
/// unknown frames.
const UNKNOWN_KIND: u8 = 0x7F;

/// One fixture frame.
struct Fixture {
    /// File name without the `.bin` extension.
    name: &'static str,
    kind: FrameKind,
    payload: Vec<u8>,
    /// What a receiver decodes the frame to.
    message: Value,
}

/// A frame whose payload is a JSON message.
fn json_fixture(name: &'static str, kind: FrameKind, message: &impl Serialize) -> Fixture {
    let payload = serde_json::to_vec(message).unwrap();
    let message = serde_json::from_slice(&payload).unwrap();
    Fixture {
        name,
        kind,
        payload,
        message,
    }
}

fn hello() -> Fixture {
    let hello = Hello {
        protocol: PROTOCOL_NAME.into(),
        version: PROTOCOL_VERSION,
        audio: AudioFormat::v1(),
    };
    json_fixture("hello", FrameKind::Hello, &hello)
}

fn call_start(call_id: u64, encrypted: bool) -> Event {
    Event::CallStart {
        call_id: CallId(call_id),
        system: SYSTEM.into(),
        talkgroup: 200,
        source: (!encrypted).then_some(1001),
        frequency_hz: 851_012_500,
        slot: None,
        timestamp_ms: TIMESTAMP_MS,
        encrypted,
        emergency: false,
        priority: Some(4),
        patched_talkgroups: if encrypted { vec![] } else { vec![200, 210] },
    }
}

fn patch() -> Patch {
    Patch {
        system: SYSTEM.into(),
        supergroup: 200,
        members: vec![200, 210],
        timestamp_ms: TIMESTAMP_MS,
    }
}

fn clear_the_air(beeps: u32) -> ClearTheAir {
    ClearTheAir {
        system: SYSTEM.into(),
        talkgroup: 300,
        beeps,
        timestamp_ms: TIMESTAMP_MS,
    }
}

/// One of every event, and a second `call_start` with the optional fields
/// the other leaves out.
fn events() -> Vec<Fixture> {
    let event = |name, event: Event| json_fixture(name, FrameKind::Event, &event);
    vec![
        event("event_call_start", call_start(7, false)),
        event("event_call_start_encrypted", call_start(8, true)),
        event(
            "event_call_update",
            Event::CallUpdate {
                call_id: CallId(7),
                source: Some(1002),
                emergency: Some(true),
                encrypted: None,
            },
        ),
        event(
            "event_call_end",
            Event::CallEnd {
                call_id: CallId(7),
                reason: CallEndReason::Terminator,
                frame_count: 50,
                timestamp_ms: TIMESTAMP_MS + 1_000,
            },
        ),
        event("event_patch_started", Event::PatchStarted(patch())),
        event("event_patch_updated", Event::PatchUpdated(patch())),
        event("event_patch_ended", Event::PatchEnded(patch())),
        event(
            "event_clear_the_air_started",
            Event::ClearTheAirStarted(clear_the_air(1)),
        ),
        event(
            "event_clear_the_air_ended",
            Event::ClearTheAirEnded(clear_the_air(3)),
        ),
    ]
}

fn commands() -> Vec<Fixture> {
    let subscribe = Command::Subscribe {
        targets: vec![
            Target {
                system: SYSTEM.into(),
                talkgroup: 200,
            },
            Target {
                system: SYSTEM.into(),
                talkgroup: 300,
            },
        ],
    };
    vec![
        json_fixture("command_subscribe", FrameKind::Command, &subscribe),
        json_fixture(
            "command_subscribe_all",
            FrameKind::Command,
            &Command::SubscribeAll,
        ),
    ]
}

/// The audio, heartbeat and unknown-kind frames, whose payloads are not
/// JSON.
fn binary_frames() -> Vec<Fixture> {
    let packet = AudioPacket {
        call_id: CallId(7),
        sequence: 0,
        data: TONE_OPUS_PACKET.to_vec(),
    };
    vec![
        Fixture {
            name: "audio",
            kind: FrameKind::Audio,
            payload: packet.to_payload(),
            message: json!({
                "call_id": packet.call_id.0,
                "sequence": packet.sequence,
                "data": packet.data,
            }),
        },
        Fixture {
            name: "heartbeat",
            kind: FrameKind::Heartbeat,
            payload: Vec::new(),
            message: Value::Null,
        },
        Fixture {
            name: "unknown_kind",
            kind: FrameKind::Unknown(UNKNOWN_KIND),
            payload: b"added by a later revision".to_vec(),
            message: Value::Null,
        },
    ]
}

fn all_fixtures() -> Vec<Fixture> {
    let mut fixtures = vec![hello()];
    fixtures.extend(events());
    fixtures.extend(commands());
    fixtures.extend(binary_frames());
    fixtures
}

fn kind_name(kind: FrameKind) -> &'static str {
    match kind {
        FrameKind::Hello => "hello",
        FrameKind::Event => "event",
        FrameKind::Audio => "audio",
        FrameKind::Command => "command",
        FrameKind::Heartbeat => "heartbeat",
        FrameKind::Unknown(_) => "unknown",
    }
}

/// Every fixture file's name and bytes.
fn generate() -> BTreeMap<String, Vec<u8>> {
    let fixtures = all_fixtures();
    let mut files = BTreeMap::new();
    let mut stream = Vec::new();
    let mut described = Vec::new();
    for fixture in &fixtures {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, fixture.kind, &fixture.payload).unwrap();
        stream.extend_from_slice(&bytes);
        let file = format!("{}.bin", fixture.name);
        described.push(json!({
            "file": file,
            "kind": kind_name(fixture.kind),
            "kind_byte": fixture.kind.to_byte(),
            "length": bytes.len(),
            "message": fixture.message,
        }));
        files.insert(file, bytes);
    }
    let index = json!({
        "about": "Golden trunker-wire frames, generated by crates/wire/tests/fixtures.rs. \
                  Regenerate with: TRUNKER_REGENERATE=1 cargo test -p trunker-wire --test fixtures",
        "protocol": PROTOCOL_NAME,
        "version": PROTOCOL_VERSION,
        "heartbeat_interval_ms": HEARTBEAT_INTERVAL_MS,
        "stream": "stream.bin",
        "frames": described,
    });
    let mut json = serde_json::to_string_pretty(&index).unwrap();
    json.push('\n');
    files.insert("stream.bin".into(), stream);
    files.insert("fixtures.json".into(), json.into_bytes());
    files
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../clients/packages/protocol/fixtures")
}

#[test]
fn checked_in_fixtures_match_a_fresh_generation() {
    let dir = fixture_dir();
    let files = generate();
    if std::env::var_os(REGENERATE).is_some() {
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in &files {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
    }
    let hint = format!("regenerate with {REGENERATE}=1 cargo test -p trunker-wire --test fixtures");
    for (name, bytes) in &files {
        let on_disk =
            std::fs::read(dir.join(name)).unwrap_or_else(|error| panic!("{name}: {error}; {hint}"));
        assert!(on_disk == *bytes, "{name} is stale; {hint}");
    }
    for entry in std::fs::read_dir(&dir).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(
            files.contains_key(&name),
            "{name} is not a generated fixture; remove it"
        );
    }
}

#[test]
fn every_frame_decodes_back_to_its_message() {
    for fixture in all_fixtures() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, fixture.kind, &fixture.payload).unwrap();
        let frame = trunker_wire::Frame::from_message(&bytes).unwrap();
        assert_eq!(frame.kind, fixture.kind, "{}", fixture.name);
        match fixture.kind {
            FrameKind::Hello => {
                frame.json::<Hello>(FrameKind::Hello).unwrap();
            }
            FrameKind::Event => {
                let event: Event = frame.json(FrameKind::Event).unwrap();
                assert_ne!(event, Event::Unknown, "{}", fixture.name);
            }
            FrameKind::Command => {
                frame.json::<Command>(FrameKind::Command).unwrap();
            }
            FrameKind::Audio => {
                let packet = AudioPacket::from_payload(&frame.payload).unwrap();
                assert_eq!(packet.data, TONE_OPUS_PACKET);
            }
            FrameKind::Heartbeat | FrameKind::Unknown(_) => {}
        }
    }
}

#[test]
fn the_audio_fixture_is_20_ms_of_tone_as_p25_encodes_it() {
    assert_eq!(TONE_OPUS_PACKET[0], SILK_NARROWBAND_20_MS_TOC);
    let mut decoder = opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Mono).unwrap();
    let mut pcm = [0_i16; AUDIO_FRAME_SAMPLES];
    let samples = decoder.decode(&TONE_OPUS_PACKET, &mut pcm, false).unwrap();
    assert_eq!(samples, AUDIO_FRAME_SAMPLES);
    let peak = pcm
        .iter()
        .map(|sample| sample.unsigned_abs())
        .max()
        .unwrap();
    // A fresh decoder ramps up over the first packet; the tone's peak is
    // 8000.
    assert!(peak > 1_000, "decoded peak {peak}");
}
