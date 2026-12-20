//! Decode event model, consumer abstraction, and decode loops.
//!
//! This module defines [`DecoderEvent`], the unified event type produced
//! by the P25 decode pipeline, [`EventSink`], the trait that consumers
//! implement to handle events, and the orchestration loops for CC-only
//! and wideband trunked decoding, and the control channel scan of
//! `p25 find`.

pub mod cc_follow;
pub mod control_channel;
pub mod event;
pub mod find;
pub mod heartbeat;
pub mod mos;
pub mod quality;
pub mod study;
pub mod trunked;

pub use control_channel::ControlChannelConfig;
pub use event::{DecoderEvent, EventSink};
pub use heartbeat::HeartbeatState;
pub use trunked::TrunkedDecoderConfig;
