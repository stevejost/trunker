//! The listener: accept connections, answer each request on its own
//! thread, and turn upgrades into engine or client connections.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, bounded};
use thiserror::Error;
use trunker_wire::Role;
use trunker_wire::engine_link::{EngineCredential, is_lan_address};
use tungstenite::WebSocket;
use tungstenite::protocol::Role as SocketRole;

use crate::app::AppFiles;
use crate::auth::{Verifier, keep_keys_fresh};
use crate::history::STEP;
use crate::http::{self, Peer, Route, Status};
use crate::lock;
use crate::profiles::{RateLimit, SharedStore};
use crate::session::{COMMAND_LIMIT, ClientSession, EngineSession, SignIn};
use crate::socket::{self, PeerStream};
use crate::state::{CLIENT_QUEUE_FRAMES, ClientRefusal, ENGINE_QUEUE_FRAMES, Gateway, Outlet};
use crate::store::Store;

/// How long a connection may take to send its request head, and the
/// longest any socket write may block before the peer is dropped.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

/// Most connections reading their request at once; more are closed. Each
/// costs a thread for up to [`SOCKET_TIMEOUT`].
const MAX_PENDING_CONNECTIONS: usize = 32;

/// Pause after a failed `accept`, so a persistent failure such as running
/// out of file descriptors does not spin the accept thread.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

/// Longest shutdown waits to connect to its own listener to wake the
/// accept thread.
const WAKE_TIMEOUT: Duration = Duration::from_secs(1);

/// Why the gateway could not start.
#[derive(Debug, Error)]
pub enum StartError {
    /// The address includes every interface, public ones too.
    #[error(
        "{0} listens on every interface; without TLS and connection limits the gateway \
         is LAN only, so give a loopback or LAN address such as 127.0.0.1:7360 or 192.168.1.10:7360"
    )]
    Unspecified(SocketAddr),
    /// The address is not on the LAN.
    #[error(
        "{0} is not a loopback or LAN address; without TLS and connection limits the \
         gateway is LAN only"
    )]
    NotLan(SocketAddr),
    /// Binding or setting up the listener failed.
    #[error("cannot listen on {address}: {source}")]
    Listen {
        /// The address.
        address: SocketAddr,
        /// Why.
        source: io::Error,
    },
}

/// What the gateway serves.
pub struct GatewayConfig {
    /// Where to listen: a loopback or LAN address.
    pub listen: SocketAddr,
    /// The credential the engine must present.
    pub credential: EngineCredential,
    /// The web app, served under `/app/`; empty to serve none.
    pub app: AppFiles,
    /// Checks clients' access tokens; `None` lets everyone on the LAN in.
    pub auth: Option<Verifier>,
    /// Users' roles and profiles (#260), used only with `auth`; `None`
    /// keeps neither.
    pub store: Option<Store>,
}

/// A running gateway.
pub struct RunningGateway {
    state: Arc<Mutex<Gateway>>,
    accept: JoinHandle<()>,
    /// The accept thread's listener, held so the thread can be woken.
    listener: TcpListener,
    /// Dropped to stop the thread that refreshes the sign-in keys.
    _refresh_keys: Option<Sender<()>>,
    /// Dropped to stop the thread that samples the history.
    _sample: Sender<()>,
}

/// What every connection's thread shares.
struct Shared {
    state: Arc<Mutex<Gateway>>,
    credential: EngineCredential,
    app: AppFiles,
    auth: Option<Auth>,
    pending: AtomicUsize,
}

/// Signing in, where it is needed.
struct Auth {
    verifier: Arc<Verifier>,
    store: Option<Arc<SharedStore>>,
    /// The body of `GET /auth/config`.
    client_config: String,
}

/// Check that `address` is LAN only, and bind it.
pub(crate) fn listen(address: SocketAddr) -> Result<TcpListener, StartError> {
    if address.ip().is_unspecified() {
        return Err(StartError::Unspecified(address));
    }
    if !is_lan_address(address.ip()) {
        return Err(StartError::NotLan(address));
    }
    TcpListener::bind(address).map_err(|source| StartError::Listen { address, source })
}

/// Listen where `config` says, a LAN address, and start accepting.
pub fn start(config: GatewayConfig) -> Result<RunningGateway, StartError> {
    let address = config.listen;
    let listen_error = |source| StartError::Listen { address, source };
    let listener = listen(address)?;
    let accept_listener = listener.try_clone().map_err(listen_error)?;
    let state = Arc::new(Mutex::new(Gateway::default()));
    let store = config.store.map(|store| Arc::new(SharedStore::new(store)));
    let auth = config.auth.map(|verifier| Auth {
        store,
        client_config: verifier.client_config(),
        verifier: Arc::new(verifier),
    });
    let refresh_keys = auth
        .as_ref()
        .map(|auth| spawn_key_refresh(&auth.verifier))
        .transpose()
        .map_err(listen_error)?;
    let sample = spawn_sampling(&state).map_err(listen_error)?;
    let shared = Arc::new(Shared {
        state: Arc::clone(&state),
        credential: config.credential,
        app: config.app,
        auth,
        pending: AtomicUsize::new(0),
    });
    let accept = thread::Builder::new()
        .name("gateway-accept".into())
        .spawn(move || accept_loop(&accept_listener, &shared))
        .map_err(listen_error)?;
    Ok(RunningGateway {
        state,
        accept,
        listener,
        _refresh_keys: refresh_keys,
        _sample: sample,
    })
}

/// Start the thread that fetches the sign-in provider's keys now and
/// refreshes them until the returned sender is dropped.
fn spawn_key_refresh(verifier: &Arc<Verifier>) -> io::Result<Sender<()>> {
    let (running, stop) = bounded(0);
    let verifier = Arc::clone(verifier);
    thread::Builder::new()
        .name("gateway-keys".into())
        .spawn(move || keep_keys_fresh(&verifier, &stop))?;
    Ok(running)
}

/// Start the thread that samples the history until the returned sender is
/// dropped.
fn spawn_sampling(state: &Arc<Mutex<Gateway>>) -> io::Result<Sender<()>> {
    let (running, stop) = bounded::<()>(0);
    let state = Arc::clone(state);
    thread::Builder::new()
        .name("gateway-history".into())
        .spawn(move || {
            let every = crossbeam_channel::tick(STEP);
            loop {
                crossbeam_channel::select! {
                    recv(stop) -> _ => return,
                    recv(every) -> _ => lock(&state).sample(),
                }
            }
        })?;
    Ok(running)
}

impl RunningGateway {
    /// The address it listens on.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// The gateway's state, for tests to wait on.
    pub fn state(&self) -> &Arc<Mutex<Gateway>> {
        &self.state
    }

    /// Run until the accept thread ends, which is never short of a panic.
    pub fn wait(self) {
        if self.accept.join().is_err() {
            tracing::error!("the accept thread panicked");
        }
    }

    /// Stop: refuse new connections and close every connection after
    /// what it has queued.
    pub fn shutdown(self) {
        lock(&self.state).close();
        let woken = self
            .listener
            .local_addr()
            .and_then(|address| TcpStream::connect_timeout(&wake_address(address), WAKE_TIMEOUT));
        if let Err(error) = woken {
            tracing::warn!(%error, "cannot wake the accept thread; leaving it running");
            return;
        }
        if self.accept.join().is_err() {
            tracing::warn!("the accept thread panicked");
        }
    }
}

/// The address to connect to for reaching a listener bound to `address`:
/// an unspecified IP becomes the loopback address.
fn wake_address(mut address: SocketAddr) -> SocketAddr {
    match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => address.set_ip(Ipv4Addr::LOCALHOST.into()),
        IpAddr::V6(ip) if ip.is_unspecified() => address.set_ip(Ipv6Addr::LOCALHOST.into()),
        _ => {}
    }
    address
}

/// Accept connections until the gateway is closed, each on its own thread.
fn accept_loop(listener: &TcpListener, shared: &Arc<Shared>) {
    for stream in listener.incoming() {
        if lock(&shared.state).client_refusal() == Some(ClientRefusal::Closed) {
            break;
        }
        match stream {
            Ok(stream) => {
                if let Err(error) = spawn_connection(stream, shared) {
                    tracing::warn!(%error, "cannot set up a connection");
                }
            }
            Err(error) => {
                tracing::warn!(%error, backoff = ?ACCEPT_ERROR_BACKOFF, "accept failed");
                thread::sleep(ACCEPT_ERROR_BACKOFF);
            }
        }
    }
    tracing::debug!("accept loop stopped");
}

/// Releases a pending-connection slot when the request has been read.
struct PendingSlot<'a>(&'a AtomicUsize);

impl Drop for PendingSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Answer a new connection on its own thread, so a slow peer never holds
/// up the accept thread. Beyond [`MAX_PENDING_CONNECTIONS`] it is closed.
fn spawn_connection(stream: TcpStream, shared: &Arc<Shared>) -> io::Result<()> {
    if shared.pending.fetch_add(1, Ordering::Relaxed) >= MAX_PENDING_CONNECTIONS {
        shared.pending.fetch_sub(1, Ordering::Relaxed);
        tracing::debug!(
            limit = MAX_PENDING_CONNECTIONS,
            "too many connections opening at once"
        );
        lock(&shared.state).refused_opening();
        return Ok(());
    }
    let peer = stream.peer_addr()?;
    let shared = Arc::clone(shared);
    thread::Builder::new()
        .name(format!("gateway-conn-{peer}"))
        .spawn(move || {
            if let Err(error) = handle_connection(stream, peer, &shared) {
                tracing::debug!(%peer, %error, "connection failed");
            }
        })?;
    Ok(())
}

/// Read one request and answer it; an upgrade becomes an engine or a
/// client connection.
fn handle_connection(mut stream: TcpStream, peer: SocketAddr, shared: &Shared) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(SOCKET_TIMEOUT))?;
    stream.set_write_timeout(Some(SOCKET_TIMEOUT))?;
    let slot = PendingSlot(&shared.pending);
    let request = match http::read_request(&mut stream) {
        Ok(request) => request,
        Err(error) => {
            tracing::debug!(%peer, %error, "unreadable request");
            return match error.status() {
                Some(status) => http::write_status(&mut stream, status),
                None => Ok(()),
            };
        }
    };
    drop(slot);
    let client_config = shared.auth.as_ref().map(|auth| auth.client_config.as_str());
    match http::route(&request, &shared.credential, &shared.app, client_config) {
        Route::AuthConfig(config) => http::write_auth_config(&mut stream, config),
        Route::File(file) => http::write_file(&mut stream, file),
        Route::Status(status) => {
            if status == Status::Unauthorized {
                tracing::warn!(%peer, "an engine presented no or a wrong credential; refused");
            }
            http::write_status(&mut stream, status)
        }
        Route::Upgrade {
            peer: who,
            accept_key,
        } => {
            if who == Peer::Client
                && let Some(refusal) = lock(&shared.state).client_refusal()
            {
                tracing::debug!(%peer, ?refusal, "client refused");
                return http::write_status(&mut stream, Status::ServiceUnavailable);
            }
            http::write_upgrade(&mut stream, &accept_key)?;
            let socket = upgraded(&stream, request.rest)?;
            match who {
                Peer::Engine => start_engine(stream, socket, peer, &shared.state),
                Peer::Client => start_client(stream, socket, peer, shared),
            }
        }
    }
}

/// The WebSocket over an upgraded `stream`, whose first bytes, read with
/// the request head, are `received`. Its thread polls for input itself,
/// so reads never time out; writes keep [`SOCKET_TIMEOUT`], which is all
/// that stops a peer that has stopped reading from holding the thread.
fn upgraded(stream: &TcpStream, received: Vec<u8>) -> io::Result<WebSocket<PeerStream>> {
    stream.set_read_timeout(None)?;
    Ok(WebSocket::from_partially_read(
        PeerStream::new(stream.try_clone()?),
        received,
        SocketRole::Server,
        Some(socket::config()),
    ))
}

/// Link the engine and start its connection's thread.
fn start_engine(
    stream: TcpStream,
    socket: WebSocket<PeerStream>,
    peer: SocketAddr,
    state: &Arc<Mutex<Gateway>>,
) -> io::Result<()> {
    let (sender, queue) = bounded(ENGINE_QUEUE_FRAMES);
    let peer = peer.to_string();
    let outlet = Outlet {
        peer: peer.clone(),
        sender,
        socket: stream,
    };
    let id = lock(state).engine_connected(outlet);
    let mut session = EngineSession {
        gateway: Arc::clone(state),
        id,
    };
    let spawned = thread::Builder::new()
        .name(format!("gateway-engine-{peer}"))
        .spawn(move || {
            socket::run(socket, &queue, &peer, &mut session);
            lock(&session.gateway).engine_gone(session.id);
        });
    if let Err(error) = spawned {
        lock(state).engine_gone(id);
        return Err(error);
    }
    Ok(())
}

/// Register a client and start its connection's thread.
fn start_client(
    stream: TcpStream,
    socket: WebSocket<PeerStream>,
    peer: SocketAddr,
    shared: &Shared,
) -> io::Result<()> {
    let (sender, queue) = bounded(CLIENT_QUEUE_FRAMES);
    let peer = peer.to_string();
    let outlet = Outlet {
        peer: peer.clone(),
        sender,
        socket: stream,
    };
    let sign_in = shared
        .auth
        .as_ref()
        .map(|auth| SignIn::new(Arc::clone(&auth.verifier), auth.store.clone()));
    // Without signing in, everyone on the LAN may do everything.
    let role = sign_in.is_none().then_some(Role::Admin);
    // Refused if the engine's hello changed since the request, or the
    // gateway is full or stopping.
    let Some(id) = lock(&shared.state).add_client(outlet, role) else {
        return Ok(());
    };
    let mut session = ClientSession {
        gateway: Arc::clone(&shared.state),
        id,
        peer: peer.clone(),
        sign_in,
        commands: RateLimit::new(COMMAND_LIMIT, Instant::now()),
    };
    let spawned = thread::Builder::new()
        .name(format!("gateway-client-{peer}"))
        .spawn(move || {
            socket::run(socket, &queue, &peer, &mut session);
            lock(&session.gateway).remove_client(session.id);
        });
    if let Err(error) = spawned {
        lock(&shared.state).remove_client(id);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_log::with_log;

    #[test]
    fn connections_past_the_pending_limit_are_logged_as_a_count() {
        let shared = Arc::new(Shared {
            state: Arc::default(),
            credential: EngineCredential::new(&"x".repeat(64)).unwrap(),
            app: AppFiles::default(),
            auth: None,
            pending: AtomicUsize::new(MAX_PENDING_CONNECTIONS),
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        with_log(|log| {
            for _ in 0..2 {
                spawn_connection(TcpStream::connect(address).unwrap(), &shared).unwrap();
            }
            assert_eq!(log.text(), "");
            lock(&shared.state).sample();
            assert!(log.text().contains("connections=2"), "{}", log.text());
            let logged = log.text();
            lock(&shared.state).sample();
            assert_eq!(log.text(), logged, "nothing new");
        });
    }
}
