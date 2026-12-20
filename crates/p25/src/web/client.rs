//! One WebSocket client's thread: write its queued messages to the socket.
//!
//! A sync tungstenite socket cannot be read and written from two threads,
//! so one thread does both. It blocks on the client's queue for at most
//! [`POLL_INTERVAL`], writes what arrives, and between messages reads
//! whatever the peer sent without waiting: pongs, a close, or data
//! messages, which go to the connection's [`Protocol`]; a reply it returns
//! goes to this client alone. Reading lets tungstenite answer the peer's
//! pings and close handshake.
//!
//! Both protocols on `--web` run on this thread: web protocol v1 at `/ws`
//! and trunker-wire at `/wire`. The [`Protocol`] says how a queued item
//! becomes a message, what to do with the peer's messages, and whether
//! the connection gets a heartbeat when idle.
//!
//! The server pings every [`PING_INTERVAL`]; a peer that sends nothing at
//! all, not even a pong, for [`SILENCE_LIMIT`] is gone and is dropped.
//! The thread ends when the queue closes (the hub dropped the client or
//! the server is shutting down: queued messages are written first, then a
//! close frame with 1001 Going Away), when a write fails, when the peer
//! closes, or when the protocol says to close.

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

/// How often the server pings the peer.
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
    /// The timing of every `--web` connection: [`PING_INTERVAL`],
    /// [`SILENCE_LIMIT`].
    pub const DEFAULT: Self = Self {
        ping_interval: PING_INTERVAL,
        silence_limit: SILENCE_LIMIT,
    };
}

/// What to do after a data message from the peer.
#[derive(Debug)]
pub enum Reply {
    /// Nothing to send.
    Nothing,
    /// Send this message to the peer alone.
    Send(Message),
    /// Send these messages to the peer alone, in order.
    SendAll(Vec<Message>),
    /// The peer broke the protocol: close the connection.
    Close,
}

/// The protocol a client connection speaks over its WebSocket.
pub trait Protocol {
    /// What the client's hub queue carries.
    type Item;

    /// The message that carries one queued item.
    fn message(&self, item: Self::Item) -> Message;

    /// Handle a text or binary message from the peer.
    fn receive(&mut self, message: Message) -> Reply;

    /// The message to send once the connection has sent nothing for the
    /// returned interval, if the protocol has one.
    fn heartbeat(&self) -> Option<(Duration, Message)> {
        None
    }
}

/// What a check of the socket's input found.
enum Input {
    /// The peer sent something (and is alive).
    Heard,
    /// Nothing to read yet.
    Quiet,
    /// The peer closed the connection, or it failed.
    Closed,
    /// The peer broke the protocol: close with this code and reason.
    Violation(CloseCode, &'static str),
}

/// When the connection last did each thing that keeps it alive.
struct Clock {
    pinged: Instant,
    heard: Instant,
    polled: Instant,
    sent: Instant,
}

/// Run one client until its queue closes or its connection ends. Data
/// messages from the peer go to `protocol`, and its replies back to the
/// peer.
pub fn run<P: Protocol>(
    mut socket: WebSocket<TcpStream>,
    queue: &Receiver<P::Item>,
    peer: &str,
    keepalive: Keepalive,
    protocol: &mut P,
) {
    let now = Instant::now();
    let mut clock = Clock {
        pinged: now,
        heard: now,
        polled: now,
        sent: now,
    };
    loop {
        match queue.recv_timeout(POLL_INTERVAL) {
            Ok(item) => {
                if let Err(error) = socket.send(protocol.message(item)) {
                    tracing::debug!(peer, %error, "web client write failed");
                    break;
                }
                clock.sent = Instant::now();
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
        if !keep_alive(&mut socket, &mut clock, peer, keepalive, protocol) {
            break;
        }
    }
    let _ = socket.get_ref().shutdown(Shutdown::Both);
}

/// Between queued messages: read the peer's input, then ping and send a
/// heartbeat when due. Returns false once the connection should end.
fn keep_alive<P: Protocol>(
    socket: &mut WebSocket<TcpStream>,
    clock: &mut Clock,
    peer: &str,
    keepalive: Keepalive,
    protocol: &mut P,
) -> bool {
    let now = Instant::now();
    if now.duration_since(clock.polled) >= POLL_INTERVAL {
        clock.polled = now;
        let mut replies = Vec::new();
        match poll_input(socket, protocol, &mut replies) {
            Input::Heard => clock.heard = now,
            Input::Quiet => {}
            Input::Closed => return false,
            Input::Violation(code, reason) => {
                // Best effort: say why before going.
                let _ = socket.close(Some(CloseFrame {
                    code,
                    reason: Utf8Bytes::from_static(reason),
                }));
                let _ = socket.flush();
                return false;
            }
        }
        if replies.into_iter().any(|reply| socket.send(reply).is_err()) {
            return false;
        }
    }
    if now.duration_since(clock.heard) >= keepalive.silence_limit {
        tracing::info!(peer, silence = ?keepalive.silence_limit, "web client stopped answering; disconnecting");
        return false;
    }
    if now.duration_since(clock.pinged) >= keepalive.ping_interval {
        clock.pinged = now;
        if socket.send(Message::Ping(Bytes::new())).is_err() {
            return false;
        }
    }
    if let Some((interval, heartbeat)) = protocol.heartbeat()
        && now.duration_since(clock.sent) >= interval
    {
        clock.sent = now;
        if socket.send(heartbeat).is_err() {
            return false;
        }
    }
    true
}

/// Read everything the peer has sent so far without blocking, handing
/// data messages to `protocol` and collecting its replies in `replies`.
fn poll_input<P: Protocol>(
    socket: &mut WebSocket<TcpStream>,
    protocol: &mut P,
    replies: &mut Vec<Message>,
) -> Input {
    if socket.get_ref().set_nonblocking(true).is_err() {
        return Input::Closed;
    }
    let mut input = Input::Quiet;
    loop {
        match socket.read() {
            Ok(Message::Close(_)) => {
                // Best effort: send the close reply tungstenite queued,
                // completing the peer's close handshake.
                let _ = socket.flush();
                input = Input::Closed;
                break;
            }
            Ok(message @ (Message::Text(_) | Message::Binary(_))) => {
                input = Input::Heard;
                match protocol.receive(message) {
                    Reply::Nothing => {}
                    Reply::Send(reply) => replies.push(reply),
                    Reply::SendAll(all) => replies.extend(all),
                    Reply::Close => {
                        input = Input::Violation(CloseCode::Protocol, "protocol violation");
                        break;
                    }
                }
            }
            // Pongs and pings (answered by tungstenite).
            Ok(_) => input = Input::Heard,
            Err(tungstenite::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                break;
            }
            Err(tungstenite::Error::Capacity(error)) => {
                tracing::debug!(%error, "web client sent an oversized message");
                input = Input::Violation(CloseCode::Size, "message too big");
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
    use tungstenite::protocol::{Role, WebSocketConfig};

    use super::*;

    /// Longest a test waits for the client thread.
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// A test protocol: queued text is sent as is; text from the peer is
    /// echoed, the binary message `[0]` breaks the protocol, and an idle
    /// connection gets the heartbeat `"beat"` if one is set.
    struct Echo {
        heartbeat: Option<Duration>,
    }

    impl Protocol for Echo {
        type Item = Message;

        fn message(&self, item: Message) -> Message {
            item
        }

        fn receive(&mut self, message: Message) -> Reply {
            match message {
                Message::Text(text) => Reply::Send(Message::text(format!("echo {text}"))),
                Message::Binary(bytes) if bytes[..] == [0] => Reply::Close,
                _ => Reply::Nothing,
            }
        }

        fn heartbeat(&self) -> Option<(Duration, Message)> {
            self.heartbeat
                .map(|interval| (interval, Message::text("beat")))
        }
    }

    /// A connected pair: the browser's socket, the queue feeding the
    /// server's client thread, and a channel that fires when it ends.
    fn connect_with(
        keepalive: Keepalive,
        heartbeat: Option<Duration>,
        config: Option<WebSocketConfig>,
    ) -> (WebSocket<TcpStream>, Sender<Message>, Receiver<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let browser = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        browser.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        let (server, _) = listener.accept().unwrap();
        let (sender, queue) = bounded(8);
        let (done_sender, done) = bounded(1);
        thread::spawn(move || {
            let socket = WebSocket::from_raw_socket(server, Role::Server, config);
            run(socket, &queue, "test", keepalive, &mut Echo { heartbeat });
            let _ = done_sender.send(());
        });
        let browser = WebSocket::from_raw_socket(browser, Role::Client, None);
        (browser, sender, done)
    }

    fn connect(keepalive: Keepalive) -> (WebSocket<TcpStream>, Sender<Message>, Receiver<()>) {
        connect_with(keepalive, None, None)
    }

    /// Keepalive that neither pings nor drops within a test.
    const QUIET: Keepalive = Keepalive {
        ping_interval: TEST_TIMEOUT,
        silence_limit: TEST_TIMEOUT,
    };

    /// The next data or close message, skipping pings and pongs.
    fn next_message(browser: &mut WebSocket<TcpStream>) -> Message {
        loop {
            match browser.read().unwrap() {
                Message::Ping(_) | Message::Pong(_) => {}
                message => return message,
            }
        }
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
        let (mut browser, _sender, _done) = connect(QUIET);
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

    #[test]
    fn an_idle_connection_gets_heartbeats_and_a_busy_one_does_not() {
        let (mut browser, sender, _done) =
            connect_with(QUIET, Some(Duration::from_millis(150)), None);
        for _ in 0..2 {
            assert_eq!(next_message(&mut browser), Message::text("beat"));
        }
        // Traffic more often than the interval holds the heartbeat back.
        for index in 0..6 {
            sender.send(Message::text(format!("{index}"))).unwrap();
            assert_eq!(
                next_message(&mut browser),
                Message::text(format!("{index}"))
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_protocol_violation_closes_the_connection_with_a_reason() {
        let (mut browser, _sender, done) = connect(QUIET);
        browser.send(Message::binary(vec![1])).unwrap();
        browser.send(Message::text("still here")).unwrap();
        assert_eq!(next_message(&mut browser), Message::text("echo still here"));
        browser.send(Message::binary(vec![0])).unwrap();
        let Message::Close(Some(frame)) = next_message(&mut browser) else {
            panic!("expected a close frame");
        };
        assert_eq!(frame.code, CloseCode::Protocol);
        done.recv_timeout(TEST_TIMEOUT).unwrap();
    }

    #[test]
    fn an_oversized_message_closes_with_message_too_big() {
        let limit = WebSocketConfig::default()
            .max_message_size(Some(16))
            .max_frame_size(Some(16));
        let (mut browser, _sender, done) = connect_with(QUIET, None, Some(limit));
        browser.send(Message::text("x".repeat(16))).unwrap();
        assert_eq!(
            next_message(&mut browser),
            Message::text(format!("echo {}", "x".repeat(16)))
        );
        browser.send(Message::text("x".repeat(17))).unwrap();
        let Message::Close(Some(frame)) = next_message(&mut browser) else {
            panic!("expected a close frame");
        };
        assert_eq!(frame.code, CloseCode::Size);
        done.recv_timeout(TEST_TIMEOUT).unwrap();
    }

    #[test]
    fn a_close_from_the_peer_is_answered() {
        let (mut browser, _sender, done) = connect(QUIET);
        browser.close(None).unwrap();
        let reply = loop {
            match browser.read() {
                Ok(Message::Close(frame)) => break Ok(frame),
                Ok(_) => continue,
                Err(error) => break Err(error),
            }
        };
        // tungstenite hands the reply to the reader as the close completing.
        assert!(
            matches!(reply, Ok(_) | Err(tungstenite::Error::ConnectionClosed)),
            "{reply:?}"
        );
        done.recv_timeout(TEST_TIMEOUT).unwrap();
    }
}
