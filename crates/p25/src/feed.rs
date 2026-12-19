//! The call feed shared by `p25 trunk --serve` and `--web`.
//!
//! Both servers publish the engine's call events as trunker-wire
//! [`Event`]s and replay the calls in progress to clients that join late.
//! [`CallBook`] does that bookkeeping once for each server: it maps engine
//! events to wire events, keeps each open call's `call_start` current with
//! its updates, decides which calls may carry audio, and levels each
//! call's audio with its own [`Leveler`]. [`Servers`] hands the decoder's
//! call events to whichever servers are running.

use std::collections::HashMap;
use std::time::SystemTime;

use trunker::call_stream::{CallAudio, CallEnd, CallStart, CallUpdate};
use trunker::call_tracker::{CallId as EngineCallId, EndReason};
use trunker::decode::{DecoderEvent, EventSink};
use trunker::output::level::Leveler;
use trunker_wire::{AUDIO_FRAME_SAMPLES, CallEndReason, CallId, Event};

use crate::serve::WireSink;
use crate::web::WebSink;

/// An open call as its clients know it.
struct OpenCall {
    /// The call's start event, kept current by its updates so late joiners
    /// are replayed the latest source and labels.
    start: Event,
    /// The call's talkgroup, for audio subscriptions.
    talkgroup: u32,
    /// Whether the call is labelled encrypted; encrypted calls never carry
    /// audio (#161).
    encrypted: bool,
    /// Levels the call's audio, holding one block back.
    leveler: Leveler,
    /// Sequence number of the block the leveler holds.
    held_sequence: u32,
}

/// One leveled 20 ms block of a call's audio, ready to send.
pub struct AudioBlock<'a> {
    /// The call the block belongs to.
    pub call_id: CallId,
    /// The system the call is on, for audio subscriptions.
    pub system: &'a str,
    /// The call's talkgroup, for audio subscriptions.
    pub talkgroup: u32,
    /// The block's sequence number within its call.
    pub sequence: u32,
    /// 160 leveled 16-bit samples at 8 kHz.
    pub pcm: &'a [i16],
}

/// The open calls of one server, as wire events.
pub struct CallBook {
    /// Operator-assigned system name sent in every `call_start`.
    system: String,
    calls: HashMap<CallId, OpenCall>,
    /// Reused buffer for the leveled block last released.
    pcm: Vec<i16>,
}

impl CallBook {
    /// A book with no open calls, naming its calls' system `system`.
    pub fn new(system: String) -> Self {
        Self {
            system,
            calls: HashMap::new(),
            pcm: Vec::with_capacity(AUDIO_FRAME_SAMPLES),
        }
    }

    /// Record a started call and return its `call_start` event.
    pub fn start(&mut self, start: &CallStart) -> (CallId, Event) {
        let call_id = wire_call_id(start.id);
        let talkgroup = u32::from(start.talkgroup.value());
        let event = Event::CallStart {
            call_id,
            system: self.system.clone(),
            talkgroup,
            // The engine reports only assignable units, never 0.
            source: start.source.map(|source| source.value()),
            frequency_hz: start.frequency.hz(),
            slot: None,
            timestamp_ms: unix_millis(start.timestamp),
            encrypted: start.encrypted,
            emergency: start.emergency,
            priority: start.priority,
        };
        let call = OpenCall {
            start: event.clone(),
            talkgroup,
            encrypted: start.encrypted,
            leveler: Leveler::new(),
            held_sequence: 0,
        };
        self.calls.insert(call_id, call);
        (call_id, event)
    }

    /// Apply an update to an open call. Returns the call's `call_start`
    /// with the update applied, for late joiners, and the `call_update`
    /// event; `None` for a call that is not open.
    pub fn update(&mut self, update: &CallUpdate) -> Option<(CallId, Event, Event)> {
        let call_id = wire_call_id(update.id);
        let call = self.calls.get_mut(&call_id)?;
        let source = update.source.map(|source| source.value());
        if let Event::CallStart {
            source: current_source,
            emergency: current_emergency,
            encrypted: current_encrypted,
            ..
        } = &mut call.start
        {
            *current_source = source.or(*current_source);
            *current_emergency = update.emergency.unwrap_or(*current_emergency);
            *current_encrypted = update.encrypted.unwrap_or(*current_encrypted);
        }
        if update.encrypted == Some(true) {
            // Cut off: the block held for leveling is never sent.
            call.leveler.discard();
        }
        call.encrypted = update.encrypted.unwrap_or(call.encrypted);
        let event = Event::CallUpdate {
            call_id,
            source,
            emergency: update.emergency,
            encrypted: update.encrypted,
        };
        Some((call_id, call.start.clone(), event))
    }

    /// Forget an ended call and return its `call_end` event, with the
    /// call's last block of audio, which its leveler held back, if any.
    /// Send the block before the event.
    ///
    /// Only a terminator, which follows the call's last voice frame at
    /// once, releases the block. A call that times out has been silent for
    /// `--call-timeout`, and one displaced by a new grant or talker
    /// usually for a while too, so clients have run dry and the block
    /// would play as a lone 20 ms blip after the silence; it is dropped.
    ///
    /// The book has no clock, so a held block waits for the call's next
    /// block. When a talker keys up again on the same call after a missed
    /// terminator, the previous transmission's last 20 ms leads the new
    /// one.
    pub fn end(&mut self, end: &CallEnd) -> (CallId, Event, Option<AudioBlock<'_>>) {
        let call_id = wire_call_id(end.id);
        let terminated = matches!(
            end.reason,
            EndReason::LcTerminator | EndReason::SimpleTerminator
        );
        let last_block = self.calls.remove(&call_id).and_then(|mut call| {
            let flushed = terminated && !call.encrypted && call.leveler.flush(&mut self.pcm);
            flushed.then_some(AudioBlock {
                call_id,
                system: &self.system,
                talkgroup: call.talkgroup,
                sequence: call.held_sequence,
                pcm: &self.pcm,
            })
        });
        let event = Event::CallEnd {
            call_id,
            reason: end_reason(end.reason),
            frame_count: end.frame_count,
            timestamp_ms: unix_millis(end.timestamp),
        };
        (call_id, event, last_block)
    }

    /// Level a block of a call's audio and return the block it releases.
    ///
    /// Each call's audio is leveled one block behind (see [`Leveler`]), so
    /// this returns the call's previous block, or `None` for its first;
    /// [`end`](CallBook::end) returns the last. Audio is dropped for a
    /// call that is not open or is labelled encrypted (the engine sends
    /// none for encrypted calls; this keeps the servers silent even if it
    /// did), and for a block that is not 20 ms.
    pub fn level_audio(&mut self, audio: &CallAudio) -> Option<AudioBlock<'_>> {
        let call_id = wire_call_id(audio.id);
        let call = self
            .calls
            .get_mut(&call_id)
            .filter(|call| !call.encrypted)?;
        if audio.samples.len() != AUDIO_FRAME_SAMPLES {
            tracing::warn!(
                ?call_id,
                samples = audio.samples.len(),
                "skipping audio block that is not 20 ms"
            );
            return None;
        }
        let sequence = std::mem::replace(&mut call.held_sequence, audio.sequence);
        call.leveler
            .push(&audio.samples, &mut self.pcm)
            .then_some(AudioBlock {
                call_id,
                system: &self.system,
                talkgroup: call.talkgroup,
                sequence,
                pcm: &self.pcm,
            })
    }

    /// Number of open calls.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.calls.len()
    }
}

/// The servers `p25 trunk` runs, fed from one event sink.
pub struct Servers {
    /// The TCP wire server (`--serve`).
    pub wire: Option<WireSink>,
    /// The web server (`--web`).
    pub web: Option<WebSink>,
}

impl Servers {
    /// Whether no server runs.
    pub fn is_empty(&self) -> bool {
        self.wire.is_none() && self.web.is_none()
    }

    /// Shut every server down, flushing what clients have queued.
    pub fn shutdown(self) {
        if let Some(wire) = self.wire {
            wire.shutdown();
        }
        if let Some(web) = self.web {
            web.shutdown();
        }
    }
}

impl EventSink for Servers {
    fn handle(&mut self, event: DecoderEvent) -> bool {
        if let DecoderEvent::Call(call) = &event {
            if let Some(wire) = self.wire.as_mut() {
                wire.handle_call(call);
            }
            if let Some(web) = self.web.as_mut() {
                web.handle_call(call);
            }
        }
        true
    }
}

/// Map the engine's call id to the wire's.
pub fn wire_call_id(id: EngineCallId) -> CallId {
    CallId(id.value())
}

/// Map the engine's end reason to the wire's.
pub fn end_reason(reason: EndReason) -> CallEndReason {
    match reason {
        EndReason::LcTerminator | EndReason::SimpleTerminator => CallEndReason::Terminator,
        EndReason::Timeout => CallEndReason::Timeout,
        EndReason::Displaced => CallEndReason::Displaced,
    }
}

/// Milliseconds since the Unix epoch, or 0 for times before it.
pub fn unix_millis(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use trunker::p25::types::{Frequency, SourceId, TalkgroupId};

    const STARTED_MS: u64 = 1_700_000_000_000;

    fn start(id: u64, encrypted: bool) -> CallStart {
        CallStart {
            id: EngineCallId::new(id),
            talkgroup: TalkgroupId::new(4101),
            source: None,
            frequency: Frequency::from_hz(851_062_500),
            timestamp: SystemTime::UNIX_EPOCH + Duration::from_millis(STARTED_MS),
            encrypted,
            emergency: false,
            priority: Some(4),
            patched_talkgroups: Vec::new(),
        }
    }

    fn update(id: u64) -> CallUpdate {
        CallUpdate::new(EngineCallId::new(id))
    }

    fn audio(id: u64, sequence: u32) -> CallAudio {
        CallAudio {
            id: EngineCallId::new(id),
            sequence,
            samples: vec![100.0; AUDIO_FRAME_SAMPLES],
        }
    }

    fn call_end(id: u64) -> CallEnd {
        CallEnd {
            id: EngineCallId::new(id),
            reason: EndReason::LcTerminator,
            frame_count: 12,
            timestamp: SystemTime::UNIX_EPOCH,
            encrypted: false,
        }
    }

    /// The (call id, sequence) of the block `level_audio` releases.
    fn released(book: &mut CallBook, id: u64, sequence: u32) -> Option<(u64, u32)> {
        book.level_audio(&audio(id, sequence))
            .map(|block| (block.call_id.0, block.sequence))
    }

    /// The (call id, sequence) of the last block a call's end releases.
    fn ended_with(book: &mut CallBook, id: u64) -> Option<(u64, u32)> {
        book.end(&call_end(id))
            .2
            .map(|block| (block.call_id.0, block.sequence))
    }

    #[test]
    fn start_maps_every_field() {
        let mut book = CallBook::new("srrcs".into());
        let (call_id, event) = book.start(&start(7, false));
        assert_eq!(call_id, CallId(7));
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::json!({
                "type": "call_start", "call_id": 7, "system": "srrcs",
                "talkgroup": 4101, "source": null, "frequency_hz": 851_062_500u64,
                "slot": null, "timestamp_ms": STARTED_MS, "encrypted": false,
                "emergency": false, "priority": 4
            })
        );
    }

    #[test]
    fn audio_is_leveled_one_block_behind_and_flushed_at_the_end() {
        let mut book = CallBook::new("srrcs".into());
        book.start(&start(7, false));
        assert!(book.level_audio(&audio(7, 0)).is_none(), "first block held");
        let block = book.level_audio(&audio(7, 1)).unwrap();
        assert_eq!(
            (block.call_id, block.system, block.talkgroup, block.sequence),
            (CallId(7), "srrcs", 4101, 0)
        );
        assert_eq!(block.pcm, [1600; AUDIO_FRAME_SAMPLES], "fixed gain");
        assert_eq!(released(&mut book, 7, 2), Some((7, 1)));
        assert_eq!(ended_with(&mut book, 7), Some((7, 2)), "last block");
    }

    #[test]
    fn only_a_terminator_releases_the_held_last_block() {
        for (reason, released_last) in [
            (EndReason::LcTerminator, true),
            (EndReason::SimpleTerminator, true),
            (EndReason::Timeout, false),
            (EndReason::Displaced, false),
        ] {
            let mut book = CallBook::new("srrcs".into());
            book.start(&start(7, false));
            assert_eq!(released(&mut book, 7, 0), None);
            assert_eq!(released(&mut book, 7, 1), Some((7, 0)));
            let end = CallEnd {
                reason,
                ..call_end(7)
            };
            let (_, event, last_block) = book.end(&end);
            let last = last_block.map(|block| (block.call_id.0, block.sequence));
            let expected = released_last.then_some((7, 1));
            assert_eq!(last, expected, "{reason:?}");
            assert!(matches!(event, Event::CallEnd { .. }), "{reason:?}");
            assert_eq!(book.len(), 0, "{reason:?}");
        }
    }

    #[test]
    fn calls_are_leveled_separately() {
        let mut book = CallBook::new("srrcs".into());
        book.start(&start(1, false));
        book.start(&start(2, false));
        assert_eq!(released(&mut book, 1, 0), None);
        assert_eq!(released(&mut book, 2, 0), None);
        assert_eq!(released(&mut book, 1, 1), Some((1, 0)));
        assert_eq!(released(&mut book, 2, 1), Some((2, 0)));
        assert_eq!(ended_with(&mut book, 1), Some((1, 1)));
        assert_eq!(ended_with(&mut book, 2), Some((2, 1)));
    }

    #[test]
    fn block_that_is_not_20_ms_is_dropped() {
        let mut book = CallBook::new("srrcs".into());
        book.start(&start(1, false));
        let short = CallAudio {
            samples: vec![0.0; AUDIO_FRAME_SAMPLES / 2],
            ..audio(1, 0)
        };
        assert!(book.level_audio(&short).is_none());
        assert_eq!(ended_with(&mut book, 1), None, "nothing was held");
    }

    #[test]
    fn updates_apply_to_the_replayed_start() {
        let mut book = CallBook::new("srrcs".into());
        book.start(&start(7, false));
        let sourced = CallUpdate {
            source: Some(SourceId::new(1001)),
            ..update(7)
        };
        book.update(&sourced).unwrap();
        let emergency = CallUpdate {
            emergency: Some(true),
            ..update(7)
        };
        let (_, replay, event) = book.update(&emergency).unwrap();
        assert!(matches!(
            replay,
            Event::CallStart {
                source: Some(1001),
                emergency: true,
                encrypted: false,
                ..
            }
        ));
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::json!({"type": "call_update", "call_id": 7, "emergency": true})
        );
    }

    #[test]
    fn encrypted_calls_carry_no_audio() {
        let mut book = CallBook::new("srrcs".into());
        book.start(&start(1, true));
        book.start(&start(2, false));
        let encrypted = CallUpdate {
            encrypted: Some(true),
            ..update(2)
        };
        assert_eq!(released(&mut book, 1, 0), None);
        assert_eq!(released(&mut book, 1, 1), None);
        assert_eq!(released(&mut book, 2, 0), None);
        assert_eq!(
            released(&mut book, 2, 1),
            Some((2, 0)),
            "clear until labelled"
        );
        book.update(&encrypted).unwrap();
        assert_eq!(released(&mut book, 2, 2), None);
        assert_eq!(ended_with(&mut book, 1), None);
        assert_eq!(ended_with(&mut book, 2), None, "held block 1 is dropped");
    }

    #[test]
    fn unknown_calls_are_ignored_and_ended_calls_forgotten() {
        let mut book = CallBook::new("srrcs".into());
        assert!(book.update(&update(9)).is_none());
        assert_eq!(released(&mut book, 9, 0), None);
        assert_eq!(ended_with(&mut book, 9), None);
        book.start(&start(1, false));
        let (_, event, last_block) = book.end(&call_end(1));
        assert!(last_block.is_none(), "no audio");
        assert_eq!(book.len(), 0);
        assert!(matches!(
            event,
            Event::CallEnd {
                reason: CallEndReason::Terminator,
                frame_count: 12,
                ..
            }
        ));
        assert_eq!(released(&mut book, 1, 0), None, "ended call is closed");
    }

    #[test]
    fn end_reason_mapping() {
        assert_eq!(
            end_reason(EndReason::LcTerminator),
            CallEndReason::Terminator
        );
        assert_eq!(
            end_reason(EndReason::SimpleTerminator),
            CallEndReason::Terminator
        );
        assert_eq!(end_reason(EndReason::Timeout), CallEndReason::Timeout);
        assert_eq!(end_reason(EndReason::Displaced), CallEndReason::Displaced);
    }

    #[test]
    fn unix_millis_before_epoch_is_zero() {
        let before = SystemTime::UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(unix_millis(before), 0);
        let after = SystemTime::UNIX_EPOCH + Duration::from_millis(1234);
        assert_eq!(unix_millis(after), 1234);
    }
}
