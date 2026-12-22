//! One WebSocket connection's thread, for engines and clients alike.
//!
//! A sync tungstenite socket cannot be read and written from two threads,
//! so one thread does both, as in `p25 --web`. It blocks on the
//! connection's outgoing queue for at most [`POLL_INTERVAL`], writes what
//! arrives, and between messages reads whatever the peer sent without
//! waiting: data messages go to the connection's [`Protocol`], and
//! reading lets tungstenite answer pings and the close handshake.
//!
//! The thread pings every [`PING_INTERVAL`] and drops a peer that sends
//! nothing at all, not even a pong, for [`SILENCE_LIMIT`]; it sends the
//! wire heartbeat frame after [`HEARTBEAT_INTERVAL`] without a frame, for
//! browsers, which cannot see pings. It ends when the queue closes (the
//! gateway dropped the connection or is stopping: queued messages are
//! written first, then a close with 1001 Going Away), when a write fails,
//! when the peer closes, when the protocol says the peer broke it
//! (1002 Protocol Error, or 1009 Message Too Big), or when the protocol
//! ends it with a last frame (1008 Policy Violation).

use std::io::{self, Read};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use trunker_wire::{FrameKind, HEARTBEAT_INTERVAL_MS, MAX_FRAME_LENGTH, write_frame};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tungstenite::{Bytes, Message, Utf8Bytes, WebSocket};

use crate::SharedFrame;

/// Longest the thread waits for a queued message before checking the
/// socket for input, and the period of those checks under load.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How often the gateway pings the peer.
const PING_INTERVAL: Duration = Duration::from_secs(10);

/// How long a peer may send nothing, not even a pong, before it is
/// dropped: three missed pings.
const SILENCE_LIMIT: Duration = Duration::from_secs(30);

/// How long a connection may go without a frame before the gateway sends
/// the wire heartbeat frame.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(HEARTBEAT_INTERVAL_MS);

/// Longest a connection ended with a last frame stays open for the peer
/// to read it.
const LINGER: Duration = Duration::from_secs(1);

/// Bytes of a wire frame's length prefix.
const LENGTH_PREFIX_BYTES: usize = 4;

/// Largest message accepted from a peer: the largest wire frame with its
/// length prefix, one frame per message.
const MAX_MESSAGE_BYTES: usize = LENGTH_PREFIX_BYTES + MAX_FRAME_LENGTH as usize;

/// What to do after a data message from the peer.
#[derive(Debug, PartialEq)]
pub enum Reply {
    /// Carry on.
    Continue,
    /// The peer broke the protocol: close the connection.
    Close,
    /// Write this frame, whatever is still queued, then close the
    /// connection.
    Finish(SharedFrame),
}

/// The side of the protocol a connection speaks.
pub trait Protocol {
    /// Handle a text or binary message from the peer.
    fn receive(&mut self, message: Message) -> Reply;

    /// Called every [`POLL_INTERVAL`], after the peer's messages, to end
    /// the connection when its time is up.
    fn check(&mut self) -> Reply {
        Reply::Continue
    }
}

/// The WebSocket limits of every connection: one wire frame per message.
pub fn config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES))
}

/// The wire heartbeat frame.
pub fn heartbeat_frame() -> SharedFrame {
    let mut bytes = Vec::new();
    // An empty payload is within MAX_FRAME_LENGTH, and a Vec takes any
    // write, so this cannot fail; an empty frame would only be skipped.
    let _ = write_frame(&mut bytes, FrameKind::Heartbeat, &[]);
    SharedFrame::from(bytes)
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
    /// The protocol ends the connection with this frame.
    Finished(SharedFrame),
}

/// When the connection last did each thing that keeps it alive.
struct Clock {
    pinged: Instant,
    heard: Instant,
    polled: Instant,
    sent: Instant,
}

/// Run one connection until its queue closes or the connection ends,
/// writing queued frames as binary messages and handing the peer's
/// messages to `protocol`.
pub fn run(
    mut socket: WebSocket<TcpStream>,
    queue: &Receiver<SharedFrame>,
    peer: &str,
    protocol: &mut impl Protocol,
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
            Ok(frame) => {
                if let Err(error) = socket.send(Message::Binary(Bytes::from_owner(frame))) {
                    tracing::debug!(peer, %error, "write failed");
                    break;
                }
                clock.sent = Instant::now();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                close(&mut socket, CloseCode::Away, "closing; reconnect");
                break;
            }
        }
        if !keep_alive(&mut socket, &mut clock, peer, protocol) {
            break;
        }
    }
    let _ = socket.get_ref().shutdown(Shutdown::Both);
}

/// Send a close frame, best effort: the peer may already be gone.
fn close(socket: &mut WebSocket<TcpStream>, code: CloseCode, reason: &'static str) {
    let _ = socket.close(Some(CloseFrame {
        code,
        reason: Utf8Bytes::from_static(reason),
    }));
    let _ = socket.flush();
}

/// Send a last frame and a close, best effort, and give the peer up to
/// [`LINGER`] to read them. Closing a socket with input unread resets the
/// connection, which can lose what was just sent, so the input is read
/// and dropped meanwhile.
fn finish(socket: &mut WebSocket<TcpStream>, frame: SharedFrame) {
    if socket
        .send(Message::Binary(Bytes::from_owner(frame)))
        .is_err()
    {
        return;
    }
    close(socket, CloseCode::Policy, "sign in again");
    let mut stream = socket.get_ref();
    let _ = stream.shutdown(Shutdown::Write);
    let deadline = Instant::now() + LINGER;
    let mut discarded = [0; 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            return;
        }
        if !matches!(stream.read(&mut discarded), Ok(read) if read > 0) {
            return;
        }
    }
}

/// Between queued messages: read the peer's input, then ping and send a
/// heartbeat when due. Returns false once the connection should end.
fn keep_alive(
    socket: &mut WebSocket<TcpStream>,
    clock: &mut Clock,
    peer: &str,
    protocol: &mut impl Protocol,
) -> bool {
    let now = Instant::now();
    if now.duration_since(clock.polled) >= POLL_INTERVAL {
        clock.polled = now;
        match poll_input(socket, protocol) {
            Input::Heard => clock.heard = now,
            Input::Quiet => {}
            Input::Closed => return false,
            Input::Violation(code, reason) => {
                close(socket, code, reason);
                return false;
            }
            Input::Finished(frame) => {
                finish(socket, frame);
                return false;
            }
        }
        match protocol.check() {
            Reply::Continue => {}
            Reply::Close => return false,
            Reply::Finish(frame) => {
                finish(socket, frame);
                return false;
            }
        }
    }
    if now.duration_since(clock.heard) >= SILENCE_LIMIT {
        tracing::info!(peer, silence = ?SILENCE_LIMIT, "peer stopped answering; disconnecting");
        return false;
    }
    if now.duration_since(clock.pinged) >= PING_INTERVAL {
        clock.pinged = now;
        if socket.send(Message::Ping(Bytes::new())).is_err() {
            return false;
        }
    }
    if now.duration_since(clock.sent) >= HEARTBEAT_INTERVAL {
        clock.sent = now;
        let heartbeat = Message::Binary(Bytes::from_owner(heartbeat_frame()));
        if socket.send(heartbeat).is_err() {
            return false;
        }
    }
    true
}

/// Read everything the peer has sent so far without blocking, handing
/// data messages to `protocol`.
fn poll_input(socket: &mut WebSocket<TcpStream>, protocol: &mut impl Protocol) -> Input {
    if socket.get_ref().set_nonblocking(true).is_err() {
        return Input::Closed;
    }
    let mut input = Input::Quiet;
    loop {
        match socket.read() {
            Ok(Message::Close(_)) => {
                // Send the close reply tungstenite queued, completing the
                // peer's close handshake.
                let _ = socket.flush();
                input = Input::Closed;
                break;
            }
            Ok(message @ (Message::Text(_) | Message::Binary(_))) => {
                input = Input::Heard;
                match protocol.receive(message) {
                    Reply::Continue => {}
                    Reply::Close => {
                        input = Input::Violation(CloseCode::Protocol, "protocol violation");
                        break;
                    }
                    Reply::Finish(frame) => {
                        input = Input::Finished(frame);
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
                tracing::debug!(%error, "peer sent an oversized message");
                input = Input::Violation(CloseCode::Size, "message too big");
                break;
            }
            Err(error) => {
                tracing::debug!(%error, "read ended");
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
