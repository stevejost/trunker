//! One web client's thread: write its queued messages to the WebSocket.
//!
//! A sync tungstenite socket cannot be read and written from two threads,
//! so one thread does both. It blocks on the client's queue for at most
//! [`POLL_INTERVAL`], writes what arrives, and between messages reads
//! whatever the browser sent without waiting: pongs, a close, or text
//! frames, which protocol v1 ignores. Reading lets tungstenite answer the
//! browser's pings and close handshake.
//!
//! The server pings every [`PING_INTERVAL`]; a peer that sends nothing at
//! all, not even a pong, for [`SILENCE_LIMIT`] is gone and is dropped.
//! The thread ends when the queue closes (the hub dropped the client or
//! the server is shutting down: queued messages are written first, then a
//! close frame), when a write fails, or when the peer closes.

use std::io;
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use tungstenite::{Bytes, Message, WebSocket};

/// Longest the thread waits for a queued message before checking the
/// socket for input, and the period of those checks under load.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How often the server pings the page (web protocol v1).
pub const PING_INTERVAL: Duration = Duration::from_secs(10);

/// How long a peer may send nothing, not even a pong, before it is
/// dropped: three missed pings.
const SILENCE_LIMIT: Duration = Duration::from_secs(30);

/// What a check of the socket's input found.
enum Input {
    /// The peer sent something (and is alive).
    Heard,
    /// Nothing to read yet.
    Quiet,
    /// The peer closed the connection or broke the protocol.
    Closed,
}

/// Run one client until its queue closes or its connection ends.
pub fn run(mut socket: WebSocket<TcpStream>, queue: &Receiver<Message>, peer: &str) {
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
                let _ = socket.close(None);
                let _ = socket.flush();
                break;
            }
        }
        let now = Instant::now();
        if now.duration_since(last_poll) >= POLL_INTERVAL {
            last_poll = now;
            match poll_input(&mut socket) {
                Input::Heard => last_heard = now,
                Input::Quiet => {}
                Input::Closed => break,
            }
        }
        if now.duration_since(last_heard) >= SILENCE_LIMIT {
            tracing::info!(peer, silence = ?SILENCE_LIMIT, "web client stopped answering; disconnecting");
            break;
        }
        if now.duration_since(last_ping) >= PING_INTERVAL {
            last_ping = now;
            if socket.send(Message::Ping(Bytes::new())).is_err() {
                break;
            }
        }
    }
    let _ = socket.get_ref().shutdown(Shutdown::Both);
}

/// Read everything the peer has sent so far without blocking.
fn poll_input(socket: &mut WebSocket<TcpStream>) -> Input {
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
            // Pongs, pings (answered by tungstenite) and ignored text.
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
