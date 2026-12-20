//! Call processors: plug-ins that watch every call and report what they
//! recognise (#176).
//!
//! The trunked decoder hands each [`CallProcessor`] every call event in
//! order: a call's start (talkgroup, source, frequency, labels), its
//! decoded audio in 20 ms blocks of 8 kHz PCM, its updates and its end.
//! Encrypted calls carry no audio here, as everywhere else (#161). A
//! processor looks only at what it cares about and pushes
//! [`ProcessorEvent`]s, which the decoder prints and sends on like any
//! other event.
//!
//! Processors only observe: they cannot change a call, its audio or its
//! events.
//!
//! Time is the stream's own clock (seconds of signal since the decode
//! began), never the wall clock, so a file decodes to the same events
//! every time.

pub mod clear_the_air;

use std::time::Duration;

use crate::call_stream::CallEvent;

pub use clear_the_air::{ClearTheAirChange, ClearTheAirDetector, ClearTheAirEvent};

/// What a call processor reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessorEvent {
    /// A talkgroup's clear-the-air alert started or ended.
    ClearTheAir(ClearTheAirEvent),
}

/// A plug-in that watches every call.
pub trait CallProcessor {
    /// Take one call event, delivered at `now` on the stream's clock.
    fn on_call_event(&mut self, event: &CallEvent, now: Duration, out: &mut Vec<ProcessorEvent>);

    /// Let time pass with no event: called regularly, so a state can end
    /// when nothing arrives.
    fn tick(&mut self, now: Duration, out: &mut Vec<ProcessorEvent>);

    /// The decode is stopping at `now`: end every state.
    fn finish(&mut self, now: Duration, out: &mut Vec<ProcessorEvent>);
}
