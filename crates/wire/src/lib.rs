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
//! | 5    | server -> client | Heartbeat on an idle connection; empty, ignored |
//!
//! Receivers skip frames of any other kind ([`FrameKind::Unknown`]), so
//! later revisions can add kinds without breaking older peers.
//!
//! The same byte stream works over a pipe, TCP, or one WebSocket binary
//! message per frame.

mod error;
mod frame;
mod message;

pub use error::WireError;
pub use frame::{Frame, FrameKind, MAX_FRAME_LENGTH, read_frame, write_frame};
pub use message::{
    AUDIO_CHANNELS, AUDIO_CODEC, AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE_HZ,
    AudioFormat, AudioPacket, CallEndReason, CallId, ClearTheAir, Command, Event, Hello,
    PROTOCOL_NAME, PROTOCOL_VERSION, Patch, Target,
};
