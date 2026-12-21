//! `p25 trunk --web`: the desk scanner page and its live feed, over plain
//! HTTP on the LAN. There is no authentication, so never expose it to the
//! internet (the same rule as `--serve`).
//!
//! One port serves the page (compiled into the binary, see [`http`]) and a
//! WebSocket at `/ws` carrying web protocol v1:
//!
//! 1. a `hello` text message naming the protocol, the system, the
//!    audio format (8 kHz mono `pcm_s16le` in 20 ms blocks) and whether
//!    the investigate buffer is on: `investigate: {enabled, window_s}`
//!    (#236). With it off the page disables its Investigate feature;
//! 2. a `talkgroups` text message with the `--talkgroups` table (empty
//!    without one);
//! 3. a `patch_started` for every active supergroup patch (#174), a
//!    `clear_the_air_started` for every active clear-the-air alert (#176)
//!    and a `call_start` for every call in progress, then live events:
//!    the trunker-wire [`Event`](trunker_wire::Event) JSON as text
//!    messages;
//! 4. audio as binary messages, one per 20 ms block of one call: call id
//!    (u64 LE), sequence (u32 LE), then 160 i16 LE samples, levelled like
//!    the wire stream: one block behind, so a call's last block comes
//!    just before its `call_end`, or is dropped if the call timed out or
//!    was displaced. Every call's audio goes to every client; the page
//!    chooses what to play. Encrypted calls never carry audio (#161).
//!
//! A client may send one request, `{"type":"investigate","call_id":N}`:
//! save the conversation of that call's talkgroup (see
//! [`trunker::investigate`]). The answer goes to that client alone:
//! `{"type":"investigate_reply","call_id":N,"accepted":true,"bundle":..,
//! "talkgroup":..}`, or `"accepted":false` with a `reason`. Other text is
//! ignored. Each client has a bounded queue, as in [`hub`](crate::hub):
//! the decode thread never waits for a client, and a client that falls
//! behind is dropped (the page reconnects).
//!
//! The same port serves trunker-wire at `/wire` (see [`wire`]): one wire
//! frame per binary message, byte for byte what `--serve` sends on TCP,
//! from the same wire feed, so Opus is encoded once for both. Everything
//! v1 carries is on `/wire` too (#251): the system name and investigate
//! buffer in its hello, the talkgroup table, and investigate requests,
//! answered by the same [`hub::investigate_reply`]. Web protocol v1 and
//! its page stay until the React scanner replaces them (#253).
//! `/wire/signal` is the same feed without events or audio (#280), for
//! the signal debugger page, whose socket then never carries a unit ID.

pub(crate) mod client;
mod http;
pub(crate) mod wire;

use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use crossbeam_channel::bounded;
use serde::{Deserialize, Serialize};
use trunker::call_processor::ClearTheAirEvent;
use trunker::call_stream::{CallAudio, CallEvent};
use trunker::investigate::InvestigateHandle;
use trunker::patch::PatchEvent;
use trunker_wire::{
    AUDIO_CHANNELS, AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE_HZ, CallId, Event,
    MAX_FRAME_LENGTH,
};
use tungstenite::protocol::{Role, WebSocketConfig};
use tungstenite::{Message, WebSocket};

use crate::feed::{AudioBlock, CallBook};
use crate::hub::{self, CLIENT_QUEUE_FRAMES, Client, Hub, SharedFrame, Subscriptions};
use crate::lock;
use crate::serve::WireEndpoint;
use crate::talkgroups::{Talkgroup, TalkgroupTable};

/// Protocol name in the `hello` message.
pub const WEB_PROTOCOL_NAME: &str = "trunker-web";

/// Web protocol version in the `hello` message.
pub const WEB_PROTOCOL_VERSION: u32 = 1;

/// Codec of the audio messages: raw signed 16-bit little-endian PCM.
pub const WEB_AUDIO_CODEC: &str = "pcm_s16le";

/// Bytes of the call id at the start of an audio message.
const CALL_ID_BYTES: usize = 8;
/// Bytes of the sequence number after the call id.
const SEQUENCE_BYTES: usize = 4;
/// Bytes of one i16 sample.
const SAMPLE_BYTES: usize = 2;
/// Bytes of one audio message: header and one 20 ms block.
pub const AUDIO_MESSAGE_BYTES: usize =
    CALL_ID_BYTES + SEQUENCE_BYTES + AUDIO_FRAME_SAMPLES * SAMPLE_BYTES;

/// How long a connection may take to send its request head, and the
/// longest any socket write may block before the client is dropped.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

/// Most connections reading their request at once; more are closed. Each
/// costs a thread for up to [`SOCKET_TIMEOUT`].
const MAX_PENDING_CONNECTIONS: usize = 32;

/// Bytes of a wire frame's length prefix.
const WIRE_LENGTH_PREFIX_BYTES: usize = 4;

/// Largest message accepted from a client: the largest wire frame with
/// its length prefix, so any command valid on TCP is valid on `/wire`.
/// Investigate requests and wire commands are tiny; this bounds what a
/// misbehaving client can make the server buffer. A larger message closes
/// the connection with 1009 Message Too Big.
pub(crate) const MAX_CLIENT_MESSAGE_BYTES: usize =
    WIRE_LENGTH_PREFIX_BYTES + MAX_FRAME_LENGTH as usize;

/// The `hello` message.
#[derive(Serialize)]
struct WebHello<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    protocol: &'static str,
    version: u32,
    system: &'a str,
    audio: WebAudioFormat,
    investigate: WebInvestigate,
}

/// Whether the investigate buffer is on, named in `hello`.
#[derive(Serialize)]
struct WebInvestigate {
    enabled: bool,
    /// The window in seconds; 0 when off.
    window_s: u32,
}

/// A text message from the page; only `investigate` is understood.
#[derive(Deserialize)]
struct ClientRequest {
    #[serde(rename = "type")]
    kind: String,
    call_id: Option<u64>,
}

/// The answer to an `investigate` request.
#[derive(Debug, Serialize)]
struct InvestigateReply {
    #[serde(rename = "type")]
    kind: &'static str,
    call_id: Option<u64>,
    accepted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    bundle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    talkgroup: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

/// The audio format named in `hello`.
#[derive(Serialize)]
struct WebAudioFormat {
    codec: &'static str,
    sample_rate: u32,
    channels: u8,
    frame_ms: u32,
}

/// The `talkgroups` message.
#[derive(Serialize)]
struct WebTalkgroups<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    talkgroups: Vec<&'a Talkgroup>,
}

/// Start the web server on `address` and return the sink that feeds it.
///
/// The listener is bound before returning so a bad address fails before
/// decoding starts. `system` names the system in `hello` and in events.
/// With `investigate`, `hello` says the investigate buffer is on and the
/// page's requests are answered from it; without, it says off and every
/// request is refused. `/wire` clients join `wire`, the wire feed.
pub fn start(
    address: &str,
    system: String,
    talkgroups: &TalkgroupTable,
    investigate: Option<InvestigateHandle>,
    wire: WireEndpoint,
) -> Result<WebSink> {
    let listener = TcpListener::bind(address).with_context(|| {
        format!("cannot listen on {address} for --web; use HOST:PORT such as 0.0.0.0:8080")
    })?;
    serve(listener, system, talkgroups, investigate, wire)
}

/// Serve the page and feeds from an already-bound listener.
fn serve(
    listener: TcpListener,
    system: String,
    talkgroups: &TalkgroupTable,
    investigate: Option<InvestigateHandle>,
    wire: WireEndpoint,
) -> Result<WebSink> {
    let local_addr = listener.local_addr()?;
    let greeting = Arc::new([
        hello_message(&system, investigate.as_ref())?,
        talkgroups_message(talkgroups)?,
    ]);
    let hub = Arc::new(Mutex::new(Hub::default()));
    let accept_listener = listener
        .try_clone()
        .context("cannot share the web listener with its accept thread")?;
    let connection = Connection {
        hub: Arc::clone(&hub),
        greeting,
        investigate: investigate.clone(),
        wire,
    };
    let pending = Arc::new(AtomicUsize::new(0));
    let accept = thread::Builder::new()
        .name("web-accept".into())
        .spawn(move || {
            hub::accept_loop(accept_listener, &connection.hub, |stream| {
                spawn_connection(stream, &connection, &pending)
            });
        })
        .context("cannot spawn the web accept thread")?;

    tracing::info!(
        %local_addr,
        %system,
        talkgroups = talkgroups.len(),
        "web scanner listening (plain HTTP, no authentication: LAN only)"
    );
    Ok(WebSink {
        book: CallBook::new(system),
        hub,
        accept,
        listener,
        investigate,
    })
}

/// Event sink that publishes call events and audio to web clients.
pub struct WebSink {
    /// The open calls as wire events.
    book: CallBook,
    hub: Arc<Mutex<Hub<Message>>>,
    /// Thread accepting connections, stopped on shutdown.
    accept: JoinHandle<()>,
    /// The accept thread's listener, held open until shutdown so the
    /// accept thread can always be woken.
    listener: TcpListener,
    /// The investigate buffer, kept the audio the page receives, if on.
    investigate: Option<InvestigateHandle>,
}

impl WebSink {
    /// Stop accepting connections and close every client after flushing
    /// what is already queued, within [`hub::SHUTDOWN_FLUSH_TIMEOUT`].
    pub fn shutdown(self) {
        let writers = lock(&self.hub).close();
        hub::stop_accept_loop(self.accept, &self.listener);
        hub::join_writers(writers, hub::SHUTDOWN_FLUSH_TIMEOUT);
    }

    /// Publish one call event.
    pub fn handle_call(&mut self, event: &CallEvent) {
        match event {
            CallEvent::Started(start) => {
                let (call_id, event) = self.book.start(start);
                if let Some(message) = event_message(&event) {
                    lock(&self.hub).call_started(call_id, message);
                }
            }
            CallEvent::Audio(audio) => self.call_audio(audio),
            CallEvent::Updated(update) => {
                let Some((call_id, start, event)) = self.book.update(update) else {
                    return;
                };
                if let (Some(start), Some(message)) = (event_message(&start), event_message(&event))
                {
                    lock(&self.hub).call_updated(call_id, start, message);
                }
            }
            CallEvent::Ended(end) => {
                let (call_id, event, last_block) = self.book.end(end);
                if let Some(block) = last_block {
                    note_heard(self.investigate.as_ref(), &block);
                    send_audio(&self.hub, &block);
                }
                if let Some(message) = event_message(&event) {
                    lock(&self.hub).call_ended(call_id, message);
                }
            }
        }
    }

    /// Publish one patch change, and keep the patch for late joiners
    /// while it is active.
    pub fn handle_patch(&mut self, event: &PatchEvent) {
        let (supergroup, event, replay) = self.book.patch(event, SystemTime::now());
        let replay = replay.as_ref().and_then(event_message);
        if let Some(message) = event_message(&event) {
            lock(&self.hub).patch_changed(supergroup, replay, message);
        }
    }

    /// Publish one clear-the-air change, and keep the alert for late
    /// joiners while it is active.
    pub fn handle_clear_the_air(&mut self, event: &ClearTheAirEvent) {
        let (talkgroup, event, replay) = self.book.clear_the_air(event, SystemTime::now());
        let replay = replay.as_ref().and_then(event_message);
        if let Some(message) = event_message(&event) {
            lock(&self.hub).clear_the_air_changed(talkgroup, replay, message);
        }
    }

    fn call_audio(&mut self, audio: &CallAudio) {
        if let Some(block) = self.book.level_audio(audio) {
            note_heard(self.investigate.as_ref(), &block);
            send_audio(&self.hub, &block);
        }
    }
}

/// Keep a block the page receives in the investigate buffer, if on.
fn note_heard(investigate: Option<&InvestigateHandle>, block: &AudioBlock) {
    if let Some(investigate) = investigate {
        investigate.note_heard(
            trunker::call_tracker::CallId::new(block.call_id.0),
            block.pcm,
        );
    }
}

/// Web protocol v1's side of one connection: the queue holds finished
/// messages, and the page's text messages are investigate requests.
struct WebV1Session {
    investigate: Option<InvestigateHandle>,
}

impl client::Protocol for WebV1Session {
    type Item = Message;

    fn message(&self, message: Message) -> Message {
        message
    }

    fn receive(&mut self, message: Message) -> client::Reply {
        let Message::Text(text) = message else {
            return client::Reply::Nothing;
        };
        answer_request(&text, self.investigate.as_ref())
            .map_or(client::Reply::Nothing, client::Reply::Send)
    }
}

/// Answer a text message from the page: an `investigate` request gets an
/// `investigate_reply`; anything else is ignored.
fn answer_request(text: &str, investigate: Option<&InvestigateHandle>) -> Option<Message> {
    let request: ClientRequest = serde_json::from_str(text).ok()?;
    if request.kind != "investigate" {
        return None;
    }
    let reply = match (request.call_id, investigate) {
        (None, Some(_)) => {
            tracing::info!("investigation refused: the request names no call_id");
            InvestigateReply {
                kind: "investigate_reply",
                call_id: None,
                accepted: false,
                bundle: None,
                talkgroup: None,
                reason: Some("the request names no call_id".to_string()),
            }
        }
        (call_id, investigate) => {
            // Without a call id the buffer is off here, which refuses any id.
            let reply = hub::investigate_reply(investigate, CallId(call_id.unwrap_or_default()));
            InvestigateReply {
                kind: "investigate_reply",
                call_id,
                accepted: reply.accepted,
                bundle: reply.bundle,
                talkgroup: reply.talkgroup,
                reason: reply.reason,
            }
        }
    };
    serde_json::to_string(&reply).ok().map(Message::text)
}

/// Send one leveled block of a call's audio to every client.
fn send_audio(hub: &Mutex<Hub<Message>>, block: &AudioBlock) {
    let message = audio_message(block.call_id, block.sequence, block.pcm);
    lock(hub).send_audio(block.system, block.talkgroups, &message);
}

/// The `hello` text message.
fn hello_message(system: &str, investigate: Option<&InvestigateHandle>) -> Result<Message> {
    let hello = WebHello {
        kind: "hello",
        protocol: WEB_PROTOCOL_NAME,
        version: WEB_PROTOCOL_VERSION,
        system,
        audio: WebAudioFormat {
            codec: WEB_AUDIO_CODEC,
            sample_rate: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS,
            frame_ms: AUDIO_FRAME_MS,
        },
        investigate: WebInvestigate {
            enabled: investigate.is_some(),
            window_s: investigate.map_or(0, InvestigateHandle::window_seconds),
        },
    };
    let json = serde_json::to_string(&hello).context("cannot encode the web hello")?;
    Ok(Message::text(json))
}

/// The `talkgroups` text message.
fn talkgroups_message(table: &TalkgroupTable) -> Result<Message> {
    let talkgroups = WebTalkgroups {
        kind: "talkgroups",
        talkgroups: table.talkgroups().collect(),
    };
    let json = serde_json::to_string(&talkgroups).context("cannot encode the talkgroup table")?;
    Ok(Message::text(json))
}

/// A wire event as a text message, logging on failure.
fn event_message(event: &Event) -> Option<Message> {
    match serde_json::to_string(event) {
        Ok(json) => Some(Message::text(json)),
        Err(error) => {
            tracing::warn!(%error, "cannot serialize web event");
            None
        }
    }
}

/// One block of a call's audio as a binary message.
fn audio_message(call_id: CallId, sequence: u32, pcm: &[i16]) -> Message {
    let mut bytes = Vec::with_capacity(AUDIO_MESSAGE_BYTES);
    bytes.extend_from_slice(&call_id.0.to_le_bytes());
    bytes.extend_from_slice(&sequence.to_le_bytes());
    for sample in pcm {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    Message::binary(bytes)
}

/// Releases a pending-connection slot when the connection's request is
/// done.
struct PendingSlot(Arc<AtomicUsize>);

impl Drop for PendingSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What every connection shares: web protocol v1's hub and greeting, the
/// investigate buffer, and the wire feed. Cheap to clone.
#[derive(Clone)]
struct Connection {
    hub: Arc<Mutex<Hub<Message>>>,
    greeting: Arc<[Message; 2]>,
    investigate: Option<InvestigateHandle>,
    wire: WireEndpoint,
}

/// Hand a new connection to its own thread, so a slow peer never holds up
/// the accept thread. Beyond [`MAX_PENDING_CONNECTIONS`] it is closed.
fn spawn_connection(
    stream: TcpStream,
    connection: &Connection,
    pending: &Arc<AtomicUsize>,
) -> io::Result<()> {
    if pending.fetch_add(1, Ordering::Relaxed) >= MAX_PENDING_CONNECTIONS {
        pending.fetch_sub(1, Ordering::Relaxed);
        tracing::warn!(
            limit = MAX_PENDING_CONNECTIONS,
            "too many web connections opening at once; closing one"
        );
        return Ok(());
    }
    let slot = PendingSlot(Arc::clone(pending));
    let peer = stream.peer_addr()?;
    let connection = connection.clone();
    thread::Builder::new()
        .name(format!("web-conn-{peer}"))
        .spawn(move || {
            if let Err(error) = handle_connection(stream, peer, connection, slot) {
                tracing::debug!(%peer, %error, "web connection failed");
            }
        })?;
    Ok(())
}

/// Read one request and answer it; an upgrade becomes a feed client.
fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    connection: Connection,
    slot: PendingSlot,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(SOCKET_TIMEOUT))?;
    stream.set_write_timeout(Some(SOCKET_TIMEOUT))?;
    let request = match http::read_request(&mut stream) {
        Ok(request) => request,
        Err(error) => {
            tracing::debug!(%peer, %error, "unreadable web request");
            return match error.status() {
                Some(status) => http::write_status(&mut stream, status),
                None => Ok(()),
            };
        }
    };
    drop(slot);
    match http::route(&request) {
        http::Route::File(file) => http::write_file(&mut stream, file),
        http::Route::Reject(status) => {
            tracing::debug!(%peer, path = %request.path, ?status, "web request refused");
            http::write_status(&mut stream, status)
        }
        http::Route::Upgrade {
            endpoint,
            accept_key,
        } => {
            http::write_upgrade(&mut stream, &accept_key)?;
            let upgraded = Upgraded {
                stream,
                received: request.rest,
                peer,
            };
            start_session(upgraded, endpoint, connection)
        }
    }
}

/// Start an upgraded connection's client in the hub of its protocol.
/// Every client starts out receiving every call's audio, except a
/// signal-only one, which never gets events or audio (#280).
fn start_session(
    upgraded: Upgraded,
    endpoint: http::Endpoint,
    connection: Connection,
) -> io::Result<()> {
    match endpoint {
        http::Endpoint::WebV1 => {
            let session = WebV1Session {
                investigate: connection.investigate,
            };
            let greeting = &connection.greeting[..];
            let subscriptions = lock(&connection.hub).new_subscriptions();
            start_client(upgraded, &connection.hub, greeting, subscriptions, session)
        }
        http::Endpoint::Wire => {
            let subscriptions = lock(&connection.wire.hub).new_subscriptions();
            let greeting = &connection.wire.greeting[..];
            start_wire_client(upgraded, &connection.wire, greeting, subscriptions)
        }
        http::Endpoint::SignalWire => {
            let subscriptions = lock(&connection.wire.hub).new_signal_only_subscriptions();
            let greeting = connection.wire.hello();
            start_wire_client(upgraded, &connection.wire, greeting, subscriptions)
        }
    }
}

/// Start an upgraded trunker-wire connection's client with
/// `subscriptions`, greeting it with `greeting`.
fn start_wire_client(
    upgraded: Upgraded,
    wire: &WireEndpoint,
    greeting: &[SharedFrame],
    subscriptions: Arc<Subscriptions>,
) -> io::Result<()> {
    let session = wire::WireSession::new(Arc::clone(&subscriptions), upgraded.peer);
    start_client(upgraded, &wire.hub, greeting, subscriptions, session)
}

/// A connection that has just switched to WebSocket.
struct Upgraded {
    stream: TcpStream,
    /// Bytes read past the request head: the start of WebSocket frames.
    received: Vec<u8>,
    peer: SocketAddr,
}

/// Register an upgraded connection with `hub` and start its thread, which
/// speaks `session`. The client starts with `greeting`, then the hub's
/// replay, and gets what `subscriptions` let through.
///
/// The thread learns its client id once registration is done, so it can
/// remove the client however soon its connection ends.
fn start_client<P>(
    upgraded: Upgraded,
    hub: &Arc<Mutex<Hub<P::Item>>>,
    greeting: &[P::Item],
    subscriptions: Arc<Subscriptions>,
    mut session: P,
) -> io::Result<()>
where
    P: client::Protocol + Send + 'static,
    P::Item: Clone + Send + 'static,
{
    let Upgraded {
        stream,
        received,
        peer,
    } = upgraded;
    // The thread polls for input itself, so reads never time out. Writes
    // keep SOCKET_TIMEOUT: it is all that stops a peer that has stopped
    // reading from holding the thread forever.
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(SOCKET_TIMEOUT))?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_CLIENT_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_CLIENT_MESSAGE_BYTES));
    let socket =
        WebSocket::from_partially_read(stream.try_clone()?, received, Role::Server, Some(config));
    let (sender, queue) = bounded(CLIENT_QUEUE_FRAMES);
    let (id_sender, id_receiver) = bounded(1);
    let thread_hub = Arc::clone(hub);
    let peer_name = peer.to_string();
    let writer = thread::Builder::new()
        .name(format!("web-client-{peer}"))
        .spawn(move || {
            client::run(
                socket,
                &queue,
                &peer_name,
                client::Keepalive::DEFAULT,
                &mut session,
            );
            if let Ok(id) = id_receiver.recv() {
                lock(&thread_hub).remove_client(id);
            }
        })?;
    let client = Client::new(peer.to_string(), sender, subscriptions, stream, writer);
    if let Some(id) = lock(hub).add_client(client, greeting) {
        // The thread may already have ended; then nobody needs the id.
        let _ = id_sender.send(id);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod wire_tests;
