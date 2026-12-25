//! Client registry shared by `p25 trunk --serve` and `--web`.
//!
//! The [`Hub`] owns every connected client's outgoing queue and the sets of
//! calls, supergroup patches and clear-the-air alerts in progress. The
//! decode thread pushes pre-encoded frames into it; per-client writer
//! threads drain the queues onto the sockets. Nothing in here blocks the
//! decode thread: a client whose queue is full is dropped.
//!
//! Everything queued is a complete wire frame ([`SharedFrame`]), encoded
//! once and shared by every client. One hub serves both transports: TCP
//! clients of `--serve` and WebSocket clients of `--web`'s `/wire`, which
//! get the same frame bytes. The TCP client threads ([`connect_client`] and
//! its loops) live here; the WebSocket thread is the web server's, and
//! applies client commands with the same [`apply_frame`].
//!
//! Most commands change a client's subscriptions; some are requests whose
//! replies go to that client alone ([`ClientReply`]): the signal feed's,
//! `investigate` (answered from the investigate buffer, #236), and the gateway's reserved commands, which
//! an engine answers `unsupported` (#251).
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
use trunker::investigate::{InvestigateHandle, SaveRefusal};
use trunker::signal::{SignalControl, SignalOutput, SignalSubscription};
use trunker_wire::{
    CallId, Command, Event, Frame, FrameKind, InvestigateReply, SignalEvent, SignalRefusal,
    read_frame, write_frame,
};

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

/// A signal feed frame is skipped, never queued, for a client whose queue
/// already holds this many frames (#203): the feed's next message
/// supersedes it, and a lagging client must keep its audio and its
/// connection.
pub const SIGNAL_QUEUE_WATERMARK: usize = 24;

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

/// Which calls' audio a client receives. Events are never filtered by it.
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

/// What a client subscribed to, shared between its hub entry and the
/// thread that applies its commands.
#[derive(Debug)]
pub struct Subscriptions {
    /// Whether it is a signal-only connection (`/wire/signal`, #280),
    /// which never gets events or audio.
    signal_only: bool,
    /// Which calls' audio it gets.
    pub(crate) audio: Mutex<AudioFilter>,
    /// Its signal feed subscription; dropping it unsubscribes.
    signal: Mutex<Option<SignalSubscription>>,
    /// The signal feed, when the server runs one (`--signal-debug`).
    feed: Option<Arc<SignalControl>>,
    /// The investigate buffer `investigate` commands save from, when the
    /// server has one.
    investigate: Option<InvestigateHandle>,
}

/// A reply to one client's command, sent to that client alone.
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "a reply lives only until it is encoded, a few per command"
)]
pub enum ClientReply {
    /// An event (kind 2): `investigate_reply` or `unsupported`.
    Event(Event),
    /// A signal feed event (kind 6).
    Signal(SignalEvent),
}

impl Subscriptions {
    /// A new connection's: every call's audio, no signal feed. `feed` is
    /// the server's signal feed, if it runs one.
    pub fn new(feed: Option<Arc<SignalControl>>) -> Self {
        Self {
            signal_only: false,
            audio: Mutex::new(AudioFilter::All),
            signal: Mutex::new(None),
            feed,
            investigate: None,
        }
    }

    /// A signal-only connection's (#280): no events, not even the replay
    /// of open calls, and no audio (its filter stays empty, whatever it
    /// asks); the signal feed once it subscribes. So it never gets a unit
    /// ID.
    pub fn signal_only(feed: Option<Arc<SignalControl>>) -> Self {
        Self {
            signal_only: true,
            audio: Mutex::new(AudioFilter::Targets(Vec::new())),
            ..Self::new(feed)
        }
    }

    /// Whether audio for a call on `system` with `talkgroups` passes;
    /// never on a signal-only connection, whatever its filter says.
    fn wants_audio(&self, system: &str, talkgroups: &[u32]) -> bool {
        !self.signal_only && lock(&self.audio).wants(system, talkgroups)
    }

    /// Whether the client gets `output` of the signal feed.
    fn wants_signal(&self, output: &SignalOutput) -> bool {
        lock(&self.signal)
            .as_ref()
            .is_some_and(|subscription| output.is_for(subscription))
    }

    /// Apply a command; returns the replies to send the client.
    fn apply(&self, command: Command, peer: SocketAddr) -> Vec<ClientReply> {
        let signal =
            |events: Vec<SignalEvent>| events.into_iter().map(ClientReply::Signal).collect();
        match command {
            Command::Subscribe { targets } => self.set_audio(AudioFilter::Targets(targets), peer),
            Command::SubscribeAll => self.set_audio(AudioFilter::All, peer),
            Command::SignalSubscribe { window, inspect_hz } => {
                return signal(self.subscribe_signal(window, inspect_hz, peer));
            }
            Command::SignalUnsubscribe => {
                tracing::info!(%peer, "client left the signal feed");
                *lock(&self.signal) = None;
            }
            Command::SignalTune { param, value } => {
                return signal(vec![self.tune_shadow(
                    "tune",
                    |subscription| subscription.tune(&param, value),
                    peer,
                )]);
            }
            Command::SignalTuneReset => {
                return signal(vec![self.tune_shadow(
                    "reset",
                    SignalSubscription::tune_reset,
                    peer,
                )]);
            }
            Command::Investigate { call_id } => {
                return self.event_reply(peer, || {
                    Event::InvestigateReply(investigate_reply(self.investigate.as_ref(), call_id))
                });
            }
            Command::Authenticate { .. } => return self.unsupported("authenticate", peer),
            Command::ProfileGet => return self.unsupported("profile_get", peer),
            Command::ProfilePut { .. } => return self.unsupported("profile_put", peer),
            Command::GatewayHistoryGet => return self.unsupported("gateway_history_get", peer),
            Command::GatewayStatusGet => return self.unsupported("gateway_status_get", peer),
            Command::UsersGet => return self.unsupported("users_get", peer),
            Command::UserName { .. } => return self.unsupported("user_name", peer),
            Command::UserProfileGet { .. } => return self.unsupported("user_profile_get", peer),
            Command::UserProfilePut { .. } => return self.unsupported("user_profile_put", peer),
            Command::Unknown => {
                tracing::debug!(%peer, "ignoring a command this version does not know")
            }
        }
        Vec::new()
    }

    /// The reply `event` makes, unless this is a signal-only connection,
    /// which never gets an event (#280): it is ignored there.
    fn event_reply(&self, peer: SocketAddr, event: impl FnOnce() -> Event) -> Vec<ClientReply> {
        if self.signal_only {
            tracing::debug!(%peer, "ignoring a request for an event on a signal-only connection");
            return Vec::new();
        }
        vec![ClientReply::Event(event())]
    }

    /// The reply to a command this server does not implement: `command`,
    /// one the gateway will (#204, #260).
    fn unsupported(&self, command: &str, peer: SocketAddr) -> Vec<ClientReply> {
        tracing::info!(%peer, command, "client sent a command only a gateway implements");
        self.event_reply(peer, || Event::Unsupported {
            command: command.into(),
        })
    }

    fn set_audio(&self, filter: AudioFilter, peer: SocketAddr) {
        if self.signal_only {
            tracing::debug!(%peer, "ignoring an audio subscription on a signal-only connection");
            return;
        }
        tracing::info!(%peer, ?filter, "client changed audio subscription");
        *lock(&self.audio) = filter;
    }

    /// Apply a shadow receiver command, `apply` (logged as `action`), to
    /// the client's signal feed subscription; the reply.
    fn tune_shadow(
        &self,
        action: &str,
        apply: impl FnOnce(&SignalSubscription) -> SignalEvent,
        peer: SocketAddr,
    ) -> SignalEvent {
        let reason = if self.feed.is_none() {
            SignalRefusal::NotEnabled
        } else if let Some(subscription) = lock(&self.signal).as_ref() {
            let reply = apply(subscription);
            tracing::info!(%peer, action, accepted = !matches!(reply, SignalEvent::Refused { .. }),
                "client changed the shadow receiver");
            return reply;
        } else {
            SignalRefusal::NoInspection
        };
        tracing::info!(%peer, action, ?reason, "shadow receiver change refused");
        SignalEvent::Refused { reason }
    }

    /// Subscribe to the signal feed, or change the subscription held.
    fn subscribe_signal(
        &self,
        window: trunker_wire::SignalWindow,
        inspect_hz: Option<u64>,
        peer: SocketAddr,
    ) -> Vec<SignalEvent> {
        let Some(feed) = &self.feed else {
            tracing::info!(%peer, "signal feed asked for but not enabled");
            return vec![SignalEvent::Refused {
                reason: SignalRefusal::NotEnabled,
            }];
        };
        let mut signal = lock(&self.signal);
        if let Some(subscription) = signal.as_mut() {
            tracing::info!(%peer, ?window, ?inspect_hz, "client changed its signal feed subscription");
            return subscription.change(window, inspect_hz);
        }
        let subscribed = feed.subscribe(window, inspect_hz);
        tracing::info!(%peer, ?window, ?inspect_hz, accepted = subscribed.subscription.is_some(),
            "client asked for the signal feed");
        *signal = subscribed.subscription;
        subscribed.replies
    }
}

/// One connected client as seen by the hub.
pub struct Client {
    /// Peer address, for logging.
    peer: String,
    /// Outgoing frame queue, drained by the writer thread.
    sender: Sender<SharedFrame>,
    /// Subscriptions, updated by the thread applying its commands.
    subscriptions: Arc<Subscriptions>,
    /// Signal feed frames skipped because its queue was past the
    /// watermark.
    signal_skipped: u64,
    /// Socket, shut down when the client is dropped for misbehaving.
    socket: TcpStream,
    /// Writer thread, joined on server shutdown so queued frames flush.
    writer: JoinHandle<()>,
}

impl Client {
    /// A client whose writer thread drains `sender`'s queue onto `socket`,
    /// receiving what `subscriptions` let through. They are shared with
    /// whichever thread applies the client's commands.
    pub fn new(
        peer: String,
        sender: Sender<SharedFrame>,
        subscriptions: Arc<Subscriptions>,
        socket: TcpStream,
        writer: JoinHandle<()>,
    ) -> Self {
        Self {
            peer,
            sender,
            subscriptions,
            signal_skipped: 0,
            socket,
            writer,
        }
    }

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

/// Connected clients and the calls currently in progress. Every event
/// goes to every client except signal-only ones (#280).
#[derive(Default)]
pub struct Hub {
    clients: BTreeMap<ClientId, Client>,
    /// Identifier for the next registered client.
    next_client_id: u64,
    /// Call id to its encoded `call_start` frame, replayed to late joiners.
    open_calls: BTreeMap<CallId, SharedFrame>,
    /// Supergroup to its patch's encoded `patch_started` frame, replayed
    /// to late joiners before the calls.
    open_patches: BTreeMap<u32, SharedFrame>,
    /// Talkgroup to its clear-the-air alert's encoded
    /// `clear_the_air_started` frame, replayed to late joiners after the
    /// patches and before the calls.
    open_alerts: BTreeMap<u32, SharedFrame>,
    /// Set by [`Hub::close`]; a closed hub registers no new clients.
    closed: bool,
    /// The signal feed new clients may subscribe to (`--signal-debug`).
    signal: Option<Arc<SignalControl>>,
    /// The investigate buffer new clients may save from.
    investigate: Option<InvestigateHandle>,
}

impl Hub {
    /// Apply client `id`'s `frame` to its `subscriptions` and queue the
    /// replies, all under the hub lock: no feed frame is queued between a
    /// subscription and its `info`. Returns `false` if the client broke
    /// the protocol.
    pub fn apply(
        &mut self,
        id: ClientId,
        frame: &Frame,
        subscriptions: &Subscriptions,
        peer: SocketAddr,
    ) -> bool {
        let Applied::Continue(events) = apply_frame(frame, subscriptions, peer) else {
            return false;
        };
        for reply in events.iter().filter_map(reply_frame) {
            self.reply(id, reply);
        }
        true
    }
}

impl Hub {
    /// Let clients subscribe to the signal feed `signal`.
    pub fn set_signal(&mut self, signal: Arc<SignalControl>) {
        self.signal = Some(signal);
    }

    /// Let clients save conversations from the investigate buffer
    /// `investigate` (#236).
    pub fn set_investigate(&mut self, investigate: InvestigateHandle) {
        self.investigate = Some(investigate);
    }

    /// A new connection's subscriptions.
    pub fn new_subscriptions(&self) -> Arc<Subscriptions> {
        Arc::new(Subscriptions {
            investigate: self.investigate.clone(),
            ..Subscriptions::new(self.signal.clone())
        })
    }

    /// A new signal-only connection's subscriptions (#280).
    pub fn new_signal_only_subscriptions(&self) -> Arc<Subscriptions> {
        Arc::new(Subscriptions::signal_only(self.signal.clone()))
    }
}

impl Hub {
    /// Register a client: queue the greeting (the hello and anything else
    /// every connection starts with), the active patches, alerts and the
    /// in-progress calls (none for a signal-only client), then add it.
    ///
    /// Runs under the hub lock, so the client sees every later event exactly
    /// once and never an event for a call before that call's start.
    ///
    /// After [`Hub::close`], or with [`MAX_CLIENTS`] already registered,
    /// the client is refused: its socket is shut down and nothing is
    /// queued. Returns the new client's id, or `None` if it was refused.
    pub fn add_client(&mut self, client: Client, greeting: &[SharedFrame]) -> Option<ClientId> {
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
        if !send_all(&client, greeting) {
            return None;
        }
        // A signal-only client never gets events, so not the open ones.
        if !client.subscriptions.signal_only {
            let replay = self
                .open_patches
                .values()
                .chain(self.open_alerts.values())
                .chain(self.open_calls.values());
            if !send_all(&client, replay) {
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
    pub fn call_started(&mut self, call_id: CallId, frame: SharedFrame) {
        self.open_calls.insert(call_id, frame.clone());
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

    /// Send a patch change of `supergroup` to every client, and replay
    /// `replay` (the patch's `patch_started` with its current members) to
    /// clients that join later, or nothing once the patch has ended.
    pub fn patch_changed(
        &mut self,
        supergroup: u32,
        replay: Option<SharedFrame>,
        frame: SharedFrame,
    ) {
        set_replay(&mut self.open_patches, supergroup, replay);
        self.broadcast(&frame);
    }

    /// Send a clear-the-air change of `talkgroup` to every client, and
    /// replay `replay` (the alert's `clear_the_air_started`) to clients
    /// that join later, or nothing once the alert has ended.
    pub fn clear_the_air_changed(
        &mut self,
        talkgroup: u32,
        replay: Option<SharedFrame>,
        frame: SharedFrame,
    ) {
        set_replay(&mut self.open_alerts, talkgroup, replay);
        self.broadcast(&frame);
    }

    /// Whether any client is subscribed to `system` and any of
    /// `talkgroups`, so that a call's audio is worth encoding.
    pub fn wants_audio(&self, system: &str, talkgroups: &[u32]) -> bool {
        self.clients
            .values()
            .any(|client| client.subscriptions.wants_audio(system, talkgroups))
    }

    /// Send an audio frame of a call to clients subscribed to `system` and
    /// any of `talkgroups`: the call's own and its patch's members.
    pub fn send_audio(&mut self, system: &str, talkgroups: &[u32], frame: &SharedFrame) {
        self.clients.retain(|_, client| {
            if !client.subscriptions.wants_audio(system, talkgroups) {
                return true;
            }
            try_send(client, frame)
        });
    }

    /// Queue a reply to one client's command. Going through the hub, a
    /// reply never holds a queue open: a client already removed gets
    /// none. A reply that does not fit is dropped like a skipped feed
    /// frame, and never drops the client; it can ask again.
    pub fn reply(&mut self, id: ClientId, frame: SharedFrame) {
        if let Some(client) = self.clients.get(&id) {
            let _ = client.sender.try_send(frame);
        }
    }

    /// Whether any client gets `output` of the signal feed.
    pub fn wants_signal(&self, output: &SignalOutput) -> bool {
        self.clients
            .values()
            .any(|client| client.subscriptions.wants_signal(output))
    }

    /// Send a signal feed frame (`output`, encoded) to the clients it is
    /// for. A client past [`SIGNAL_QUEUE_WATERMARK`] skips it; none is
    /// ever dropped for it.
    pub fn send_signal(&mut self, output: &SignalOutput, frame: &SharedFrame) {
        for client in self.clients.values_mut() {
            if !client.subscriptions.wants_signal(output) {
                continue;
            }
            let queued = client.sender.len() < SIGNAL_QUEUE_WATERMARK
                && client.sender.try_send(frame.clone()).is_ok();
            if !queued {
                client.signal_skipped += 1;
                tracing::debug!(peer = %client.peer, skipped = client.signal_skipped,
                    "signal feed frame skipped: client lagging");
            }
        }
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
            .map(Client::into_closing_writer)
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
            .map(|client| lock(&client.subscriptions.audio).clone())
            .collect()
    }

    /// Number of connected clients.
    #[cfg(test)]
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// Send an event frame to every client but the signal-only ones,
    /// dropping any that cannot take it.
    fn broadcast(&mut self, frame: &SharedFrame) {
        self.clients
            .retain(|_, client| client.subscriptions.signal_only || try_send(client, frame));
    }
}

/// Queue `frames` for one client; on the first failure disconnect it and
/// return false.
fn send_all<'a>(client: &Client, frames: impl IntoIterator<Item = &'a SharedFrame>) -> bool {
    frames.into_iter().all(|frame| try_send(client, frame))
}

/// Queue a frame for one client; on failure disconnect it and return false.
fn try_send(client: &Client, frame: &SharedFrame) -> bool {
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
pub fn accept_loop(
    listener: TcpListener,
    hub: &Mutex<Hub>,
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
    greeting: &[SharedFrame],
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let peer = stream.peer_addr()?;
    let (sender, receiver) = bounded(CLIENT_QUEUE_FRAMES);
    let subscriptions = lock(hub).new_subscriptions();
    let reader_stream = stream.try_clone()?;

    let writer_stream = stream.try_clone()?;
    let writer = thread::Builder::new()
        .name(format!("wire-write-{peer}"))
        .spawn(move || write_loop(writer_stream, &receiver, HEARTBEAT_INTERVAL))?;

    let client = Client::new(
        peer.to_string(),
        sender,
        Arc::clone(&subscriptions),
        stream,
        writer,
    );
    let Some(id) = lock(hub).add_client(client, greeting) else {
        return Ok(());
    };
    let reader_hub = Arc::clone(hub);
    let reader = thread::Builder::new()
        .name(format!("wire-read-{peer}"))
        .spawn(move || {
            read_loop(reader_stream, peer, |frame| {
                lock(&reader_hub).apply(id, frame, &subscriptions, peer)
            });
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

/// Hand the client's frames to `apply` until it disconnects or `apply`
/// says to drop it (returns `false`).
fn read_loop(mut stream: TcpStream, peer: SocketAddr, mut apply: impl FnMut(&Frame) -> bool) {
    loop {
        match read_frame(&mut stream) {
            Ok(frame) if apply(&frame) => {}
            Ok(_) => break,
            Err(error) => {
                tracing::debug!(%peer, %error, "wire client read ended");
                break;
            }
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

/// What applying a client frame came to.
#[derive(Debug, PartialEq)]
pub enum Applied {
    /// Keep the connection, and send the client these replies.
    Continue(Vec<ClientReply>),
    /// The client broke the protocol: disconnect it.
    Disconnect,
}

/// Apply one client frame to its subscriptions.
///
/// Heartbeats (a client's way to say it is alive where it cannot send
/// WebSocket pings) and frames of kinds this version does not know are
/// skipped; the server-only kinds are a protocol violation. A command
/// frame whose JSON does not parse is ignored and the subscriptions are
/// kept. Both wire transports use it: TCP here, WebSocket in the web
/// server.
pub fn apply_frame(frame: &Frame, subscriptions: &Subscriptions, peer: SocketAddr) -> Applied {
    match frame.kind {
        FrameKind::Command => {}
        FrameKind::Heartbeat => return Applied::Continue(Vec::new()),
        FrameKind::Unknown(byte) => {
            tracing::debug!(%peer, kind = byte, "skipping client frame of unknown kind");
            return Applied::Continue(Vec::new());
        }
        kind => {
            tracing::warn!(%peer, ?kind, "client sent a server-only frame; disconnecting");
            return Applied::Disconnect;
        }
    }
    match frame.json::<Command>(FrameKind::Command) {
        Ok(command) => Applied::Continue(subscriptions.apply(command, peer)),
        Err(error) => {
            tracing::warn!(%peer, %error, "ignoring malformed command; subscription unchanged");
            Applied::Continue(Vec::new())
        }
    }
}

/// A signal feed event as a complete frame, or `None` (logged) if it
/// cannot be encoded.
pub fn signal_event_frame(event: &SignalEvent) -> Option<SharedFrame> {
    encode_json(FrameKind::SignalEvent, event)
}

/// A reply as a complete frame of its kind, or `None` (logged) if it
/// cannot be encoded.
pub fn reply_frame(reply: &ClientReply) -> Option<SharedFrame> {
    match reply {
        ClientReply::Event(event) => encode_json(FrameKind::Event, event),
        ClientReply::Signal(event) => signal_event_frame(event),
    }
}

/// A JSON message as a complete frame of `kind`, or `None` (logged) if it
/// cannot be encoded.
fn encode_json(kind: FrameKind, message: &impl serde::Serialize) -> Option<SharedFrame> {
    let mut bytes = Vec::new();
    let written = serde_json::to_vec(message)
        .map_err(trunker_wire::WireError::from)
        .and_then(|payload| write_frame(&mut bytes, kind, &payload));
    match written {
        Ok(()) => Some(Arc::from(bytes)),
        Err(error) => {
            tracing::warn!(?kind, %error, "cannot encode a reply to a client");
            None
        }
    }
}

/// Ask `investigate`, the investigate buffer if the server has one, to
/// save the conversation of call `call_id`'s talkgroup (#236), and say
/// how it went. Both protocols' requests come here: trunker-wire's
/// `investigate` command and web protocol v1's request.
pub fn investigate_reply(
    investigate: Option<&InvestigateHandle>,
    call_id: CallId,
) -> InvestigateReply {
    let result = investigate.ok_or(SaveRefusal::Off).and_then(|investigate| {
        investigate.request_save(trunker::call_tracker::CallId::new(call_id.0))
    });
    match result {
        Ok(accepted) => InvestigateReply {
            call_id,
            accepted: true,
            bundle: Some(accepted.bundle),
            talkgroup: Some(u32::from(accepted.talkgroup.value())),
            reason: None,
        },
        Err(refusal) => {
            tracing::info!(call_id = call_id.0, reason = %refusal, "investigation refused");
            InvestigateReply {
                call_id,
                accepted: false,
                bundle: None,
                talkgroup: None,
                reason: Some(refusal.to_string()),
            }
        }
    }
}

/// Keep `replay` as `key`'s frame for late joiners, or forget `key` when
/// there is none.
fn set_replay(replays: &mut BTreeMap<u32, SharedFrame>, key: u32, replay: Option<SharedFrame>) {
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
    fn test_client(filter: AudioFilter) -> (Client, Receiver<SharedFrame>, Arc<Subscriptions>) {
        test_client_of(filter, None)
    }

    /// [`test_client`] of a server with the signal feed `feed`.
    fn test_client_of(
        filter: AudioFilter,
        feed: Option<Arc<SignalControl>>,
    ) -> (Client, Receiver<SharedFrame>, Arc<Subscriptions>) {
        let subscriptions = Arc::new(Subscriptions::new(feed));
        *lock(&subscriptions.audio) = filter;
        test_client_with(subscriptions)
    }

    /// [`test_client`] with `subscriptions`.
    fn test_client_with(
        subscriptions: Arc<Subscriptions>,
    ) -> (Client, Receiver<SharedFrame>, Arc<Subscriptions>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let (sender, receiver) = bounded(CLIENT_QUEUE_FRAMES);
        let client = Client::new(
            "test".into(),
            sender,
            Arc::clone(&subscriptions),
            socket,
            thread::spawn(|| {}),
        );
        (client, receiver, subscriptions)
    }

    /// Subscriptions with the audio filter `filter`.
    fn subscriptions(filter: AudioFilter) -> Subscriptions {
        let subscriptions = Subscriptions::new(None);
        *lock(&subscriptions.audio) = filter;
        subscriptions
    }

    /// Whether applying `frame` keeps the connection.
    fn keeps(frame: &Frame, subscriptions: &Subscriptions) -> bool {
        matches!(
            apply_frame(frame, subscriptions, test_peer()),
            Applied::Continue(_)
        )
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
        let subscriptions = subscriptions(AudioFilter::All);
        subscriptions.apply(Command::Subscribe { targets: vec![] }, test_peer());
        assert!(!subscriptions.wants_audio("srrcs", &[100]));
    }

    #[test]
    fn subscribe_all_command_maps_to_all() {
        let subscriptions = subscriptions(AudioFilter::Targets(vec![]));
        subscriptions.apply(Command::SubscribeAll, test_peer());
        assert_eq!(*lock(&subscriptions.audio), AudioFilter::All);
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
        for talkgroup in [100, 200] {
            let targets = vec![target("srrcs", talkgroup)];
            filter.apply(Command::Subscribe { targets }, test_peer());
        }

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
        *lock(&filter.audio) = AudioFilter::All;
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
        let filter = subscriptions(AudioFilter::All);
        let json = r#"{"type":"subscribe","targets":[{"system":"srrcs","talkgroup":42}]}"#;
        assert!(keeps(&command_frame(json), &filter));
        assert_eq!(
            *lock(&filter.audio),
            AudioFilter::Targets(vec![target("srrcs", 42)])
        );
    }

    #[test]
    fn malformed_and_unknown_commands_keep_the_previous_filter() {
        let previous = AudioFilter::Targets(vec![target("srrcs", 42)]);
        let filter = subscriptions(previous.clone());
        for json in [
            r#"{"type":"subscribe"}"#,
            "not json",
            r#"{"type":"bogus"}"#,
            r#"{"type":"signal_unsubscribe"}"#,
        ] {
            assert_eq!(
                apply_frame(&command_frame(json), &filter, test_peer()),
                Applied::Continue(Vec::new()),
                "{json}"
            );
            assert_eq!(*lock(&filter.audio), previous, "{json}");
        }
    }

    #[test]
    fn server_only_frames_disconnect() {
        let filter = subscriptions(AudioFilter::All);
        for (kind, payload) in [
            (FrameKind::Audio, vec![0; 12]),
            (FrameKind::Event, b"{\"type\":\"call_end\"}".to_vec()),
            (FrameKind::Hello, b"{}".to_vec()),
            (
                FrameKind::SignalEvent,
                b"{\"type\":\"log\",\"entries\":[]}".to_vec(),
            ),
            (FrameKind::SignalData, vec![1; 9]),
        ] {
            let frame = Frame { kind, payload };
            assert!(!keeps(&frame, &filter), "{kind:?}");
        }
    }

    #[test]
    fn a_client_heartbeat_is_skipped_and_filter_kept() {
        let previous = AudioFilter::Targets(vec![target("srrcs", 42)]);
        let filter = subscriptions(previous.clone());
        let frame = Frame {
            kind: FrameKind::Heartbeat,
            payload: Vec::new(),
        };
        assert!(keeps(&frame, &filter));
        assert_eq!(*lock(&filter.audio), previous);
    }

    #[test]
    fn unknown_kind_frame_is_skipped_and_filter_kept() {
        let previous = AudioFilter::Targets(vec![target("srrcs", 42)]);
        let filter = subscriptions(previous.clone());
        let frame = Frame {
            kind: FrameKind::Unknown(0x7F),
            payload: b"{\"type\":\"subscribe_all\"}".to_vec(),
        };
        assert!(keeps(&frame, &filter));
        assert_eq!(*lock(&filter.audio), previous);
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
                connect_client(stream, &accept_hub, std::slice::from_ref(&hello))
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
                connect_client(stream, &accept_hub, std::slice::from_ref(&hello))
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
        connect_client(server_side, hub, &[frame(1)]).unwrap();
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
        connect_client(server_side, &hub, &[frame(1)]).unwrap();
        assert_eq!(lock(&hub).client_count(), 1);

        server_probe.shutdown(Shutdown::Write).unwrap();
        lock(&hub).call_started(CallId(1), frame(2));

        let deadline = Instant::now() + WRITE_TIMEOUT;
        while lock(&hub).client_count() > 0 {
            assert!(Instant::now() < deadline, "client never reaped");
            thread::sleep(JOIN_POLL_INTERVAL);
        }
    }

    // --- Signal feed (--signal-debug) ---

    use trunker::p25::types::Frequency;
    use trunker::sdr::passband::Passband;
    use trunker::signal::{MAX_SUBSCRIBERS, SignalSetup};
    use trunker_wire::{
        InspectState, LoopProfile, LoopReadouts, SignalInspect, SignalModulation, SignalTable,
        SignalWindow, SpectrumRow,
    };

    const CENTER_HZ: u64 = 851_000_000;
    const INSPECTED_HZ: u64 = CENTER_HZ + 12_500;

    fn signal_feed() -> Arc<SignalControl> {
        let setup = SignalSetup {
            system: "srrcs".into(),
            device: "file".into(),
            sample_rate: 96_000,
            center: Frequency::from_hz(CENTER_HZ),
            passband: Passband::Flat,
            modulation: trunker::pipeline::Modulation::Cqpsk,
        };
        Arc::new(SignalControl::new(setup).unwrap())
    }

    fn signal_subscribe(window: SignalWindow, inspect_hz: Option<u64>) -> Command {
        Command::SignalSubscribe { window, inspect_hz }
    }

    /// The `type` of each reply.
    fn reply_types(replies: &[ClientReply]) -> Vec<String> {
        let type_of = |json: serde_json::Value| json["type"].as_str().unwrap().to_owned();
        replies
            .iter()
            .map(|reply| match reply {
                ClientReply::Signal(SignalEvent::Refused { reason }) => {
                    format!("refused {reason:?}")
                }
                ClientReply::Signal(other) => type_of(serde_json::to_value(other).unwrap()),
                ClientReply::Event(event) => type_of(serde_json::to_value(event).unwrap()),
            })
            .collect()
    }

    fn inspect(frequency_hz: u64, window: Option<SignalWindow>) -> SignalOutput {
        SignalOutput::Inspect {
            window,
            inspect: Box::new(SignalInspect {
                stream_ms: 0,
                frequency_hz,
                state: InspectState::Receiving,
                profile: LoopProfile::Voice,
                modulation: SignalModulation::Cqpsk,
                readouts: LoopReadouts::default(),
                constellation: Vec::new(),
                eye: Vec::new(),
                frames: None,
                sync: None,
                shadow: None,
            }),
        }
    }

    fn table(window: SignalWindow) -> SignalOutput {
        SignalOutput::Table(SignalTable {
            stream_ms: 0,
            window,
            coverage_s: 1,
            receiver: trunker_wire::ReceiverStrip {
                sdr_overflows: None,
                adc_overloads: None,
                dropped_iq_batches: 0,
                lo_ppm: None,
                investigate: None,
                voice_channels: 0,
            },
            rows: Vec::new(),
        })
    }

    fn spectrum() -> SignalOutput {
        SignalOutput::Spectrum(SpectrumRow {
            stream_ms: 0,
            levels: vec![0; 4],
        })
    }

    #[test]
    fn a_signal_subscribe_without_the_flag_is_refused_not_enabled() {
        let subscriptions = subscriptions(AudioFilter::All);
        let replies = subscriptions.apply(
            signal_subscribe(SignalWindow::ThirtySeconds, None),
            test_peer(),
        );
        assert_eq!(reply_types(&replies), ["refused NotEnabled"]);
        assert!(!subscriptions.wants_signal(&spectrum()));
        assert_eq!(*lock(&subscriptions.audio), AudioFilter::All, "audio kept");
    }

    #[test]
    fn signal_subscribers_are_capped_and_a_resubscribe_changes_in_place() {
        let feed = signal_feed();
        let clients: Vec<Subscriptions> = (0..MAX_SUBSCRIBERS)
            .map(|_| Subscriptions::new(Some(Arc::clone(&feed))))
            .collect();
        for client in &clients {
            let replies = client.apply(
                signal_subscribe(SignalWindow::FiveMinutes, None),
                test_peer(),
            );
            assert_eq!(reply_types(&replies), ["info", "log"]);
        }
        // Subscribing again changes the client's own subscription in
        // place: it never counts against the cap, and the client already
        // has the log's backlog.
        let again = clients[0].apply(signal_subscribe(SignalWindow::OneHour, None), test_peer());
        assert_eq!(reply_types(&again), ["info"]);
        assert_eq!(feed.subscriber_count(), MAX_SUBSCRIBERS);

        let late = Subscriptions::new(Some(Arc::clone(&feed)));
        let replies = late.apply(signal_subscribe(SignalWindow::OneHour, None), test_peer());
        assert_eq!(reply_types(&replies), ["refused Busy"]);
        assert!(!late.wants_signal(&spectrum()));

        let far = CENTER_HZ + 60_000;
        clients[1].apply(Command::SignalUnsubscribe, test_peer());
        let replies = late.apply(
            signal_subscribe(SignalWindow::OneHour, Some(far)),
            test_peer(),
        );
        assert_eq!(
            reply_types(&replies),
            ["refused OutOfBand", "info", "log"],
            "the band feed goes on without the inspection"
        );
    }

    /// A signal-only client (#280) gets its greeting and the signal feed
    /// it subscribes to, and nothing else: no replay of open patches,
    /// alerts or calls, no events and no audio, even after asking for
    /// every call's audio. A client beside it gets everything.
    #[test]
    fn a_signal_only_client_gets_no_events_and_no_audio() {
        let mut hub = Hub::default();
        hub.set_signal(signal_feed());
        hub.call_started(CallId(1), frame(10));
        hub.patch_changed(3571, Some(frame(30)), frame(30));
        hub.clear_the_air_changed(4101, Some(frame(50)), frame(50));
        let (signal, signal_rx, only) = test_client_with(hub.new_signal_only_subscriptions());
        let (plain, plain_rx, _) = test_client_with(hub.new_subscriptions());
        hub.add_client(signal, &[frame(1)]).unwrap();
        hub.add_client(plain, &[frame(1)]).unwrap();
        for command in [
            Command::SubscribeAll,
            Command::Subscribe {
                targets: vec![target("srrcs", 100)],
            },
        ] {
            assert!(only.apply(command, test_peer()).is_empty());
            assert!(
                !only.wants_audio("srrcs", &[100]),
                "no audio, whatever it asks"
            );
        }
        let replies = only.apply(
            signal_subscribe(SignalWindow::ThirtySeconds, None),
            test_peer(),
        );
        assert_eq!(reply_types(&replies), ["info", "log"]);

        hub.call_started(CallId(2), frame(20));
        hub.call_updated(CallId(1), frame(12), frame(13));
        hub.send_audio("srrcs", &[100], &frame(3));
        hub.call_ended(CallId(1), frame(11));
        hub.patch_changed(3571, None, frame(31));
        hub.clear_the_air_changed(4101, None, frame(51));
        hub.send_signal(&spectrum(), &frame(7));
        assert_eq!(received(&signal_rx), [1, 7]);
        assert_eq!(
            received(&plain_rx),
            [1, 30, 50, 10, 20, 13, 3, 11, 31, 51],
            "the other client unchanged"
        );
        assert_eq!(hub.client_count(), 2, "nobody dropped");
    }

    /// A signal-only client on a server without the feed is refused like
    /// any other, and gets no audio even if its filter were opened.
    #[test]
    fn a_signal_only_client_without_the_feed_is_refused_and_never_gets_audio() {
        let hub: Hub = Hub::default();
        let only = hub.new_signal_only_subscriptions();
        let replies = only.apply(
            signal_subscribe(SignalWindow::ThirtySeconds, None),
            test_peer(),
        );
        assert_eq!(reply_types(&replies), ["refused NotEnabled"]);

        *lock(&only.audio) = AudioFilter::All;
        assert!(!only.wants_audio("srrcs", &[100]), "the flag decides");
    }

    #[test]
    fn unsubscribe_and_disconnect_end_the_signal_subscription() {
        let feed = signal_feed();
        let mut hub = Hub::default();
        let (client, _receiver, subscriptions) =
            test_client_of(AudioFilter::All, Some(Arc::clone(&feed)));
        let id = hub.add_client(client, &[]).unwrap();
        let subscribe = signal_subscribe(SignalWindow::ThirtySeconds, None);
        subscriptions.apply(subscribe.clone(), test_peer());
        assert_eq!(feed.subscriber_count(), 1);
        subscriptions.apply(Command::SignalUnsubscribe, test_peer());
        assert_eq!(feed.subscriber_count(), 0, "unsubscribed");

        subscriptions.apply(subscribe, test_peer());
        assert_eq!(feed.subscriber_count(), 1);
        hub.remove_client(id);
        drop(subscriptions);
        assert_eq!(feed.subscriber_count(), 0, "gone with the connection");
    }

    #[test]
    fn signal_frames_go_by_window_and_inspected_channel() {
        let feed = signal_feed();
        let mut hub = Hub::default();
        let (watching, watching_queue, watching_subs) =
            test_client_of(AudioFilter::All, Some(Arc::clone(&feed)));
        let (band, band_queue, band_subs) =
            test_client_of(AudioFilter::All, Some(Arc::clone(&feed)));
        let (plain, plain_queue, _) = test_client_of(AudioFilter::All, Some(Arc::clone(&feed)));
        hub.add_client(watching, &[]);
        hub.add_client(band, &[]);
        hub.add_client(plain, &[]);
        watching_subs.apply(
            signal_subscribe(SignalWindow::ThirtySeconds, Some(INSPECTED_HZ)),
            test_peer(),
        );
        band_subs.apply(
            signal_subscribe(SignalWindow::FiveMinutes, None),
            test_peer(),
        );

        let outputs = [
            (spectrum(), 1),
            (table(SignalWindow::ThirtySeconds), 2),
            (table(SignalWindow::FiveMinutes), 3),
            (inspect(INSPECTED_HZ, None), 4),
            (inspect(INSPECTED_HZ, Some(SignalWindow::ThirtySeconds)), 5),
            (inspect(INSPECTED_HZ, Some(SignalWindow::FiveMinutes)), 6),
            (inspect(INSPECTED_HZ + 6_250, None), 7),
            (SignalOutput::Log(Vec::new()), 8),
        ];
        for (output, byte) in &outputs {
            assert_eq!(hub.wants_signal(output), *byte != 6 && *byte != 7, "{byte}");
            hub.send_signal(output, &frame(*byte));
        }
        assert_eq!(received(&watching_queue), [1, 2, 4, 5, 8]);
        assert_eq!(received(&band_queue), [1, 3, 8]);
        assert!(
            received(&plain_queue).is_empty(),
            "no subscription, no feed"
        );
    }

    #[test]
    fn a_lagging_client_skips_signal_frames_and_keeps_its_audio() {
        let feed = signal_feed();
        let mut hub = Hub::default();
        let (client, queue, subscriptions) =
            test_client_of(AudioFilter::All, Some(Arc::clone(&feed)));
        hub.add_client(client, &[]);
        subscriptions.apply(
            signal_subscribe(SignalWindow::ThirtySeconds, None),
            test_peer(),
        );
        for _ in 0..SIGNAL_QUEUE_WATERMARK {
            hub.send_audio("srrcs", &[100], &frame(1));
        }
        hub.send_signal(&spectrum(), &frame(2));
        assert_eq!(hub.client_count(), 1, "skipped, not dropped");
        hub.send_audio("srrcs", &[100], &frame(3));
        let backlog = received(&queue);
        assert_eq!(backlog.len(), SIGNAL_QUEUE_WATERMARK + 1);
        assert!(!backlog.contains(&2), "the row was skipped");
        assert_eq!(backlog.last(), Some(&3), "audio still queued");

        hub.send_signal(&spectrum(), &frame(4));
        assert_eq!(received(&queue), [4], "drained: the next row arrives");
    }

    /// On TCP the hub applies a command and queues its replies under one
    /// lock, so no feed frame lands between a subscription and its `info`.
    #[test]
    fn the_hub_queues_a_subscribes_replies_with_it() {
        let feed = signal_feed();
        let mut hub = Hub::default();
        let (client, queue, subscriptions) =
            test_client_of(AudioFilter::All, Some(Arc::clone(&feed)));
        let id = hub.add_client(client, &[]).unwrap();
        let json = r#"{"type":"signal_subscribe","window":"30s"}"#;
        assert!(hub.apply(id, &command_frame(json), &subscriptions, test_peer()));
        assert_eq!(feed.subscriber_count(), 1);
        let replies: Vec<SignalEvent> = queue
            .try_iter()
            .map(|frame| {
                let frame = read_frame(&mut &frame[..]).unwrap();
                frame.json(FrameKind::SignalEvent).unwrap()
            })
            .collect();
        assert!(matches!(
            replies[..],
            [SignalEvent::Info(_), SignalEvent::Log { .. }]
        ));
        let audio = Frame {
            kind: FrameKind::Audio,
            payload: vec![0; 12],
        };
        assert!(
            !hub.apply(id, &audio, &subscriptions, test_peer()),
            "dropped"
        );
    }

    fn signal_tune(param: &str, value: f64) -> Command {
        Command::SignalTune {
            param: param.into(),
            value,
        }
    }

    /// Tunes need the flag, then a subscription inspecting a channel; one
    /// client owns the session until it resets, and the refusals say why.
    #[test]
    fn shadow_tunes_go_to_the_inspecting_subscription() {
        let tune = || signal_tune("costas.alpha", 0.02);
        let disabled = subscriptions(AudioFilter::All);
        assert_eq!(
            reply_types(&disabled.apply(tune(), test_peer())),
            ["refused NotEnabled"]
        );
        assert_eq!(
            reply_types(&disabled.apply(Command::SignalTuneReset, test_peer())),
            ["refused NotEnabled"]
        );

        let feed = signal_feed();
        let owner = Subscriptions::new(Some(Arc::clone(&feed)));
        assert_eq!(
            reply_types(&owner.apply(tune(), test_peer())),
            ["refused NoInspection"],
            "not subscribed"
        );
        owner.apply(
            signal_subscribe(SignalWindow::ThirtySeconds, None),
            test_peer(),
        );
        assert_eq!(
            reply_types(&owner.apply(tune(), test_peer())),
            ["refused NoInspection"],
            "the band only"
        );
        let inspect = signal_subscribe(SignalWindow::ThirtySeconds, Some(INSPECTED_HZ));
        owner.apply(inspect.clone(), test_peer());
        assert_eq!(reply_types(&owner.apply(tune(), test_peer())), ["shadow"]);
        assert_eq!(
            reply_types(&owner.apply(signal_tune("costas.beta", 0.001), test_peer())),
            ["refused UnknownParam"]
        );
        assert_eq!(
            reply_types(&owner.apply(signal_tune("costas.alpha", 1.0), test_peer())),
            ["refused OutOfRange"]
        );

        let other = Subscriptions::new(Some(Arc::clone(&feed)));
        other.apply(inspect, test_peer());
        assert_eq!(
            reply_types(&other.apply(tune(), test_peer())),
            ["refused ShadowBusy"]
        );
        let reset = owner.apply(Command::SignalTuneReset, test_peer());
        assert!(matches!(
            &reset[..],
            [ClientReply::Signal(SignalEvent::Shadow(session))]
                if !session.active && session.overrides.is_empty()
        ));
        assert_eq!(reply_types(&other.apply(tune(), test_peer())), ["shadow"]);
        other.apply(Command::SignalUnsubscribe, test_peer());
        assert_eq!(
            reply_types(&owner.apply(tune(), test_peer())),
            ["shadow"],
            "free once its owner left"
        );
    }

    #[test]
    fn a_signal_subscribe_frame_replies_with_its_events() {
        let subscriptions = Subscriptions::new(Some(signal_feed()));
        let json = r#"{"type":"signal_subscribe","window":"30s","inspect_hz":851012500}"#;
        let Applied::Continue(replies) =
            apply_frame(&command_frame(json), &subscriptions, test_peer())
        else {
            panic!("kept");
        };
        assert_eq!(reply_types(&replies), ["info", "log"]);
        let frame = reply_frame(&replies[0]).unwrap();
        let decoded = read_frame(&mut &frame[..]).unwrap();
        assert_eq!(decoded.kind, FrameKind::SignalEvent);
        let event: SignalEvent = decoded.json(FrameKind::SignalEvent).unwrap();
        assert_eq!(ClientReply::Signal(event), replies[0]);
    }

    /// The one event a command's reply is, decoded from its frame.
    fn reply_event(subscriptions: &Subscriptions, json: &str) -> Event {
        let Applied::Continue(replies) =
            apply_frame(&command_frame(json), subscriptions, test_peer())
        else {
            panic!("kept");
        };
        let [reply] = &replies[..] else {
            panic!("one reply: {replies:?}");
        };
        let frame = reply_frame(reply).unwrap();
        let decoded = read_frame(&mut &frame[..]).unwrap();
        decoded.json(FrameKind::Event).unwrap()
    }

    #[test]
    fn an_investigate_without_the_buffer_is_refused_to_its_sender() {
        let subscriptions = subscriptions(AudioFilter::All);
        let reply = reply_event(&subscriptions, r#"{"type":"investigate","call_id":7}"#);
        assert_eq!(
            reply,
            Event::InvestigateReply(InvestigateReply {
                call_id: CallId(7),
                accepted: false,
                bundle: None,
                talkgroup: None,
                reason: Some(SaveRefusal::Off.to_string()),
            })
        );
    }

    #[test]
    fn the_gateways_commands_are_unsupported() {
        let subscriptions = subscriptions(AudioFilter::All);
        for (json, command) in [
            (r#"{"type":"authenticate","token":"t"}"#, "authenticate"),
            (r#"{"type":"profile_get"}"#, "profile_get"),
            (
                r#"{"type":"profile_put","base_version":0,"settings":{}}"#,
                "profile_put",
            ),
        ] {
            assert_eq!(
                reply_event(&subscriptions, json),
                Event::Unsupported {
                    command: command.into()
                },
                "{json}"
            );
        }
        assert_eq!(*lock(&subscriptions.audio), AudioFilter::All, "kept");
    }

    #[test]
    fn a_signal_only_connection_gets_no_event_replies() {
        let hub: Hub = Hub::default();
        let only = hub.new_signal_only_subscriptions();
        for json in [
            r#"{"type":"investigate","call_id":7}"#,
            r#"{"type":"authenticate","token":"t"}"#,
            r#"{"type":"profile_get"}"#,
        ] {
            assert_eq!(
                apply_frame(&command_frame(json), &only, test_peer()),
                Applied::Continue(Vec::new()),
                "{json}"
            );
        }
    }
}
