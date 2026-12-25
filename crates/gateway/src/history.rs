//! How many clients were connected and how much was sent, minute by
//! minute over the last day, for an admin's graphs. Counts only, with no
//! users, in memory and lost with the gateway.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use trunker_wire::GatewayHistory;

use crate::usage::millis;

/// Time between samples.
pub const STEP: Duration = Duration::from_secs(60);

/// Samples kept: a day. As JSON they take about 25 kB, well within a frame.
const MAX_SAMPLES: usize = 24 * 60;

/// What a gateway counts at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Signed-in clients.
    pub connections: u32,
    /// Of those, the ones subscribed to audio.
    pub audio: u32,
    /// Sent to clients since the start, in network bytes.
    pub sent_bytes: u64,
}

/// The samples of the last day.
#[derive(Default)]
pub struct History {
    /// Counts, with what was sent since the sample before.
    samples: VecDeque<Counts>,
    /// Sent since the start, at the last sample.
    sent_before: u64,
    sampled: Option<Instant>,
}

impl History {
    /// Take a sample; call it every [`STEP`].
    pub fn sample(&mut self, counts: Counts) {
        if self.samples.len() == MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(Counts {
            sent_bytes: counts.sent_bytes.saturating_sub(self.sent_before),
            ..counts
        });
        self.sent_before = counts.sent_bytes;
        self.sampled = Some(Instant::now());
    }

    /// The samples, as an admin gets them.
    pub fn message(&self) -> GatewayHistory {
        let samples = self.samples.iter();
        GatewayHistory {
            step_ms: millis(STEP),
            age_ms: self.sampled.map_or(0, |sampled| millis(sampled.elapsed())),
            connections: samples.clone().map(|sample| sample.connections).collect(),
            audio: samples.clone().map(|sample| sample.audio).collect(),
            sent_bytes: samples.map(|sample| sample.sent_bytes).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use trunker_wire::{Event, MAX_FRAME_LENGTH};

    use super::*;

    fn counts(connections: u32, sent_bytes: u64) -> Counts {
        Counts {
            connections,
            audio: 1,
            sent_bytes,
        }
    }

    #[test]
    fn a_sample_holds_what_was_sent_since_the_one_before() {
        let mut history = History::default();
        assert!(history.message().connections.is_empty());
        for sample in [counts(1, 500), counts(3, 500), counts(2, 1_700)] {
            history.sample(sample);
        }
        let message = history.message();
        assert_eq!(message.connections, [1, 3, 2]);
        assert_eq!(message.audio, [1, 1, 1]);
        assert_eq!(message.sent_bytes, [500, 0, 1_200]);
    }

    #[test]
    fn a_day_is_kept_and_fits_in_a_frame() {
        let mut history = History::default();
        // A minute of every channel to every client the gateway takes.
        const BUSIEST: u64 = 64 * 23 * 50 * 60 * 123;
        for minute in 0..=MAX_SAMPLES as u64 {
            history.sample(counts(64, 1_000 + (minute + 1) * BUSIEST));
        }
        let message = history.message();
        assert_eq!(message.sent_bytes.len(), MAX_SAMPLES);
        assert_eq!(message.sent_bytes[0], BUSIEST, "the first is gone");
        let json = serde_json::to_vec(&Event::GatewayHistory(message)).unwrap();
        assert!(json.len() < MAX_FRAME_LENGTH as usize / 2, "{}", json.len());
    }
}
