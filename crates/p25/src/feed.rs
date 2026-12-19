//! The call feed shared by `p25 trunk --serve` and `--web`.
//!
//! Both servers publish the engine's call events as trunker-wire
//! [`Event`]s and replay the calls in progress to clients that join late.
//! [`CallBook`] does that bookkeeping once for each server: it maps engine
//! events to wire events, keeps each open call's `call_start` current with
//! its updates, and says which calls may carry audio. [`Servers`] hands
//! the decoder's call events to whichever servers are running.

use std::collections::HashMap;
use std::time::SystemTime;

use trunker::call_stream::{CallEnd, CallStart, CallUpdate};
use trunker::call_tracker::{CallId as EngineCallId, EndReason};
use trunker::decode::{DecoderEvent, EventSink};
use trunker_wire::{CallEndReason, CallId, Event};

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
}

/// The open calls of one server, as wire events.
pub struct CallBook {
    /// Operator-assigned system name sent in every `call_start`.
    system: String,
    calls: HashMap<CallId, OpenCall>,
}

impl CallBook {
    /// A book with no open calls, naming its calls' system `system`.
    pub fn new(system: String) -> Self {
        Self {
            system,
            calls: HashMap::new(),
        }
    }

    /// The system name.
    pub fn system(&self) -> &str {
        &self.system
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
        call.encrypted = update.encrypted.unwrap_or(call.encrypted);
        let event = Event::CallUpdate {
            call_id,
            source,
            emergency: update.emergency,
            encrypted: update.encrypted,
        };
        Some((call_id, call.start.clone(), event))
    }

    /// Forget an ended call and return its `call_end` event.
    pub fn end(&mut self, end: &CallEnd) -> (CallId, Event) {
        let call_id = wire_call_id(end.id);
        self.calls.remove(&call_id);
        let event = Event::CallEnd {
            call_id,
            reason: end_reason(end.reason),
            frame_count: end.frame_count,
            timestamp_ms: unix_millis(end.timestamp),
        };
        (call_id, event)
    }

    /// The wire id and talkgroup of a call whose audio may be sent: one
    /// that is open and not labelled encrypted. The engine sends no audio
    /// for encrypted calls; this keeps the servers silent even if it did.
    pub fn audio_target(&self, id: EngineCallId) -> Option<(CallId, u32)> {
        let call_id = wire_call_id(id);
        let call = self.calls.get(&call_id)?;
        (!call.encrypted).then_some((call_id, call.talkgroup))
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
        }
    }

    fn update(id: u64) -> CallUpdate {
        CallUpdate::new(EngineCallId::new(id))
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
        assert_eq!(
            book.audio_target(EngineCallId::new(7)),
            Some((CallId(7), 4101))
        );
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
    fn encrypted_calls_have_no_audio_target() {
        let mut book = CallBook::new("srrcs".into());
        book.start(&start(1, true));
        book.start(&start(2, false));
        let encrypted = CallUpdate {
            encrypted: Some(true),
            ..update(2)
        };
        assert_eq!(book.audio_target(EngineCallId::new(1)), None);
        assert!(book.audio_target(EngineCallId::new(2)).is_some());
        book.update(&encrypted).unwrap();
        assert_eq!(book.audio_target(EngineCallId::new(2)), None);
    }

    #[test]
    fn unknown_calls_are_ignored_and_ended_calls_forgotten() {
        let mut book = CallBook::new("srrcs".into());
        assert!(book.update(&update(9)).is_none());
        assert_eq!(book.audio_target(EngineCallId::new(9)), None);
        book.start(&start(1, false));
        let end = CallEnd {
            id: EngineCallId::new(1),
            reason: EndReason::LcTerminator,
            frame_count: 12,
            timestamp: SystemTime::UNIX_EPOCH,
            encrypted: false,
        };
        let (_, event) = book.end(&end);
        assert_eq!(book.len(), 0);
        assert!(matches!(
            event,
            Event::CallEnd {
                reason: CallEndReason::Terminator,
                frame_count: 12,
                ..
            }
        ));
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
