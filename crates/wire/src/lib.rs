//! Wire protocol between the trunker engine and its clients.
//!
//! A connection is a stream of length-prefixed frames:
//!
//! ```text
//! frame := length:u32 (big-endian, counts kind + payload) | kind:u8 | payload
//! ```
//!
//! | Kind | Direction        | Payload                                         |
//! |------|------------------|-------------------------------------------------|
//! | 1    | server -> client | [`Hello`] as JSON, always the first frame       |
//! | 2    | server -> client | [`Event`] as JSON                               |
//! | 3    | server -> client | [`AudioPacket`]: call id, sequence, Opus packet |
//! | 4    | client -> server | [`Command`] as JSON                             |
//! | 5    | either           | Heartbeat on an idle connection; empty, ignored |
//! | 6    | server -> client | [`SignalEvent`] as JSON (signal debugger only)  |
//! | 7    | server -> client | [`SignalData`], binary (signal debugger only)   |
//!
//! Receivers skip frames of any other kind ([`FrameKind::Unknown`]), so
//! later revisions can add kinds without breaking older peers.
//!
//! # Transports
//!
//! There is one codec for every transport:
//!
//! - **TCP** (`p25 trunk --serve`): the frames back to back on the stream,
//!   read with [`read_frame`].
//! - **WebSocket** (`p25 trunk --web`, path `/wire`): each binary message
//!   carries exactly one frame, length prefix and kind byte included, so a
//!   message's bytes are the very bytes the TCP stream carries for the same
//!   frame. Decode one with [`Frame::from_message`]. Client commands go the
//!   same way, one per binary message. Text messages are not part of the
//!   protocol: a server closes the connection on one. The length prefix is
//!   redundant on a WebSocket, but keeping it means one encoder, one
//!   decoder and one set of test fixtures for both transports.
//! - **Signal-only WebSocket** (`--web`, path `/wire/signal`, #280): the
//!   same protocol for the signal debugger, with no events and no audio.
//!   A connection there gets the hello, heartbeats and, once it
//!   subscribes, the signal feed (kinds 6 and 7); never kind 2 or 3, not
//!   even the replay of open calls a connection starts with, so it never
//!   sees a unit ID. `subscribe` and `subscribe_all` are ignored there.
//!   The choice is made by the path because it must be made before the
//!   server registers the connection, which is when that replay is sent.
//! - **Engine link** (`p25 trunk --gateway`, the gateway's `/engine`,
//!   #257): the engine connects out to a gateway and is the server on that
//!   connection, as on `/wire`; only the upgrade differs, carrying the
//!   engine's credential (see [`engine_link`]).
//!
//! On either transport the server sends a heartbeat after
//! [`HEARTBEAT_INTERVAL_MS`] with no other frame, so a client that hears
//! nothing for a few intervals can treat the server as gone and reconnect.
//! A client may send heartbeats too, where it cannot send WebSocket pings;
//! servers ignore them. Any other server-to-client kind from a client is a
//! protocol violation.

pub mod engine_link;
mod error;
mod frame;
mod message;
mod service;
mod signal;
#[cfg(test)]
mod typescript;

pub use error::WireError;
pub use frame::{Frame, FrameKind, MAX_FRAME_LENGTH, read_frame, write_frame};
pub use message::{
    AUDIO_CHANNELS, AUDIO_CODEC, AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE_HZ,
    AudioFormat, AudioPacket, CallEndReason, CallId, ClearTheAir, Command, Event,
    HEARTBEAT_INTERVAL_MS, Hello, PROTOCOL_NAME, PROTOCOL_VERSION, Patch, Target,
};
pub use service::{
    ConnectionStatus, EngineStatus, GatewayHistory, GatewayStatus, InvestigateInfo,
    InvestigateReply, Profile, Role, SystemInfo, TalkgroupInfo, Talkgroups, UsageStatus, UserInfo,
};
pub use signal::{
    C4FM_LEVEL_UNIT, CONSTELLATION_UNIT, ChannelRole, ChannelRow, CompareSide,
    EYE_SAMPLES_PER_TRACE, EYE_UNITS_PER_LEVEL, EyeTrace, FrameCell, FrameCounts, FrameStrip,
    InspectState, InvestigateBuffer, Knob, KnobKind, KnobScale, KnobSet, KnobValue, LogEntry,
    LogKind, LoopProfile, LoopReadouts, ReceiverStrip, SIGNAL_DATA_SPECTRUM, ShadowCompare,
    ShadowInspect, ShadowSession, ShadowState, SignalData, SignalEvent, SignalInfo, SignalInspect,
    SignalModulation, SignalRefusal, SignalTable, SignalWindow, SpectrumAxis, SpectrumRow,
    SyncReadout, SyncState,
};
