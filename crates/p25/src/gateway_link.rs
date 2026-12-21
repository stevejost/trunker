//! `p25 trunk --gateway`: the engine's link to a gateway (#257).
//!
//! The engine connects out to the gateway, so a receiver at home needs no
//! open port. The link is one more client of the wire feed's hub, joined
//! over a WebSocket the engine opened rather than accepted: it gets the
//! same hello, talkgroup table, replay of what is open, events, audio and
//! heartbeats as a `/wire` client, and its commands (`investigate`) are
//! applied the same way, by the same thread loop as `--web`'s clients.
//! See [`trunker_wire::engine_link`] for the handshake: the credential
//! travels in the upgrade's `Authorization` header and nowhere else, and
//! is never logged.
//!
//! The link reconnects with backoff whenever it fails or drops, until the
//! feed shuts down. Until gateways have TLS (#259) it is plain `ws://`,
//! which carries the credential in clear, so the gateway must be at a LAN
//! address.

use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossbeam_channel::bounded;
use trunker_wire::engine_link::{EngineCredential, is_lan_address};
use tungstenite::WebSocket;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::{HeaderValue, StatusCode, Uri, header};
use tungstenite::protocol::WebSocketConfig;

use crate::hub::{CLIENT_QUEUE_FRAMES, Client, Hub};
use crate::lock;
use crate::serve::WireEndpoint;
use crate::web::client::{self, Keepalive};
use crate::web::wire::WireSession;

/// Longest wait for the gateway to accept the TCP connection, and for
/// each read or write of the handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Delay before the first reconnect; it doubles with each failure.
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);

/// Longest delay between reconnects.
const MAX_BACKOFF: Duration = Duration::from_secs(15);

/// How often a waiting link checks whether the feed has shut down.
const SHUTDOWN_POLL: Duration = Duration::from_millis(100);

/// Where the link goes: the URL as given, and its host and port.
#[derive(Debug, Clone)]
struct Target {
    uri: Uri,
    host: String,
    port: u16,
}

/// Check `url` and `credential`, then keep the feed behind `endpoint`
/// linked to the gateway at `url` from a thread of its own until the
/// feed shuts down.
pub fn start(url: &str, credential: EngineCredential, endpoint: WireEndpoint) -> Result<()> {
    let target = target(url)?;
    resolve(&target)?;
    tracing::info!(gateway = %target.uri, "linking to the gateway (plain WebSocket: LAN only)");
    thread::Builder::new()
        .name("gateway-link".into())
        .spawn(move || supervise(&target, &credential, &endpoint))
        .context("cannot spawn the gateway link thread")?;
    Ok(())
}

/// Parse `--gateway`: a `ws://` URL with a host and no user name or
/// password (the credential never goes in the URL).
fn target(url: &str) -> Result<Target> {
    let uri: Uri = url.parse().with_context(|| {
        format!("--gateway {url:?} is not a URL such as ws://192.168.1.10:7360/engine")
    })?;
    match uri.scheme_str() {
        Some("ws") => {}
        Some("wss") => bail!(
            "--gateway: wss:// is not supported yet (gateway TLS is #259); use ws:// to a gateway on the LAN"
        ),
        _ => bail!("--gateway {url:?} must start with ws://"),
    }
    let Some(authority) = uri.authority() else {
        bail!("--gateway {url:?} names no host");
    };
    if authority.as_str().contains('@') {
        bail!(
            "--gateway must not carry a user name or password; the credential goes in \
             --engine-credential-file or {}",
            trunker_wire::engine_link::ENGINE_CREDENTIAL_ENV
        );
    }
    Ok(Target {
        host: authority.host().to_owned(),
        port: authority.port_u16().unwrap_or(80),
        uri,
    })
}

/// The gateway's addresses; an error unless every one is on the LAN, the
/// only place the credential may go in clear.
fn resolve(target: &Target) -> Result<Vec<SocketAddr>> {
    let host = target.host.trim_start_matches('[').trim_end_matches(']');
    let addresses: Vec<SocketAddr> = (host, target.port)
        .to_socket_addrs()
        .with_context(|| format!("cannot resolve the gateway host {host}"))?
        .collect();
    if addresses.is_empty() || !addresses.iter().all(|address| is_lan_address(address.ip())) {
        bail!(
            "--gateway: {host} is not a loopback or LAN address; without TLS the link carries \
             the engine credential in clear, so it stays on the LAN"
        );
    }
    Ok(addresses)
}

/// Link, and relink with backoff, until the feed shuts down.
fn supervise(target: &Target, credential: &EngineCredential, endpoint: &WireEndpoint) {
    let mut failures: u32 = 0;
    while !lock(&endpoint.hub).is_closed() {
        match connect(target, credential) {
            Ok((socket, peer)) => {
                failures = 0;
                tracing::info!(gateway = %target.uri, "linked to the gateway");
                if let Err(error) = run_link(socket, peer, endpoint) {
                    tracing::warn!(%error, "cannot run the gateway link");
                }
                if lock(&endpoint.hub).is_closed() {
                    break;
                }
                tracing::warn!(gateway = %target.uri, "gateway link lost; reconnecting");
            }
            Err(error) => {
                failures = failures.saturating_add(1);
                tracing::warn!(gateway = %target.uri, %error, retry_in = ?backoff(failures),
                    "cannot link to the gateway");
            }
        }
        wait_unless_closed(backoff(failures.max(1)), &endpoint.hub);
    }
    tracing::debug!("gateway link stopped");
}

/// The delay before reconnect attempt `failures`: doubling from
/// [`INITIAL_BACKOFF`] up to [`MAX_BACKOFF`].
fn backoff(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    INITIAL_BACKOFF
        .saturating_mul(1 << doublings)
        .min(MAX_BACKOFF)
}

/// Sleep for `delay`, or less once the hub closes.
fn wait_unless_closed(delay: Duration, hub: &Mutex<Hub>) {
    let deadline = Instant::now() + delay;
    while Instant::now() < deadline && !lock(hub).is_closed() {
        thread::sleep(SHUTDOWN_POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// Open the link: TCP, then the WebSocket upgrade with the credential.
fn connect(
    target: &Target,
    credential: &EngineCredential,
) -> Result<(WebSocket<TcpStream>, SocketAddr)> {
    let stream = connect_any(&resolve(target)?).context("cannot reach the gateway")?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    let peer = stream.peer_addr()?;
    let mut request = (&target.uri).into_client_request()?;
    // A credential is printable ASCII, which every header value may be.
    let mut authorization = HeaderValue::from_str(&credential.authorization())
        .context("the engine credential cannot travel in a header")?;
    authorization.set_sensitive(true);
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, authorization);
    let config = WebSocketConfig::default()
        .max_message_size(Some(crate::web::MAX_CLIENT_MESSAGE_BYTES))
        .max_frame_size(Some(crate::web::MAX_CLIENT_MESSAGE_BYTES));
    match tungstenite::client::client_with_config(request, stream, Some(config)) {
        Ok((socket, _)) => {
            // The link's thread polls for input itself, as a web client's
            // does; writes keep the timeout.
            socket.get_ref().set_read_timeout(None)?;
            Ok((socket, peer))
        }
        Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response)))
            if response.status() == StatusCode::UNAUTHORIZED =>
        {
            bail!("the gateway refused the engine credential (401): it must match the gateway's")
        }
        Err(error) => bail!("WebSocket handshake failed: {error}"),
    }
}

/// A TCP connection to the first of `addresses` that answers, or the
/// last one's error.
fn connect_any(addresses: &[SocketAddr]) -> io::Result<TcpStream> {
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "no address");
    for address in addresses {
        match TcpStream::connect_timeout(address, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

/// Join the link to the feed's hub as a client, and return once it ends.
fn run_link(
    socket: WebSocket<TcpStream>,
    peer: SocketAddr,
    endpoint: &WireEndpoint,
) -> io::Result<()> {
    let stream = socket.get_ref().try_clone()?;
    let subscriptions = lock(&endpoint.hub).new_subscriptions();
    let mut session = WireSession::new(Arc::clone(&subscriptions), peer);
    let (sender, queue) = bounded(CLIENT_QUEUE_FRAMES);
    let (id_sender, id_receiver) = bounded(1);
    let (done_sender, done) = bounded::<()>(1);
    let hub = Arc::clone(&endpoint.hub);
    let name = format!("gateway {peer}");
    let thread_name = name.clone();
    let writer = thread::Builder::new()
        .name("gateway-link-io".into())
        .spawn(move || {
            client::run(
                socket,
                &queue,
                &thread_name,
                Keepalive::DEFAULT,
                &mut session,
            );
            if let Ok(id) = id_receiver.recv() {
                lock(&hub).remove_client(id);
            }
            let _ = done_sender.send(());
        })?;
    let client = Client::new(name, sender, subscriptions, stream, writer);
    if let Some(id) = lock(&endpoint.hub).add_client(client, &endpoint.greeting) {
        let _ = id_sender.send(id);
    }
    drop(id_sender);
    // Err only if the thread is gone without a word, which is an end too.
    let _ = done.recv();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::hash::{BuildHasher, RandomState};
    use std::net::TcpListener;

    use trunker_wire::{Frame, FrameKind, Hello};
    use tungstenite::Message;
    use tungstenite::handshake::server::{ErrorResponse, Request, Response};

    use super::*;
    use crate::serve::{self, FeedSettings};

    fn throwaway_credential() -> EngineCredential {
        let state = RandomState::new();
        let text: String = (0..4)
            .map(|part| format!("{:016x}", state.hash_one(part)))
            .collect();
        EngineCredential::new(&text).unwrap()
    }

    #[test]
    fn the_url_must_be_plain_websocket_with_no_credentials() {
        assert_eq!(target("ws://127.0.0.1:7360/engine").unwrap().port, 7360);
        assert_eq!(target("ws://localhost/engine").unwrap().port, 80);
        for bad in [
            "wss://127.0.0.1:7360/engine",
            "http://127.0.0.1:7360/engine",
            "ws://user:secret@127.0.0.1:7360/engine",
            "127.0.0.1:7360",
        ] {
            assert!(target(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_gateway_must_be_on_the_lan() {
        assert!(resolve(&target("ws://127.0.0.1:7360/engine").unwrap()).is_ok());
        assert!(resolve(&target("ws://[::1]:7360/engine").unwrap()).is_ok());
        assert!(resolve(&target("ws://192.168.1.10:7360/engine").unwrap()).is_ok());
        assert!(resolve(&target("ws://8.8.8.8:7360/engine").unwrap()).is_err());
    }

    #[test]
    fn backoff_doubles_to_its_cap() {
        assert_eq!(backoff(1), INITIAL_BACKOFF);
        assert_eq!(backoff(2), INITIAL_BACKOFF * 2);
        assert_eq!(backoff(100), MAX_BACKOFF);
    }

    /// Accept one engine on `listener`, checking its credential as a
    /// gateway does, and return its first frame.
    fn accept_hello(listener: &TcpListener, credential: &EngineCredential) -> Frame {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let check = |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
            let presented = request.headers().get(header::AUTHORIZATION).unwrap();
            assert!(credential.accepts(presented.to_str().unwrap()));
            assert_eq!(request.uri().path(), "/engine");
            Ok(response)
        };
        let mut socket = tungstenite::accept_hdr(stream, check).unwrap();
        loop {
            if let Message::Binary(bytes) = socket.read().unwrap() {
                return Frame::from_message(&bytes).unwrap();
            }
        }
    }

    #[test]
    fn the_link_greets_the_gateway_and_comes_back_after_a_drop() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/engine", listener.local_addr().unwrap());
        let credential = throwaway_credential();
        let sink = serve::feed(FeedSettings::named("demo")).unwrap();
        start(&url, credential.clone(), sink.endpoint()).unwrap();

        let hello: Hello = accept_hello(&listener, &credential)
            .json(FrameKind::Hello)
            .unwrap();
        assert_eq!(hello.systems[0].name, "demo");
        // The first connection is dropped when accept_hello returns; the
        // link comes back and greets again.
        let again = accept_hello(&listener, &credential);
        assert_eq!(again.kind, FrameKind::Hello);
        sink.shutdown();
    }
}
