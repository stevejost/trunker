//! The call feed shared by `p25 trunk --serve` and `--web`.
//!
//! Both servers publish the engine's call events as trunker-wire
//! [`Event`]s and replay the calls in progress to clients that join late.
//! [`CallBook`] does that bookkeeping once for each server: it maps engine
//! events to wire events, keeps each open call's `call_start` current with
//! its updates, decides which calls may carry audio, and levels each
//! call's audio with its own [`Leveler`]. It does the same for supergroup
//! patches (#174), keeping each active patch's `patch_started` current for
//! late joiners, and maps clear-the-air alerts (#176) the same way.
//! [`Servers`] hands the decoder's call, patch and clear-the-air events to
//! whichever servers are running.

use std::collections::{BTreeMap, HashMap};
use std::time::SystemTime;

use trunker::call_processor::ClearTheAirEvent;
use trunker::call_stream::{CallAudio, CallEnd, CallStart, CallUpdate};
use trunker::call_tracker::{CallId as EngineCallId, EndReason};
use trunker::decode::{DecoderEvent, EventSink};
use trunker::output::level::Leveler;
use trunker::p25::types::TalkgroupId;
use trunker::patch::PatchEvent;
use trunker_wire::{AUDIO_FRAME_SAMPLES, CallEndReason, CallId, ClearTheAir, Event, Patch};

use crate::serve::WireSink;
use crate::web::WebSink;

/// An open call as its clients know it.
struct OpenCall {
    /// The call's start event, kept current by its updates so late joiners
    /// are replayed the latest source and labels.
    start: Event,
    /// The call's talkgroup, then its patch's members if it is on a
    /// patched supergroup, for audio subscriptions.
    talkgroups: Vec<u32>,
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
    /// The call's talkgroup, then its patch's members, for audio
    /// subscriptions: a client following any of them gets the audio.
    pub talkgroups: &'a [u32],
    /// The block's sequence number within its call.
    pub sequence: u32,
    /// 160 leveled 16-bit samples at 8 kHz.
    pub pcm: &'a [i16],
}

/// The open calls and active patches of one server, as wire events.
pub struct CallBook {
    /// Operator-assigned system name sent in every `call_start`.
    system: String,
    calls: HashMap<CallId, OpenCall>,
    /// Each active patch as its `patch_started` replay carries it (start
    /// time, current members), by supergroup.
    patches: BTreeMap<u32, Patch>,
    /// Reused buffer for the leveled block last released.
    pcm: Vec<i16>,
    /// The talkgroups of the call that ended last, for its last block.
    ended_talkgroups: Vec<u32>,
}

impl CallBook {
    /// A book with no open calls, naming its calls' system `system`.
    pub fn new(system: String) -> Self {
        Self {
            system,
            calls: HashMap::new(),
            patches: BTreeMap::new(),
            pcm: Vec::with_capacity(AUDIO_FRAME_SAMPLES),
            ended_talkgroups: Vec::new(),
        }
    }

    /// Record a started call and return its `call_start` event.
    pub fn start(&mut self, start: &CallStart) -> (CallId, Event) {
        let call_id = wire_call_id(start.id);
        let talkgroup = u32::from(start.talkgroup.value());
        let patched_talkgroups = wire_talkgroups(&start.patched_talkgroups);
        let talkgroups = std::iter::once(talkgroup)
            .chain(patched_talkgroups.iter().copied())
            .collect();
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
            patched_talkgroups,
        };
        let call = OpenCall {
            start: event.clone(),
            talkgroups,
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
            self.ended_talkgroups = call.talkgroups;
            flushed.then_some(AudioBlock {
                call_id,
                system: &self.system,
                talkgroups: &self.ended_talkgroups,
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
                talkgroups: &call.talkgroups,
                sequence,
                pcm: &self.pcm,
            })
    }

    /// Record a patch change made at `now` and return the event to send
    /// every client, with the patch's `patch_started` to replay to clients
    /// that join later, or `None` once it has ended. Both are keyed by the
    /// supergroup, the first value returned.
    ///
    /// A replayed `patch_started` keeps the time the patch started and
    /// carries its current members.
    pub fn patch(&mut self, event: &PatchEvent, now: SystemTime) -> (u32, Event, Option<Event>) {
        let change = event.change();
        let supergroup = u32::from(change.supergroup.value());
        let patch = Patch {
            system: self.system.clone(),
            supergroup,
            members: wire_talkgroups(&change.members),
            timestamp_ms: unix_millis(now),
        };
        let (event, replay) = match event {
            PatchEvent::Started(_) => (Event::PatchStarted(patch.clone()), Some(patch)),
            PatchEvent::Updated(_) => {
                // Keep the start time; a patch never started here is
                // replayed from this update.
                let replay = self.patches.get(&supergroup).map_or_else(
                    || patch.clone(),
                    |started| Patch {
                        members: patch.members.clone(),
                        ..started.clone()
                    },
                );
                (Event::PatchUpdated(patch), Some(replay))
            }
            PatchEvent::Ended(_) => (Event::PatchEnded(patch), None),
        };
        match &replay {
            Some(started) => self.patches.insert(supergroup, started.clone()),
            None => self.patches.remove(&supergroup),
        };
        (supergroup, event, replay.map(Event::PatchStarted))
    }

    /// Map a clear-the-air change made at `now` to the event to send every
    /// client, with the alert's `clear_the_air_started` to replay to
    /// clients that join later, or `None` once it has ended. Both are keyed
    /// by the talkgroup, the first value returned.
    pub fn clear_the_air(
        &self,
        event: &ClearTheAirEvent,
        now: SystemTime,
    ) -> (u32, Event, Option<Event>) {
        let change = event.change();
        let talkgroup = u32::from(change.talkgroup.value());
        let alert = ClearTheAir {
            system: self.system.clone(),
            talkgroup,
            beeps: change.beeps,
            timestamp_ms: unix_millis(now),
        };
        match event {
            ClearTheAirEvent::Started(_) => {
                let started = Event::ClearTheAirStarted(alert);
                (talkgroup, started.clone(), Some(started))
            }
            ClearTheAirEvent::Ended(_) => (talkgroup, Event::ClearTheAirEnded(alert), None),
        }
    }

    /// Number of open calls.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.calls.len()
    }
}

/// The servers `p25 trunk` runs, fed from one event sink.
pub struct Servers {
    /// The wire feed: with `--serve` its TCP server, and with `--web` the
    /// feed of the web server's `/wire` clients. Shut down before `web`.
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
        match &event {
            DecoderEvent::Call(call) => {
                if let Some(wire) = self.wire.as_mut() {
                    wire.handle_call(call);
                }
                if let Some(web) = self.web.as_mut() {
                    web.handle_call(call);
                }
            }
            DecoderEvent::Patch(patch) => {
                if let Some(wire) = self.wire.as_mut() {
                    wire.handle_patch(patch);
                }
                if let Some(web) = self.web.as_mut() {
                    web.handle_patch(patch);
                }
            }
            DecoderEvent::ClearTheAir(alert) => {
                if let Some(wire) = self.wire.as_mut() {
                    wire.handle_clear_the_air(alert);
                }
                if let Some(web) = self.web.as_mut() {
                    web.handle_clear_the_air(alert);
                }
            }
            // The signal feed is a wire-protocol diagnostic alone.
            DecoderEvent::Signal(output) => {
                if let Some(wire) = self.wire.as_mut() {
                    wire.handle_signal(output);
                }
            }
            _ => {}
        }
        true
    }
}

/// Map the engine's call id to the wire's.
pub fn wire_call_id(id: EngineCallId) -> CallId {
    CallId(id.value())
}

/// Talkgroups as the wire's numbers, in order.
fn wire_talkgroups(talkgroups: &[TalkgroupId]) -> Vec<u32> {
    talkgroups
        .iter()
        .map(|talkgroup| u32::from(talkgroup.value()))
        .collect()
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
    use trunker::call_processor::ClearTheAirChange;
    use trunker::p25::types::{Frequency, SourceId};
    use trunker::patch::PatchChange;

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
    fn a_patched_call_lists_its_members_and_routes_audio_by_them() {
        let mut book = CallBook::new("srrcs".into());
        let patched = CallStart {
            talkgroup: TalkgroupId::new(3571),
            patched_talkgroups: vec![TalkgroupId::new(3565), TalkgroupId::new(3571)],
            ..start(7, false)
        };
        let (_, event) = book.start(&patched);
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["talkgroup"], 3571);
        assert_eq!(json["patched_talkgroups"], serde_json::json!([3565, 3571]));
        assert!(book.level_audio(&audio(7, 0)).is_none());
        let block = book.level_audio(&audio(7, 1)).unwrap();
        assert_eq!(block.talkgroups, [3571, 3565, 3571]);
        let (_, _, last) = book.end(&call_end(7));
        assert_eq!(
            last.unwrap().talkgroups,
            [3571, 3565, 3571],
            "last block too"
        );
    }

    fn patch_change(members: &[u16], seconds: u64) -> PatchChange {
        PatchChange {
            supergroup: TalkgroupId::new(3327),
            members: members.iter().copied().map(TalkgroupId::new).collect(),
            stream_time: Duration::from_secs(seconds),
        }
    }

    fn at_ms(milliseconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(milliseconds)
    }

    #[test]
    fn patch_events_map_to_wire_events_and_replays() {
        let mut book = CallBook::new("srrcs".into());
        let started = PatchEvent::Started(patch_change(&[3327], 0));
        let (supergroup, event, replay) = book.patch(&started, at_ms(STARTED_MS));
        assert_eq!(supergroup, 3327);
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::json!({
                "type": "patch_started", "system": "srrcs", "supergroup": 3327,
                "members": [3327], "timestamp_ms": STARTED_MS
            })
        );
        assert_eq!(replay.as_ref(), Some(&event));

        let updated = PatchEvent::Updated(patch_change(&[3327, 3329], 1));
        let (_, event, replay) = book.patch(&updated, at_ms(STARTED_MS + 700));
        let Event::PatchUpdated(patch) = event else {
            panic!("not an update: {event:?}");
        };
        assert_eq!(
            (patch.members, patch.timestamp_ms),
            (vec![3327, 3329], STARTED_MS + 700)
        );
        let Some(Event::PatchStarted(replay)) = replay else {
            panic!("an active patch is replayed as started");
        };
        assert_eq!(
            (replay.members, replay.timestamp_ms),
            (vec![3327, 3329], STARTED_MS),
            "current members, original start"
        );

        let ended = PatchEvent::Ended(patch_change(&[3327, 3329], 40));
        let (_, event, replay) = book.patch(&ended, at_ms(STARTED_MS + 40_000));
        assert!(matches!(event, Event::PatchEnded(_)), "{event:?}");
        assert!(replay.is_none(), "an ended patch is not replayed");
        assert!(book.patches.is_empty());
    }

    #[test]
    fn clear_the_air_events_map_to_wire_events_and_replays() {
        let book = CallBook::new("srrcs".into());
        let change = |beeps| ClearTheAirChange {
            talkgroup: TalkgroupId::new(4101),
            beeps,
            stream_time: Duration::from_secs(3),
        };
        let started = ClearTheAirEvent::Started(change(1));
        let (talkgroup, event, replay) = book.clear_the_air(&started, at_ms(STARTED_MS));
        assert_eq!(talkgroup, 4101);
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::json!({
                "type": "clear_the_air_started", "system": "srrcs", "talkgroup": 4101,
                "beeps": 1, "timestamp_ms": STARTED_MS
            })
        );
        assert_eq!(replay.as_ref(), Some(&event), "replayed while active");

        let ended = ClearTheAirEvent::Ended(change(4));
        let (_, event, replay) = book.clear_the_air(&ended, at_ms(STARTED_MS + 45_000));
        let Event::ClearTheAirEnded(alert) = event else {
            panic!("not an end: {event:?}");
        };
        assert_eq!((alert.beeps, alert.timestamp_ms), (4, STARTED_MS + 45_000));
        assert!(replay.is_none(), "an ended alert is not replayed");
    }

    #[test]
    fn an_update_of_a_patch_never_started_is_replayed_from_the_update() {
        let mut book = CallBook::new("srrcs".into());
        let updated = PatchEvent::Updated(patch_change(&[3327, 3329], 1));
        let (_, _, replay) = book.patch(&updated, at_ms(5));
        let Some(Event::PatchStarted(replay)) = replay else {
            panic!("replayed as started");
        };
        assert_eq!((replay.members, replay.timestamp_ms), (vec![3327, 3329], 5));
    }

    #[test]
    fn audio_is_leveled_one_block_behind_and_flushed_at_the_end() {
        let mut book = CallBook::new("srrcs".into());
        book.start(&start(7, false));
        assert!(book.level_audio(&audio(7, 0)).is_none(), "first block held");
        let block = book.level_audio(&audio(7, 1)).unwrap();
        assert_eq!(
            (
                block.call_id,
                block.system,
                block.talkgroups,
                block.sequence
            ),
            (CallId(7), "srrcs", &[4101][..], 0)
        );
        assert_eq!(block.pcm, [800; AUDIO_FRAME_SAMPLES], "fixed gain");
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
