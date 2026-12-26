//! What connections send and how long they last, for an admin's status
//! page. Counted in memory since the gateway started, and written nowhere:
//! it says how much each user listens, which only an admin may know.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use trunker_wire::{ConnectionStatus, UsageStatus};

use crate::lock;

/// What the network adds to a wire frame sent by itself, in bytes: the
/// WebSocket header (2, RFC 6455 §5.2), a TLS 1.3 record (5 + 1 + 16, RFC
/// 8446 §5.2), and the TCP (32, with timestamps) and IPv4 (20) headers. An
/// audio frame is smaller than this, so leaving it out would show less than
/// half of the traffic.
pub const MESSAGE_OVERHEAD_BYTES: u64 = 76;

/// Most users counted by name, so that the status fits in one frame.
const MAX_USERS: usize = 200;

/// Estimated bytes on the network of a wire frame of `length` bytes.
pub fn network_bytes(length: usize) -> u64 {
    length as u64 + MESSAGE_OVERHEAD_BYTES
}

/// A duration in whole milliseconds.
pub fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// What one connection, or all of one user's, came to.
#[derive(Debug, Clone, Copy, Default)]
struct Usage {
    connected: Duration,
    audio: Duration,
    sent_bytes: u64,
}

impl Usage {
    fn add(&mut self, other: Self) {
        self.connected += other.connected;
        self.audio += other.audio;
        self.sent_bytes += other.sent_bytes;
    }
}

/// Totals over connections.
#[derive(Debug, Clone, Default)]
pub struct Totals {
    /// Sent to clients, in network bytes.
    pub sent_bytes: u64,
    /// Connections dropped for not keeping up.
    pub too_slow: u32,
    users: BTreeMap<String, Usage>,
}

impl Totals {
    /// Count what `meter` has measured so far.
    pub fn add(&mut self, meter: &Meter) {
        let usage = meter.usage();
        self.sent_bytes += usage.sent_bytes;
        self.too_slow += u32::from(meter.too_slow.get());
        let Some(user) = &meter.user else { return };
        if let Some(total) = self.users.get_mut(user) {
            total.add(usage);
        } else if self.users.len() < MAX_USERS {
            self.users.insert(user.clone(), usage);
        }
    }

    /// The totals of each user.
    pub fn users(self) -> Vec<UsageStatus> {
        let status = |(user, usage): (String, Usage)| UsageStatus {
            user,
            connected_ms: millis(usage.connected),
            audio_ms: millis(usage.audio),
            sent_bytes: usage.sent_bytes,
        };
        self.users.into_iter().map(status).collect()
    }
}

/// Measures one client's connection, and adds itself to the totals of the
/// ended ones when dropped, however the connection ends.
pub struct Meter {
    /// The provider's subject for the user, once a token of theirs was
    /// accepted; `None` until then,
    /// and where there is no signing in. Never logged.
    pub user: Option<String>,
    /// Whether the client was dropped for not keeping up.
    pub too_slow: Cell<bool>,
    opened: Instant,
    /// Since when it is subscribed to audio, if it is.
    audio_since: Option<Instant>,
    /// Time subscribed to audio before `audio_since`.
    audio_before: Duration,
    sent_bytes: Cell<u64>,
    ended: Arc<Mutex<Totals>>,
}

impl Meter {
    /// Measure a connection that opens now, subscribed to all audio.
    pub fn new(ended: &Arc<Mutex<Totals>>) -> Self {
        let now = Instant::now();
        Self {
            user: None,
            too_slow: Cell::new(false),
            opened: now,
            audio_since: Some(now),
            audio_before: Duration::ZERO,
            sent_bytes: Cell::new(0),
            ended: Arc::clone(ended),
        }
    }

    /// A wire frame of `length` bytes was queued for the client.
    pub fn sent(&self, length: usize) {
        self.sent_bytes
            .set(self.sent_bytes.get() + network_bytes(length));
    }

    /// The client subscribed to some audio, or to none.
    pub fn set_audio(&mut self, on: bool) {
        self.audio_before = self.audio();
        self.audio_since = on.then(Instant::now);
    }

    /// The connection as an admin sees it; `id` tells it from others.
    pub fn status(&self, id: u64) -> ConnectionStatus {
        ConnectionStatus {
            id,
            user: self.user.clone(),
            connected_ms: millis(self.opened.elapsed()),
            audio: self.audio_since.is_some(),
            sent_bytes: self.sent_bytes.get(),
        }
    }

    fn audio(&self) -> Duration {
        self.audio_before
            + self
                .audio_since
                .map_or(Duration::ZERO, |since| since.elapsed())
    }

    fn usage(&self) -> Usage {
        Usage {
            connected: self.opened.elapsed(),
            audio: self.audio(),
            sent_bytes: self.sent_bytes.get(),
        }
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        lock(&self.ended).add(self);
    }
}

#[cfg(test)]
mod tests {
    use std::thread::sleep;

    use super::*;

    const MOMENT: Duration = Duration::from_millis(20);

    #[test]
    fn a_users_connections_add_up_when_they_end() {
        let ended = Arc::default();
        for length in [47, 1_000] {
            let mut meter = Meter::new(&ended);
            meter.user = Some("user-1".into());
            meter.sent(length);
        }
        let unknown = Meter::new(&ended);
        unknown.too_slow.set(true);
        unknown.sent(100);
        drop(unknown);
        let totals = lock(&ended).clone();
        assert_eq!(totals.sent_bytes, 1_147 + 3 * MESSAGE_OVERHEAD_BYTES);
        assert_eq!(totals.too_slow, 1);
        let users = totals.users();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].sent_bytes, 1_047 + 2 * MESSAGE_OVERHEAD_BYTES);
    }

    #[test]
    fn only_time_with_audio_counts_as_audio() {
        let ended = Arc::default();
        let mut meter = Meter::new(&ended);
        assert!(meter.status(1).audio);
        sleep(MOMENT);
        meter.set_audio(false);
        let audio = meter.audio();
        assert!(audio >= MOMENT);
        sleep(MOMENT);
        assert_eq!(meter.audio(), audio);
        assert!(!meter.status(1).audio);
        meter.set_audio(true);
        sleep(MOMENT);
        assert!(meter.audio() >= audio + MOMENT);
        assert!(meter.opened.elapsed() >= meter.audio() + MOMENT);
    }

    #[test]
    fn users_past_the_limit_count_only_in_the_whole() {
        let ended = Arc::default();
        for user in 0..=MAX_USERS {
            let mut meter = Meter::new(&ended);
            meter.user = Some(format!("user-{user}"));
            meter.sent(0);
        }
        let totals = lock(&ended).clone();
        assert_eq!(
            totals.sent_bytes,
            (MAX_USERS as u64 + 1) * MESSAGE_OVERHEAD_BYTES
        );
        assert_eq!(totals.users().len(), MAX_USERS);
    }
}
