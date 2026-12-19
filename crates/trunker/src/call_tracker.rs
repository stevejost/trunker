//! Storage for the open voice calls, one per voice channel.
//!
//! [`CallTracker`] holds each channel's current [`Call`] and hands out call
//! identifiers. It makes no lifecycle decisions: the
//! [`CallStream`](crate::call_stream::CallStream) owns every transition
//! (start, announce, displace, end) and is the only source of call events.

use std::collections::HashMap;

use crate::p25::service_options::ServiceOptions;
use crate::p25::types::{Frequency, SourceId, TalkgroupId};

/// Lifecycle state of an open voice call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallState {
    /// Grant received, awaiting first voice frame.
    Pending,
    /// Voice frames are arriving; the call has been announced.
    Active,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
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
    /// Source named by the initial grant for this call, if any.
    ///
    /// Kept when link control corrects `source`, so repeats of that grant
    /// are still recognised as refreshes.
    pub granted_source: Option<SourceId>,
    /// Service options from the latest grant for this call that carried
    /// them (TIA-102.AABC-E §2.3.24); `None` when no grant did.
    pub service_options: Option<ServiceOptions>,
    /// Service options from the latest group voice link control on the
    /// call's channel (TIA-102.AABF-D §7.3.1); `None` until one arrives.
    pub link_control_options: Option<ServiceOptions>,
    /// Whether the call is labelled encrypted, as last announced (#161).
    pub encrypted: bool,
    /// Whether the call is labelled an emergency, as last announced.
    pub emergency: bool,
    /// Number of decoded voice frames in this call.
    pub frame_count: u32,
    /// Number of voice frames that carried decoded audio.
    ///
    /// Can trail `frame_count` when frames arrive before carrier
    /// acquisition or audio decoding is disabled.
    pub audio_frame_count: u32,
    /// Current lifecycle state.
    pub state: CallState,
}

/// The open call on each voice channel.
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

    /// Start a pending call on a channel with a new identifier.
    ///
    /// Returns the call it replaced, if the channel had one.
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
            service_options: None,
            link_control_options: None,
            encrypted: false,
            emergency: false,
            frame_count: 0,
            audio_frame_count: 0,
            state: CallState::Pending,
        };
        self.calls.insert(frequency, call)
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

    /// Stop tracking the call on a channel and return it.
    pub fn remove_call(&mut self, frequency: Frequency) -> Option<Call> {
        self.calls.remove(&frequency)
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

    fn test_frequency() -> Frequency {
        Frequency::from_hz(851_062_500)
    }

    fn test_talkgroup() -> TalkgroupId {
        TalkgroupId::new(100)
    }

    fn test_source() -> SourceId {
        SourceId::new(12345)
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
    fn default_creates_empty_tracker() {
        let tracker = CallTracker::default();
        assert_eq!(tracker.active_call_count(), 0);
    }

    #[test]
    fn start_call_creates_pending_call() {
        let mut tracker = CallTracker::new();
        let replaced = tracker.start_call(test_frequency(), test_talkgroup(), test_source());

        assert!(replaced.is_none());
        assert_eq!(tracker.active_call_count(), 1);
        let call = tracker.get_call(&test_frequency()).unwrap();
        assert_eq!(call.state, CallState::Pending);
        assert_eq!(call.frame_count, 0);
        assert_eq!(call.talkgroup, test_talkgroup());
        assert_eq!(call.source, test_source());
        assert!(!call.source_confirmed, "grant sources start unconfirmed");
        assert_eq!(call.granted_source, None, "set by the caller");
    }

    #[test]
    fn start_call_returns_replaced_call() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        tracker.start_call(freq, TalkgroupId::new(100), test_source());
        tracker.count_frame(freq);

        let old = tracker
            .start_call(freq, TalkgroupId::new(200), test_source())
            .expect("should return the replaced call");

        assert_eq!(old.talkgroup, TalkgroupId::new(100));
        assert_eq!(old.frame_count, 1);
        let call = tracker.get_call(&freq).unwrap();
        assert_eq!(call.talkgroup, TalkgroupId::new(200));
        assert_eq!(call.frame_count, 0);
        assert_eq!(tracker.active_call_count(), 1);
    }

    #[test]
    fn multiple_frequencies_tracked_independently() {
        let mut tracker = CallTracker::new();
        let freq_a = Frequency::from_hz(851_062_500);
        let freq_b = Frequency::from_hz(851_068_750);

        tracker.start_call(freq_a, TalkgroupId::new(100), test_source());
        tracker.start_call(freq_b, TalkgroupId::new(200), test_source());
        assert_eq!(tracker.active_call_count(), 2);

        tracker.remove_call(freq_a);
        assert_eq!(tracker.active_call_count(), 1);
        assert!(tracker.get_call(&freq_b).is_some());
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
    fn audio_sequence_counts_only_claimed_frames() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        tracker.start_call(freq, test_talkgroup(), test_source());
        tracker.count_frame(freq);
        tracker.count_frame(freq);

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
    fn remove_call_returns_the_call() {
        let mut tracker = CallTracker::new();
        let freq = test_frequency();
        assert!(tracker.remove_call(freq).is_none(), "nothing to remove");
        tracker.start_call(freq, test_talkgroup(), test_source());

        let removed = tracker.remove_call(freq).unwrap();

        assert_eq!(removed.talkgroup, test_talkgroup());
        assert_eq!(tracker.active_call_count(), 0);
        assert!(tracker.get_call(&freq).is_none());
    }
}
