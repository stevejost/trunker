//! Call stream: turns grants and voice channel events into call lifecycle
//! events (start, audio, end) for downstream consumers.
//!
//! A call is announced with [`CallEvent::Started`] only when its first voice
//! frame arrives. Grants that never produce voice (late grant updates after
//! a terminator, out-of-range calls) stay silent, so consumers see exactly
//! one start and one end for every call that carried audio.

use std::time::SystemTime;

use crate::call_tracker::{Call, CallId, CallState, CallTracker, EndReason};
use crate::channel_manager::VoiceChannelEvent;
use crate::p25::ident::IdentTable;
use crate::p25::tsbk::{Tsbk, TsbkPayload};
use crate::p25::types::{Frequency, SourceId, TalkgroupId};

/// A voice grant resolved to a receive frequency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceGrant {
    /// Voice channel receive frequency.
    pub frequency: Frequency,
    /// Talkgroup the channel was granted to.
    pub talkgroup: TalkgroupId,
    /// Requesting unit; zero when the grant type does not carry one.
    pub source: SourceId,
}

/// A call began carrying voice.
#[derive(Debug, Clone)]
pub struct CallStart {
    /// Identifier shared by this call's audio and end events.
    pub id: CallId,
    /// Talkgroup of the call.
    pub talkgroup: TalkgroupId,
    /// Transmitting unit, if the grant reported one.
    pub source: Option<SourceId>,
    /// Voice channel receive frequency.
    pub frequency: Frequency,
    /// Wall-clock time of the first voice frame.
    pub timestamp: SystemTime,
}

/// One 20 ms block of decoded call audio.
#[derive(Debug, Clone)]
pub struct CallAudio {
    /// Call this audio belongs to.
    pub id: CallId,
    /// Index of this audio block within the call, starting at 0.
    ///
    /// Counts only voice frames that carried audio, so sequences are
    /// gapless. Frames decoded before carrier acquisition have no audio
    /// and are not numbered.
    pub sequence: u32,
    /// PCM samples: 8 kHz mono, raw vocoder scale (typical peak ~1000).
    pub samples: Vec<f32>,
}

/// A call that carried voice has ended.
#[derive(Debug, Clone)]
pub struct CallEnd {
    /// The call that ended.
    pub id: CallId,
    /// Why it ended.
    pub reason: EndReason,
    /// Number of voice frames the call carried (including any that
    /// carried no audio).
    pub frame_count: u32,
    /// Wall-clock time the end was detected.
    pub timestamp: SystemTime,
}

/// A call lifecycle event.
#[derive(Debug, Clone)]
pub enum CallEvent {
    /// First voice frame of a call.
    Started(CallStart),
    /// Decoded audio for an announced call.
    Audio(CallAudio),
    /// End of an announced call.
    Ended(CallEnd),
}

/// Tracks calls and emits [`CallEvent`]s.
#[derive(Default)]
pub struct CallStream {
    tracker: CallTracker,
}

impl CallStream {
    /// Create a call stream with no active calls.
    pub fn new() -> Self {
        Self::default()
    }

    /// Handle an in-band voice grant.
    ///
    /// A repeat grant for the talkgroup already on that frequency is a
    /// refresh and changes nothing. A grant for a different talkgroup
    /// replaces the current call, ending it as [`EndReason::Displaced`].
    pub fn handle_grant(&mut self, grant: VoiceGrant, out: &mut Vec<CallEvent>) {
        let is_refresh = self
            .tracker
            .get_call(&grant.frequency)
            .is_some_and(|call| call.talkgroup == grant.talkgroup);
        if is_refresh {
            return;
        }
        if let Some(displaced) =
            self.tracker
                .start_call(grant.frequency, grant.talkgroup, grant.source)
        {
            push_end(displaced, out);
        }
    }

    /// Handle an event from a voice channel pipeline.
    pub fn handle_voice_event(&mut self, event: &VoiceChannelEvent, out: &mut Vec<CallEvent>) {
        let was_pending = self
            .tracker
            .get_call(&event.frequency)
            .is_some_and(|call| call.state == CallState::Pending);

        if let Some(ended) = self.tracker.process_event(event) {
            push_end(ended, out);
            return;
        }
        let Some(call) = self.tracker.get_call(&event.frequency) else {
            return;
        };
        if was_pending && call.state == CallState::Active {
            out.push(CallEvent::Started(call_start(call)));
        }
        let Some(samples) = &event.audio else {
            return;
        };
        if let Some((id, sequence)) = self.tracker.next_audio_sequence(event.frequency) {
            out.push(CallEvent::Audio(CallAudio {
                id,
                sequence,
                samples: samples.clone(),
            }));
        }
    }

    /// Handle a voice channel torn down for inactivity.
    pub fn handle_channel_expired(&mut self, frequency: Frequency, out: &mut Vec<CallEvent>) {
        if let Some(ended) = self.tracker.timeout_call(frequency) {
            push_end(ended, out);
        }
    }

    /// End every open call, for when the decoder stops.
    ///
    /// Announced calls end with [`EndReason::Timeout`], so every
    /// [`CallEvent::Started`] is matched by a [`CallEvent::Ended`].
    pub fn finish(&mut self, out: &mut Vec<CallEvent>) {
        for call in self.tracker.timeout_all() {
            push_end(call, out);
        }
    }

    /// Number of calls currently tracked (pending or active).
    pub fn active_call_count(&self) -> usize {
        self.tracker.active_call_count()
    }
}

/// Resolve every voice grant carried by a TSBK to a frequency.
///
/// Grant updates carry no source unit, so their `source` is zero. Channels
/// missing from the identifier table are skipped.
pub fn voice_grants(tsbk: &Tsbk, ident_table: &IdentTable) -> Vec<VoiceGrant> {
    let no_source = SourceId::new(0);
    let assignments = match &tsbk.payload {
        TsbkPayload::GroupVoiceChannelGrant {
            channel,
            talkgroup,
            source,
        } => vec![(*channel, *talkgroup, *source)],
        TsbkPayload::GroupVoiceChannelGrantUpdate {
            channel_a,
            talkgroup_a,
            channel_b,
            talkgroup_b,
        } => vec![
            (*channel_a, *talkgroup_a, no_source),
            (*channel_b, *talkgroup_b, no_source),
        ],
        TsbkPayload::GroupVoiceChannelGrantUpdateExplicit {
            receive_channel,
            talkgroup,
            ..
        } => vec![(*receive_channel, *talkgroup, no_source)],
        _ => Vec::new(),
    };
    assignments
        .into_iter()
        .filter_map(|(channel, talkgroup, source)| {
            let frequency = ident_table.resolve_frequency(channel)?;
            Some(VoiceGrant {
                frequency,
                talkgroup,
                source,
            })
        })
        .collect()
}

/// Build the start event for a call that just became active.
fn call_start(call: &Call) -> CallStart {
    CallStart {
        id: call.id,
        talkgroup: call.talkgroup,
        source: (call.source.value() != 0).then_some(call.source),
        frequency: call.frequency,
        timestamp: SystemTime::now(),
    }
}

/// Emit an end event, but only for calls that were announced (had voice).
fn push_end(call: Call, out: &mut Vec<CallEvent>) {
    if call.frame_count == 0 {
        return;
    }
    out.push(CallEvent::Ended(CallEnd {
        id: call.id,
        reason: call.end_reason.unwrap_or(EndReason::Timeout),
        frame_count: call.frame_count,
        timestamp: SystemTime::now(),
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::nid::{DataUnit, NetworkId};
    use crate::p25::receiver::ReceiverEvent;
    use crate::p25::tsbk::{TsbkHeader, TsbkOpcode};
    use crate::p25::types::{ChannelNumber, Nac};
    use crate::p25::voice::frame::VoiceFrame;

    const FREQUENCY_HZ: u64 = 851_062_500;

    fn grant(talkgroup: u16, source: u32) -> VoiceGrant {
        VoiceGrant {
            frequency: Frequency::from_hz(FREQUENCY_HZ),
            talkgroup: TalkgroupId::new(talkgroup),
            source: SourceId::new(source),
        }
    }

    fn voice_event(event: ReceiverEvent, audio: Option<Vec<f32>>) -> VoiceChannelEvent {
        VoiceChannelEvent {
            frequency: Frequency::from_hz(FREQUENCY_HZ),
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(0),
            nac: Nac::new(0x5FC),
            event,
            audio,
        }
    }

    fn frame_with_audio() -> VoiceChannelEvent {
        let frame = VoiceFrame {
            chunks: [0; 8],
            errors: [0; 7],
        };
        voice_event(ReceiverEvent::VoiceFrame(frame), Some(vec![0.5; 160]))
    }

    fn terminator() -> VoiceChannelEvent {
        voice_event(
            ReceiverEvent::Nid(NetworkId {
                access_code: Nac::new(0x5FC),
                data_unit: DataUnit::VoiceSimpleTerminator,
                parity_ok: true,
            }),
            None,
        )
    }

    /// Start a call on the test frequency and feed it `frames` voice frames.
    fn active_call(stream: &mut CallStream, frames: usize) -> Vec<CallEvent> {
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 4242), &mut out);
        for _ in 0..frames {
            stream.handle_voice_event(&frame_with_audio(), &mut out);
        }
        out
    }

    #[test]
    fn grant_alone_emits_nothing() {
        let mut stream = CallStream::new();
        assert!(active_call(&mut stream, 0).is_empty());
    }

    #[test]
    fn first_frame_emits_start_then_audio() {
        let mut stream = CallStream::new();
        let events = active_call(&mut stream, 1);

        assert_eq!(events.len(), 2);
        let CallEvent::Started(start) = &events[0] else {
            panic!("expected Started, got {:?}", events[0]);
        };
        assert_eq!(start.talkgroup, TalkgroupId::new(100));
        assert_eq!(start.source, Some(SourceId::new(4242)));
        assert_eq!(start.frequency, Frequency::from_hz(FREQUENCY_HZ));
        let CallEvent::Audio(audio) = &events[1] else {
            panic!("expected Audio, got {:?}", events[1]);
        };
        assert_eq!(audio.id, start.id);
        assert_eq!(audio.sequence, 0);
        assert_eq!(audio.samples.len(), 160);
    }

    #[test]
    fn audio_sequence_increments_and_start_is_sent_once() {
        let mut stream = CallStream::new();
        let events = active_call(&mut stream, 3);

        let starts = events
            .iter()
            .filter(|e| matches!(e, CallEvent::Started(_)))
            .count();
        let sequences: Vec<u32> = events
            .iter()
            .filter_map(|e| match e {
                CallEvent::Audio(audio) => Some(audio.sequence),
                _ => None,
            })
            .collect();
        assert_eq!(starts, 1);
        assert_eq!(sequences, [0, 1, 2]);
    }

    #[test]
    fn frame_without_audio_still_announces_call() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 4242), &mut out);
        let frame = VoiceFrame {
            chunks: [0; 8],
            errors: [0; 7],
        };
        stream.handle_voice_event(
            &voice_event(ReceiverEvent::VoiceFrame(frame), None),
            &mut out,
        );

        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], CallEvent::Started(_)));
    }

    #[test]
    fn grant_update_source_is_reported_as_unknown() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 0), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);

        let CallEvent::Started(start) = &out[0] else {
            panic!("expected Started");
        };
        assert_eq!(start.source, None);
    }

    #[test]
    fn terminator_ends_announced_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 2);
        out.clear();
        stream.handle_voice_event(&terminator(), &mut out);

        assert_eq!(out.len(), 1);
        let CallEvent::Ended(end) = &out[0] else {
            panic!("expected Ended, got {:?}", out[0]);
        };
        assert_eq!(end.reason, EndReason::SimpleTerminator);
        assert_eq!(end.frame_count, 2);
    }

    #[test]
    fn terminator_for_silent_call_emits_nothing() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 0);
        stream.handle_voice_event(&terminator(), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn repeat_grant_for_same_talkgroup_keeps_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_grant(grant(100, 0), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);

        assert_eq!(out.len(), 1, "only audio, no restart: {out:?}");
        let CallEvent::Audio(audio) = &out[0] else {
            panic!("expected Audio");
        };
        assert_eq!(audio.sequence, 1);
    }

    #[test]
    fn grant_for_new_talkgroup_displaces_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        let first_id = match &out[0] {
            CallEvent::Started(start) => start.id,
            other => panic!("expected Started, got {other:?}"),
        };
        out.clear();
        stream.handle_grant(grant(200, 7), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);

        let CallEvent::Ended(end) = &out[0] else {
            panic!("expected Ended, got {:?}", out[0]);
        };
        assert_eq!(end.id, first_id);
        assert_eq!(end.reason, EndReason::Displaced);
        let CallEvent::Started(start) = &out[1] else {
            panic!("expected Started, got {:?}", out[1]);
        };
        assert_ne!(start.id, first_id);
        assert_eq!(start.talkgroup, TalkgroupId::new(200));
    }

    #[test]
    fn channel_expiry_ends_call_with_timeout() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_channel_expired(Frequency::from_hz(FREQUENCY_HZ), &mut out);

        let CallEvent::Ended(end) = &out[0] else {
            panic!("expected Ended");
        };
        assert_eq!(end.reason, EndReason::Timeout);
    }

    #[test]
    fn expiry_of_unknown_frequency_emits_nothing() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_channel_expired(Frequency::from_hz(FREQUENCY_HZ), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn frames_after_end_are_ignored_until_next_grant() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        stream.handle_voice_event(&terminator(), &mut out);
        out.clear();
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn audio_sequence_contiguous_when_early_frames_lack_audio() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 4242), &mut out);
        let frame = VoiceFrame {
            chunks: [0; 8],
            errors: [0; 7],
        };
        let silent = voice_event(ReceiverEvent::VoiceFrame(frame), None);
        stream.handle_voice_event(&silent, &mut out);
        stream.handle_voice_event(&silent, &mut out);
        for _ in 0..3 {
            stream.handle_voice_event(&frame_with_audio(), &mut out);
        }
        stream.handle_voice_event(&terminator(), &mut out);

        let sequences: Vec<u32> = out
            .iter()
            .filter_map(|e| match e {
                CallEvent::Audio(audio) => Some(audio.sequence),
                _ => None,
            })
            .collect();
        assert_eq!(sequences, [0, 1, 2], "sequence counts audio frames only");
        let Some(CallEvent::Ended(end)) = out.last() else {
            panic!("expected Ended last, got {out:?}");
        };
        assert_eq!(end.frame_count, 5, "frame_count counts every voice frame");
    }

    #[test]
    fn shutdown_ends_open_calls() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 2);
        let second = VoiceGrant {
            frequency: Frequency::from_hz(FREQUENCY_HZ + 12_500),
            ..grant(300, 0)
        };
        // A pending call that never carried voice ends silently.
        stream.handle_grant(second, &mut out);
        out.clear();

        stream.finish(&mut out);

        assert_eq!(out.len(), 1, "only the announced call ends: {out:?}");
        let CallEvent::Ended(end) = &out[0] else {
            panic!("expected Ended");
        };
        assert_eq!(end.reason, EndReason::Timeout);
        assert_eq!(end.frame_count, 2);
        assert_eq!(stream.active_call_count(), 0);
    }

    /// Check the call event contract: per id, one Started before any
    /// Audio, at most one Ended, nothing after Ended, ids increasing.
    fn assert_call_invariants(events: &[CallEvent]) {
        use std::collections::HashMap;
        let mut state: HashMap<CallId, &str> = HashMap::new();
        let mut last_started: Option<u64> = None;
        for event in events {
            match event {
                CallEvent::Started(start) => {
                    assert!(state.insert(start.id, "started").is_none(), "{event:?}");
                    let id = start.id.value();
                    assert!(last_started.is_none_or(|last| id > last), "{event:?}");
                    last_started = Some(id);
                }
                CallEvent::Audio(audio) => {
                    assert_eq!(state.get(&audio.id), Some(&"started"), "{event:?}");
                }
                CallEvent::Ended(end) => {
                    assert_eq!(state.insert(end.id, "ended"), Some("started"), "{event:?}");
                }
            }
        }
        assert!(
            state.values().all(|s| *s == "ended"),
            "every announced call must end: {state:?}"
        );
    }

    #[test]
    fn call_event_invariants_hold_across_lifecycle() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 2);
        stream.handle_grant(grant(200, 7), &mut out); // displaces
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&terminator(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out); // ignored
        stream.handle_grant(grant(300, 8), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.finish(&mut out);

        assert_call_invariants(&out);
        let starts = out
            .iter()
            .filter(|e| matches!(e, CallEvent::Started(_)))
            .count();
        assert_eq!(starts, 3);
    }

    // -- voice_grants --

    /// Channel 9 on identifier 6 resolves to `FREQUENCY_HZ`.
    const KNOWN_CHANNEL: u16 = 0x6009;
    /// Identifier 7 is absent from the test table.
    const UNKNOWN_CHANNEL: u16 = 0x7009;

    fn ident_table() -> IdentTable {
        let mut table = IdentTable::new();
        table.update(&tsbk(TsbkPayload::IdentifierUpdate {
            identifier: 6,
            bandwidth: 12_500,
            transmit_offset: -45_000_000,
            channel_spacing: 6_250,
            base_frequency: 851_006_250,
        }));
        table
    }

    fn tsbk(payload: TsbkPayload) -> Tsbk {
        Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                // voice_grants reads only the payload.
                opcode: TsbkOpcode::Unknown(0),
                manufacturer_id: 0,
            },
            payload,
        }
    }

    #[test]
    fn voice_grants_keeps_grant_source() {
        let grants = voice_grants(
            &tsbk(TsbkPayload::GroupVoiceChannelGrant {
                channel: ChannelNumber::new(KNOWN_CHANNEL),
                talkgroup: TalkgroupId::new(100),
                source: SourceId::new(4242),
            }),
            &ident_table(),
        );
        assert_eq!(grants, [grant(100, 4242)]);
    }

    #[test]
    fn voice_grants_update_skips_unresolvable_half() {
        let grants = voice_grants(
            &tsbk(TsbkPayload::GroupVoiceChannelGrantUpdate {
                channel_a: ChannelNumber::new(UNKNOWN_CHANNEL),
                talkgroup_a: TalkgroupId::new(100),
                channel_b: ChannelNumber::new(KNOWN_CHANNEL),
                talkgroup_b: TalkgroupId::new(200),
            }),
            &ident_table(),
        );
        assert_eq!(grants, [grant(200, 0)], "updates carry no source");
    }

    #[test]
    fn voice_grants_explicit_update_uses_receive_channel() {
        let grants = voice_grants(
            &tsbk(TsbkPayload::GroupVoiceChannelGrantUpdateExplicit {
                service_options: 0,
                transmit_channel: ChannelNumber::new(UNKNOWN_CHANNEL),
                receive_channel: ChannelNumber::new(KNOWN_CHANNEL),
                talkgroup: TalkgroupId::new(300),
            }),
            &ident_table(),
        );
        assert_eq!(grants, [grant(300, 0)]);
    }

    #[test]
    fn voice_grants_ignores_non_grant_payloads() {
        let grants = voice_grants(&tsbk(TsbkPayload::Unknown { data: [0; 8] }), &ident_table());
        assert!(grants.is_empty());
    }
}
