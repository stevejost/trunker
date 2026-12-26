//! The gateway's state: the engine link, what the engine has said, and
//! the connected clients, all behind one lock.
//!
//! Every connection's thread calls in here with what its peer sent; the
//! state decides who gets what and queues it. Queues are bounded and
//! nothing in here waits on a socket: a client whose queue is full is
//! dropped, so a slow client never holds up the engine link or the other
//! clients.
//!
//! One engine at a time (one system per gateway). An engine that connects
//! while another is linked replaces it. When the engine goes away, every
//! open call, patch and alert is ended for the clients, who stay
//! connected; a reconnecting engine replays what is still open, and its
//! hello must match the one clients were greeted with, or they are closed
//! to reconnect and be greeted anew.
//!
//! Where signing in is needed (#204), a client gets the hello alone until
//! [`Gateway::sign_in`]; the token itself is checked elsewhere, without
//! the lock.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Sender, TrySendError};
use trunker_wire::{
    AudioFormat, AudioPacket, CallId, Command, EngineStatus, Event, Frame, FrameKind,
    GatewayStatus, Hello, InvestigateReply, PROTOCOL_NAME, PROTOCOL_VERSION, Role, SignalEvent,
    SignalRefusal, Target,
};

use crate::book::Book;
use crate::content::{for_listener, sees_unit_ids};
use crate::history::{Counts, History};
use crate::metrics::Metrics;
use crate::usage::{Meter, Totals, millis, network_bytes};
use crate::{SharedFrame, encode, event_frame, lock};

/// Most clients signed in at once, those whose stored role is still being
/// read included (or connected, where there is no signing in); more are
/// refused with 503.
pub const MAX_CLIENTS: usize = 64;

/// Most clients without an accepted token, counted apart from
/// [`MAX_CLIENTS`] so that they never keep a signed-in client out. One more
/// takes the place of the oldest: a client that means to sign in does so a
/// round trip after it connects, so idle ones cannot hold these places.
pub const MAX_UNSIGNED_CLIENTS: usize = 16;

/// Most connections of one user: a phone, a tablet and a browser, and as
/// many again that lost their network and are not yet missed (30 s). One
/// more is refused rather than replacing the oldest, whose client would
/// reconnect and push out the next, for ever.
pub const MAX_CLIENTS_PER_USER: usize = 6;

/// Frames a client's queue holds before the client is dropped: the
/// engine's own per-client queue, about 0.45 s of every call's audio at
/// SRRCS's peak.
pub const CLIENT_QUEUE_FRAMES: usize = 240;

/// Commands queued for the engine at most; past it a command is refused.
pub const ENGINE_QUEUE_FRAMES: usize = 16;

/// Most targets in one `subscribe`; a longer list is refused, and
/// `subscribe_all` is there for more.
pub const MAX_SUBSCRIBE_TARGETS: usize = 512;

/// Investigate requests waiting for the engine's reply at most; past it
/// one is refused at once.
const MAX_PENDING_INVESTIGATIONS: usize = 64;

/// Identifier of one client connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClientId(u64);

/// Identifier of one engine connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineId(u64);

/// Which calls' audio a client receives. Events are never filtered by it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AudioFilter {
    /// Every call's (the default for new connections).
    All,
    /// Only calls on these talkgroups, by system.
    Targets(HashMap<String, HashSet<u32>>),
}

impl AudioFilter {
    /// Only calls on `targets`.
    fn only(targets: Vec<Target>) -> Self {
        let mut systems: HashMap<String, HashSet<u32>> = HashMap::new();
        for target in targets {
            systems
                .entry(target.system)
                .or_default()
                .insert(target.talkgroup);
        }
        Self::Targets(systems)
    }

    /// Number of targets chosen; `None` for all calls.
    fn target_count(&self) -> Option<usize> {
        match self {
            Self::All => None,
            Self::Targets(systems) => Some(systems.values().map(HashSet::len).sum()),
        }
    }

    /// Whether a call on `system` with `talkgroups` (its own and its
    /// patch's members) passes.
    fn wants(&self, system: &str, talkgroups: &[u32]) -> bool {
        match self {
            Self::All => true,
            Self::Targets(systems) => systems.get(system).is_some_and(|wanted| {
                talkgroups
                    .iter()
                    .any(|talkgroup| wanted.contains(talkgroup))
            }),
        }
    }

    /// Whether no call passes.
    fn is_silent(&self) -> bool {
        matches!(self, Self::Targets(targets) if targets.is_empty())
    }
}

/// A connection's outgoing side: its queue, and its socket to cut it off.
pub struct Outlet {
    /// Peer address, for logging.
    pub peer: String,
    /// Frames for the connection's thread to write.
    pub sender: Sender<SharedFrame>,
    /// The socket, shut down when the connection is dropped for lagging
    /// or replaced.
    pub socket: TcpStream,
}

impl Outlet {
    /// Queue `frame`; false if the queue is full or gone.
    fn send(&self, frame: &SharedFrame) -> bool {
        match self.sender.try_send(frame.clone()) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                tracing::warn!(peer = %self.peer, queue_frames = self.sender.capacity(),
                    "connection too slow, its queue is full; disconnecting");
                self.cut();
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// Shut the socket down, waking the connection's thread.
    fn cut(&self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

/// A connected client.
struct Client {
    outlet: Outlet,
    audio: AudioFilter,
    /// What the user may do; `None` until signed in, and until then the
    /// client gets nothing but the hello.
    role: Option<Role>,
    /// Whose it is, from [`Gateway::token_accepted`] on, and what is sent.
    meter: Meter,
}

impl Client {
    /// Whether it has one of the [`MAX_CLIENTS`] places: it is signed in,
    /// or its token was accepted and its role is being read.
    fn has_place(&self) -> bool {
        self.role.is_some() || self.meter.user.is_some()
    }

    /// Queue `frame`; false if the queue is full or gone.
    fn send(&self, frame: &SharedFrame) -> bool {
        let sent = self.outlet.send(frame);
        if sent {
            self.meter.sent(frame.len());
        } else if self.outlet.sender.is_full() {
            self.meter.too_slow.set(true);
        }
        sent
    }

    /// Queue what everyone gets, if signed in; false if the queue is full
    /// or gone.
    fn relay(&self, frame: &SharedFrame) -> bool {
        self.role.is_none() || self.send(frame)
    }
}

/// The linked engine.
struct Engine {
    id: EngineId,
    outlet: Outlet,
    /// Whether its hello has arrived.
    greeted: bool,
    linked: Instant,
    /// Received from it, in network bytes.
    received_bytes: u64,
}

/// Why a client cannot connect now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientRefusal {
    /// No engine has said hello yet, so there is nothing to greet with.
    NoEngine,
    /// All [`MAX_CLIENTS`] places are taken.
    Full,
    /// The gateway is stopping.
    Closed,
}

/// The gateway's state.
pub struct Gateway {
    started: Instant,
    /// What the ended connections came to.
    ended: Arc<Mutex<Totals>>,
    /// Most clients signed in at once.
    most_connections: usize,
    history: History,
    /// Times an engine linked.
    engine_links: u64,
    /// Received from all engines, in network bytes.
    received_bytes: u64,
    engine: Option<Engine>,
    next_engine_id: u64,
    /// The engine's hello, as clients are greeted with it.
    hello: Option<Hello>,
    /// The hello frame, then the talkgroup table's parts.
    greeting: Vec<SharedFrame>,
    book: Book,
    clients: BTreeMap<ClientId, Client>,
    next_client_id: u64,
    /// Clients that ended without signing in since the last sample.
    ended_unsigned: u32,
    /// Connections closed unread since the last sample, as too many were
    /// opening.
    refused_opening: u32,
    /// Investigations sent to the engine, oldest first, with who asked.
    pending: VecDeque<(CallId, ClientId)>,
    closed: bool,
}

impl Default for Gateway {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            ended: Arc::default(),
            most_connections: 0,
            history: History::default(),
            engine_links: 0,
            received_bytes: 0,
            engine: None,
            next_engine_id: 0,
            hello: None,
            greeting: Vec::new(),
            book: Book::default(),
            clients: BTreeMap::new(),
            next_client_id: 0,
            ended_unsigned: 0,
            refused_opening: 0,
            pending: VecDeque::new(),
            closed: false,
        }
    }
}

impl Gateway {
    /// Link a new engine, replacing any linked one. Its frames go to
    /// [`Gateway::engine_frame`] under the returned id.
    pub fn engine_connected(&mut self, outlet: Outlet) -> EngineId {
        if let Some(old) = self.engine.take() {
            tracing::warn!(old = %old.outlet.peer, new = %outlet.peer,
                "another engine connected with the credential; replacing the linked one");
            old.outlet.cut();
            self.engine_lost();
        }
        let id = EngineId(self.next_engine_id);
        self.next_engine_id += 1;
        self.engine_links += 1;
        tracing::info!(peer = %outlet.peer, "engine linked");
        self.engine = Some(Engine {
            id,
            outlet,
            greeted: false,
            linked: Instant::now(),
            received_bytes: 0,
        });
        id
    }

    /// The connection of engine `id` ended. Ignored if another engine has
    /// replaced it.
    pub fn engine_gone(&mut self, id: EngineId) {
        if self.engine.as_ref().is_some_and(|engine| engine.id == id) {
            if let Some(engine) = self.engine.take() {
                tracing::warn!(peer = %engine.outlet.peer, "engine link lost");
            }
            self.engine_lost();
        }
    }

    /// Handle one frame from engine `id` (`bytes` is the whole frame).
    /// Returns false if the engine broke the protocol or is no longer
    /// the linked one, to close its connection.
    pub fn engine_frame(&mut self, id: EngineId, frame: &Frame, bytes: SharedFrame) -> bool {
        let Some(engine) = self.engine.as_mut().filter(|engine| engine.id == id) else {
            return false;
        };
        let received = network_bytes(bytes.len());
        engine.received_bytes += received;
        self.received_bytes += received;
        let greeted = engine.greeted;
        match frame.kind {
            FrameKind::Hello if !greeted => self.engine_hello(frame),
            FrameKind::Event if greeted => {
                match frame.json::<Event>(FrameKind::Event) {
                    Ok(event) => self.engine_event(&event, bytes),
                    Err(error) => tracing::warn!(%error, "skipping a malformed engine event"),
                }
                true
            }
            FrameKind::Audio if greeted => {
                self.engine_audio(&frame.payload, &bytes);
                true
            }
            // Heartbeats, the signal feed (never asked for) and kinds
            // newer than this gateway, whose content it cannot vet.
            FrameKind::Heartbeat
            | FrameKind::SignalEvent
            | FrameKind::SignalData
            | FrameKind::Unknown(_) => true,
            kind => {
                tracing::warn!(
                    ?kind,
                    greeted,
                    "engine broke the protocol; disconnecting it"
                );
                false
            }
        }
    }

    /// Whether a client could connect now, or why not.
    pub fn client_refusal(&self) -> Option<ClientRefusal> {
        if self.closed {
            Some(ClientRefusal::Closed)
        } else if self.greeting.is_empty() {
            Some(ClientRefusal::NoEngine)
        } else if self.with_place().count() >= MAX_CLIENTS {
            Some(ClientRefusal::Full)
        } else {
            None
        }
    }

    /// Register a client. With a `role`: queue its greeting and the replay
    /// of what is open, then send it every later event. With `None` it
    /// must sign in first: queue the hello alone, and nothing more until
    /// [`Gateway::sign_in`]; it may take the place of an older one without
    /// an accepted token ([`MAX_UNSIGNED_CLIENTS`]). Returns `None`, cutting
    /// it off, when it cannot connect after all.
    pub fn add_client(&mut self, outlet: Outlet, role: Option<Role>) -> Option<ClientId> {
        if let Some(refusal) = self.client_refusal() {
            tracing::debug!(peer = %outlet.peer, ?refusal, "client refused");
            outlet.cut();
            return None;
        }
        if role.is_none() {
            self.make_room_for_unsigned();
        }
        let client = Client {
            outlet,
            audio: AudioFilter::All,
            role,
            meter: Meter::new(&self.ended),
        };
        let greeted = match role {
            Some(role) => self
                .greeting
                .iter()
                .chain(self.book.replay(sees_unit_ids(role)))
                .all(|frame| client.send(frame)),
            None => self.greeting.iter().take(1).all(|hello| client.send(hello)),
        };
        if !greeted {
            return None;
        }
        if role.is_some() {
            tracing::info!(peer = %client.outlet.peer, open_calls = self.book.call_count(), "client connected");
        } else {
            tracing::debug!(peer = %client.outlet.peer, "client connected, not signed in");
        }
        let id = ClientId(self.next_client_id);
        self.next_client_id += 1;
        self.clients.insert(id, client);
        self.count_signed_in();
        Some(id)
    }

    /// Drop the oldest client without an accepted token if there are
    /// [`MAX_UNSIGNED_CLIENTS`].
    fn make_room_for_unsigned(&mut self) {
        let unsigned = || {
            self.clients
                .iter()
                .filter(|(_, client)| !client.has_place())
        };
        if unsigned().count() < MAX_UNSIGNED_CLIENTS {
            return;
        }
        // Ids count up, so the first is the oldest.
        if let Some(oldest) = unsigned().next().map(|(id, _)| *id) {
            self.remove_client(oldest);
        }
    }

    /// Whether `subject` can have one more of the places.
    fn has_room_for(&self, subject: &str) -> bool {
        let of_user = self
            .with_place()
            .filter(|client| client.meter.user.as_deref() == Some(subject));
        self.with_place().count() < MAX_CLIENTS && of_user.count() < MAX_CLIENTS_PER_USER
    }

    /// Client `id`'s token for `subject` was accepted. If it is the
    /// client's first, give it a place, so that clients without one cannot
    /// push it out while its role is read; it still gets nothing until
    /// [`Gateway::sign_in`]. Without room for it ([`MAX_CLIENTS`],
    /// [`MAX_CLIENTS_PER_USER`]), close the connection. Returns whether the
    /// client is still connected.
    pub fn token_accepted(&mut self, id: ClientId, subject: &str) -> bool {
        let has_room = self.has_room_for(subject);
        let Some(client) = self.clients.get_mut(&id) else {
            return false;
        };
        if client.has_place() {
            return true;
        }
        if !has_room {
            tracing::debug!(peer = %client.outlet.peer, "too many connections to sign one more in");
            self.remove_client(id);
            return false;
        }
        client.meter.user = Some(subject.to_owned());
        true
    }

    /// Sign client `id` in as `subject` with `role`, once it has its place
    /// ([`Gateway::token_accepted`]). Tell it so, and the first time send
    /// the rest of its greeting, the replay of what is open, and from then
    /// on every event. All under one lock, so it misses nothing and gets
    /// nothing twice.
    pub fn sign_in(&mut self, id: ClientId, subject: &str, role: Role) {
        if !self.token_accepted(id, subject) {
            return;
        }
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let first = client.role.replace(role).is_none();
        let sent = event_frame(&Event::SignedIn { role })
            .is_some_and(|signed_in| client.send(&signed_in))
            && (!first
                || self
                    .greeting
                    .iter()
                    .skip(1)
                    .chain(self.book.replay(sees_unit_ids(role)))
                    .all(|frame| client.send(frame)));
        tracing::info!(peer = %client.outlet.peer, ?role, first, "client signed in");
        if !sent {
            self.clients.remove(&id);
        }
        self.count_signed_in();
    }

    fn signed_in(&self) -> impl Iterator<Item = &Client> {
        self.clients.values().filter(|client| client.role.is_some())
    }

    fn with_place(&self) -> impl Iterator<Item = &Client> {
        self.clients.values().filter(|client| client.has_place())
    }

    fn count_signed_in(&mut self) {
        self.most_connections = self.most_connections.max(self.signed_in().count());
    }

    /// What all connections came to, open ones included.
    fn totals(&self) -> Totals {
        let mut totals = lock(&self.ended).clone();
        for client in self.clients.values() {
            totals.add(&client.meter);
        }
        totals
    }

    /// The totals for Prometheus.
    pub fn metrics(&self) -> Metrics {
        let totals = self.totals();
        let count = |wanted: fn(&Client) -> bool| {
            let clients = self.clients.values().filter(|client| wanted(client));
            u32::try_from(clients.count()).unwrap_or(u32::MAX)
        };
        Metrics {
            counts: Counts {
                connections: count(|client| client.role.is_some()),
                audio: count(|client| client.role.is_some() && !client.audio.is_silent()),
                sent_bytes: totals.sent_bytes,
            },
            too_slow: totals.too_slow,
            engine_linked: self.engine_ready(),
            engine_links: self.engine_links,
            received_bytes: self.received_bytes,
            open_calls: self.book.call_count(),
            started_at: (unix_millis() / 1000).saturating_sub(self.started.elapsed().as_secs()),
        }
    }

    /// Count a connection that was closed unread, as too many were opening.
    pub fn refused_opening(&mut self) {
        self.refused_opening = self.refused_opening.saturating_add(1);
    }

    /// Add this moment to the history, and log how many clients ended
    /// without signing in since the last, and how many connections were
    /// closed unread: one by one they are logged only for debugging, as
    /// anyone can make them without end.
    pub fn sample(&mut self) {
        let clients = std::mem::take(&mut self.ended_unsigned);
        if clients > 0 {
            tracing::info!(clients, "connections ended without signing in");
        }
        let connections = std::mem::take(&mut self.refused_opening);
        if connections > 0 {
            tracing::warn!(connections, "too many connections opening at once; closed");
        }
        let counts = self.metrics().counts;
        self.history.sample(counts);
    }

    /// Who is connected and what is sent, for client `id`.
    fn status(&self, id: ClientId) -> GatewayStatus {
        let totals = self.totals();
        let engine = self.engine.as_ref().map(|engine| EngineStatus {
            linked_ms: millis(engine.linked.elapsed()),
            received_bytes: engine.received_bytes,
        });
        let signed_in = self
            .clients
            .iter()
            .filter(|(_, client)| client.role.is_some());
        GatewayStatus {
            user: self
                .clients
                .get(&id)
                .and_then(|client| client.meter.user.clone()),
            uptime_ms: millis(self.started.elapsed()),
            sent_bytes: totals.sent_bytes,
            most_connections: u32::try_from(self.most_connections).unwrap_or(u32::MAX),
            too_slow: totals.too_slow,
            engine,
            connections: signed_in
                .map(|(id, client)| client.meter.status(id.0))
                .collect(),
            usage: totals.users(),
        }
    }

    /// Queue a profile reply for client `id`, if it is still connected.
    /// One that cannot take it is dropped, as it would wait for the reply
    /// for ever; it asks again when it reconnects.
    pub fn profile_reply(&mut self, id: ClientId, frame: &SharedFrame) {
        self.clients
            .retain(|client_id, client| *client_id != id || client.send(frame));
    }

    /// Queue `frame`, a profile that was saved, for the signed-in
    /// connections of its user, `subject`, but for `saver`, which knows. One that cannot take
    /// it is dropped, and reads the profile when it reconnects.
    pub fn push_profile(&mut self, saver: ClientId, subject: &str, frame: &SharedFrame) {
        self.clients.retain(|id, client| {
            *id == saver || client.meter.user.as_deref() != Some(subject) || client.relay(frame)
        });
    }

    /// Forget a client whose connection ended.
    pub fn remove_client(&mut self, id: ClientId) {
        let Some(client) = self.clients.remove(&id) else {
            return;
        };
        if client.role.is_some() {
            tracing::info!(peer = %client.outlet.peer, "client disconnected");
        } else {
            self.ended_unsigned = self.ended_unsigned.saturating_add(1);
            tracing::debug!(peer = %client.outlet.peer, "client gone without signing in");
        }
    }

    /// Apply a command from client `id`, ignored until it has signed in.
    /// Replies go to its queue alone. `authenticate` only gets here when
    /// there is no signing in, and a profile command when there is no
    /// profile store: see [`crate::profiles`].
    pub fn client_command(&mut self, id: ClientId, command: Command) {
        let Some(role) = self.clients.get(&id).and_then(|client| client.role) else {
            return;
        };
        match command {
            Command::Subscribe { targets } if targets.len() > MAX_SUBSCRIBE_TARGETS => {
                tracing::debug!(targets = targets.len(), "too many targets; refused");
                self.unsupported(id, "subscribe");
            }
            Command::Subscribe { targets } => self.set_audio(id, AudioFilter::only(targets)),
            Command::SubscribeAll => self.set_audio(id, AudioFilter::All),
            Command::Investigate { call_id } => self.investigate(id, role, call_id),
            Command::SignalSubscribe { .. }
            | Command::SignalTune { .. }
            | Command::SignalTuneReset => {
                let refused = SignalEvent::Refused {
                    reason: SignalRefusal::NotEnabled,
                };
                self.reply(id, encode(FrameKind::SignalEvent, &refused));
            }
            Command::GatewayStatusGet if role == Role::Admin => {
                let status = event_frame(&Event::GatewayStatus(self.status(id)));
                self.reply(id, status);
            }
            Command::GatewayHistoryGet if role == Role::Admin => {
                let history = event_frame(&Event::GatewayHistory(self.history.message()));
                self.reply(id, history);
            }
            Command::GatewayHistoryGet => self.unsupported(id, "gateway_history_get"),
            Command::GatewayStatusGet => self.unsupported(id, "gateway_status_get"),
            Command::Authenticate { .. } => self.unsupported(id, "authenticate"),
            Command::ProfileGet => self.unsupported(id, "profile_get"),
            Command::ProfilePut { .. } => self.unsupported(id, "profile_put"),
            Command::UsersGet => self.unsupported(id, "users_get"),
            Command::UserName { .. } => self.unsupported(id, "user_name"),
            Command::UserProfileGet { .. } => self.unsupported(id, "user_profile_get"),
            Command::UserProfilePut { .. } => self.unsupported(id, "user_profile_put"),
            Command::SignalUnsubscribe | Command::Unknown => {}
        }
    }

    /// Stop: refuse new clients, and close every connection after what it
    /// has queued.
    pub fn close(&mut self) {
        self.closed = true;
        self.clients.clear();
        self.engine = None;
    }

    /// Whether client `id` is still connected.
    pub fn is_connected(&self, id: ClientId) -> bool {
        self.clients.contains_key(&id)
    }

    /// Number of connected clients.
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// Whether an engine is linked and has said hello.
    pub fn engine_ready(&self) -> bool {
        self.engine.as_ref().is_some_and(|engine| engine.greeted)
    }

    /// The engine's hello: check it, and greet clients with it from now
    /// on. A hello unlike the one clients were greeted with closes them,
    /// so they reconnect to the new one.
    fn engine_hello(&mut self, frame: &Frame) -> bool {
        let hello = match frame.json::<Hello>(FrameKind::Hello) {
            Ok(hello) if compatible(&hello) => hello,
            Ok(hello) => {
                tracing::warn!(protocol = %hello.protocol, version = hello.version,
                    audio = ?hello.audio, "engine speaks another protocol; disconnecting it");
                return false;
            }
            Err(error) => {
                tracing::warn!(%error, "engine sent a malformed hello; disconnecting it");
                return false;
            }
        };
        if self.hello.as_ref().is_some_and(|old| *old != hello) && !self.clients.is_empty() {
            tracing::info!(
                clients = self.clients.len(),
                "the engine's hello changed; closing clients so they reconnect"
            );
            self.clients.clear();
        }
        let systems: Vec<&str> = hello
            .systems
            .iter()
            .map(|system| system.name.as_str())
            .collect();
        tracing::info!(?systems, "engine said hello");
        // Encoded here, not the engine's bytes: it goes to clients who have
        // not signed in.
        self.greeting = encode(FrameKind::Hello, &hello).into_iter().collect();
        self.hello = Some(hello);
        if let Some(engine) = self.engine.as_mut() {
            engine.greeted = true;
        }
        true
    }

    /// Pass an engine event on: call, patch and alert events to every
    /// client, the talkgroup table to every client (and to later ones),
    /// a reply to the client that asked. Anything else is dropped: the
    /// gateway relays only what it knows.
    fn engine_event(&mut self, event: &Event, bytes: SharedFrame) {
        match event {
            Event::Talkgroups(table) => {
                if table.part == 0 {
                    self.greeting.truncate(1);
                }
                // Encoded here, not the engine's bytes: listeners get it too.
                if let Some(table) = event_frame(event) {
                    self.greeting.push(table.clone());
                    self.broadcast(&table);
                }
            }
            Event::InvestigateReply(reply) => self.investigate_answered(reply.call_id, bytes),
            Event::Unsupported { command } if command == "investigate" => {
                if let Some((_, client)) = self.pending.pop_front() {
                    self.reply(client, Some(bytes));
                }
            }
            _ if self.book.record(event, &bytes) => self.relay_event(event, &bytes),
            _ => tracing::debug!("dropping an engine event the gateway does not relay"),
        }
    }

    /// Send an audio packet to the clients subscribed to its call.
    fn engine_audio(&mut self, payload: &[u8], bytes: &SharedFrame) {
        let packet = match AudioPacket::from_payload(payload) {
            Ok(packet) => packet,
            Err(error) => {
                tracing::warn!(%error, "skipping a malformed audio packet");
                return;
            }
        };
        let Some(route) = self.book.audio(packet.call_id) else {
            return;
        };
        self.clients.retain(|_, client| {
            !client.audio.wants(route.system, route.talkgroups) || client.relay(bytes)
        });
    }

    /// The engine went away: end what it left open, and refuse the
    /// investigations it will never answer.
    fn engine_lost(&mut self) {
        for frame in self.book.end_all(unix_millis()) {
            self.broadcast(&frame);
        }
        for (call_id, client) in std::mem::take(&mut self.pending) {
            self.refuse_investigation(client, call_id, "the receiver disconnected");
        }
    }

    /// Forward client `id`'s investigate request to the engine, or refuse
    /// it at once. It saves raw IQ, so it is for admins.
    fn investigate(&mut self, id: ClientId, role: Role, call_id: CallId) {
        let offered = self.hello.as_ref().is_some_and(|hello| {
            hello
                .systems
                .iter()
                .any(|system| system.investigate.is_some())
        });
        let refusal = if role != Role::Admin {
            "only an admin can save conversations"
        } else if self.engine.is_none() {
            "no receiver is connected"
        } else if !offered {
            "this server cannot save conversations"
        } else if self.pending.len() >= MAX_PENDING_INVESTIGATIONS {
            "too many requests; try again"
        } else if self.send_to_engine(&Command::Investigate { call_id }) {
            self.pending.push_back((call_id, id));
            return;
        } else {
            "the receiver is busy; try again"
        };
        self.refuse_investigation(id, call_id, refusal);
    }

    /// Queue a command for the engine; false if there is none or its
    /// queue is full.
    fn send_to_engine(&self, command: &Command) -> bool {
        let frame = encode(FrameKind::Command, command);
        match (&self.engine, frame) {
            (Some(engine), Some(frame)) => engine.outlet.sender.try_send(frame).is_ok(),
            _ => false,
        }
    }

    /// Route the engine's reply about `call_id` to the oldest client
    /// waiting for it.
    fn investigate_answered(&mut self, call_id: CallId, bytes: SharedFrame) {
        let waiting = self
            .pending
            .iter()
            .position(|(pending, _)| *pending == call_id);
        match waiting.and_then(|index| self.pending.remove(index)) {
            Some((_, client)) => self.reply(client, Some(bytes)),
            None => tracing::debug!(call_id = call_id.0, "an investigate reply nobody waits for"),
        }
    }

    fn refuse_investigation(&mut self, id: ClientId, call_id: CallId, reason: &str) {
        tracing::debug!(call_id = call_id.0, reason, "investigation refused");
        let reply = Event::InvestigateReply(InvestigateReply {
            call_id,
            accepted: false,
            bundle: None,
            talkgroup: None,
            reason: Some(reason.into()),
        });
        self.reply(id, event_frame(&reply));
    }

    fn unsupported(&mut self, id: ClientId, command: &str) {
        let event = Event::Unsupported {
            command: command.into(),
        };
        self.reply(id, event_frame(&event));
    }

    fn set_audio(&mut self, id: ClientId, filter: AudioFilter) {
        if let Some(client) = self.clients.get_mut(&id) {
            let targets = filter.target_count();
            tracing::info!(peer = %client.outlet.peer, all = targets.is_none(), targets,
                "client changed audio subscription");
            client.meter.set_audio(!filter.is_silent());
            client.audio = filter;
        }
    }

    /// Queue a reply for one client. A reply that does not fit is dropped
    /// and never drops the client: it can ask again.
    fn reply(&mut self, id: ClientId, frame: Option<SharedFrame>) {
        if let (Some(client), Some(frame)) = (self.clients.get(&id), frame)
            && client.outlet.sender.try_send(frame.clone()).is_ok()
        {
            client.meter.sent(frame.len());
        }
    }

    /// Send an engine event to every signed-in client: the engine's own
    /// `bytes` to those who may see unit IDs, and to the others what
    /// [`for_listener`] leaves of it.
    fn relay_event(&mut self, event: &Event, bytes: &SharedFrame) {
        let listeners = for_listener(event).as_ref().and_then(event_frame);
        self.clients.retain(|_, client| {
            if client.role.is_some_and(sees_unit_ids) {
                client.relay(bytes)
            } else {
                listeners.as_ref().is_none_or(|frame| client.relay(frame))
            }
        });
    }

    /// Send a frame to every signed-in client, dropping any that cannot
    /// take it. Only for frames that every role may have.
    fn broadcast(&mut self, frame: &SharedFrame) {
        self.clients.retain(|_, client| client.relay(frame));
    }
}

/// Whether an engine's hello is one this gateway relays: trunker-wire of
/// this version, with v1 audio.
fn compatible(hello: &Hello) -> bool {
    hello.protocol == PROTOCOL_NAME
        && hello.version == PROTOCOL_VERSION
        && hello.audio == AudioFormat::v1()
}

/// Now, in milliseconds since the Unix epoch.
pub(crate) fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}
