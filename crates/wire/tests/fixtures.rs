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
    AudioFormat, AudioPacket, CallEndReason, CallId, ChannelRole, ChannelRow, ClearTheAir, Command,
    CompareSide, ConnectionStatus, EngineStatus, Event, EyeTrace, FrameCell, FrameCounts,
    FrameKind, FrameStrip, GatewayHistory, GatewayStatus, HEARTBEAT_INTERVAL_MS, Hello,
    InspectState, InvestigateBuffer, InvestigateInfo, InvestigateReply, Knob, KnobKind, KnobScale,
    KnobSet, KnobValue, LogEntry, LogKind, LoopProfile, LoopReadouts, PROTOCOL_NAME,
    PROTOCOL_VERSION, Patch, Profile, ReceiverStrip, Role, ShadowCompare, ShadowInspect,
    ShadowSession, ShadowState, SignalData, SignalEvent, SignalInfo, SignalInspect,
    SignalModulation, SignalRefusal, SignalTable, SignalWindow, SpectrumAxis, SpectrumRow,
    SyncReadout, SyncState, SystemInfo, TalkgroupInfo, Talkgroups, Target, UsageStatus, UserInfo,
    write_frame,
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
/// packet is kept here rather than encoded at test time. `p25`'s tests
/// check that it decodes to 20 ms of tone. (This crate's library stays
/// free of libopus; only `tests/opus_fixtures.rs` uses it.)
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
        systems: vec![SystemInfo {
            name: SYSTEM.into(),
            investigate: Some(InvestigateInfo { window_s: 120 }),
        }],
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
        slot: encrypted.then_some(1),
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

/// A talkgroup table entry; `mode` is RadioReference's.
fn talkgroup(talkgroup: u32, alpha_tag: &str, category: &str, mode: &str) -> TalkgroupInfo {
    TalkgroupInfo {
        talkgroup,
        alpha_tag: alpha_tag.into(),
        description: format!("{alpha_tag} (synthetic)"),
        tag: String::new(),
        category: category.into(),
        mode: mode.into(),
    }
}

fn investigate_reply(accepted: bool) -> Event {
    Event::InvestigateReply(InvestigateReply {
        call_id: CallId(7),
        accepted,
        bundle: accepted.then(|| "20231114-221320-tg200".into()),
        talkgroup: accepted.then_some(200),
        reason: (!accepted).then(|| "a save of talkgroup 200 is already in progress".into()),
    })
}

fn call_end(reason: CallEndReason) -> Event {
    Event::CallEnd {
        call_id: CallId(7),
        reason,
        frame_count: 50,
        timestamp_ms: TIMESTAMP_MS + 1_000,
    }
}

/// One of every event; a second `call_start` and `call_update` with the
/// optional fields the first leaves out, and a `call_end` per reason.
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
            "event_call_update_encrypted",
            Event::CallUpdate {
                call_id: CallId(7),
                source: None,
                emergency: None,
                encrypted: Some(true),
            },
        ),
        event("event_call_end", call_end(CallEndReason::Terminator)),
        event("event_call_end_timeout", call_end(CallEndReason::Timeout)),
        event(
            "event_call_end_displaced",
            call_end(CallEndReason::Displaced),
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
        event(
            "event_talkgroups",
            Event::Talkgroups(Talkgroups {
                system: SYSTEM.into(),
                part: 0,
                parts: 1,
                talkgroups: vec![
                    talkgroup(200, "Dispatch", "County", "D"),
                    talkgroup(210, "Tac 1", "County", "D"),
                    talkgroup(300, "Ops", "", "DE"),
                ],
            }),
        ),
        event("event_investigate_reply", investigate_reply(true)),
        event("event_investigate_reply_refused", investigate_reply(false)),
        event(
            "event_unsupported",
            Event::Unsupported {
                command: "authenticate".into(),
            },
        ),
        event(
            "event_signed_in",
            Event::SignedIn {
                role: Role::Listener,
            },
        ),
        event(
            "event_auth_failed",
            Event::AuthFailed {
                reason: "token signature does not verify".into(),
            },
        ),
        event("event_auth_expired", Event::AuthExpired),
        event("event_profile_saved", Event::ProfileSaved { version: 4 }),
        event(
            "event_profile_failed",
            Event::ProfileFailed {
                reason: "your settings could not be saved; try again later".into(),
                retry: true,
            },
        ),
        event(
            "event_profile",
            Event::Profile(Profile {
                version: 3,
                settings: json!({"scan_lists": ["County"], "volume": 0.8}),
            }),
        ),
        event(
            "event_users",
            Event::Users {
                users: vec![
                    UserInfo {
                        user: "user-2".into(),
                        name: Some("Kitchen".into()),
                    },
                    UserInfo {
                        user: "user-3".into(),
                        name: None,
                    },
                ],
            },
        ),
        event(
            "event_user_profile",
            Event::UserProfile {
                user: "user-2".into(),
                profile: Profile {
                    version: 3,
                    settings: json!({"scan_lists": ["County"], "volume": 0.8}),
                },
            },
        ),
        event(
            "event_user_profile_saved",
            Event::UserProfileSaved {
                user: "user-2".into(),
                version: 4,
            },
        ),
        event(
            "event_user_failed",
            Event::UserFailed {
                reason: "only an admin can do this".into(),
            },
        ),
        event(
            "event_gateway_history",
            Event::GatewayHistory(GatewayHistory {
                step_ms: 60_000,
                age_ms: 12_000,
                connections: vec![1, 3],
                audio: vec![0, 2],
                sent_bytes: vec![4_000, 2_900_000],
            }),
        ),
        event(
            "event_gateway_status",
            Event::GatewayStatus(GatewayStatus {
                user: Some("user-1".into()),
                uptime_ms: 7_200_000,
                sent_bytes: 90_000_000,
                most_connections: 3,
                too_slow: 1,
                engine: Some(EngineStatus {
                    linked_ms: 7_100_000,
                    received_bytes: 80_000_000,
                }),
                connections: vec![ConnectionStatus {
                    id: 4,
                    user: Some("user-2".into()),
                    connected_ms: 60_000,
                    audio: true,
                    sent_bytes: 1_500_000,
                }],
                usage: vec![UsageStatus {
                    user: "user-2".into(),
                    connected_ms: 3_600_000,
                    audio_ms: 3_000_000,
                    sent_bytes: 75_000_000,
                }],
            }),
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
        json_fixture(
            "command_signal_subscribe",
            FrameKind::Command,
            &Command::SignalSubscribe {
                window: SignalWindow::FiveMinutes,
                inspect_hz: Some(851_012_500),
            },
        ),
        json_fixture(
            "command_signal_subscribe_band",
            FrameKind::Command,
            &Command::SignalSubscribe {
                window: SignalWindow::OneHour,
                inspect_hz: None,
            },
        ),
        json_fixture(
            "command_signal_unsubscribe",
            FrameKind::Command,
            &Command::SignalUnsubscribe,
        ),
        json_fixture(
            "command_signal_tune",
            FrameKind::Command,
            &Command::SignalTune {
                param: "gardner.gain_mu".into(),
                value: 0.006,
            },
        ),
        json_fixture(
            "command_signal_tune_reset",
            FrameKind::Command,
            &Command::SignalTuneReset,
        ),
        json_fixture(
            "command_investigate",
            FrameKind::Command,
            &Command::Investigate { call_id: CallId(7) },
        ),
        json_fixture(
            "command_authenticate",
            FrameKind::Command,
            &Command::Authenticate {
                token: "synthetic.access.token".into(),
            },
        ),
        json_fixture(
            "command_profile_get",
            FrameKind::Command,
            &Command::ProfileGet,
        ),
        json_fixture(
            "command_profile_put",
            FrameKind::Command,
            &Command::ProfilePut {
                base_version: 3,
                settings: json!({"scan_lists": ["County"], "volume": 0.8}),
            },
        ),
        json_fixture("command_users_get", FrameKind::Command, &Command::UsersGet),
        json_fixture(
            "command_gateway_history_get",
            FrameKind::Command,
            &Command::GatewayHistoryGet,
        ),
        json_fixture(
            "command_gateway_status_get",
            FrameKind::Command,
            &Command::GatewayStatusGet,
        ),
        json_fixture(
            "command_user_name",
            FrameKind::Command,
            &Command::UserName {
                user: "user-2".into(),
                name: "Kitchen".into(),
            },
        ),
        json_fixture(
            "command_user_profile_get",
            FrameKind::Command,
            &Command::UserProfileGet {
                user: "user-2".into(),
            },
        ),
        json_fixture(
            "command_user_profile_put",
            FrameKind::Command,
            &Command::UserProfilePut {
                user: "user-2".into(),
                base_version: 3,
                settings: json!({"scan_lists": ["County"], "volume": 0.8}),
            },
        ),
    ]
}

/// The stream time of the signal fixtures, in milliseconds.
const STREAM_MS: u64 = 61_250;

fn signal_info() -> SignalEvent {
    SignalEvent::Info(SignalInfo {
        window: SignalWindow::FiveMinutes,
        system: "srrcs".into(),
        device: "file".into(),
        sample_rate_hz: 6_000_000,
        center_hz: 851_000_000,
        spectrum: SpectrumAxis {
            first_hz: 848_696_000.0,
            column_hz: 2_250.0,
            columns: 4,
            min_dbfs_hz: -150.0,
            step_db: 0.5,
            interval_ms: 200,
        },
        inspect_hz: Some(851_012_500),
        knobs: Some(KnobSet {
            control: vec![gain_mu(0.012)],
            voice: vec![
                gain_mu(0.003),
                Knob {
                    param: "afc.costas_hold_symbols".into(),
                    doc: "Consecutive symbols outside a data unit before a confirmed Costas \
                          loop is held; 0 = never"
                        .into(),
                    kind: KnobKind::Integer,
                    live: 360.0,
                    min: 0.0,
                    max: 4_800.0,
                    scale: KnobScale::Linear,
                    acquisition: false,
                },
            ],
        }),
    })
}

/// The timing loop gain knob, live at `live`.
fn gain_mu(live: f64) -> Knob {
    Knob {
        param: "gardner.gain_mu".into(),
        doc: "Timing loop proportional gain after the first sync, samples per unit of \
              normalised error"
            .into(),
        kind: KnobKind::Real,
        live,
        min: 0.0015,
        max: 0.05,
        scale: KnobScale::Log,
        acquisition: false,
    }
}

fn signal_table() -> SignalEvent {
    let control = ChannelRow {
        frequency_hz: 850_987_500,
        role: ChannelRole::Control,
        talkgroup: None,
        encrypted: false,
        algorithm_id: None,
        on_s: 300,
        power_dbfs: Some(-61.2),
        snr_db: Some(24.5),
        mer_db: Some(21.3),
        phase_error_deg: Some(3.4),
        evm_pct: Some(5.93),
        impaired_pct: None,
        frames: 0,
        sync_losses: 1,
        offset_hz: Some(0.3),
        corrected_bits_per_min: None,
        crc_failures: 2,
        tsbks: Some(12_150),
        tsbk_per_s: Some(40.5),
        nac: Some(0x5FC),
    };
    let voice = ChannelRow {
        frequency_hz: 851_012_500,
        role: ChannelRole::Voice,
        talkgroup: Some(200),
        encrypted: false,
        algorithm_id: None,
        on_s: 41,
        power_dbfs: Some(-70.4),
        snr_db: Some(15.1),
        mer_db: Some(9.8),
        phase_error_deg: Some(11.2),
        evm_pct: Some(19.55),
        impaired_pct: Some(1.27),
        frames: 2_050,
        sync_losses: 0,
        offset_hz: Some(-1.5),
        corrected_bits_per_min: Some(312.4),
        crc_failures: 0,
        tsbks: None,
        tsbk_per_s: None,
        nac: None,
    };
    let encrypted = ChannelRow {
        frequency_hz: 851_037_500,
        role: ChannelRole::VoiceIdle,
        talkgroup: Some(300),
        encrypted: true,
        algorithm_id: Some(0x84),
        on_s: 0,
        power_dbfs: None,
        snr_db: None,
        mer_db: None,
        phase_error_deg: None,
        evm_pct: None,
        impaired_pct: None,
        frames: 0,
        sync_losses: 0,
        offset_hz: None,
        corrected_bits_per_min: None,
        crc_failures: 0,
        tsbks: None,
        tsbk_per_s: None,
        nac: None,
    };
    SignalEvent::Table(SignalTable {
        stream_ms: STREAM_MS,
        window: SignalWindow::FiveMinutes,
        coverage_s: 61,
        receiver: ReceiverStrip {
            sdr_overflows: Some(0),
            adc_overloads: None,
            dropped_iq_batches: 0,
            lo_ppm: Some(0.523),
            investigate: Some(InvestigateBuffer {
                window_s: 120,
                memory_bytes: 1_048_576,
            }),
            voice_channels: 1,
        },
        rows: vec![control, voice, encrypted],
    })
}

/// The loops of the inspect fixtures.
fn readouts() -> LoopReadouts {
    LoopReadouts {
        agc_gain_db: Some(41.3),
        afc_offset_hz: Some(-2.1),
        carrier_residual_hz: Some(0.8),
        carrier_hz: Some(-1.3),
        timing_detector_rms_pct: Some(4.12),
        timing_clipped_pct: Some(0.0),
        symbol_level_db: Some(1.9),
        c4fm_offset_hz: None,
        c4fm_deviation_hz: None,
    }
}

fn signal_inspect(frames: bool) -> SignalEvent {
    let cells = [
        FrameCell::Clean,
        FrameCell::Corrected,
        FrameCell::Repeated,
        FrameCell::Muted,
        FrameCell::Silence,
        FrameCell::Fill,
        FrameCell::SourceErasure,
        FrameCell::Lost,
        FrameCell::Encrypted,
    ];
    SignalEvent::Inspect(SignalInspect {
        stream_ms: STREAM_MS,
        frequency_hz: 851_012_500,
        state: InspectState::Receiving,
        profile: LoopProfile::Voice,
        modulation: SignalModulation::Cqpsk,
        readouts: readouts(),
        constellation: vec![[45, 46], [-44, 45], [-46, -45], [45, -44]],
        eye: vec![EyeTrace {
            offset: -12,
            samples: vec![-60, -40, -10, 20, 50, 93, 50, 20, -10, -40, -60],
        }],
        frames: frames.then(|| FrameStrip {
            cells: cells.to_vec(),
            counts: FrameCounts {
                clean: 1_900,
                corrected: 120,
                repeated: 20,
                muted: 4,
                silence: 0,
                fill: 6,
                source_erasure: 2,
                lost: 4,
                encrypted: 0,
            },
        }),
        sync: Some(SyncReadout {
            state: SyncState::Locked,
            losses: 1,
        }),
        shadow: None,
    })
}

/// The control channel inspected, with a shadow receiver session on it.
fn signal_inspect_shadow() -> SignalEvent {
    let side = |mer_db, phase_error_deg, tsbks| CompareSide {
        acquired_ms: Some(212),
        symbols: 24_310,
        mer_db,
        phase_error_deg: Some(phase_error_deg),
        frames: None,
        sync_losses: 0,
        tsbks: Some(tsbks),
        crc_failures: Some(1),
    };
    let locked = SyncReadout {
        state: SyncState::Locked,
        losses: 0,
    };
    SignalEvent::Inspect(SignalInspect {
        stream_ms: STREAM_MS,
        frequency_hz: 850_987_500,
        state: InspectState::Receiving,
        profile: LoopProfile::Control,
        modulation: SignalModulation::Cqpsk,
        readouts: readouts(),
        constellation: vec![[45, 46]],
        eye: Vec::new(),
        frames: None,
        sync: Some(locked),
        shadow: Some(Box::new(ShadowInspect {
            state: ShadowState::Receiving,
            overrides: vec![KnobValue {
                param: "rx_filter.taps".into(),
                value: 31.0,
            }],
            epoch_ms: Some(56_000),
            readouts: readouts(),
            constellation: vec![[44, -45]],
            eye: Vec::new(),
            sync: Some(locked),
            compare: Some(ShadowCompare {
                span_s: 5.25,
                reference: side(Some(27.1), 2.6, 212),
                shadow: side(None, 3.1, 211),
            }),
        })),
    })
}

/// The reply to a tune (`active`) or a reset.
fn signal_shadow(active: bool) -> SignalEvent {
    SignalEvent::Shadow(ShadowSession {
        frequency_hz: 850_987_500,
        overrides: if active {
            vec![KnobValue {
                param: "rx_filter.taps".into(),
                value: 31.0,
            }]
        } else {
            Vec::new()
        },
        active,
    })
}

fn signal_log() -> SignalEvent {
    let entry = |kind, frequency_hz, count| LogEntry {
        timestamp_ms: TIMESTAMP_MS,
        stream_ms: STREAM_MS,
        kind,
        frequency_hz,
        talkgroup: None,
        algorithm_id: None,
        count,
        ppm: None,
    };
    SignalEvent::Log {
        entries: vec![
            entry(LogKind::Started, Some(851_000_000), None),
            LogEntry {
                ppm: Some(0.523),
                ..entry(LogKind::LoCorrection, None, None)
            },
            LogEntry {
                talkgroup: Some(300),
                algorithm_id: Some(0x84),
                ..entry(LogKind::EncryptedCall, Some(851_037_500), None)
            },
            entry(LogKind::VoiceSyncLost, Some(851_012_500), Some(2)),
        ],
    }
}

/// One of every signal event, the second `inspect` with the frame strip.
fn signal_events() -> Vec<Fixture> {
    let event = |name, event: SignalEvent| json_fixture(name, FrameKind::SignalEvent, &event);
    vec![
        event("signal_info", signal_info()),
        event(
            "signal_refused",
            SignalEvent::Refused {
                reason: SignalRefusal::NotEnabled,
            },
        ),
        event("signal_table", signal_table()),
        event("signal_inspect", signal_inspect(false)),
        event("signal_inspect_frames", signal_inspect(true)),
        event("signal_inspect_shadow", signal_inspect_shadow()),
        event("signal_log", signal_log()),
        event("signal_shadow", signal_shadow(true)),
        event("signal_shadow_reset", signal_shadow(false)),
        event(
            "signal_refused_no_inspection",
            SignalEvent::Refused {
                reason: SignalRefusal::NoInspection,
            },
        ),
        event(
            "signal_refused_unknown_param",
            SignalEvent::Refused {
                reason: SignalRefusal::UnknownParam,
            },
        ),
        event(
            "signal_refused_out_of_range",
            SignalEvent::Refused {
                reason: SignalRefusal::OutOfRange,
            },
        ),
        event(
            "signal_refused_shadow_busy",
            SignalEvent::Refused {
                reason: SignalRefusal::ShadowBusy,
            },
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
    let spectrum = SpectrumRow {
        stream_ms: STREAM_MS,
        levels: vec![0, 40, 180, 255],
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
            name: "signal_spectrum",
            kind: FrameKind::SignalData,
            payload: spectrum.to_payload(),
            message: json!({
                "stream_ms": spectrum.stream_ms,
                "levels": spectrum.levels,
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
    fixtures.extend(signal_events());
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
        FrameKind::SignalEvent => "signal_event",
        FrameKind::SignalData => "signal_data",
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
            FrameKind::SignalEvent => {
                let event: SignalEvent = frame.json(FrameKind::SignalEvent).unwrap();
                assert_ne!(event, SignalEvent::Unknown, "{}", fixture.name);
            }
            FrameKind::SignalData => {
                let data = SignalData::from_payload(&frame.payload).unwrap();
                assert!(matches!(data, SignalData::Spectrum(_)), "{}", fixture.name);
            }
            FrameKind::Heartbeat | FrameKind::Unknown(_) => {}
        }
    }
}

#[test]
fn the_audio_fixture_is_a_silk_narrowband_20_ms_packet() {
    assert_eq!(TONE_OPUS_PACKET[0], SILK_NARROWBAND_20_MS_TOC);
}
