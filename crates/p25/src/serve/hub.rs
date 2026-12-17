//! Client registry for `p25 trunk --serve`.
//!
//! The [`Hub`] owns every connected client's outgoing queue and the set of
//! calls in progress. The decode thread pushes pre-encoded frames into it;
//! per-client writer threads drain the queues onto the sockets. Nothing in
//! here blocks the decode thread: a client whose queue is full is dropped.

use std::collections::BTreeMap;
use std::io::Write;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use trunker_wire::{CallId, Command, Frame, FrameKind, read_frame};

use crate::lock;
use crate::mixer::MAX_QUEUE_FRAMES;

/// A complete wire frame (length prefix, kind and payload), encoded once and
/// shared by every client it is sent to.
pub type SharedFrame = Arc<[u8]>;

/// Concurrent calls a client queue is sized for.
///
/// Exceeds the default `--max-voices` of 10, so a client subscribed to
/// everything can fall 300 ms behind on a busy system before it is dropped.
/// (300 ms is the client jitter buffer's maximum depth, [`MAX_QUEUE_FRAMES`].)
const QUEUE_CALL_HEADROOM: usize = 16;

/// Frames a client's outgoing queue holds before the client is dropped.
pub const CLIENT_QUEUE_FRAMES: usize = MAX_QUEUE_FRAMES * QUEUE_CALL_HEADROOM;

/// Longest a single socket write may block before the client is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Which calls' audio a client receives. Events are never filtered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioFilter {
    /// Audio for every call (the default for new connections).
    All,
    /// Audio only for these `(system, talkgroup)` targets.
    Targets(Vec<trunker_wire::Target>),
}

impl AudioFilter {
    /// Whether audio for `talkgroup` on `system` passes this filter.
    pub fn wants(&self, system: &str, talkgroup: u32) -> bool {
        match self {
            Self::All => true,
            Self::Targets(targets) => targets
                .iter()
                .any(|target| target.system == system && target.talkgroup == talkgroup),
        }
    }
}

impl From<Command> for AudioFilter {
    fn from(command: Command) -> Self {
        match command {
            Command::Subscribe { targets } => Self::Targets(targets),
            Command::SubscribeAll => Self::All,
        }
    }
}

/// One connected client as seen by the hub.
pub struct Client {
    /// Peer address, for logging.
    peer: String,
    /// Outgoing frame queue, drained by the writer thread.
    sender: Sender<SharedFrame>,
    /// Audio subscription, updated by the reader thread.
    filter: Arc<Mutex<AudioFilter>>,
    /// Socket, shut down when the client is dropped for misbehaving.
    socket: Option<TcpStream>,
    /// Writer thread, joined on server shutdown so queued frames flush.
    writer: Option<JoinHandle<()>>,
}

impl Client {
    /// Tear the client down after a failed send.
    fn disconnect(&self, error: &TrySendError<SharedFrame>) {
        match error {
            TrySendError::Full(_) => tracing::warn!(
                peer = %self.peer,
                queue_frames = CLIENT_QUEUE_FRAMES,
                "client too slow, outgoing queue full; disconnecting"
            ),
            TrySendError::Disconnected(_) => {
                tracing::info!(peer = %self.peer, "client disconnected");
            }
        }
        if let Some(socket) = &self.socket {
            // Already-closed sockets are fine: we only want both threads gone.
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

/// Connected clients and the calls currently in progress.
#[derive(Default)]
pub struct Hub {
    clients: Vec<Client>,
    /// Call id to its encoded `call_start` frame, replayed to late joiners.
    open_calls: BTreeMap<CallId, SharedFrame>,
}

impl Hub {
    /// Register a client: queue the hello and in-progress calls, then add it.
    ///
    /// Runs under the hub lock, so the client sees every later event exactly
    /// once and never an event for a call before that call's start.
    pub fn add_client(&mut self, client: Client, hello: &SharedFrame) {
        let greeting = std::iter::once(hello).chain(self.open_calls.values());
        for frame in greeting {
            if let Err(error) = client.sender.try_send(Arc::clone(frame)) {
                client.disconnect(&error);
                return;
            }
        }
        tracing::info!(peer = %client.peer, open_calls = self.open_calls.len(), "client connected");
        self.clients.push(client);
    }

    /// Record a started call and send its start event to every client.
    pub fn call_started(&mut self, call_id: CallId, frame: SharedFrame) {
        self.open_calls.insert(call_id, Arc::clone(&frame));
        self.broadcast(&frame);
    }

    /// Send an open call's update event to every client, and replay
    /// `start` (the call's start event with the update applied) to clients
    /// that join later. Updates for calls that are not open are dropped.
    pub fn call_updated(&mut self, call_id: CallId, start: SharedFrame, frame: SharedFrame) {
        let Some(replay) = self.open_calls.get_mut(&call_id) else {
            return;
        };
        *replay = start;
        self.broadcast(&frame);
    }

    /// Forget an ended call and send its end event to every client.
    pub fn call_ended(&mut self, call_id: CallId, frame: SharedFrame) {
        self.open_calls.remove(&call_id);
        self.broadcast(&frame);
    }

    /// Send an audio frame to clients subscribed to `(system, talkgroup)`.
    pub fn send_audio(&mut self, system: &str, talkgroup: u32, frame: &SharedFrame) {
        self.clients.retain(|client| {
            if !lock(&client.filter).wants(system, talkgroup) {
                return true;
            }
            try_send(client, frame)
        });
    }

    /// Close every client queue and return the writer threads to join.
    ///
    /// Writers flush what is already queued before exiting.
    pub fn close(&mut self) -> Vec<JoinHandle<()>> {
        self.open_calls.clear();
        self.clients
            .drain(..)
            .filter_map(|mut client| client.writer.take())
            .collect()
    }

    /// Every connected client's current audio filter.
    #[cfg(test)]
    pub fn filters(&self) -> Vec<AudioFilter> {
        self.clients
            .iter()
            .map(|client| lock(&client.filter).clone())
            .collect()
    }

    /// Number of connected clients.
    #[cfg(test)]
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// Send a frame to every client, dropping any that cannot take it.
    fn broadcast(&mut self, frame: &SharedFrame) {
        self.clients.retain(|client| try_send(client, frame));
    }
}

/// Queue a frame for one client; on failure disconnect it and return false.
fn try_send(client: &Client, frame: &SharedFrame) -> bool {
    match client.sender.try_send(Arc::clone(frame)) {
        Ok(()) => true,
        Err(error) => {
            client.disconnect(&error);
            false
        }
    }
}

/// Accept connections forever, registering each with the hub.
pub fn accept_loop(listener: TcpListener, hub: Arc<Mutex<Hub>>, hello: SharedFrame) {
    for stream in listener.incoming() {
        let result = stream.and_then(|stream| connect_client(stream, &hub, &hello));
        if let Err(error) = result {
            tracing::warn!(%error, "failed to accept wire client");
        }
    }
}

/// Spawn a client's reader and writer threads and register it.
fn connect_client(stream: TcpStream, hub: &Mutex<Hub>, hello: &SharedFrame) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let peer = stream.peer_addr()?;
    let (sender, receiver) = bounded(CLIENT_QUEUE_FRAMES);
    let filter = Arc::new(Mutex::new(AudioFilter::All));

    let reader_stream = stream.try_clone()?;
    let reader_filter = Arc::clone(&filter);
    thread::Builder::new()
        .name(format!("wire-read-{peer}"))
        .spawn(move || read_loop(reader_stream, &reader_filter, peer))?;

    let writer_stream = stream.try_clone()?;
    let writer = thread::Builder::new()
        .name(format!("wire-write-{peer}"))
        .spawn(move || write_loop(writer_stream, &receiver))?;

    let client = Client {
        peer: peer.to_string(),
        sender,
        filter,
        socket: Some(stream),
        writer: Some(writer),
    };
    lock(hub).add_client(client, hello);
    Ok(())
}

/// Write queued frames to the socket until the queue closes or a write fails.
fn write_loop(mut stream: TcpStream, frames: &Receiver<SharedFrame>) {
    for frame in frames {
        if let Err(error) = stream.write_all(&frame) {
            tracing::debug!(%error, "wire client write failed");
            break;
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

/// Apply the client's commands to its audio filter until it disconnects.
fn read_loop(mut stream: TcpStream, filter: &Mutex<AudioFilter>, peer: SocketAddr) {
    loop {
        match read_frame(&mut stream) {
            Ok(frame) if apply_frame(&frame, filter, peer) => {}
            Ok(_) => break,
            Err(error) => {
                tracing::debug!(%peer, %error, "wire client read ended");
                break;
            }
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

/// Apply one client frame to its filter; returns false to disconnect.
///
/// Non-command frames are a protocol violation. A command frame whose JSON
/// does not parse is ignored and the previous filter is kept.
fn apply_frame(frame: &Frame, filter: &Mutex<AudioFilter>, peer: SocketAddr) -> bool {
    if frame.kind != FrameKind::Command {
        tracing::warn!(%peer, kind = ?frame.kind, "client sent a non-command frame; disconnecting");
        return false;
    }
    match frame.json::<Command>(FrameKind::Command) {
        Ok(command) => {
            tracing::info!(%peer, ?command, "client changed audio subscription");
            *lock(filter) = AudioFilter::from(command);
        }
        Err(error) => {
            tracing::warn!(%peer, %error, "ignoring malformed command; subscription unchanged");
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use trunker_wire::Target;

    fn frame(byte: u8) -> SharedFrame {
        Arc::from(vec![byte])
    }

    /// A client with no socket or threads; the test holds its receiver.
    fn test_client(
        filter: AudioFilter,
    ) -> (Client, Receiver<SharedFrame>, Arc<Mutex<AudioFilter>>) {
        let (sender, receiver) = bounded(CLIENT_QUEUE_FRAMES);
        let filter = Arc::new(Mutex::new(filter));
        let client = Client {
            peer: "test".into(),
            sender,
            filter: Arc::clone(&filter),
            socket: None,
            writer: None,
        };
        (client, receiver, filter)
    }

    fn target(system: &str, talkgroup: u32) -> Target {
        Target {
            system: system.into(),
            talkgroup,
        }
    }

    fn received(receiver: &Receiver<SharedFrame>) -> Vec<u8> {
        receiver.try_iter().map(|frame| frame[0]).collect()
    }

    #[test]
    fn audio_filter_subscribe_all_default() {
        // New connections start with `All` (see `connect_client`).
        assert!(AudioFilter::All.wants("srrcs", 1234));
        assert!(AudioFilter::All.wants("other", 0));
    }

    #[test]
    fn audio_filter_subscribe_targets() {
        let filter = AudioFilter::Targets(vec![target("srrcs", 100), target("srrcs", 200)]);
        assert!(filter.wants("srrcs", 100));
        assert!(filter.wants("srrcs", 200));
        assert!(!filter.wants("srrcs", 300));
    }

    #[test]
    fn subscribe_empty_means_no_audio() {
        let filter = AudioFilter::from(Command::Subscribe { targets: vec![] });
        assert!(!filter.wants("srrcs", 100));
    }

    #[test]
    fn subscribe_all_command_maps_to_all() {
        assert_eq!(AudioFilter::from(Command::SubscribeAll), AudioFilter::All);
    }

    #[test]
    fn system_name_mismatch_filtered() {
        let filter = AudioFilter::Targets(vec![target("srrcs", 100)]);
        assert!(!filter.wants("other", 100));
    }

    #[test]
    fn subscribe_replaces_prior() {
        let mut hub = Hub::default();
        let (client, receiver, filter) = test_client(AudioFilter::All);
        hub.add_client(client, &frame(1));
        *lock(&filter) = AudioFilter::from(Command::Subscribe {
            targets: vec![target("srrcs", 100)],
        });
        *lock(&filter) = AudioFilter::from(Command::Subscribe {
            targets: vec![target("srrcs", 200)],
        });

        hub.send_audio("srrcs", 100, &frame(3));
        hub.send_audio("srrcs", 200, &frame(4));
        assert_eq!(received(&receiver), [1, 4]);
    }

    #[test]
    fn events_ignore_subscription() {
        let mut hub = Hub::default();
        let (client, receiver, _) = test_client(AudioFilter::Targets(vec![]));
        hub.add_client(client, &frame(1));

        hub.call_started(CallId(7), frame(2));
        hub.send_audio("srrcs", 100, &frame(3));
        hub.call_ended(CallId(7), frame(4));
        assert_eq!(received(&receiver), [1, 2, 4]);
    }

    #[test]
    fn audio_only_to_matching_clients() {
        let mut hub = Hub::default();
        let (wanted, wanted_rx, _) = test_client(AudioFilter::Targets(vec![target("srrcs", 100)]));
        let (other, other_rx, _) = test_client(AudioFilter::Targets(vec![target("srrcs", 200)]));
        hub.add_client(wanted, &frame(1));
        hub.add_client(other, &frame(1));

        hub.send_audio("srrcs", 100, &frame(3));
        assert_eq!(received(&wanted_rx), [1, 3]);
        assert_eq!(received(&other_rx), [1]);
    }

    #[test]
    fn update_replaces_replayed_start() {
        let mut hub = Hub::default();
        let (client, receiver, _) = test_client(AudioFilter::All);
        hub.add_client(client, &frame(1));
        hub.call_started(CallId(1), frame(10));
        hub.call_updated(CallId(1), frame(12), frame(13));
        hub.call_updated(CallId(9), frame(92), frame(93)); // not open: dropped
        assert_eq!(received(&receiver), [1, 10, 13]);

        let (late, late_receiver, _) = test_client(AudioFilter::All);
        hub.add_client(late, &frame(1));
        assert_eq!(
            received(&late_receiver),
            [1, 12],
            "updated start, no update"
        );
    }

    #[test]
    fn replay_in_progress_calls_only() {
        let mut hub = Hub::default();
        hub.call_started(CallId(1), frame(10));
        hub.call_started(CallId(2), frame(20));
        hub.call_ended(CallId(1), frame(11));

        let (late, receiver, _) = test_client(AudioFilter::All);
        hub.add_client(late, &frame(1));
        // Hello, then the original start frame of the still-open call only.
        assert_eq!(received(&receiver), [1, 20]);
    }

    #[test]
    fn client_whose_greeting_overflows_its_queue_is_not_registered() {
        let mut hub = Hub::default();
        // Hello plus this many replayed starts is one more than fits.
        for id in 0..CLIENT_QUEUE_FRAMES {
            hub.call_started(CallId(id as u64), frame(2));
        }
        let (client, _receiver, _) = test_client(AudioFilter::All);
        hub.add_client(client, &frame(1));
        assert_eq!(hub.client_count(), 0);
    }

    #[test]
    fn slow_client_queue_full_disconnects() {
        let mut hub = Hub::default();
        let (slow, _slow_rx, _) = test_client(AudioFilter::All);
        let (fast, fast_rx, _) = test_client(AudioFilter::All);
        hub.add_client(slow, &frame(1));
        hub.add_client(fast, &frame(1));
        assert_eq!(hub.client_count(), 2);

        // The fast client drains its queue; the slow one never does. The
        // hello already used one slot, so the slow queue fills first.
        let _ = received(&fast_rx);
        for _ in 0..CLIENT_QUEUE_FRAMES {
            hub.send_audio("srrcs", 1, &frame(3));
            let _ = received(&fast_rx);
        }
        assert_eq!(hub.client_count(), 1, "slow client dropped");

        hub.send_audio("srrcs", 1, &frame(5));
        assert_eq!(received(&fast_rx), [5], "fast client unaffected");
    }

    fn command_frame(json: &str) -> Frame {
        Frame {
            kind: FrameKind::Command,
            payload: json.as_bytes().to_vec(),
        }
    }

    fn test_peer() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 0))
    }

    #[test]
    fn subscribe_command_frame_updates_filter() {
        let filter = Mutex::new(AudioFilter::All);
        let json = r#"{"type":"subscribe","targets":[{"system":"srrcs","talkgroup":42}]}"#;
        assert!(apply_frame(&command_frame(json), &filter, test_peer()));
        assert_eq!(
            *lock(&filter),
            AudioFilter::Targets(vec![target("srrcs", 42)])
        );
    }

    #[test]
    fn malformed_subscribe_keeps_previous_filter() {
        let previous = AudioFilter::Targets(vec![target("srrcs", 42)]);
        let filter = Mutex::new(previous.clone());
        for json in [r#"{"type":"subscribe"}"#, "not json", r#"{"type":"bogus"}"#] {
            assert!(
                apply_frame(&command_frame(json), &filter, test_peer()),
                "{json}"
            );
            assert_eq!(*lock(&filter), previous, "{json}");
        }
    }

    #[test]
    fn non_command_frame_disconnects() {
        let filter = Mutex::new(AudioFilter::All);
        let frame = Frame {
            kind: FrameKind::Audio,
            payload: vec![0; 12],
        };
        assert!(!apply_frame(&frame, &filter, test_peer()));
    }

    #[test]
    fn disconnected_client_removed_on_next_send() {
        let mut hub = Hub::default();
        let (client, receiver, _) = test_client(AudioFilter::All);
        hub.add_client(client, &frame(1));
        drop(receiver);

        hub.call_started(CallId(1), frame(2));
        assert_eq!(hub.client_count(), 0);
    }

    #[test]
    fn close_removes_clients_and_calls() {
        let mut hub = Hub::default();
        let (client, _receiver, _) = test_client(AudioFilter::All);
        hub.add_client(client, &frame(1));
        hub.call_started(CallId(1), frame(2));

        assert!(hub.close().is_empty(), "test client has no writer thread");
        assert_eq!(hub.client_count(), 0);
        let (late, receiver, _) = test_client(AudioFilter::All);
        hub.add_client(late, &frame(1));
        assert_eq!(received(&receiver), [1], "no replay after close");
    }
}
