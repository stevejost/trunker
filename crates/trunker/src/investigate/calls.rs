//! The calls of the investigate window, as the call stream announced
//! them, with the audio the web page received for each; and the book of
//! saves that enforces the save limits.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use crate::call_stream::CallEvent;
use crate::call_tracker::CallId;
use crate::p25::types::{Frequency, TalkgroupId};

use super::{SaveLimits, SaveRefusal};

/// One call of the window.
#[derive(Debug, Clone, PartialEq)]
pub struct CallRecord {
    /// The call's talkgroup.
    pub talkgroup: TalkgroupId,
    /// The voice channel the call is on.
    pub frequency: Frequency,
    /// Wideband sample index at which the call started.
    pub start_sample: u64,
    /// Wideband sample index at which it ended; `None` while it runs.
    pub end_sample: Option<u64>,
    /// Whether the call is labelled encrypted. Encrypted calls are never
    /// saved.
    pub encrypted: bool,
    /// The 8 kHz 16-bit PCM the web page received for the call, in order.
    pub heard: Vec<i16>,
    /// Whether `heard` was freed out of the window: audio arriving later
    /// is not kept, so a save's count of audio taken stays aligned.
    heard_freed: bool,
}

impl CallRecord {
    /// Whether the call ran at any time at or after wideband sample
    /// `sample`.
    pub fn reaches(&self, sample: u64) -> bool {
        self.end_sample.is_none_or(|end| end >= sample)
    }
}

/// The calls of the window by engine call id.
#[derive(Debug, Default)]
pub struct CallDirectory {
    calls: BTreeMap<CallId, CallRecord>,
}

impl CallDirectory {
    /// Apply a call stream event seen at wideband sample `now`. Audio
    /// events carry the engine's raw audio and are ignored: the page's
    /// audio arrives through [`note_heard`](Self::note_heard).
    pub fn note_call(&mut self, event: &CallEvent, now: u64) {
        match event {
            CallEvent::Started(start) => {
                self.calls.insert(
                    start.id,
                    CallRecord {
                        talkgroup: start.talkgroup,
                        frequency: start.frequency,
                        start_sample: now,
                        end_sample: None,
                        encrypted: start.encrypted,
                        heard: Vec::new(),
                        heard_freed: false,
                    },
                );
            }
            CallEvent::Updated(update) => {
                if let Some(call) = self.calls.get_mut(&update.id)
                    && update.encrypted == Some(true)
                {
                    call.encrypted = true;
                    call.heard = Vec::new();
                }
            }
            CallEvent::Ended(end) => {
                if let Some(call) = self.calls.get_mut(&end.id) {
                    call.end_sample = Some(now);
                    call.encrypted |= end.encrypted;
                }
            }
            CallEvent::Audio(_) => {}
        }
    }

    /// Append PCM the web page received for call `call_id`. Encrypted
    /// and unknown calls keep none, nor calls whose audio was freed.
    pub fn note_heard(&mut self, call_id: CallId, pcm: &[i16]) {
        if let Some(call) = self.calls.get_mut(&call_id)
            && !call.encrypted
            && !call.heard_freed
        {
            call.heard.extend_from_slice(pcm);
        }
    }

    /// The call with id `call_id`.
    pub fn get(&self, call_id: CallId) -> Option<&CallRecord> {
        self.calls.get(&call_id)
    }

    /// The calls of `talkgroup` that ran at or after wideband sample
    /// `since`, by id.
    pub fn calls_of(&self, talkgroup: TalkgroupId, since: u64) -> Vec<(CallId, &CallRecord)> {
        self.calls
            .iter()
            .filter(|(_, call)| call.talkgroup == talkgroup && call.reaches(since))
            .map(|(&id, call)| (id, call))
            .collect()
    }

    /// Every encrypted call of any talkgroup, by channel: its start and
    /// end wideband samples, the end [`u64::MAX`] while it runs.
    pub fn encrypted_spans(&self) -> BTreeMap<Frequency, Vec<(u64, u64)>> {
        let mut spans: BTreeMap<Frequency, Vec<(u64, u64)>> = BTreeMap::new();
        for call in self.calls.values().filter(|call| call.encrypted) {
            spans
                .entry(call.frequency)
                .or_default()
                .push((call.start_sample, call.end_sample.unwrap_or(u64::MAX)));
        }
        spans
    }

    /// Forget calls that ended before wideband sample `before`.
    pub fn prune(&mut self, before: u64) {
        self.calls.retain(|_, call| call.reaches(before));
    }

    /// Free the heard PCM of calls that ended before wideband sample
    /// `before`; they keep no audio that arrives later. Their records stay
    /// until [`prune`](Self::prune).
    pub fn drop_heard(&mut self, before: u64) {
        for call in self.calls.values_mut() {
            if !call.reaches(before) && !call.heard_freed {
                call.heard = Vec::new();
                call.heard_freed = true;
            }
        }
    }

    /// Bytes of heard PCM held.
    pub fn heard_bytes(&self) -> usize {
        self.calls
            .values()
            .map(|call| call.heard.capacity() * std::mem::size_of::<i16>())
            .sum()
    }
}

/// How long the hourly save limit looks back.
const HOUR: Duration = Duration::from_secs(3600);

/// The saves in progress and the recent requests, against the limits.
#[derive(Debug)]
pub struct SaveBook {
    limits: SaveLimits,
    /// Talkgroups with a save in progress.
    in_progress: BTreeSet<TalkgroupId>,
    /// When each save of the last hour was accepted, oldest first.
    accepted: VecDeque<Instant>,
}

impl SaveBook {
    /// A book with no saves, enforcing `limits`.
    pub fn new(limits: SaveLimits) -> Self {
        Self {
            limits,
            in_progress: BTreeSet::new(),
            accepted: VecDeque::new(),
        }
    }

    /// Admit a save of `talkgroup` requested at `now`, or say which limit
    /// refuses it.
    pub fn admit(&mut self, talkgroup: TalkgroupId, now: Instant) -> Result<(), SaveRefusal> {
        while self
            .accepted
            .front()
            .is_some_and(|&at| now.duration_since(at) >= HOUR)
        {
            self.accepted.pop_front();
        }
        if self.in_progress.contains(&talkgroup) {
            return Err(SaveRefusal::AlreadySaving(talkgroup));
        }
        if self.in_progress.len() >= self.limits.max_in_progress {
            return Err(SaveRefusal::TooManySaves(self.limits.max_in_progress));
        }
        if self.accepted.len() >= self.limits.max_per_hour {
            return Err(SaveRefusal::HourlyLimit(self.limits.max_per_hour));
        }
        self.in_progress.insert(talkgroup);
        self.accepted.push_back(now);
        Ok(())
    }

    /// Record that the save of `talkgroup` has finished.
    pub fn finish(&mut self, talkgroup: TalkgroupId) {
        self.in_progress.remove(&talkgroup);
    }

    /// Whether no save is in progress (or accepted and not yet started).
    pub fn is_idle(&self) -> bool {
        self.in_progress.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::call_stream::{CallEnd, CallStart, CallUpdate};
    use crate::call_tracker::{CallId, EndReason};

    fn start(id: u64, talkgroup: u16) -> CallEvent {
        CallEvent::Started(CallStart {
            id: CallId::new(id),
            talkgroup: TalkgroupId::new(talkgroup),
            source: None,
            frequency: Frequency::from_hz(851_012_500),
            timestamp: SystemTime::UNIX_EPOCH,
            encrypted: false,
            emergency: false,
            priority: None,
            patched_talkgroups: Vec::new(),
        })
    }

    fn end(id: u64) -> CallEvent {
        CallEvent::Ended(CallEnd {
            id: CallId::new(id),
            reason: EndReason::SimpleTerminator,
            frame_count: 0,
            timestamp: SystemTime::UNIX_EPOCH,
            encrypted: false,
        })
    }

    #[test]
    fn calls_are_tracked_from_start_to_end_and_pruned() {
        let mut directory = CallDirectory::default();
        directory.note_call(&start(1, 4101), 100);
        directory.note_heard(CallId::new(1), &[1, 2, 3]);
        directory.note_call(&end(1), 500);
        let call = directory.get(CallId::new(1)).unwrap();
        assert_eq!((call.start_sample, call.end_sample), (100, Some(500)));
        assert_eq!(call.heard, vec![1, 2, 3]);
        assert_eq!(directory.calls_of(TalkgroupId::new(4101), 400).len(), 1);
        assert!(directory.calls_of(TalkgroupId::new(4101), 501).is_empty());
        directory.prune(501);
        assert!(directory.get(CallId::new(1)).is_none());
    }

    #[test]
    fn heard_audio_is_freed_once_the_call_ended_before_the_horizon() {
        let mut directory = CallDirectory::default();
        directory.note_call(&start(1, 4101), 100);
        directory.note_call(&start(2, 4101), 200);
        directory.note_heard(CallId::new(1), &[1; 800]);
        directory.note_heard(CallId::new(2), &[2; 800]);
        directory.note_call(&end(1), 500);
        directory.drop_heard(500);
        assert_eq!(directory.heard_bytes(), 2 * 1600);
        directory.drop_heard(501);
        // The ended call's audio is freed, its record kept; the running
        // call keeps its audio.
        assert!(directory.get(CallId::new(1)).unwrap().heard.is_empty());
        assert_eq!(directory.get(CallId::new(2)).unwrap().heard.len(), 800);
        assert_eq!(directory.heard_bytes(), 1600);
        // Audio arriving after the free is not kept: a save's count of
        // audio taken would no longer match.
        directory.note_heard(CallId::new(1), &[1; 800]);
        assert!(directory.get(CallId::new(1)).unwrap().heard.is_empty());
    }

    #[test]
    fn an_encrypted_call_keeps_no_audio() {
        let mut directory = CallDirectory::default();
        directory.note_call(&start(1, 4101), 100);
        directory.note_heard(CallId::new(1), &[1, 2, 3]);
        let mut update = CallUpdate::new(CallId::new(1));
        update.encrypted = Some(true);
        directory.note_call(&CallEvent::Updated(update), 200);
        directory.note_heard(CallId::new(1), &[4]);
        let call = directory.get(CallId::new(1)).unwrap();
        assert!(call.encrypted);
        assert!(call.heard.is_empty());
    }

    #[test]
    fn the_book_enforces_every_limit() {
        let limits = SaveLimits {
            max_in_progress: 2,
            max_per_hour: 3,
            ..SaveLimits::default()
        };
        let mut book = SaveBook::new(limits);
        let now = Instant::now();
        let tg = TalkgroupId::new;
        assert_eq!(book.admit(tg(1), now), Ok(()));
        assert_eq!(
            book.admit(tg(1), now),
            Err(SaveRefusal::AlreadySaving(tg(1)))
        );
        assert_eq!(book.admit(tg(2), now), Ok(()));
        assert_eq!(book.admit(tg(3), now), Err(SaveRefusal::TooManySaves(2)));
        book.finish(tg(1));
        assert_eq!(book.admit(tg(3), now), Ok(()));
        book.finish(tg(2));
        assert_eq!(book.admit(tg(4), now), Err(SaveRefusal::HourlyLimit(3)));
        // An hour later the old requests no longer count.
        assert_eq!(book.admit(tg(4), now + HOUR), Ok(()));
    }
}
