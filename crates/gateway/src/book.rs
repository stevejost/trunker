//! What is open on the engine's system: calls, supergroup patches and
//! clear-the-air alerts, each kept as the frame a client that joins late
//! is replayed, as the engine's hub keeps them. Calls also keep what audio
//! subscriptions match them on.
//!
//! The book reads the engine's events and says which to pass on. When the
//! engine goes away, [`Book::end_all`] closes everything it held, since
//! the engine will never send those ends.

use std::collections::BTreeMap;

use trunker_wire::{CallEndReason, CallId, ClearTheAir, Event, Patch};

use crate::content::for_listener;
use crate::{SharedFrame, event_frame};

/// A call in progress.
struct OpenCall {
    /// Its `call_start`, with every later update applied.
    start: Event,
    /// `start` encoded, replayed to clients that join late.
    frame: SharedFrame,
    /// The same for a listener, without the unit ID.
    listener_frame: Option<SharedFrame>,
    /// The system it is on.
    system: String,
    /// Its talkgroup, then its patch's members when it is on a supergroup:
    /// a client subscribed to any of them gets its audio.
    talkgroups: Vec<u32>,
    /// Whether it is labelled encrypted; it then carries no audio.
    encrypted: bool,
    /// Audio packets the engine sent for it.
    packets: u32,
}

/// A patch in progress: its `patch_started` with the current members.
struct OpenPatch {
    patch: Patch,
    frame: SharedFrame,
}

/// An alert in progress and its `clear_the_air_started`.
struct OpenAlert {
    alert: ClearTheAir,
    frame: SharedFrame,
}

/// The open calls, patches and alerts of the engine's system.
#[derive(Default)]
pub struct Book {
    calls: BTreeMap<CallId, OpenCall>,
    patches: BTreeMap<u32, OpenPatch>,
    alerts: BTreeMap<u32, OpenAlert>,
}

/// Where an audio packet goes: the call's system and talkgroups.
pub struct AudioRoute<'a> {
    /// The call's system.
    pub system: &'a str,
    /// The call's talkgroup and its patch's members.
    pub talkgroups: &'a [u32],
}

impl Book {
    /// Record a call, patch or alert event. Returns whether clients get
    /// it: an update or end of a call that is not open is dropped, as the
    /// engine's hub drops them.
    pub fn record(&mut self, event: &Event, frame: &SharedFrame) -> bool {
        match event {
            Event::CallStart { .. } => self.start_call(event, frame),
            Event::CallUpdate { call_id, .. } => return self.update_call(*call_id, event),
            Event::CallEnd { call_id, .. } => return self.calls.remove(call_id).is_some(),
            Event::PatchStarted(patch) | Event::PatchUpdated(patch) => self.open_patch(patch),
            Event::PatchEnded(patch) => {
                self.patches.remove(&patch.supergroup);
            }
            Event::ClearTheAirStarted(alert) => {
                // Encoded here, not the engine's bytes: listeners get it too.
                if let Some(frame) = event_frame(event) {
                    let alert = alert.clone();
                    self.alerts
                        .insert(alert.talkgroup, OpenAlert { alert, frame });
                }
            }
            Event::ClearTheAirEnded(alert) => {
                self.alerts.remove(&alert.talkgroup);
            }
            _ => return false,
        }
        true
    }

    /// The route of one audio packet of call `call_id`, counting it; none
    /// for a call that is not open or is encrypted.
    pub fn audio(&mut self, call_id: CallId) -> Option<AudioRoute<'_>> {
        let call = self
            .calls
            .get_mut(&call_id)
            .filter(|call| !call.encrypted)?;
        call.packets = call.packets.saturating_add(1);
        Some(AudioRoute {
            system: &call.system,
            talkgroups: &call.talkgroups,
        })
    }

    /// What a client that joins now is replayed, in order: the patches,
    /// the alerts, then the calls, with their unit IDs only if `unit_ids`.
    pub fn replay(&self, unit_ids: bool) -> impl Iterator<Item = &SharedFrame> {
        let patches = self.patches.values().map(|open| &open.frame);
        let alerts = self.alerts.values().map(|open| &open.frame);
        let calls = self.calls.values().filter_map(move |call| {
            if unit_ids {
                Some(&call.frame)
            } else {
                call.listener_frame.as_ref()
            }
        });
        patches.chain(alerts).chain(calls)
    }

    /// Number of open calls.
    pub fn call_count(&self) -> usize {
        self.calls.len()
    }

    /// Close everything open, as of `timestamp_ms` (Unix milliseconds):
    /// the frames that tell clients so. A call ends as `timeout` with the
    /// packets its audio carried.
    pub fn end_all(&mut self, timestamp_ms: u64) -> Vec<SharedFrame> {
        let patches = std::mem::take(&mut self.patches).into_values().map(|open| {
            Event::PatchEnded(Patch {
                timestamp_ms,
                ..open.patch
            })
        });
        let alerts = std::mem::take(&mut self.alerts).into_values().map(|open| {
            Event::ClearTheAirEnded(ClearTheAir {
                timestamp_ms,
                ..open.alert
            })
        });
        let calls = std::mem::take(&mut self.calls)
            .into_iter()
            .map(|(call_id, call)| Event::CallEnd {
                call_id,
                reason: CallEndReason::Timeout,
                frame_count: call.packets,
                timestamp_ms,
            });
        let events: Vec<Event> = patches.chain(alerts).chain(calls).collect();
        events.iter().filter_map(event_frame).collect()
    }

    fn start_call(&mut self, start: &Event, frame: &SharedFrame) {
        let Event::CallStart {
            call_id,
            system,
            talkgroup,
            encrypted,
            patched_talkgroups,
            ..
        } = start
        else {
            return;
        };
        let mut talkgroups = vec![*talkgroup];
        talkgroups.extend(patched_talkgroups);
        let call = OpenCall {
            start: start.clone(),
            frame: frame.clone(),
            listener_frame: listener_frame(start),
            system: system.clone(),
            talkgroups,
            encrypted: *encrypted,
            packets: 0,
        };
        self.calls.insert(*call_id, call);
    }

    /// Apply an update to its open call's replayed start; false if the
    /// call is not open.
    fn update_call(&mut self, call_id: CallId, update: &Event) -> bool {
        let Some(call) = self.calls.get_mut(&call_id) else {
            return false;
        };
        let Event::CallUpdate {
            source: new_source,
            emergency: new_emergency,
            encrypted: new_encrypted,
            ..
        } = update
        else {
            return false;
        };
        if let Event::CallStart {
            source,
            emergency,
            encrypted,
            ..
        } = &mut call.start
        {
            *source = new_source.or(*source);
            *emergency = new_emergency.unwrap_or(*emergency);
            *encrypted = new_encrypted.unwrap_or(*encrypted);
            call.encrypted = *encrypted;
        }
        if let Some(frame) = event_frame(&call.start) {
            call.frame = frame;
        }
        call.listener_frame = listener_frame(&call.start);
        true
    }

    /// Keep a started or updated patch, replayed as a `patch_started` with
    /// its current members and the time it started.
    fn open_patch(&mut self, patch: &Patch) {
        let started_ms = self
            .patches
            .get(&patch.supergroup)
            .map_or(patch.timestamp_ms, |open| open.patch.timestamp_ms);
        let patch = Patch {
            timestamp_ms: started_ms,
            ..patch.clone()
        };
        if let Some(frame) = event_frame(&Event::PatchStarted(patch.clone())) {
            self.patches
                .insert(patch.supergroup, OpenPatch { patch, frame });
        }
    }
}

/// `event` encoded as a listener may have it.
fn listener_frame(event: &Event) -> Option<SharedFrame> {
    for_listener(event).as_ref().and_then(event_frame)
}

#[cfg(test)]
mod tests {
    use trunker_wire::{Frame, FrameKind};

    use super::*;

    /// A synthetic unit ID, never a real radio's.
    const UNIT: u32 = 7_000_001;

    fn start(call_id: u64, talkgroup: u32, patched: Vec<u32>) -> Event {
        Event::CallStart {
            call_id: CallId(call_id),
            system: "demo".into(),
            talkgroup,
            source: None,
            frequency_hz: 851_000_000,
            slot: None,
            timestamp_ms: 1_000,
            encrypted: false,
            emergency: false,
            priority: None,
            patched_talkgroups: patched,
        }
    }

    fn record(book: &mut Book, event: Event) -> bool {
        let frame = event_frame(&event).unwrap();
        book.record(&event, &frame)
    }

    fn decoded(frame: &SharedFrame) -> Event {
        Frame::from_message(frame)
            .unwrap()
            .json(FrameKind::Event)
            .unwrap()
    }

    fn replayed(book: &Book) -> Vec<Event> {
        book.replay(true).map(decoded).collect()
    }

    fn update(call_id: u64, source: Option<u32>, encrypted: Option<bool>) -> Event {
        Event::CallUpdate {
            call_id: CallId(call_id),
            source,
            emergency: None,
            encrypted,
        }
    }

    #[test]
    fn a_call_is_replayed_with_its_updates_until_it_ends() {
        let mut book = Book::default();
        assert!(record(&mut book, start(1, 100, vec![])));
        assert!(record(&mut book, update(1, Some(UNIT), None)));
        let Event::CallStart { source, .. } = &replayed(&book)[0] else {
            panic!();
        };
        assert_eq!(*source, Some(UNIT));
        let listener: Vec<Event> = book.replay(false).map(decoded).collect();
        assert_eq!(listener, [start(1, 100, vec![])], "no unit ID");
        let end = Event::CallEnd {
            call_id: CallId(1),
            reason: CallEndReason::Terminator,
            frame_count: 3,
            timestamp_ms: 2_000,
        };
        assert!(record(&mut book, end.clone()));
        assert!(replayed(&book).is_empty());
        assert!(
            !record(&mut book, end),
            "an end of a closed call is dropped"
        );
        assert!(!record(&mut book, update(1, Some(UNIT), None)));
    }

    #[test]
    fn audio_routes_by_talkgroup_and_patch_members_and_never_for_encryption() {
        let mut book = Book::default();
        record(&mut book, start(1, 100, vec![100, 200]));
        let route = book.audio(CallId(1)).unwrap();
        assert_eq!(
            (route.system, route.talkgroups),
            ("demo", &[100, 100, 200][..])
        );
        assert!(book.audio(CallId(9)).is_none(), "not open");
        record(&mut book, update(1, None, Some(true)));
        assert!(book.audio(CallId(1)).is_none(), "encrypted");
    }

    #[test]
    fn patches_replay_their_start_time_with_current_members_before_alerts_and_calls() {
        let mut book = Book::default();
        let patch = |members: Vec<u32>, timestamp_ms| Patch {
            system: "demo".into(),
            supergroup: 100,
            members,
            timestamp_ms,
        };
        let alert = ClearTheAir {
            system: "demo".into(),
            talkgroup: 300,
            beeps: 1,
            timestamp_ms: 5,
        };
        record(&mut book, start(1, 100, vec![]));
        record(&mut book, Event::ClearTheAirStarted(alert.clone()));
        record(&mut book, Event::PatchStarted(patch(vec![100, 200], 10)));
        record(
            &mut book,
            Event::PatchUpdated(patch(vec![100, 200, 201], 20)),
        );
        let replay = replayed(&book);
        assert_eq!(
            replay[0],
            Event::PatchStarted(patch(vec![100, 200, 201], 10))
        );
        assert_eq!(replay[1], Event::ClearTheAirStarted(alert.clone()));
        assert!(matches!(replay[2], Event::CallStart { .. }));
        record(&mut book, Event::PatchEnded(patch(vec![], 30)));
        record(&mut book, Event::ClearTheAirEnded(alert));
        assert_eq!(replayed(&book).len(), 1);
    }

    #[test]
    fn end_all_closes_everything_with_the_packets_heard() {
        let mut book = Book::default();
        record(&mut book, start(1, 100, vec![]));
        book.audio(CallId(1));
        book.audio(CallId(1));
        let patch = Patch {
            system: "demo".into(),
            supergroup: 100,
            members: vec![100, 200],
            timestamp_ms: 10,
        };
        record(&mut book, Event::PatchStarted(patch.clone()));
        let ends: Vec<Event> = book.end_all(99).iter().map(decoded).collect();
        assert_eq!(
            ends,
            [
                Event::PatchEnded(Patch {
                    timestamp_ms: 99,
                    ..patch
                }),
                Event::CallEnd {
                    call_id: CallId(1),
                    reason: CallEndReason::Timeout,
                    frame_count: 2,
                    timestamp_ms: 99,
                },
            ]
        );
        assert_eq!(book.call_count(), 0);
        assert!(replayed(&book).is_empty());
    }

    #[test]
    fn other_events_are_not_the_books() {
        let mut book = Book::default();
        assert!(!record(&mut book, Event::AuthExpired));
    }
}
