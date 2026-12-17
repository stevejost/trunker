//! Voice call lifecycle tracking.
//!
//! Layers on top of [`ChannelManager`] to represent logical "calls" with
//! start/end boundaries. Each call transitions through three states:
//!
//! - **Pending**: grant received from CC, awaiting first voice frame.
//! - **Active**: voice frames are arriving.
//! - **Ended**: terminator received or grant timed out.
//!
//! Call end is detected by voice LC terminator (TDULC) NID, simple
//! terminator (TDU) NID, or grant timeout (fallback).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::channel_manager::VoiceChannelEvent;
use crate::p25::nid::DataUnit;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::{Frequency, SourceId, TalkgroupId};

/// Lifecycle state of a voice call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallState {
    /// Grant received, awaiting first voice frame.
    Pending,
    /// Voice frames are arriving.
    Active,
    /// Call has ended (terminator or timeout).
    Ended,
}

/// Reason a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// Voice LC terminator (TDULC) received.
    LcTerminator,
    /// Simple terminator (TDU) received.
    SimpleTerminator,
    /// Grant timed out without terminator.
    Timeout,
    /// A new grant replaced this call on the same frequency.
    Displaced,
}

/// Identifier for one call, unique within a [`CallTracker`]'s lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CallId(u64);

impl CallId {
    /// Create a call identifier from a raw value.
    pub fn new(value: u64) -> Self {
        Self(value)
    }

    /// Return the raw identifier value.
    pub fn value(self) -> u64 {
        self.0
    }
}

/// Metadata for a single voice call.
#[derive(Debug, Clone)]
pub struct Call {
    /// Identifier assigned when the call was started.
    pub id: CallId,
    /// Receive frequency of this call in hertz.
    pub frequency: Frequency,
    /// Talkgroup for this call.
    pub talkgroup: TalkgroupId,
    /// Source unit that initiated the call (zero when unknown).
    pub source: SourceId,
    /// Whether voice link control has confirmed `source`.
    ///
    /// A grant names the requesting unit; link control names the unit
    /// actually talking (TIA-102.AABF-D §7.3.1).
    pub source_confirmed: bool,
    /// Source named by the explicit grant for this call, if any.
    ///
    /// Kept when link control corrects `source`, so repeats of that grant
    /// are still recognised as refreshes.
    pub granted_source: Option<SourceId>,
    /// Wall-clock time when the grant was received.
    pub start_time: Instant,
    /// Wall-clock time when the call ended.
    pub end_time: Option<Instant>,
    /// Number of decoded voice frames in this call.
    pub frame_count: u32,
    /// Number of voice frames that carried decoded audio.
    ///
    /// Can trail `frame_count` when frames arrive before carrier
    /// acquisition or audio decoding is disabled.
    pub audio_frame_count: u32,
    /// Current lifecycle state.
    pub state: CallState,
    /// Why the call ended (set when state transitions to Ended).
    pub end_reason: Option<EndReason>,
}

impl Call {
    /// Duration of the call from start to end.
    ///
    /// Returns `None` if the call has not ended yet.
    pub fn duration(&self) -> Option<Duration> {
        self.end_time.map(|end| end.duration_since(self.start_time))
    }
}

/// Tracks voice call lifecycles across frequencies.
///
/// Feed [`VoiceChannelEvent`]s from the [`ChannelManager`] to track
/// call start, activity, and termination. Completed calls are returned
/// to the caller for recording or logging.
pub struct CallTracker {
    /// Active calls keyed by receive frequency.
    calls: HashMap<Frequency, Call>,
    /// Identifier for the next call started.
    next_id: u64,
}

impl CallTracker {
    /// Create a new call tracker with no active calls.
    pub fn new() -> Self {
        Self {
            calls: HashMap::new(),
            next_id: 1,
        }
    }

    /// Start tracking a new call from a control channel grant.
    ///
    /// If a call already exists at this frequency, the displaced call is
    /// returned with state `Ended` so the caller can finalize its recording.
    pub fn start_call(
        &mut self,
        frequency: Frequency,
        talkgroup: TalkgroupId,
        source: SourceId,
    ) -> Option<Call> {
        let id = CallId(self.next_id);
        self.next_id += 1;
        let call = Call {
            id,
            frequency,
            talkgroup,
            source,
            source_confirmed: false,
            granted_source: None,
            start_time: Instant::now(),
            end_time: None,
            frame_count: 0,
            audio_frame_count: 0,
            state: CallState::Pending,
            end_reason: None,
        };
        let displaced = self.calls.insert(frequency, call);
        displaced.map(|mut old| {
            old.state = CallState::Ended;
            old.end_reason = Some(EndReason::Displaced);
            old.end_time = Some(Instant::now());
            old
        })
    }

    /// Process a voice channel event and update call state.
    ///
    /// Returns `Some(call)` when a call transitions to Ended,
    /// allowing the caller to finalize recording or logging.
    pub fn process_event(&mut self, event: &VoiceChannelEvent) -> Option<Call> {
        match &event.event {
            ReceiverEvent::VoiceFrame(_) => {
                if let Some(call) = self.calls.get_mut(&event.frequency) {
                    call.state = CallState::Active;
                }
                self.count_frame(event.frequency);
                None
            }
            ReceiverEvent::Nid(nid) => match nid.data_unit {
                DataUnit::VoiceSimpleTerminator => {
                    self.end_call(event.frequency, EndReason::SimpleTerminator)
                }
                DataUnit::VoiceLcTerminator => {
                    self.end_call(event.frequency, EndReason::LcTerminator)
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// End a call due to grant timeout.
    ///
    /// Called by the channel manager when a voice channel expires.
    pub fn timeout_call(&mut self, frequency: Frequency) -> Option<Call> {
        self.end_call(frequency, EndReason::Timeout)
    }

    /// Claim the next audio sequence number for the call at a frequency.
    ///
    /// Returns the call's identifier and a sequence that counts only
    /// frames carrying audio, so audio sequences have no gaps.
    pub fn next_audio_sequence(&mut self, frequency: Frequency) -> Option<(CallId, u32)> {
        let call = self.calls.get_mut(&frequency)?;
        let sequence = call.audio_frame_count;
        call.audio_frame_count += 1;
        Some((call.id, sequence))
    }

    /// End every tracked call due to timeout (for shutdown).
    ///
    /// Calls are returned in the order they were started.
    pub fn timeout_all(&mut self) -> Vec<Call> {
        let frequencies: Vec<Frequency> = self.calls.keys().copied().collect();
        let mut ended: Vec<Call> = frequencies
            .into_iter()
            .filter_map(|frequency| self.timeout_call(frequency))
            .collect();
        ended.sort_by_key(|call| call.id.value());
        ended
    }

    /// Return the number of currently tracked calls.
    pub fn active_call_count(&self) -> usize {
        self.calls.len()
    }

    /// Look up the current call at a frequency, if any.
    pub fn get_call(&self, frequency: &Frequency) -> Option<&Call> {
        self.calls.get(frequency)
    }

    /// Look up the current call at a frequency for modification.
    pub fn get_call_mut(&mut self, frequency: &Frequency) -> Option<&mut Call> {
        self.calls.get_mut(frequency)
    }

    /// Every tracked call, in no particular order.
    pub fn calls(&self) -> impl Iterator<Item = &Call> {
        self.calls.values()
    }

    /// Count a voice frame against the call at a frequency, if any.
    pub fn count_frame(&mut self, frequency: Frequency) {
        if let Some(call) = self.calls.get_mut(&frequency) {
            call.frame_count += 1;
        }
    }

    /// End a call and remove it from tracking.
    pub fn end_call(&mut self, frequency: Frequency, reason: EndReason) -> Option<Call> {
        self.calls.remove(&frequency).map(|mut call| {
            call.state = CallState::Ended;
            call.end_reason = Some(reason);
            call.end_time = Some(Instant::now());
            call
        })
    }
}

impl Default for CallTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::nid::{DataUnit, NetworkId};
    use crate::p25::types::Nac;
    use crate::p25::voice::frame::VoiceFrame;

    fn test_frequency() -> Frequency {
        Frequency::from_hz(851_062_500)
    }

    fn test_talkgroup() -> TalkgroupId {
        TalkgroupId::new(100)
    }

    fn test_source() -> SourceId {
        SourceId::new(12345)
    }

    fn make_voice_frame_event(frequency: Frequency) -> VoiceChannelEvent {
        VoiceChannelEvent {
            frequency,
            talkgroup: test_talkgroup(),
            source: test_source(),
            nac: Nac::new(0x293),
            event: ReceiverEvent::VoiceFrame(VoiceFrame {
                chunks: [0; 8],
                errors: [0; 7],
            }),
            audio: None,
        }
    }

    fn make_nid_event(frequency: Frequency, data_unit: DataUnit) -> VoiceChannelEvent {
        VoiceChannelEvent {
            frequency,
            talkgroup: test_talkgroup(),
            source: test_source(),
            nac: Nac::new(0x293),
            event: ReceiverEvent::Nid(NetworkId {
                access_code: Nac::new(0x293),
                data_unit,
                parity_ok: true,
            }),
            audio: None,
        }
    }

    #[test]
    fn each_call_gets_a_distinct_id() {
        let mut tracker = CallTracker::new();
        let first_freq = test_frequency();
        let second_freq = Frequency::from_hz(851_087_500);
        tracker.start_call(first_freq, test_talkgroup(), test_source());
        tracker.start_call(second_freq, test_talkgroup(), test_source());

        let first = tracker.get_call(&first_freq).unwrap().id;
        let second = tracker.get_call(&second_freq).unwrap().id;
        assert_ne!(first, second);

        // A replacement call on the same frequency also gets a new id.
        tracker.start_call(first_freq, TalkgroupId::new(200), test_source());
        let replacement = tracker.get_call(&first_freq).unwrap().id;
        assert_ne!(replacement, first);
        assert_ne!(replacement, second);
    }

    #[test]
    fn new_tracker_has_no_calls() {
        let tracker = CallTracker::new();
        assert_eq!(tracker.active_call_count(), 0);
    }

    #[test]
    fn start_call_creates_pending_call() {
        let mut tracker = CallTracker::new();
        tracker.start_call(test_frequency(), test_talkgroup(), test_source());

        assert_eq!(tracker.active_call_count(), 1);
        let call = tracker.get_call(&test_frequency()).unwrap();
        assert_eq!(call.state, CallState::Pending);
        assert_eq!(call.frame_count, 0);
        assert_eq!(call.talkgroup, test_talkgroup());
        assert_eq!(call.source, test_source());
        assert!(!call.source_confirmed, "grant sources start unconfirmed");
        assert_eq!(call.granted_source, None, "set by the caller");
        assert!(call.end_reason.is_none());
    }

    #[test]
    fn voice_frame_transitions_pending_to_active() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        tracker.start_call(freq, test_talkgroup(), test_source());

        let event = make_voice_frame_event(freq);
        let ended = tracker.process_event(&event);

        assert!(ended.is_none());
        let call = tracker.get_call(&freq).unwrap();
        assert_eq!(call.state, CallState::Active);
        assert_eq!(call.frame_count, 1);
    }

    #[test]
    fn voice_frames_increment_count() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        tracker.start_call(freq, test_talkgroup(), test_source());

        for _ in 0..5 {
            tracker.process_event(&make_voice_frame_event(freq));
        }

        let call = tracker.get_call(&freq).unwrap();
        assert_eq!(call.frame_count, 5);
        assert_eq!(call.state, CallState::Active);
    }

    #[test]
    fn count_frame_counts_without_changing_state() {
        let mut tracker = CallTracker::new();
        tracker.start_call(test_frequency(), test_talkgroup(), test_source());
        tracker.count_frame(test_frequency());
        tracker.count_frame(Frequency::from_hz(1)); // untracked: no-op

        let call = tracker.get_call(&test_frequency()).unwrap();
        assert_eq!(call.frame_count, 1);
        assert_eq!(call.state, CallState::Pending, "callers own the state");
    }

    #[test]
    fn lc_terminator_ends_call() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        tracker.start_call(freq, test_talkgroup(), test_source());
        tracker.process_event(&make_voice_frame_event(freq));

        let event = make_nid_event(freq, DataUnit::VoiceLcTerminator);
        let ended = tracker.process_event(&event);

        let call = ended.expect("call should have ended");
        assert_eq!(call.state, CallState::Ended);
        assert_eq!(call.end_reason, Some(EndReason::LcTerminator));
        assert_eq!(call.frame_count, 1);
        assert_eq!(tracker.active_call_count(), 0);
    }

    #[test]
    fn simple_terminator_ends_call() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        tracker.start_call(freq, test_talkgroup(), test_source());
        tracker.process_event(&make_voice_frame_event(freq));

        let event = make_nid_event(freq, DataUnit::VoiceSimpleTerminator);
        let ended = tracker.process_event(&event);

        let call = ended.expect("call should have ended");
        assert_eq!(call.end_reason, Some(EndReason::SimpleTerminator));
        assert_eq!(tracker.active_call_count(), 0);
    }

    #[test]
    fn timeout_ends_call() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        tracker.start_call(freq, test_talkgroup(), test_source());

        let ended = tracker.timeout_call(freq);

        let call = ended.expect("call should have ended");
        assert_eq!(call.state, CallState::Ended);
        assert_eq!(call.end_reason, Some(EndReason::Timeout));
        assert_eq!(tracker.active_call_count(), 0);
    }

    #[test]
    fn timeout_nonexistent_frequency_returns_none() {
        let mut tracker = CallTracker::new();
        let ended = tracker.timeout_call(test_frequency());
        assert!(ended.is_none());
    }

    #[test]
    fn event_for_untracked_frequency_is_ignored() {
        let mut tracker = CallTracker::new();
        let event = make_voice_frame_event(test_frequency());
        let ended = tracker.process_event(&event);
        assert!(ended.is_none());
        assert_eq!(tracker.active_call_count(), 0);
    }

    #[test]
    fn start_call_returns_displaced_call() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();

        let displaced = tracker.start_call(freq, TalkgroupId::new(100), test_source());
        assert!(
            displaced.is_none(),
            "first call should not displace anything"
        );

        tracker.process_event(&make_voice_frame_event(freq));

        // Replace with new call on same frequency.
        let displaced = tracker.start_call(freq, TalkgroupId::new(200), test_source());
        let old_call = displaced.expect("should return displaced call");
        assert_eq!(old_call.talkgroup, TalkgroupId::new(100));
        assert_eq!(old_call.state, CallState::Ended);
        assert_eq!(old_call.end_reason, Some(EndReason::Displaced));
        assert_eq!(old_call.frame_count, 1);
        assert!(old_call.end_time.is_some());

        // New call should be in place.
        let call = tracker.get_call(&freq).unwrap();
        assert_eq!(call.talkgroup, TalkgroupId::new(200));
        assert_eq!(call.state, CallState::Pending);
        assert_eq!(call.frame_count, 0);
    }

    #[test]
    fn multiple_frequencies_tracked_independently() {
        let mut tracker = CallTracker::new();
        let freq_a = Frequency::from_hz(851_062_500);
        let freq_b = Frequency::from_hz(851_068_750);

        tracker.start_call(freq_a, TalkgroupId::new(100), test_source());
        tracker.start_call(freq_b, TalkgroupId::new(200), test_source());
        assert_eq!(tracker.active_call_count(), 2);

        // End one, the other persists.
        tracker.timeout_call(freq_a);
        assert_eq!(tracker.active_call_count(), 1);
        assert!(tracker.get_call(&freq_b).is_some());
    }

    #[test]
    fn non_terminator_nid_does_not_end_call() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        tracker.start_call(freq, test_talkgroup(), test_source());

        // LDU1 NID should not end the call.
        let event = make_nid_event(freq, DataUnit::VoiceLcFrameGroup);
        let ended = tracker.process_event(&event);
        assert!(ended.is_none());
        assert_eq!(tracker.active_call_count(), 1);
    }

    #[test]
    fn default_creates_empty_tracker() {
        let tracker = CallTracker::default();
        assert_eq!(tracker.active_call_count(), 0);
    }

    #[test]
    fn pending_call_has_no_end_time() {
        let mut tracker = CallTracker::new();
        tracker.start_call(test_frequency(), test_talkgroup(), test_source());

        let call = tracker.get_call(&test_frequency()).unwrap();
        assert!(call.end_time.is_none());
        assert!(call.duration().is_none());
    }

    #[test]
    fn ended_call_has_end_time_and_duration() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        tracker.start_call(freq, test_talkgroup(), test_source());

        let ended = tracker.timeout_call(freq).unwrap();
        assert!(ended.end_time.is_some());
        let duration = ended.duration().expect("ended call should have duration");
        // Duration should be positive (start and end are distinct instants).
        assert!(duration.as_nanos() > 0);
    }

    #[test]
    fn terminator_sets_end_time() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        tracker.start_call(freq, test_talkgroup(), test_source());
        tracker.process_event(&make_voice_frame_event(freq));

        let event = make_nid_event(freq, DataUnit::VoiceLcTerminator);
        let ended = tracker.process_event(&event).unwrap();

        assert!(ended.end_time.is_some());
        assert!(ended.duration().is_some());
    }

    #[test]
    fn audio_sequence_counts_only_claimed_frames() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        tracker.start_call(freq, test_talkgroup(), test_source());
        tracker.process_event(&make_voice_frame_event(freq));
        tracker.process_event(&make_voice_frame_event(freq));

        let (id, first) = tracker.next_audio_sequence(freq).unwrap();
        let (_, second) = tracker.next_audio_sequence(freq).unwrap();

        assert_eq!(id, tracker.get_call(&freq).unwrap().id);
        assert_eq!((first, second), (0, 1));
        assert_eq!(tracker.get_call(&freq).unwrap().frame_count, 2);
    }

    #[test]
    fn audio_sequence_for_untracked_frequency_is_none() {
        let mut tracker = CallTracker::new();
        assert!(tracker.next_audio_sequence(test_frequency()).is_none());
    }

    #[test]
    fn timeout_all_ends_every_call_in_start_order() {
        let mut tracker = CallTracker::new();
        let second_freq = Frequency::from_hz(851_068_750);
        tracker.start_call(second_freq, test_talkgroup(), test_source());
        tracker.start_call(test_frequency(), test_talkgroup(), test_source());

        let ended = tracker.timeout_all();

        let ids: Vec<u64> = ended.iter().map(|call| call.id.value()).collect();
        assert_eq!(ids, [1, 2]);
        assert!(
            ended
                .iter()
                .all(|call| call.end_reason == Some(EndReason::Timeout))
        );
        assert_eq!(tracker.active_call_count(), 0);
    }

    #[test]
    fn get_call_mut_edits_tracked_call() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        assert!(tracker.get_call_mut(&freq).is_none());
        tracker.start_call(freq, test_talkgroup(), SourceId::new(0));

        tracker.get_call_mut(&freq).unwrap().source = test_source();

        assert_eq!(tracker.get_call(&freq).unwrap().source, test_source());
    }

    #[test]
    fn calls_lists_every_tracked_call() {
        let mut tracker = CallTracker::new();
        assert_eq!(tracker.calls().count(), 0);
        tracker.start_call(test_frequency(), test_talkgroup(), test_source());
        tracker.start_call(
            Frequency::from_hz(851_068_750),
            TalkgroupId::new(200),
            test_source(),
        );

        let mut talkgroups: Vec<u16> = tracker.calls().map(|c| c.talkgroup.value()).collect();
        talkgroups.sort_unstable();
        assert_eq!(talkgroups, [100, 200]);
    }

    #[test]
    fn end_call_removes_with_given_reason() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        assert!(tracker.end_call(freq, EndReason::Displaced).is_none());
        tracker.start_call(freq, test_talkgroup(), test_source());

        let ended = tracker.end_call(freq, EndReason::Displaced).unwrap();

        assert_eq!(ended.end_reason, Some(EndReason::Displaced));
        assert_eq!(tracker.active_call_count(), 0);
    }
}
