//! What each kind of connection does with its peer's messages: one wire
//! frame per binary message, handed to the gateway's state.
//!
//! A text message, or a binary one that is not exactly one frame, breaks
//! the protocol and closes the connection, as on `p25 --web`'s `/wire`.
//!
//! A client's session also signs it in (#204): it checks each
//! `authenticate` token on the connection's own thread, without the
//! gateway's lock, and ends the connection when no token comes in time or
//! the last one expires.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use trunker_wire::{Command, Event, Frame, FrameKind};
use tungstenite::Message;

use crate::auth::{Refusal, User, Verifier};
use crate::socket::{Protocol, Reply};
use crate::state::{ClientId, EngineId, Gateway, unix_millis};
use crate::{SharedFrame, event_frame, lock};

/// How long a client may take to sign in after connecting.
pub const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(10);

/// The engine's side of its link.
pub struct EngineSession {
    /// The gateway's state.
    pub gateway: Arc<Mutex<Gateway>>,
    /// This connection's engine id.
    pub id: EngineId,
}

impl Protocol for EngineSession {
    fn receive(&mut self, message: Message) -> Reply {
        let Some((frame, bytes)) = wire_frame(message, "engine") else {
            return Reply::Close;
        };
        if lock(&self.gateway).engine_frame(self.id, &frame, bytes) {
            Reply::Continue
        } else {
            Reply::Close
        }
    }
}

/// A client's side of its connection.
pub struct ClientSession {
    /// The gateway's state.
    pub gateway: Arc<Mutex<Gateway>>,
    /// This connection's client id.
    pub id: ClientId,
    /// The peer, for logging.
    pub peer: String,
    /// How far it has signed in; `None` where there is no signing in.
    pub sign_in: Option<SignIn>,
}

/// A client's signing in.
pub struct SignIn {
    verifier: Arc<Verifier>,
    connected: Instant,
    /// The user of the last token accepted.
    user: Option<User>,
}

impl SignIn {
    /// The state of a client that connects now, to be checked by
    /// `verifier`.
    pub fn new(verifier: Arc<Verifier>) -> Self {
        Self {
            verifier,
            connected: Instant::now(),
            user: None,
        }
    }

    /// Check a token, which must be for the same user as the one before,
    /// if any. An error is the reason for the client.
    fn accept(&mut self, token: &str, peer: &str) -> Result<&User, &'static str> {
        let user = self.verifier.verify(token).map_err(|refusal| {
            tracing::warn!(peer, %refusal, "sign-in refused");
            match refusal {
                Refusal::Unavailable => "signing in is not available right now; try again later",
                _ => "the sign-in was not accepted; sign in again",
            }
        })?;
        if self
            .user
            .as_ref()
            .is_some_and(|old| old.subject != user.subject)
        {
            tracing::warn!(peer, "a token for another user; refused");
            return Err("this connection belongs to another user; reconnect");
        }
        Ok(self.user.insert(user))
    }

    /// What to tell a client whose time is up, if it is.
    fn overdue(&self) -> Option<Event> {
        match &self.user {
            None if self.connected.elapsed() >= SIGN_IN_TIMEOUT => Some(Event::AuthFailed {
                reason: "no sign-in in time; reconnect".into(),
            }),
            Some(user) if unix_millis() / 1000 > user.expires_at => Some(Event::AuthExpired),
            _ => None,
        }
    }
}

impl ClientSession {
    /// Apply a command.
    fn command(&mut self, command: Command) -> Reply {
        match (command, &mut self.sign_in) {
            (Command::Authenticate { token }, Some(sign_in)) => {
                match sign_in.accept(&token, &self.peer).map(|user| user.role) {
                    Ok(role) => lock(&self.gateway).sign_in(self.id, role),
                    Err(reason) => {
                        return self.finish(&Event::AuthFailed {
                            reason: reason.into(),
                        });
                    }
                }
            }
            (command, _) => lock(&self.gateway).client_command(self.id, command),
        }
        Reply::Continue
    }

    /// End the connection with `event`. The client is forgotten first, so
    /// nothing more is queued for it.
    fn finish(&self, event: &Event) -> Reply {
        lock(&self.gateway).remove_client(self.id);
        event_frame(event).map_or(Reply::Close, Reply::Finish)
    }
}

impl Protocol for ClientSession {
    /// Apply a command. Heartbeats (a browser's keepalive) and frames of
    /// kinds this gateway does not know are skipped, and a command whose
    /// JSON does not parse is ignored; a server-only kind closes the
    /// connection.
    fn receive(&mut self, message: Message) -> Reply {
        let peer = &self.peer;
        let Some((frame, _)) = wire_frame(message, peer) else {
            return Reply::Close;
        };
        match frame.kind {
            FrameKind::Command => match frame.json::<Command>(FrameKind::Command) {
                Ok(command) => return self.command(command),
                // Not the error, which may quote a token.
                Err(_) => tracing::warn!(peer, "ignoring a malformed command"),
            },
            FrameKind::Heartbeat | FrameKind::Unknown(_) => {}
            kind => {
                tracing::warn!(
                    peer,
                    ?kind,
                    "client sent a server-only frame; disconnecting"
                );
                return Reply::Close;
            }
        }
        Reply::Continue
    }

    fn check(&mut self) -> Reply {
        match self.sign_in.as_ref().and_then(SignIn::overdue) {
            Some(event) => {
                tracing::info!(peer = self.peer, "the client's time to sign in ran out");
                self.finish(&event)
            }
            None => Reply::Continue,
        }
    }
}

/// The one frame a binary message holds, with its bytes; `None` (logged)
/// for anything else.
fn wire_frame(message: Message, peer: &str) -> Option<(Frame, SharedFrame)> {
    let Message::Binary(bytes) = message else {
        tracing::warn!(peer, "a text message; disconnecting");
        return None;
    };
    match Frame::from_message(&bytes) {
        Ok(frame) => Some((frame, SharedFrame::from(&bytes[..]))),
        Err(error) => {
            tracing::warn!(peer, %error, "a malformed frame; disconnecting");
            None
        }
    }
}
