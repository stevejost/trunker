//! One web client's thread: write its queued messages to the WebSocket.
//!
//! A sync tungstenite socket cannot be read and written from two threads,
//! so one thread does both. It blocks on the client's queue for at most
//! [`POLL_INTERVAL`], writes what arrives, and between messages reads
//! whatever the browser sent without waiting: pongs, a close, or text
//! frames, which go to the caller's request handler; a reply it returns
//! goes to this client alone. Reading lets tungstenite answer the
//! browser's pings and close handshake.
//!
//! The server pings every [`PING_INTERVAL`]; a peer that sends nothing at
//! all, not even a pong, for [`SILENCE_LIMIT`] is gone and is dropped.
//! The thread ends when the queue closes (the hub dropped the client or
//! the server is shutting down: queued messages are written first, then a
//! close frame with 1001 Going Away), when a write fails, or when the peer
//! closes.

use std::io;
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use tungstenite::protocol::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Bytes, Message, Utf8Bytes, WebSocket};

/// Longest the thread waits for a queued message before checking the
/// socket for input, and the period of those checks under load.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How often the server pings the page (web protocol v1).
pub const PING_INTERVAL: Duration = Duration::from_secs(10);

/// How long a peer may send nothing, not even a pong, before it is
/// dropped: three missed pings.
const SILENCE_LIMIT: Duration = Duration::from_secs(30);

/// A client connection's keepalive timing.
#[derive(Debug, Clone, Copy)]
pub struct Keepalive {
    /// How often the server pings.
    pub ping_interval: Duration,
    /// How long the peer may stay silent before it is dropped.
    pub silence_limit: Duration,
}

impl Keepalive {
    /// The timing of web protocol v1: [`PING_INTERVAL`], [`SILENCE_LIMIT`].
    pub const V1: Self = Self {
        ping_interval: PING_INTERVAL,
        silence_limit: SILENCE_LIMIT,
    };
}

/// What a check of the socket's input found.
enum Input {
    /// The peer sent something (and is alive).
    Heard,
    /// Nothing to read yet.
    Quiet,
    /// The peer closed the connection or broke the protocol.
    Closed,
}

/// Answers a text message from the page: the reply to send it, if any.
pub type RequestHandler<'a> = &'a mut dyn FnMut(&str) -> Option<Message>;

/// Run one client until its queue closes or its connection ends. Text
/// messages from the page go to `requests`, and its replies back to the
/// page.
pub fn run(
    mut socket: WebSocket<TcpStream>,
    queue: &Receiver<Message>,
    peer: &str,
    keepalive: Keepalive,
    requests: RequestHandler<'_>,
) {
    let now = Instant::now();
    let (mut last_ping, mut last_heard, mut last_poll) = (now, now, now);
    loop {
        match queue.recv_timeout(POLL_INTERVAL) {
            Ok(message) => {
                if let Err(error) = socket.send(message) {
                    tracing::debug!(peer, %error, "web client write failed");
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                // Best effort: the peer may already be gone.
                let _ = socket.close(Some(CloseFrame {
                    code: CloseCode::Away,
                    reason: Utf8Bytes::from_static("server shutting down"),
                }));
                let _ = socket.flush();
                break;
            }
        }
        let now = Instant::now();
        if now.duration_since(last_poll) >= POLL_INTERVAL {
            last_poll = now;
            let mut replies = Vec::new();
            match poll_input(&mut socket, requests, &mut replies) {
                Input::Heard => last_heard = now,
                Input::Quiet => {}
                Input::Closed => break,
            }
            if replies.into_iter().any(|reply| socket.send(reply).is_err()) {
                break;
            }
        }
        if now.duration_since(last_heard) >= keepalive.silence_limit {
            tracing::info!(peer, silence = ?keepalive.silence_limit, "web client stopped answering; disconnecting");
            break;
        }
        if now.duration_since(last_ping) >= keepalive.ping_interval {
            last_ping = now;
            if socket.send(Message::Ping(Bytes::new())).is_err() {
                break;
            }
        }
    }
    let _ = socket.get_ref().shutdown(Shutdown::Both);
}

/// Read everything the peer has sent so far without blocking, handing
/// text messages to `requests` and collecting its replies in `replies`.
fn poll_input(
    socket: &mut WebSocket<TcpStream>,
    requests: RequestHandler<'_>,
    replies: &mut Vec<Message>,
) -> Input {
    if socket.get_ref().set_nonblocking(true).is_err() {
        return Input::Closed;
    }
    let mut input = Input::Quiet;
    loop {
        match socket.read() {
            Ok(Message::Close(_)) => {
                input = Input::Closed;
                break;
            }
            Ok(Message::Text(text)) => {
                input = Input::Heard;
                replies.extend(requests(&text));
            }
            // Pongs, pings (answered by tungstenite) and binary frames.
            Ok(_) => input = Input::Heard,
            Err(tungstenite::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                break;
            }
            Err(error) => {
                tracing::debug!(%error, "web client read ended");
                input = Input::Closed;
                break;
            }
        }
    }
    if socket.get_ref().set_nonblocking(false).is_err() {
        return Input::Closed;
    }
    input
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use crossbeam_channel::{Sender, bounded};
    use tungstenite::protocol::Role;

    use super::*;

    /// Longest a test waits for the client thread.
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// A connected pair: the browser's socket, the queue feeding the
    /// server's client thread, and a channel that fires when it ends.
    fn connect(keepalive: Keepalive) -> (WebSocket<TcpStream>, Sender<Message>, Receiver<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let browser = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        browser.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        let (server, _) = listener.accept().unwrap();
        let (sender, queue) = bounded(8);
        let (done_sender, done) = bounded(1);
        thread::spawn(move || {
            let socket = WebSocket::from_raw_socket(server, Role::Server, None);
            run(socket, &queue, "test", keepalive, &mut |text: &str| {
                Some(Message::text(format!("echo {text}")))
            });
            let _ = done_sender.send(());
        });
        let browser = WebSocket::from_raw_socket(browser, Role::Client, None);
        (browser, sender, done)
    }

    #[test]
    fn pings_then_closes_with_going_away_when_the_queue_closes() {
        let (mut browser, sender, done) = connect(Keepalive {
            ping_interval: Duration::from_millis(20),
            silence_limit: TEST_TIMEOUT,
        });
        assert!(matches!(browser.read().unwrap(), Message::Ping(_)));
        drop(sender);
        let close = loop {
            match browser.read().unwrap() {
                Message::Close(frame) => break frame,
                _ => continue,
            }
        };
        assert_eq!(close.map(|frame| frame.code), Some(CloseCode::Away));
        done.recv_timeout(TEST_TIMEOUT).unwrap();
    }

    #[test]
    fn a_text_request_is_answered_to_its_sender() {
        let (mut browser, _sender, _done) = connect(Keepalive {
            ping_interval: TEST_TIMEOUT,
            silence_limit: TEST_TIMEOUT,
        });
        browser.send(Message::text("hi")).unwrap();
        let reply = loop {
            match browser.read().unwrap() {
                Message::Text(text) => break text,
                _ => continue,
            }
        };
        assert_eq!(reply.as_str(), "echo hi");
    }

    #[test]
    fn a_peer_that_never_answers_is_dropped() {
        let (_browser, _sender, done) = connect(Keepalive {
            ping_interval: Duration::from_millis(20),
            silence_limit: Duration::from_millis(200),
        });
        // The browser never reads, so it never pongs; the queue stays open.
        done.recv_timeout(TEST_TIMEOUT).unwrap();
    }
}
