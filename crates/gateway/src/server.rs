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
use crate::headers::{ConnectSource, SecurityHeaders, SourceError, connect_src};
use crate::history::STEP;
use crate::http::{
    self, Peer, REQUEST_TIMEOUT, RESPONSE_TIMEOUT, Route, SOCKET_TIMEOUT, Status, TimedStream,
};
use crate::lock;
use crate::profiles::SharedStore;
use crate::session::{ClientSession, EngineSession, SignIn};
use crate::socket::{self, PeerStream};
use crate::state::{CLIENT_QUEUE_FRAMES, ClientRefusal, ENGINE_QUEUE_FRAMES, Gateway, Outlet};
use crate::store::Store;

/// Most connections reading their request, or taking a short answer, at
/// once; more are closed. Each costs a thread, for up to
/// [`REQUEST_TIMEOUT`] while it reads.
const MAX_PENDING_CONNECTIONS: usize = 32;

/// Most files of the app being sent at once; more get `503`. Each costs a
/// thread for up to [`RESPONSE_TIMEOUT`]. With
/// [`MAX_PENDING_CONNECTIONS`] it bounds the threads of connections that
/// are not WebSockets; it is apart from it so that slow downloads never
/// keep an engine or a client from connecting.
const MAX_FILE_RESPONSES: usize = 128;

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
    /// The page could not be allowed to reach the sign-in provider.
    #[error("the OIDC issuer cannot be named in a Content-Security-Policy: {0}")]
    Issuer(#[from] SourceError),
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
    /// Origins the app may connect to besides the gateway's and the
    /// sign-in issuer's.
    pub connect_sources: Vec<ConnectSource>,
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
    headers: SecurityHeaders,
    auth: Option<Auth>,
    /// Connections whose request is being read or answered.
    pending: Arc<Slots>,
    /// Files being sent.
    responses: Arc<Slots>,
    /// How long a peer may take to receive a whole response:
    /// [`RESPONSE_TIMEOUT`], but for tests.
    response_timeout: Duration,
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
    let mut connect_sources = config.connect_sources;
    if let Some(verifier) = &config.auth {
        connect_sources.push(ConnectSource::of_url(verifier.issuer())?);
    }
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
        headers: SecurityHeaders::new(&connect_sources),
        auth,
        pending: Slots::new(MAX_PENDING_CONNECTIONS),
        responses: Slots::new(MAX_FILE_RESPONSES),
        response_timeout: RESPONSE_TIMEOUT,
    });
    let accept = thread::Builder::new()
        .name("gateway-accept".into())
        .spawn(move || accept_loop(&accept_listener, &shared))
        .map_err(listen_error)?;
    tracing::info!(
        connect_src = %connect_src(&connect_sources),
        "the web app may connect only to these; one built with a SENTRY_DSN needs the DSN's \
         origin here (--csp-connect-src), or its reports are blocked"
    );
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

/// A limit on how many connections do something at once.
struct Slots {
    used: AtomicUsize,
    limit: usize,
}

impl Slots {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            used: AtomicUsize::new(0),
            limit,
        })
    }

    /// Take a slot until the returned value is dropped; `None` when all
    /// are taken.
    fn take(self: &Arc<Self>) -> Option<Slot> {
        // Holds a slot from the start, so it is given back either way.
        let slot = Slot(Arc::clone(self));
        (self.used.fetch_add(1, Ordering::Relaxed) < self.limit).then_some(slot)
    }
}

/// One of the [`Slots`], released when dropped.
struct Slot(Arc<Slots>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.used.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Answer a new connection on its own thread, so a slow peer never holds
/// up the accept thread. Beyond [`MAX_PENDING_CONNECTIONS`] it is closed.
fn spawn_connection(stream: TcpStream, shared: &Arc<Shared>) -> io::Result<()> {
    let accepted = Instant::now();
    let Some(slot) = shared.pending.take() else {
        tracing::warn!(
            limit = MAX_PENDING_CONNECTIONS,
            "too many connections opening at once"
        );
        return Ok(());
    };
    let peer = stream.peer_addr()?;
    let shared = Arc::clone(shared);
    thread::Builder::new()
        .name(format!("gateway-conn-{peer}"))
        .spawn(move || {
            if let Err(error) = handle_connection(stream, peer, &shared, slot, accepted) {
                tracing::debug!(%peer, %error, "connection failed");
            }
        })?;
    Ok(())
}

/// Read one request and answer it; an upgrade becomes an engine or a
/// client connection. `pending` is held until the answer is written or,
/// for a file, until that has a slot of its own.
fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    shared: &Shared,
    pending: Slot,
    accepted: Instant,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let read = http::read_request(&mut TimedStream::new(&stream, accepted + REQUEST_TIMEOUT));
    let mut answer = TimedStream::new(&stream, Instant::now() + shared.response_timeout);
    let headers = &shared.headers;
    let request = match read {
        Ok(request) => request,
        Err(error) => {
            tracing::debug!(%peer, %error, "unreadable request");
            return match error.status() {
                Some(status) => http::write_status(&mut answer, headers, status),
                None => Ok(()),
            };
        }
    };
    let client_config = shared.auth.as_ref().map(|auth| auth.client_config.as_str());
    match http::route(&request, &shared.credential, &shared.app, client_config) {
        Route::AuthConfig(config) => http::write_auth_config(&mut answer, headers, config),
        Route::File(file) => {
            let Some(_response) = shared.responses.take() else {
                tracing::warn!(limit = MAX_FILE_RESPONSES, "too many files being sent");
                return http::write_status(&mut answer, headers, Status::ServiceUnavailable);
            };
            drop(pending);
            http::write_file(&mut answer, headers, file)
        }
        Route::Status(status) => {
            if status == Status::Unauthorized {
                tracing::warn!(%peer, "an engine presented no or a wrong credential; refused");
            }
            http::write_status(&mut answer, headers, status)
        }
        Route::Upgrade {
            peer: who,
            accept_key,
        } => {
            if who == Peer::Client
                && let Some(refusal) = lock(&shared.state).client_refusal()
            {
                tracing::info!(%peer, ?refusal, "client refused");
                return http::write_status(&mut answer, headers, Status::ServiceUnavailable);
            }
            http::write_upgrade(&mut answer, &accept_key)?;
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
/// so reads never time out; one write may block for [`SOCKET_TIMEOUT`],
/// which is all that stops a peer that has stopped reading from holding
/// the thread.
fn upgraded(stream: &TcpStream, received: Vec<u8>) -> io::Result<WebSocket<PeerStream>> {
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(SOCKET_TIMEOUT))?;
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
    use std::io::{Read, Write};

    use super::*;

    const CREDENTIAL: &str = "test-credential-0123456789abcdef0123";

    /// What the connections of a gateway that serves `app` share.
    fn shared(app: AppFiles) -> Shared {
        Shared {
            state: Arc::default(),
            credential: EngineCredential::new(CREDENTIAL).unwrap(),
            app,
            headers: SecurityHeaders::new(&[]),
            auth: None,
            pending: Slots::new(1),
            responses: Slots::new(1),
            response_timeout: RESPONSE_TIMEOUT,
        }
    }

    /// A peer that has sent `request` to a gateway.
    fn send(request: &str, shared: Shared) -> TcpStream {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        spawn_connection(listener.accept().unwrap().0, &Arc::new(shared)).unwrap();
        peer.write_all(request.as_bytes()).unwrap();
        peer.set_read_timeout(Some(SOCKET_TIMEOUT)).unwrap();
        peer
    }

    /// What a gateway that sends at most `file_responses` files at once
    /// answers to `request`.
    fn answer(request: &str, app: AppFiles, file_responses: usize) -> String {
        let shared = Shared {
            responses: Slots::new(file_responses),
            ..shared(app)
        };
        let mut head = [0u8; 12];
        send(request, shared).read_exact(&mut head).unwrap();
        String::from_utf8(head.to_vec()).unwrap()
    }

    fn app(name: &str, index: &[u8]) -> AppFiles {
        let directory = std::env::temp_dir().join(format!(
            "trunker-gateway-server-{name}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("index.html"), index).unwrap();
        let app = AppFiles::load(&directory).unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        app
    }

    #[test]
    fn slots_are_limited_and_given_back() {
        let slots = Slots::new(2);
        let first = slots.take().unwrap();
        let _second = slots.take().unwrap();
        assert!(slots.take().is_none());
        assert!(slots.take().is_none());
        drop(first);
        let _third = slots.take().unwrap();
        assert!(slots.take().is_none());
    }

    #[test]
    fn at_the_limit_of_files_being_sent_only_files_are_refused() {
        let get = "GET /app/ HTTP/1.1\r\n\r\n";
        assert_eq!(answer(get, app("room", b"<html>"), 1), "HTTP/1.1 200");
        assert_eq!(answer(get, app("full", b"<html>"), 0), "HTTP/1.1 503");
        let engine = format!(
            "GET /engine HTTP/1.1\r\nAuthorization: Bearer {CREDENTIAL}\r\n\
             Upgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        assert_eq!(answer(&engine, app("engine", b"<html>"), 0), "HTTP/1.1 101");
    }

    #[test]
    fn a_peer_that_reads_its_response_slowly_is_disconnected_at_the_deadline() {
        /// Takes the peer below 20 s to read, and does not fit the sockets'
        /// buffers.
        const BODY_BYTES: usize = 64 * 1024 * 1024;
        /// Enough at a time that the gateway's writes keep going through,
        /// so that [`SOCKET_TIMEOUT`] never ends them: the system lets a
        /// blocked writer go on only once much of its buffer has drained.
        const READ_BYTES: usize = 64 * 1024;
        const PAUSE: Duration = Duration::from_millis(20);
        const DEADLINE: Duration = Duration::from_secs(1);
        /// For a busy machine.
        const SLACK: Duration = Duration::from_secs(3);
        let shared = Shared {
            response_timeout: DEADLINE,
            ..shared(app("slow", &vec![b' '; BODY_BYTES]))
        };
        let started = Instant::now();
        let mut peer = send("GET /app/ HTTP/1.1\r\n\r\n", shared);
        let mut some = vec![0u8; READ_BYTES];
        // A closed connection shows at once when writing to it fails;
        // reading would first go through what the buffers still hold.
        while matches!(peer.read(&mut some), Ok(1..)) && peer.write_all(b"x").is_ok() {
            assert!(started.elapsed() < DEADLINE + SLACK, "still connected");
            thread::sleep(PAUSE);
        }
        let took = started.elapsed();
        assert!(took >= DEADLINE, "disconnected early, after {took:?}");
    }
}
