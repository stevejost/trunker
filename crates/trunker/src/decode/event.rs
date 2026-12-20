//! Decoder events and the sink trait for consuming them.
//!
//! [`DecoderEvent`] is the unified event type emitted by the decode
//! pipeline. Consumers implement [`EventSink`] to handle events
//! (JSON output, WebSocket broadcast, audio recording, etc.).

use std::time::SystemTime;

use crate::call_processor::ClearTheAirEvent;
use crate::call_stream::CallEvent;
use crate::decode::cc_follow::{CcAcquired, CcLost};
use crate::p25::error::P25Error;
use crate::p25::nid::NetworkId;
use crate::p25::tsbk::Tsbk;
use crate::p25::voice::control::LinkControlFields;
use crate::p25::voice::crypto::CryptoControlFields;
use crate::p25::voice::frame::VoiceFrame;
use crate::p25::voice::header::VoiceHeaderFields;
use crate::patch::PatchEvent;
use crate::signal::SignalOutput;

/// A decoded event from the P25 pipeline.
///
/// Each variant carries the minimum data needed by downstream consumers.
/// Events are produced by the decode loop and dispatched to one or more
/// [`EventSink`] implementations.
#[derive(Debug)]
pub enum DecoderEvent {
    /// A TSBK was successfully decoded and CRC-verified.
    Tsbk(Tsbk),

    /// The control channel pipeline acquired frame sync.
    CcSync,

    /// The trunked decoder acquired a control channel (on start-up or
    /// after a switch). Sent before the channel's first TSBK.
    CcAcquired(CcAcquired),

    /// The followed control channel went quiet; the trunked decoder probes
    /// the other candidates.
    CcLost(CcLost),

    /// The identifier table was updated with new channel parameters.
    IdentTableUpdated,

    /// A decoded IMBE voice frame.
    VoiceFrame(VoiceFrame),

    /// Decoded PCM audio samples from a voice channel.
    ///
    /// Contains 160 f32 samples (20 ms at 8 kHz) along with call context.
    AudioFrame {
        /// Receive frequency in Hz.
        frequency: u64,
        /// Talkgroup ID.
        talkgroup: u16,
        /// Source unit ID.
        source: u32,
        /// PCM audio samples (8 kHz, mono, raw vocoder f32, typical peak ~1000).
        samples: Vec<f32>,
    },

    /// A decoded Link Control word (from LDU1).
    LinkControl(LinkControlFields),

    /// A decoded Crypto Control word (from LDU2).
    CryptoControl(CryptoControlFields),

    /// A decoded voice header (from HDU).
    VoiceHeader(VoiceHeaderFields),

    /// A 16-bit low-speed data fragment from a voice frame group.
    DataFragment(u16),

    /// A NID decoded on a voice channel pipeline.
    VoiceChannelNid(NetworkId),

    /// A call lifecycle event (start, audio, end) from the trunked decoder.
    Call(CallEvent),

    /// A supergroup patch started, changed members or ended (#174), from
    /// the trunked decoder.
    Patch(PatchEvent),

    /// A talkgroup's clear-the-air alert started or ended (#176), from the
    /// trunked decoder.
    ClearTheAir(ClearTheAirEvent),

    /// A periodic heartbeat for health monitoring.
    Heartbeat {
        /// UTC timestamp for this heartbeat.
        timestamp: SystemTime,
        /// Decoder uptime in seconds.
        uptime_seconds: u64,
        /// Total TSBKs decoded since startup.
        tsbk_count: u64,
        /// TSBK decode rate (per second) over the last interval.
        tsbk_rate: f64,
        /// Number of active voice channel pipelines.
        active_voice_channels: u32,
        /// Whether the CC pipeline currently has frame sync.
        cc_sync: bool,
        /// The control channel's latest carrier offset estimate (#162),
        /// once known.
        carrier: Option<CarrierEstimate>,
    },

    /// A decode error occurred (non-fatal).
    Error(P25Error),

    /// A message of the signal feed (#203, `--signal-debug`), from the
    /// trunked decoder while a client subscribes. Only the wire server
    /// uses it.
    Signal(Box<SignalOutput>),
}

/// A control channel's carrier offset, measured by its AFC (#162).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CarrierEstimate {
    /// The carrier's offset from its nominal frequency, in hertz.
    pub offset_hz: f64,
    /// The receiver's LO error that offset implies, in parts per million;
    /// `None` when the channel's frequency is unknown.
    pub lo_ppm: Option<f64>,
}

/// Trait for consuming decoder events.
///
/// Implementors process events as they arrive from the decode pipeline.
/// The return value signals whether the pipeline should continue running.
pub trait EventSink {
    /// Handle a single decoder event.
    ///
    /// Returns `true` if the pipeline should continue, or `false` to
    /// request a graceful shutdown.
    fn handle(&mut self, event: DecoderEvent) -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::tsbk::{TsbkHeader, TsbkOpcode, TsbkPayload};

    /// A test sink that collects events.
    struct CollectingSink {
        events: Vec<String>,
    }

    impl CollectingSink {
        fn new() -> Self {
            Self { events: Vec::new() }
        }
    }

    impl EventSink for CollectingSink {
        fn handle(&mut self, event: DecoderEvent) -> bool {
            self.events.push(format!("{event:?}"));
            true
        }
    }

    #[test]
    fn sink_receives_tsbk_event() {
        let mut sink = CollectingSink::new();
        let tsbk = Tsbk {
            header: TsbkHeader {
                opcode: TsbkOpcode::NetworkStatusBroadcast,
                last_block: true,
                protected: false,
                manufacturer_id: 0x00,
            },
            payload: TsbkPayload::Unknown { data: [0; 8] },
        };
        assert!(sink.handle(DecoderEvent::Tsbk(tsbk)));
        assert_eq!(sink.events.len(), 1);
    }

    #[test]
    fn sink_receives_cc_sync_event() {
        let mut sink = CollectingSink::new();
        assert!(sink.handle(DecoderEvent::CcSync));
        assert_eq!(sink.events.len(), 1);
    }

    #[test]
    fn sink_can_request_shutdown() {
        struct ShutdownSink;
        impl EventSink for ShutdownSink {
            fn handle(&mut self, _event: DecoderEvent) -> bool {
                false
            }
        }
        let mut sink = ShutdownSink;
        assert!(!sink.handle(DecoderEvent::CcSync));
    }

    #[test]
    fn heartbeat_event_carries_fields() {
        let event = DecoderEvent::Heartbeat {
            timestamp: SystemTime::UNIX_EPOCH,
            uptime_seconds: 42,
            tsbk_count: 100,
            tsbk_rate: 2.5,
            active_voice_channels: 3,
            cc_sync: true,
            carrier: None,
        };
        assert!(matches!(
            event,
            DecoderEvent::Heartbeat {
                tsbk_count: 100,
                ..
            }
        ));
    }

    #[test]
    fn error_event_wraps_p25_error() {
        let error = P25Error::NoFrameSync;
        let event = DecoderEvent::Error(error);
        assert!(matches!(event, DecoderEvent::Error(P25Error::NoFrameSync)));
    }
}
