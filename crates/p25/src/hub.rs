//! Client registry shared by `p25 trunk --serve` and `--web`.
//!
//! The [`Hub`] owns every connected client's outgoing queue and the sets of
//! calls, supergroup patches and clear-the-air alerts in progress. The
//! decode thread pushes pre-encoded frames into it; per-client writer
//! threads drain the queues onto the sockets. Nothing in here blocks the
//! decode thread: a client whose queue is full is dropped.
//!
//! The hub is generic over the frame type `F`: complete wire frames
//! ([`SharedFrame`]) for trunker-wire clients, WebSocket messages for web
//! protocol v1. Either is cheap to clone, so one encoding is shared by
//! every client. One wire hub serves both wire transports: TCP clients of
//! `--serve` and WebSocket clients of `--web`'s `/wire`, which get the same
//! frame bytes. The TCP client threads ([`connect_client`] and its loops)
//! live here; the WebSocket thread is the web server's, and applies client
//! commands with the same [`apply_frame`].
//!
//! Resource limits: at most [`MAX_CLIENTS`] clients are registered; a
//! client is removed as soon as its reader thread sees the connection end,
//! and idle connections get a heartbeat so a peer that vanished without
//! closing is noticed when the write fails. Accept errors back off.
//!
//! On shutdown the hub is closed (no new clients), the accept thread is
//! woken and joined, and writers get one shared deadline to flush before
//! their sockets are cut.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use trunker_wire::{CallId, Command, Frame, FrameKind, read_frame, write_frame};

use crate::lock;

/// A complete wire frame (length prefix, kind and payload), encoded once and
/// shared by every client it is sent to.
pub type SharedFrame = Arc<[u8]>;

/// Audio frames per call a client may fall behind by: 300 ms of 20 ms
/// packets. Further behind than that, live audio is no longer live.
const QUEUE_FRAMES_PER_CALL: usize = 15;

/// Concurrent calls a client queue is sized for.
///
/// Exceeds the default `--max-voices` of 10, so a client subscribed to
/// everything can fall [`QUEUE_FRAMES_PER_CALL`] frames behind on a busy
/// system before it is dropped.
const QUEUE_CALL_HEADROOM: usize = 16;

/// Frames a client's outgoing queue holds before the client is dropped.
pub const CLIENT_QUEUE_FRAMES: usize = QUEUE_FRAMES_PER_CALL * QUEUE_CALL_HEADROOM;

/// Longest a single socket write may block before the client is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Total time all writers together get to flush their queues on shutdown
/// before the sockets of any still writing are shut down.
pub const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// How often shutdown checks whether every writer has finished.
const JOIN_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Longest shutdown waits to connect to its own listener to wake the
/// accept thread.
const WAKE_TIMEOUT: Duration = Duration::from_secs(1);

/// Most clients registered at once. Each costs two threads, a socket and
/// a queue of up to [`CLIENT_QUEUE_FRAMES`] frames; connections beyond
/// this are closed without a hello.
pub const MAX_CLIENTS: usize = 64;

/// How long a connection may go without a frame before the writer sends
/// a heartbeat. Writing is what reveals a peer that vanished without
/// closing the connection.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(trunker_wire::HEARTBEAT_INTERVAL_MS);

/// Pause after a failed `accept`, so a persistent failure such as running
/// out of file descriptors does not spin the accept thread.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

/// Hub-assigned identifier of one registered client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClientId(u64);

/// Which calls' audio a client receives. Events are never filtered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioFilter {
    /// Audio for every call (the default for new connections).
    All,
    /// Audio only for these `(system, talkgroup)` targets.
    Targets(Vec<trunker_wire::Target>),
}

impl AudioFilter {
    /// Whether audio for a call on `system` passes this filter, given
    /// the call's `talkgroups`: its own and, on a patched supergroup, its
    /// patch's members (#174). Any one of them subscribed is enough.
    pub fn wants(&self, system: &str, talkgroups: &[u32]) -> bool {
        match self {
            Self::All => true,
            Self::Targets(targets) => targets
                .iter()
                .any(|target| target.system == system && talkgroups.contains(&target.talkgroup)),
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
pub struct Client<F> {
    /// Peer address, for logging.
    peer: String,
    /// Outgoing frame queue, drained by the writer thread.
    sender: Sender<F>,
    /// Audio subscription, updated by the reader thread.
    filter: Arc<Mutex<AudioFilter>>,
    /// Socket, shut down when the client is dropped for misbehaving.
    socket: TcpStream,
    /// Writer thread, joined on server shutdown so queued frames flush.
    writer: JoinHandle<()>,
}

impl<F> Client<F> {
    /// A client whose writer thread drains `sender`'s queue onto `socket`,
    /// receiving the audio `filter` lets through. The filter is shared
    /// with whichever thread applies the client's commands.
    pub fn new(
        peer: String,
        sender: Sender<F>,
        filter: Arc<Mutex<AudioFilter>>,
        socket: TcpStream,
        writer: JoinHandle<()>,
    ) -> Self {
        Self {
            peer,
            sender,
            filter,
            socket,
            writer,
        }
    }

    /// Tear the client down after a failed send.
    fn disconnect(&self, error: &TrySendError<F>) {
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
        shut_down(&self.socket);
    }

    /// The writer thread to join on shutdown, with the socket to cut it off.
    ///
    /// Consuming the client drops its queue sender, so the writer exits
    /// once it has written everything already queued.
    fn into_closing_writer(self) -> ClosingWriter {
        ClosingWriter {
            peer: self.peer,
            thread: self.writer,
            socket: self.socket,
        }
    }
}

/// A writer thread flushing its last frames after [`Hub::close`].
pub struct ClosingWriter {
    /// Peer address, for logging.
    peer: String,
    /// The writer thread.
    thread: JoinHandle<()>,
    /// Socket, shut down if the writer misses the flush deadline.
    socket: TcpStream,
}

/// Shut a client socket down in both directions, waking its threads.
fn shut_down(socket: &TcpStream) {
    // Already-closed sockets are fine: we only want both threads gone.
    let _ = socket.shutdown(Shutdown::Both);
}

/// Connected clients and the calls currently in progress.
pub struct Hub<F = SharedFrame> {
    clients: BTreeMap<ClientId, Client<F>>,
    /// Identifier for the next registered client.
    next_client_id: u64,
    /// Call id to its encoded `call_start` frame, replayed to late joiners.
    open_calls: BTreeMap<CallId, F>,
    /// Supergroup to its patch's encoded `patch_started` frame, replayed
    /// to late joiners before the calls.
    open_patches: BTreeMap<u32, F>,
    /// Talkgroup to its clear-the-air alert's encoded
    /// `clear_the_air_started` frame, replayed to late joiners after the
    /// patches and before the calls.
    open_alerts: BTreeMap<u32, F>,
    /// Set by [`Hub::close`]; a closed hub registers no new clients.
    closed: bool,
}

impl<F> Default for Hub<F> {
    fn default() -> Self {
        Self {
            clients: BTreeMap::new(),
            next_client_id: 0,
            open_calls: BTreeMap::new(),
            open_patches: BTreeMap::new(),
            open_alerts: BTreeMap::new(),
            closed: false,
        }
    }
}

impl<F: Clone> Hub<F> {
    /// Register a client: queue the greeting (the hello and anything else
    /// every connection starts with), the active patches and the
    /// in-progress calls, then add it.
    ///
    /// Runs under the hub lock, so the client sees every later event exactly
    /// once and never an event for a call before that call's start.
    ///
    /// After [`Hub::close`], or with [`MAX_CLIENTS`] already registered,
    /// the client is refused: its socket is shut down and nothing is
    /// queued. Returns the new client's id, or `None` if it was refused.
    pub fn add_client(&mut self, client: Client<F>, greeting: &[F]) -> Option<ClientId> {
        if self.closed {
            tracing::info!(peer = %client.peer, "server shutting down; refusing client");
            shut_down(&client.socket);
            return None;
        }
        if self.clients.len() >= MAX_CLIENTS {
            tracing::warn!(
                peer = %client.peer,
                max_clients = MAX_CLIENTS,
                "client limit reached; refusing client"
            );
            shut_down(&client.socket);
            return None;
        }
        let replay = self
            .open_patches
            .values()
            .chain(self.open_alerts.values())
            .chain(self.open_calls.values());
        for frame in greeting.iter().chain(replay) {
            if let Err(error) = client.sender.try_send(frame.clone()) {
                client.disconnect(&error);
                return None;
            }
        }
        tracing::info!(peer = %client.peer, open_calls = self.open_calls.len(), "client connected");
        let id = ClientId(self.next_client_id);
        self.next_client_id += 1;
        self.clients.insert(id, client);
        Some(id)
    }

    /// Remove a client whose connection ended. Dropping it closes its
    /// queue, so its writer thread exits. Unknown ids (clients already
    /// dropped for being slow, or taken by [`Hub::close`]) are ignored.
    pub fn remove_client(&mut self, id: ClientId) {
        if let Some(client) = self.clients.remove(&id) {
            tracing::info!(peer = %client.peer, "client disconnected");
            shut_down(&client.socket);
        }
    }

    /// Record a started call and send its start event to every client.
    pub fn call_started(&mut self, call_id: CallId, frame: F) {
        self.open_calls.insert(call_id, frame.clone());
        self.broadcast(&frame);
    }

    /// Send an open call's update event to every client, and replay
    /// `start` (the call's start event with the update applied) to clients
    /// that join later. Updates for calls that are not open are dropped.
    pub fn call_updated(&mut self, call_id: CallId, start: F, frame: F) {
        let Some(replay) = self.open_calls.get_mut(&call_id) else {
            return;
        };
        *replay = start;
        self.broadcast(&frame);
    }

    /// Forget an ended call and send its end event to every client.
    pub fn call_ended(&mut self, call_id: CallId, frame: F) {
        self.open_calls.remove(&call_id);
        self.broadcast(&frame);
    }

    /// Send a patch change of `supergroup` to every client, and replay
    /// `replay` (the patch's `patch_started` with its current members) to
    /// clients that join later, or nothing once the patch has ended.
    pub fn patch_changed(&mut self, supergroup: u32, replay: Option<F>, frame: F) {
        set_replay(&mut self.open_patches, supergroup, replay);
        self.broadcast(&frame);
    }

    /// Send a clear-the-air change of `talkgroup` to every client, and
    /// replay `replay` (the alert's `clear_the_air_started`) to clients
    /// that join later, or nothing once the alert has ended.
    pub fn clear_the_air_changed(&mut self, talkgroup: u32, replay: Option<F>, frame: F) {
        set_replay(&mut self.open_alerts, talkgroup, replay);
        self.broadcast(&frame);
    }

    /// Whether any client is subscribed to `system` and any of
    /// `talkgroups`, so that a call's audio is worth encoding.
    pub fn wants_audio(&self, system: &str, talkgroups: &[u32]) -> bool {
        self.clients
            .values()
            .any(|client| lock(&client.filter).wants(system, talkgroups))
    }

    /// Send an audio frame of a call to clients subscribed to `system` and
    /// any of `talkgroups`: the call's own and its patch's members.
    pub fn send_audio(&mut self, system: &str, talkgroups: &[u32], frame: &F) {
        self.clients.retain(|_, client| {
            if !lock(&client.filter).wants(system, talkgroups) {
                return true;
            }
            try_send(client, frame)
        });
    }

    /// Stop registering clients, close every client queue, and return the
    /// writers to pass to [`join_writers`].
    ///
    /// Writers flush what is already queued before exiting.
    pub fn close(&mut self) -> Vec<ClosingWriter> {
        self.closed = true;
        self.open_calls.clear();
        self.open_patches.clear();
        self.open_alerts.clear();
        std::mem::take(&mut self.clients)
            .into_values()
            .map(Client::<F>::into_closing_writer)
            .collect()
    }

    /// Whether [`Hub::close`] has been called.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Every connected client's current audio filter.
    #[cfg(test)]
    pub fn filters(&self) -> Vec<AudioFilter> {
        self.clients
            .values()
            .map(|client| lock(&client.filter).clone())
            .collect()
    }

    /// Number of connected clients.
    #[cfg(test)]
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// Send a frame to every client, dropping any that cannot take it.
    fn broadcast(&mut self, frame: &F) {
        self.clients.retain(|_, client| try_send(client, frame));
    }
}

/// Queue a frame for one client; on failure disconnect it and return false.
fn try_send<F: Clone>(client: &Client<F>, frame: &F) -> bool {
    match client.sender.try_send(frame.clone()) {
        Ok(()) => true,
        Err(error) => {
            client.disconnect(&error);
            false
        }
    }
}

/// Join writers, giving them `flush_timeout` in total to flush.
///
/// All writers flush at the same time, so N stalled clients cost one
/// `flush_timeout`, not N write timeouts. Writers still running at the
/// deadline have their sockets shut down, which fails their blocked write.
pub fn join_writers(writers: Vec<ClosingWriter>, flush_timeout: Duration) {
    let deadline = Instant::now() + flush_timeout;
    while writers.iter().any(|writer| !writer.thread.is_finished()) && Instant::now() < deadline {
        thread::sleep(JOIN_POLL_INTERVAL);
    }
    for writer in writers {
        if !writer.thread.is_finished() {
            tracing::warn!(
                peer = %writer.peer,
                ?flush_timeout,
                "client did not take its last frames in time; disconnecting"
            );
            shut_down(&writer.socket);
        }
        if writer.thread.join().is_err() {
            tracing::warn!(peer = %writer.peer, "wire writer thread panicked");
        }
    }
}

/// Accept connections until the hub is closed, handing each to `connect`.
///
/// The loop checks the closed flag on each connection, so it notices the
/// close on its next one; [`stop_accept_loop`] makes that connection.
/// `connect` runs on the accept thread, so it must not wait on the peer.
pub fn accept_loop<F: Clone>(
    listener: TcpListener,
    hub: &Mutex<Hub<F>>,
    mut connect: impl FnMut(TcpStream) -> io::Result<()>,
) {
    for stream in listener.incoming() {
        if lock(hub).is_closed() {
            break;
        }
        accept_one(stream, &mut connect);
    }
    tracing::debug!("accept loop stopped");
}

/// Hand one accepted connection to `connect`, or back off after a failed
/// accept.
fn accept_one(
    stream: io::Result<TcpStream>,
    connect: &mut impl FnMut(TcpStream) -> io::Result<()>,
) {
    match stream {
        Ok(stream) => {
            if let Err(error) = connect(stream) {
                tracing::warn!(%error, "failed to set up client");
            }
        }
        Err(error) => {
            tracing::warn!(%error, backoff = ?ACCEPT_ERROR_BACKOFF, "failed to accept client");
            thread::sleep(ACCEPT_ERROR_BACKOFF);
        }
    }
}

/// Wake a closed hub's accept loop by connecting to `listener`, then join
/// its thread. Returns whether the thread was joined.
///
/// `listener` must be a clone of the loop's listener, kept open by the
/// caller: the wake connection then succeeds even when a client connecting
/// just after the close has already stopped the loop. If the thread can
/// neither be woken nor has finished, it is left to end with the process
/// rather than risk blocking shutdown forever.
pub fn stop_accept_loop(thread: JoinHandle<()>, listener: &TcpListener) -> bool {
    let woken = listener
        .local_addr()
        .and_then(|address| TcpStream::connect_timeout(&wake_address(address), WAKE_TIMEOUT));
    match woken {
        Ok(_) => {}
        // Already stopped by another connection: nothing to wake.
        Err(_) if thread.is_finished() => {}
        Err(error) => {
            tracing::warn!(%error, "cannot wake the wire accept thread; leaving it running");
            return false;
        }
    }
    if thread.join().is_err() {
        tracing::warn!("wire accept thread panicked");
    }
    true
}

/// The address to connect to for reaching a listener bound to `address`:
/// an unspecified IP (`0.0.0.0` or `::`) becomes the loopback address.
fn wake_address(mut address: SocketAddr) -> SocketAddr {
    match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => address.set_ip(Ipv4Addr::LOCALHOST.into()),
        IpAddr::V6(ip) if ip.is_unspecified() => address.set_ip(Ipv6Addr::LOCALHOST.into()),
        _ => {}
    }
    address
}

/// Register a wire client and spawn its writer and reader threads.
///
/// The reader starts only once the client is registered, so the client
/// is removed however soon its connection ends.
pub fn connect_client(
    stream: TcpStream,
    hub: &Arc<Mutex<Hub>>,
    hello: &SharedFrame,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let peer = stream.peer_addr()?;
    let (sender, receiver) = bounded(CLIENT_QUEUE_FRAMES);
    let filter = Arc::new(Mutex::new(AudioFilter::All));
    let reader_stream = stream.try_clone()?;

    let writer_stream = stream.try_clone()?;
    let writer = thread::Builder::new()
        .name(format!("wire-write-{peer}"))
        .spawn(move || write_loop(writer_stream, &receiver, HEARTBEAT_INTERVAL))?;

    let client = Client {
        peer: peer.to_string(),
        sender,
        filter: Arc::clone(&filter),
        socket: stream,
        writer,
    };
    let Some(id) = lock(hub).add_client(client, std::slice::from_ref(hello)) else {
        return Ok(());
    };
    let reader_hub = Arc::clone(hub);
    let reader = thread::Builder::new()
        .name(format!("wire-read-{peer}"))
        .spawn(move || {
            read_loop(reader_stream, &filter, peer);
            lock(&reader_hub).remove_client(id);
        });
    if let Err(error) = reader {
        lock(hub).remove_client(id);
        return Err(error);
    }
    Ok(())
}

/// Write queued frames to the socket until the queue closes or a write
/// fails, sending a heartbeat whenever `heartbeat_interval` passes
/// without a frame.
fn write_loop(mut stream: TcpStream, frames: &Receiver<SharedFrame>, heartbeat_interval: Duration) {
    loop {
        let result = match frames.recv_timeout(heartbeat_interval) {
            Ok(frame) => stream.write_all(&frame).map_err(Into::into),
            Err(RecvTimeoutError::Timeout) => write_frame(&mut stream, FrameKind::Heartbeat, &[]),
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if let Err(error) = result {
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
/// Heartbeats (a client's way to say it is alive where it cannot send
/// WebSocket pings) and frames of kinds this version does not know are
/// skipped; the server-only kinds are a protocol violation. A command
/// frame whose JSON does not parse is ignored and the previous filter is
/// kept. Both wire transports use it: TCP here, WebSocket in the web
/// server.
pub fn apply_frame(frame: &Frame, filter: &Mutex<AudioFilter>, peer: SocketAddr) -> bool {
    match frame.kind {
        FrameKind::Command => {}
        FrameKind::Heartbeat => return true,
        FrameKind::Unknown(byte) => {
            tracing::debug!(%peer, kind = byte, "skipping client frame of unknown kind");
            return true;
        }
        kind => {
            tracing::warn!(%peer, ?kind, "client sent a server-only frame; disconnecting");
            return false;
        }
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

/// Keep `replay` as `key`'s frame for late joiners, or forget `key` when
/// there is none.
fn set_replay<F>(replays: &mut BTreeMap<u32, F>, key: u32, replay: Option<F>) {
    match replay {
        Some(replay) => replays.insert(key, replay),
        None => replays.remove(&key),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use trunker_wire::Target;

    fn frame(byte: u8) -> SharedFrame {
        Arc::from(vec![byte])
    }

    /// A client on a loopback socket whose peer has already gone, with a
    /// writer thread that does nothing; the test holds its receiver.
    fn test_client(
        filter: AudioFilter,
    ) -> (
        Client<SharedFrame>,
        Receiver<SharedFrame>,
        Arc<Mutex<AudioFilter>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let (sender, receiver) = bounded(CLIENT_QUEUE_FRAMES);
        let filter = Arc::new(Mutex::new(filter));
        let client = Client {
            peer: "test".into(),
            sender,
            filter: Arc::clone(&filter),
            socket,
            writer: thread::spawn(|| {}),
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
        assert!(AudioFilter::All.wants("srrcs", &[1234]));
        assert!(AudioFilter::All.wants("other", &[0]));
    }

    #[test]
    fn audio_filter_subscribe_targets() {
        let filter = AudioFilter::Targets(vec![target("srrcs", 100), target("srrcs", 200)]);
        assert!(filter.wants("srrcs", &[100]));
        assert!(filter.wants("srrcs", &[200]));
        assert!(!filter.wants("srrcs", &[300]));
    }

    #[test]
    fn subscribe_empty_means_no_audio() {
        let filter = AudioFilter::from(Command::Subscribe { targets: vec![] });
        assert!(!filter.wants("srrcs", &[100]));
    }

    #[test]
    fn subscribe_all_command_maps_to_all() {
        assert_eq!(AudioFilter::from(Command::SubscribeAll), AudioFilter::All);
    }

    #[test]
    fn system_name_mismatch_filtered() {
        let filter = AudioFilter::Targets(vec![target("srrcs", 100)]);
        assert!(!filter.wants("other", &[100]));
    }

    #[test]
    fn subscribe_replaces_prior() {
        let mut hub = Hub::default();
        let (client, receiver, filter) = test_client(AudioFilter::All);
        hub.add_client(client, &[frame(1)]);
        *lock(&filter) = AudioFilter::from(Command::Subscribe {
            targets: vec![target("srrcs", 100)],
        });
        *lock(&filter) = AudioFilter::from(Command::Subscribe {
            targets: vec![target("srrcs", 200)],
        });

        hub.send_audio("srrcs", &[100], &frame(3));
        hub.send_audio("srrcs", &[200], &frame(4));
        assert_eq!(received(&receiver), [1, 4]);
    }

    #[test]
    fn events_ignore_subscription() {
        let mut hub = Hub::default();
        let (client, receiver, _) = test_client(AudioFilter::Targets(vec![]));
        hub.add_client(client, &[frame(1)]);

        hub.call_started(CallId(7), frame(2));
        hub.send_audio("srrcs", &[100], &frame(3));
        hub.call_ended(CallId(7), frame(4));
        assert_eq!(received(&receiver), [1, 2, 4]);
    }

    #[test]
    fn audio_only_to_matching_clients() {
        let mut hub = Hub::default();
        let (wanted, wanted_rx, _) = test_client(AudioFilter::Targets(vec![target("srrcs", 100)]));
        let (other, other_rx, _) = test_client(AudioFilter::Targets(vec![target("srrcs", 200)]));
        hub.add_client(wanted, &[frame(1)]);
        hub.add_client(other, &[frame(1)]);

        hub.send_audio("srrcs", &[100], &frame(3));
        assert_eq!(received(&wanted_rx), [1, 3]);
        assert_eq!(received(&other_rx), [1]);
    }

    #[test]
    fn audio_is_wanted_only_while_a_client_subscribes_to_it() {
        let mut hub = Hub::default();
        assert!(!hub.wants_audio("srrcs", &[100]), "no clients");
        let (client, _receiver, filter) =
            test_client(AudioFilter::Targets(vec![target("srrcs", 200)]));
        hub.add_client(client, &[frame(1)]);
        assert!(!hub.wants_audio("srrcs", &[100]));
        assert!(hub.wants_audio("srrcs", &[100, 200]), "a patch member");
        *lock(&filter) = AudioFilter::All;
        assert!(hub.wants_audio("srrcs", &[100]));
    }

    #[test]
    fn update_replaces_replayed_start() {
        let mut hub = Hub::default();
        let (client, receiver, _) = test_client(AudioFilter::All);
        hub.add_client(client, &[frame(1)]);
        hub.call_started(CallId(1), frame(10));
        hub.call_updated(CallId(1), frame(12), frame(13));
        hub.call_updated(CallId(9), frame(92), frame(93)); // not open: dropped
        assert_eq!(received(&receiver), [1, 10, 13]);

        let (late, late_receiver, _) = test_client(AudioFilter::All);
        hub.add_client(late, &[frame(1)]);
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
        hub.add_client(late, &[frame(1)]);
        // Hello, then the original start frame of the still-open call only.
        assert_eq!(received(&receiver), [1, 20]);
    }

    #[test]
    fn member_subscription_gets_audio_of_its_supergroup_calls() {
        let mut hub = Hub::default();
        let (member, member_rx, _) = test_client(AudioFilter::Targets(vec![target("srrcs", 3565)]));
        let (other, other_rx, _) = test_client(AudioFilter::Targets(vec![target("srrcs", 200)]));
        hub.add_client(member, &[frame(1)]);
        hub.add_client(other, &[frame(1)]);

        // A call on supergroup 3571, patched with 3565.
        hub.send_audio("srrcs", &[3571, 3565, 3571], &frame(3));
        assert_eq!(received(&member_rx), [1, 3]);
        assert_eq!(received(&other_rx), [1]);
    }

    #[test]
    fn audio_filter_matches_any_of_a_calls_talkgroups() {
        let filter = AudioFilter::Targets(vec![target("srrcs", 3565)]);
        assert!(filter.wants("srrcs", &[3571, 3565, 3571]));
        assert!(!filter.wants("srrcs", &[3571]));
        assert!(!filter.wants("other", &[3571, 3565]));
        assert!(!filter.wants("srrcs", &[]));
        assert!(AudioFilter::All.wants("srrcs", &[]));
    }

    #[test]
    fn active_patches_are_replayed_before_calls_and_ended_ones_are_not() {
        let mut hub = Hub::default();
        hub.call_started(CallId(1), frame(10));
        hub.patch_changed(3571, Some(frame(30)), frame(30));
        hub.patch_changed(3327, Some(frame(40)), frame(40));
        hub.patch_changed(3571, Some(frame(31)), frame(32)); // updated
        hub.patch_changed(3327, None, frame(41)); // ended

        let (late, receiver, _) = test_client(AudioFilter::All);
        hub.add_client(late, &[frame(1)]);
        // Hello, the patch with its current members, then the call.
        assert_eq!(received(&receiver), [1, 31, 10]);
    }

    #[test]
    fn active_alerts_are_replayed_after_patches_before_calls() {
        let mut hub = Hub::default();
        hub.call_started(CallId(1), frame(10));
        hub.clear_the_air_changed(4101, Some(frame(50)), frame(50));
        hub.patch_changed(3571, Some(frame(30)), frame(30));
        hub.clear_the_air_changed(5201, Some(frame(60)), frame(60));
        hub.clear_the_air_changed(5201, None, frame(61)); // ended

        let (late, receiver, _) = test_client(AudioFilter::Targets(vec![]));
        hub.add_client(late, &[frame(1)]);
        assert_eq!(received(&receiver), [1, 30, 50, 10]);
        hub.clear_the_air_changed(4101, None, frame(51));
        assert_eq!(received(&receiver), [51], "sent to every client");
    }

    #[test]
    fn patch_changes_go_to_every_client() {
        let mut hub = Hub::default();
        let (client, receiver, _) = test_client(AudioFilter::Targets(vec![]));
        hub.add_client(client, &[frame(1)]);
        hub.patch_changed(3571, Some(frame(30)), frame(30));
        hub.patch_changed(3571, None, frame(33));
        assert_eq!(received(&receiver), [1, 30, 33]);
    }

    #[test]
    fn client_whose_greeting_overflows_its_queue_is_not_registered() {
        let mut hub = Hub::default();
        // Hello plus this many replayed starts is one more than fits.
        for id in 0..CLIENT_QUEUE_FRAMES {
            hub.call_started(CallId(id as u64), frame(2));
        }
        let (client, _receiver, _) = test_client(AudioFilter::All);
        hub.add_client(client, &[frame(1)]);
        assert_eq!(hub.client_count(), 0);
    }

    #[test]
    fn slow_client_queue_full_disconnects() {
        let mut hub = Hub::default();
        let (slow, _slow_rx, _) = test_client(AudioFilter::All);
        let (fast, fast_rx, _) = test_client(AudioFilter::All);
        hub.add_client(slow, &[frame(1)]);
        hub.add_client(fast, &[frame(1)]);
        assert_eq!(hub.client_count(), 2);

        // The fast client drains its queue; the slow one never does. The
        // hello already used one slot, so the slow queue fills first.
        let _ = received(&fast_rx);
        for _ in 0..CLIENT_QUEUE_FRAMES {
            hub.send_audio("srrcs", &[1], &frame(3));
            let _ = received(&fast_rx);
        }
        assert_eq!(hub.client_count(), 1, "slow client dropped");

        hub.send_audio("srrcs", &[1], &frame(5));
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
    fn server_only_frames_disconnect() {
        let filter = Mutex::new(AudioFilter::All);
        for (kind, payload) in [
            (FrameKind::Audio, vec![0; 12]),
            (FrameKind::Event, b"{\"type\":\"call_end\"}".to_vec()),
            (FrameKind::Hello, b"{}".to_vec()),
        ] {
            let frame = Frame { kind, payload };
            assert!(!apply_frame(&frame, &filter, test_peer()), "{kind:?}");
        }
    }

    #[test]
    fn a_client_heartbeat_is_skipped_and_filter_kept() {
        let previous = AudioFilter::Targets(vec![target("srrcs", 42)]);
        let filter = Mutex::new(previous.clone());
        let frame = Frame {
            kind: FrameKind::Heartbeat,
            payload: Vec::new(),
        };
        assert!(apply_frame(&frame, &filter, test_peer()));
        assert_eq!(*lock(&filter), previous);
    }

    #[test]
    fn unknown_kind_frame_is_skipped_and_filter_kept() {
        let previous = AudioFilter::Targets(vec![target("srrcs", 42)]);
        let filter = Mutex::new(previous.clone());
        let frame = Frame {
            kind: FrameKind::Unknown(0x7F),
            payload: b"{\"type\":\"subscribe_all\"}".to_vec(),
        };
        assert!(apply_frame(&frame, &filter, test_peer()));
        assert_eq!(*lock(&filter), previous);
    }

    #[test]
    fn disconnected_client_removed_on_next_send() {
        let mut hub = Hub::default();
        let (client, receiver, _) = test_client(AudioFilter::All);
        hub.add_client(client, &[frame(1)]);
        drop(receiver);

        hub.call_started(CallId(1), frame(2));
        assert_eq!(hub.client_count(), 0);
    }

    #[test]
    fn close_removes_clients_and_calls() {
        let mut hub = Hub::default();
        let (client, _receiver, _) = test_client(AudioFilter::All);
        hub.add_client(client, &[frame(1)]);
        hub.call_started(CallId(1), frame(2));

        assert!(!hub.is_closed());
        let writers = hub.close();
        assert_eq!(writers.len(), 1, "the client's writer, to be joined");
        assert!(hub.is_closed());
        assert_eq!(hub.client_count(), 0);
        join_writers(writers, SHUTDOWN_FLUSH_TIMEOUT);
    }

    #[test]
    fn closed_hub_refuses_new_clients() {
        let mut hub = Hub::default();
        hub.call_started(CallId(1), frame(2));
        let _ = hub.close();

        let (late, receiver, _) = test_client(AudioFilter::All);
        hub.add_client(late, &[frame(1)]);
        assert_eq!(hub.client_count(), 0, "not registered after close");
        assert!(
            receiver.recv().is_err(),
            "no hello or replay, and the queue is closed"
        );
    }

    #[test]
    fn wake_address_maps_unspecified_to_loopback() {
        let v4 = SocketAddr::from(([0, 0, 0, 0], 7355));
        assert_eq!(wake_address(v4), SocketAddr::from(([127, 0, 0, 1], 7355)));
        let v6 = SocketAddr::from((Ipv6Addr::UNSPECIFIED, 7355));
        assert_eq!(
            wake_address(v6),
            SocketAddr::from((Ipv6Addr::LOCALHOST, 7355))
        );
        let specific = SocketAddr::from(([192, 168, 1, 5], 7355));
        assert_eq!(wake_address(specific), specific);
    }

    #[test]
    fn accept_loop_exits_after_close() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let held = listener.try_clone().unwrap();
        let hub = Arc::new(Mutex::new(Hub::default()));
        let accept_hub = Arc::clone(&hub);
        let thread = thread::spawn(move || {
            let hello = frame(1);
            accept_loop(listener, &accept_hub.clone(), |stream| {
                connect_client(stream, &accept_hub, &hello)
            });
        });

        let _ = lock(&hub).close();
        assert!(stop_accept_loop(thread, &held), "joined");
        assert_eq!(
            lock(&hub).client_count(),
            0,
            "wake connection not registered"
        );
    }

    #[test]
    fn client_racing_the_close_does_not_leave_the_accept_thread() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let held = listener.try_clone().unwrap();
        let hub = Arc::new(Mutex::new(Hub::default()));
        let accept_hub = Arc::clone(&hub);
        let thread = thread::spawn(move || {
            let hello = frame(1);
            accept_loop(listener, &accept_hub.clone(), |stream| {
                connect_client(stream, &accept_hub, &hello)
            });
        });

        let _ = lock(&hub).close();
        // A real client, not the wake-up, stops the loop.
        let _client = TcpStream::connect(address).unwrap();
        let deadline = Instant::now() + WRITE_TIMEOUT;
        while !thread.is_finished() {
            assert!(Instant::now() < deadline, "accept loop never stopped");
            thread::sleep(JOIN_POLL_INTERVAL);
        }
        assert!(stop_accept_loop(thread, &held), "joined, not abandoned");
        assert_eq!(lock(&hub).client_count(), 0);
    }

    /// Register a client on a real socket; the returned peer reads only if
    /// the test makes it.
    fn socket_client(hub: &Arc<Mutex<Hub>>, listener: &TcpListener) -> TcpStream {
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server_side, _) = listener.accept().unwrap();
        connect_client(server_side, hub, &frame(1)).unwrap();
        peer
    }

    #[test]
    fn stalled_writers_share_one_flush_deadline() {
        const STALLED_CLIENTS: usize = 3;
        const FLUSH_TIMEOUT: Duration = Duration::from_millis(200);
        const FRAMES: u64 = 64;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hub = Arc::new(Mutex::new(Hub::default()));
        let _peers: Vec<TcpStream> = (0..STALLED_CLIENTS)
            .map(|_| socket_client(&hub, &listener))
            .collect();
        // 64 MiB per client: far more than the socket buffers hold, so every
        // writer ends up blocked in a write.
        let big: SharedFrame = Arc::from(vec![0_u8; 1 << 20]);
        for id in 0..FRAMES {
            lock(&hub).call_started(CallId(id), Arc::clone(&big));
        }
        assert_eq!(lock(&hub).client_count(), STALLED_CLIENTS);

        let started = Instant::now();
        let writers = lock(&hub).close();
        assert_eq!(writers.len(), STALLED_CLIENTS);
        join_writers(writers, FLUSH_TIMEOUT);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= FLUSH_TIMEOUT,
            "writers were stalled: {elapsed:?}"
        );
        assert!(
            elapsed < WRITE_TIMEOUT,
            "cut off at the shared deadline, not after a write timeout: {elapsed:?}"
        );
    }

    #[test]
    fn healthy_writers_join_without_waiting_for_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hub = Arc::new(Mutex::new(Hub::default()));
        let mut peer = socket_client(&hub, &listener);
        lock(&hub).call_started(CallId(1), frame(2));

        let started = Instant::now();
        let writers = lock(&hub).close();
        join_writers(writers, WRITE_TIMEOUT);
        assert!(started.elapsed() < WRITE_TIMEOUT, "no wait once flushed");

        let mut flushed = Vec::new();
        std::io::Read::read_to_end(&mut peer, &mut flushed).unwrap();
        assert_eq!(flushed, [1, 2], "hello and the queued frame, then EOF");
    }

    #[test]
    fn client_beyond_the_limit_is_refused() {
        let mut hub = Hub::default();
        let mut receivers = Vec::new();
        for _ in 0..MAX_CLIENTS {
            let (client, receiver, _) = test_client(AudioFilter::All);
            assert!(hub.add_client(client, &[frame(1)]).is_some());
            receivers.push(receiver);
        }

        let (extra, extra_receiver, _) = test_client(AudioFilter::All);
        assert_eq!(hub.add_client(extra, &[frame(1)]), None);
        assert_eq!(hub.client_count(), MAX_CLIENTS);
        assert!(
            extra_receiver.recv().is_err(),
            "no hello, and the queue is closed"
        );
    }

    #[test]
    fn removed_client_frees_its_slot_and_queue() {
        let mut hub = Hub::default();
        let (client, receiver, _) = test_client(AudioFilter::All);
        let id = hub.add_client(client, &[frame(1)]).unwrap();
        let (other, other_receiver, _) = test_client(AudioFilter::All);
        let other_id = hub.add_client(other, &[frame(1)]).unwrap();
        assert_ne!(id, other_id);

        hub.remove_client(id);
        hub.remove_client(id); // already gone: ignored
        assert_eq!(hub.client_count(), 1);
        assert_eq!(received(&receiver), [1], "hello only");
        assert!(receiver.recv().is_err(), "queue closed");
        hub.call_started(CallId(1), frame(2));
        assert_eq!(received(&other_receiver), [1, 2], "other client kept");
    }

    #[test]
    fn idle_writer_sends_heartbeats() {
        const INTERVAL: Duration = Duration::from_millis(20);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.set_read_timeout(Some(WRITE_TIMEOUT)).unwrap();
        let (server_side, _) = listener.accept().unwrap();
        let (sender, receiver) = bounded::<SharedFrame>(1);
        let writer = thread::spawn(move || write_loop(server_side, &receiver, INTERVAL));

        for _ in 0..2 {
            let heartbeat = read_frame(&mut peer).unwrap();
            assert_eq!(heartbeat.kind, FrameKind::Heartbeat);
            assert!(heartbeat.payload.is_empty());
        }
        drop(sender);
        writer.join().unwrap();
    }

    #[test]
    fn writer_with_traffic_sends_no_heartbeat() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server_side, _) = listener.accept().unwrap();
        let (sender, receiver) = bounded::<SharedFrame>(4);
        let writer = thread::spawn(move || write_loop(server_side, &receiver, WRITE_TIMEOUT));
        sender.send(frame(7)).unwrap();
        drop(sender);
        writer.join().unwrap();

        let mut written = Vec::new();
        std::io::Read::read_to_end(&mut peer, &mut written).unwrap();
        assert_eq!(written, [7]);
    }

    #[test]
    fn accept_error_backs_off_and_registers_nothing() {
        let started = Instant::now();
        let mut connected = 0;
        accept_one(Err(io::Error::other("too many open files")), &mut |_| {
            connected += 1;
            Ok(())
        });
        assert!(started.elapsed() >= ACCEPT_ERROR_BACKOFF);
        assert_eq!(connected, 0);
    }

    #[test]
    fn closed_connection_is_removed_by_its_reader() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hub = Arc::new(Mutex::new(Hub::default()));
        let peer = socket_client(&hub, &listener);
        assert_eq!(lock(&hub).client_count(), 1);

        drop(peer);
        let deadline = Instant::now() + WRITE_TIMEOUT;
        while lock(&hub).client_count() > 0 {
            assert!(Instant::now() < deadline, "client never reaped");
            thread::sleep(JOIN_POLL_INTERVAL);
        }
    }

    #[test]
    fn failed_write_wakes_the_reader_and_removes_the_client() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hub = Arc::new(Mutex::new(Hub::default()));
        // The peer stays open and silent, so only the writer can notice.
        let _peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server_side, _) = listener.accept().unwrap();
        let server_probe = server_side.try_clone().unwrap();
        connect_client(server_side, &hub, &frame(1)).unwrap();
        assert_eq!(lock(&hub).client_count(), 1);

        server_probe.shutdown(Shutdown::Write).unwrap();
        lock(&hub).call_started(CallId(1), frame(2));

        let deadline = Instant::now() + WRITE_TIMEOUT;
        while lock(&hub).client_count() > 0 {
            assert!(Instant::now() < deadline, "client never reaped");
            thread::sleep(JOIN_POLL_INTERVAL);
        }
    }
}
