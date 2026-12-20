//! The receiver log (design §3.6): typed state transitions, rate limited.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use trunker_wire::{LogEntry, LogKind};

/// Repeats of a kind on a channel within this long are summed into the
/// next entry, in stream milliseconds.
const REPEAT_WINDOW_MS: u64 = 10_000;

/// Rate limits [`LogEntry`]s per kind and channel.
#[derive(Debug, Default)]
pub(crate) struct ReceiverLog {
    /// Per (kind, frequency): the stream time of the last entry made, and
    /// the occurrences since that were not.
    last: BTreeMap<(LogKind, Option<u64>), (u64, u32)>,
}

impl ReceiverLog {
    /// An entry for `entry`, if one is due: `None` within
    /// [`REPEAT_WINDOW_MS`] of the last of its kind and channel, which
    /// is counted into the next one instead. `count` is how many times it
    /// happened (1 if `None`).
    pub(crate) fn note(&mut self, mut entry: LogEntry) -> Option<LogEntry> {
        let key = (entry.kind, entry.frequency_hz);
        let happened = entry.count.unwrap_or(1);
        let mut total = happened;
        if let Some((last_ms, suppressed)) = self.last.get_mut(&key) {
            if entry.stream_ms < *last_ms + REPEAT_WINDOW_MS {
                *suppressed = suppressed.saturating_add(happened);
                return None;
            }
            total = total.saturating_add(*suppressed);
        }
        self.last.insert(key, (entry.stream_ms, 0));
        entry.count = (total > 1).then_some(total);
        Some(entry)
    }
}

/// A log entry of `kind` at stream time `stream_ms`, stamped with the
/// wall clock.
pub(crate) fn entry(kind: LogKind, stream_ms: u64) -> LogEntry {
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    LogEntry {
        timestamp_ms,
        stream_ms,
        kind,
        frequency_hz: None,
        talkgroup: None,
        algorithm_id: None,
        count: None,
        ppm: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset(stream_ms: u64, frequency_hz: u64) -> LogEntry {
        LogEntry {
            frequency_hz: Some(frequency_hz),
            ..entry(LogKind::CcSyncReset, stream_ms)
        }
    }

    #[test]
    fn repeats_within_ten_seconds_are_summed_into_the_next_entry() {
        let mut log = ReceiverLog::default();
        assert!(log.note(reset(0, 1)).is_some());
        assert!(log.note(reset(3_000, 1)).is_none());
        assert!(log.note(reset(6_000, 1)).is_none());
        assert!(log.note(reset(6_000, 2)).is_some(), "another channel");
        let next = log.note(reset(12_000, 1)).unwrap();
        assert_eq!(next.count, Some(3));
        let lone = log.note(reset(30_000, 1)).unwrap();
        assert_eq!(lone.count, None);
    }
}
