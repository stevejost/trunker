//! `p25 trunk --web`: the scanner app and its live feed, over plain HTTP
//! on the LAN. There is no authentication, so never expose it to the
//! internet (the same rule as `--serve`).
//!
//! One port serves the React app (compiled into the binary with the
//! `web-ui` feature, see [`http`]) and trunker-wire at `/wire` (see
//! [`wire`]): one wire frame per binary message, byte for byte what
//! `--serve` sends on TCP, from the same wire feed, so Opus is encoded
//! once for both. `/wire/signal` is the same feed without events or audio
//! (#280), for the signal debugger page, whose socket then never carries a
//! unit ID.
//!
//! The server keeps no clients of its own: each one joins the wire feed's
//! hub, whose bounded queues mean the decode thread never waits for one.

pub(crate) mod client;
mod http;
pub(crate) mod wire;

use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use crossbeam_channel::bounded;
use trunker_wire::MAX_FRAME_LENGTH;
use tungstenite::WebSocket;
use tungstenite::protocol::{Role, WebSocketConfig};

use crate::hub::{self, CLIENT_QUEUE_FRAMES, Client, SharedFrame, Subscriptions};
use crate::lock;
use crate::serve::WireEndpoint;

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
/// Commands are tiny; this bounds what a misbehaving client can make the
/// server buffer. A larger message closes
/// the connection with 1009 Message Too Big.
pub(crate) const MAX_CLIENT_MESSAGE_BYTES: usize =
    WIRE_LENGTH_PREFIX_BYTES + MAX_FRAME_LENGTH as usize;

/// Start the web server on `address`; its `/wire` clients join `wire`, the
/// wire feed.
///
/// The listener is bound before returning so a bad address fails before
/// decoding starts.
pub fn start(address: &str, wire: WireEndpoint) -> Result<WebServer> {
    let listener = TcpListener::bind(address).with_context(|| {
        format!("cannot listen on {address} for --web; use HOST:PORT such as 0.0.0.0:8080")
    })?;
    serve(listener, wire)
}

/// Serve the app and the wire feed from an already-bound listener.
fn serve(listener: TcpListener, wire: WireEndpoint) -> Result<WebServer> {
    let local_addr = listener.local_addr()?;
    let accept_listener = listener
        .try_clone()
        .context("cannot share the web listener with its accept thread")?;
    let pending = Arc::new(AtomicUsize::new(0));
    let accept = thread::Builder::new()
        .name("web-accept".into())
        .spawn(move || {
            hub::accept_loop(accept_listener, &wire.hub, |stream| {
                spawn_connection(stream, &wire, &pending)
            });
        })
        .context("cannot spawn the web accept thread")?;

    tracing::info!(
        %local_addr,
        "web scanner listening (plain HTTP, no authentication: LAN only)"
    );
    Ok(WebServer { accept, listener })
}

/// The running web server.
pub struct WebServer {
    /// Thread accepting connections, stopped on shutdown.
    accept: JoinHandle<()>,
    /// The accept thread's listener, held open until shutdown so the
    /// accept thread can always be woken.
    listener: TcpListener,
}

impl WebServer {
    /// Stop accepting connections. Call it after
    /// [`WireSink::shutdown`](crate::serve::WireSink::shutdown), which
    /// closes the hub: its clients, and the accept loop's reason to run.
    pub fn shutdown(self) {
        hub::stop_accept_loop(self.accept, &self.listener);
    }
}

/// Releases a pending-connection slot when the connection's request is
/// done.
struct PendingSlot(Arc<AtomicUsize>);

impl Drop for PendingSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Hand a new connection to its own thread, so a slow peer never holds up
/// the accept thread. Beyond [`MAX_PENDING_CONNECTIONS`] it is closed.
fn spawn_connection(
    stream: TcpStream,
    wire: &WireEndpoint,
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
    let wire = wire.clone();
    thread::Builder::new()
        .name(format!("web-conn-{peer}"))
        .spawn(move || {
            if let Err(error) = handle_connection(stream, peer, &wire, slot) {
                tracing::debug!(%peer, %error, "web connection failed");
            }
        })?;
    Ok(())
}

/// Read one request and answer it; an upgrade becomes a feed client.
fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    wire: &WireEndpoint,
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
        http::Route::Redirect(location) => http::write_redirect(&mut stream, location),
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
            start_session(upgraded, endpoint, wire)
        }
    }
}

/// Start an upgraded connection's client in the wire feed's hub. Every
/// client starts out receiving every call's audio, except a signal-only
/// one, which never gets events or audio (#280).
fn start_session(
    upgraded: Upgraded,
    endpoint: http::Endpoint,
    wire: &WireEndpoint,
) -> io::Result<()> {
    let (subscriptions, greeting) = match endpoint {
        http::Endpoint::Wire => (lock(&wire.hub).new_subscriptions(), &wire.greeting[..]),
        http::Endpoint::SignalWire => (
            lock(&wire.hub).new_signal_only_subscriptions(),
            wire.hello(),
        ),
    };
    start_client(upgraded, wire, greeting, subscriptions)
}

/// A connection that has just switched to WebSocket.
struct Upgraded {
    stream: TcpStream,
    /// Bytes read past the request head: the start of WebSocket frames.
    received: Vec<u8>,
    peer: SocketAddr,
}

/// Register an upgraded connection with the wire feed's hub and start its
/// thread. The client starts with `greeting`, then the hub's replay, and
/// gets what `subscriptions` let through.
///
/// The thread learns its client id once registration is done, so it can
/// remove the client however soon its connection ends.
fn start_client(
    upgraded: Upgraded,
    wire: &WireEndpoint,
    greeting: &[SharedFrame],
    subscriptions: Arc<Subscriptions>,
) -> io::Result<()> {
    let mut session = wire::WireSession::new(Arc::clone(&subscriptions), upgraded.peer);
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
    let thread_hub = Arc::clone(&wire.hub);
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
    if let Some(id) = lock(&wire.hub).add_client(client, greeting) {
        // The thread may already have ended; then nobody needs the id.
        let _ = id_sender.send(id);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod wire_tests;
