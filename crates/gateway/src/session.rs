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

/// Why a client's token was not taken.
enum NotAccepted {
    /// It was refused, for this reason in words for the user.
    Refused(&'static str),
    /// It could not be checked, which says nothing about the token.
    Unchecked,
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
    /// if any.
    ///
    /// The connection waits meanwhile, its queue included. That matters
    /// only for a token signed with a key the gateway has yet to fetch: if
    /// the provider is slow and many calls are up, the queue can fill and
    /// the client is dropped, and has to reconnect. Accepted, as it takes a
    /// new key between two hourly refreshes.
    fn accept(&mut self, token: &str, peer: &str) -> Result<&User, NotAccepted> {
        let user = self.verifier.verify(token).map_err(|refusal| {
            tracing::warn!(peer, %refusal, "sign-in refused");
            match refusal {
                Refusal::Unavailable => NotAccepted::Unchecked,
                _ => NotAccepted::Refused("the sign-in was not accepted; sign in again"),
            }
        })?;
        if self
            .user
            .as_ref()
            .is_some_and(|old| old.subject != user.subject)
        {
            tracing::warn!(peer, "a token for another user; refused");
            return Err(NotAccepted::Refused(
                "this connection belongs to another user; reconnect",
            ));
        }
        Ok(self.user.insert(user))
    }

    /// Whether the client has let the time to sign in, or its token, run
    /// out.
    fn overdue(&self) -> bool {
        match &self.user {
            None => self.connected.elapsed() >= SIGN_IN_TIMEOUT,
            Some(user) => unix_millis() / 1000 > user.expires_at,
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
                    Err(NotAccepted::Refused(reason)) => {
                        return self.finish(&Event::AuthFailed {
                            reason: reason.into(),
                        });
                    }
                    Err(NotAccepted::Unchecked) => return Reply::HangUp,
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
                // Not the error, which may quote a token; and only for
                // debugging, as anyone can send these without end.
                Err(_) => tracing::debug!(peer, "ignoring a malformed command"),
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
        let Some(sign_in) = self.sign_in.as_ref().filter(|sign_in| sign_in.overdue()) else {
            return Reply::Continue;
        };
        tracing::info!(peer = self.peer, "the client's time to sign in ran out");
        if sign_in.user.is_some() {
            self.finish(&Event::AuthExpired)
        } else {
            // No token was refused, so no `auth_failed`.
            Reply::HangUp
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

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::net::{TcpListener, TcpStream};

    use crossbeam_channel::{Receiver, bounded};
    use trunker_wire::{AudioFormat, Hello, PROTOCOL_NAME, PROTOCOL_VERSION, write_frame};

    use super::*;
    use crate::auth::{AuthConfig, FetchError};
    use crate::encode;
    use crate::state::Outlet;
    use crate::tokens::{AUDIENCE, ISSUER, SigningKey, claims};

    /// Collects what is logged.
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A connection's outgoing side, and the queue it fills.
    fn outlet() -> (Outlet, Receiver<SharedFrame>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (sender, queue) = bounded(8);
        let outlet = Outlet {
            peer: "peer".into(),
            sender,
            socket: TcpStream::connect(listener.local_addr().unwrap()).unwrap(),
        };
        (outlet, queue)
    }

    /// A client that has connected and not signed in.
    fn client() -> ClientSession {
        let hello = Hello {
            protocol: PROTOCOL_NAME.into(),
            version: PROTOCOL_VERSION,
            audio: AudioFormat::v1(),
            systems: Vec::new(),
        };
        let bytes = encode(FrameKind::Hello, &hello).unwrap();
        let mut gateway = Gateway::default();
        let engine = gateway.engine_connected(outlet().0);
        assert!(gateway.engine_frame(engine, &Frame::from_message(&bytes).unwrap(), bytes));
        let (outlet, _queue) = outlet();
        let id = gateway.add_client(outlet, None).unwrap();
        let config = AuthConfig {
            issuer: ISSUER.into(),
            client_id: "app".into(),
            audience: AUDIENCE.into(),
            admin_subjects: Vec::new(),
        };
        let fetch = Box::new(|_: &str| Err(FetchError::Status(503)));
        ClientSession {
            gateway: Arc::new(Mutex::new(gateway)),
            id,
            peer: "peer".into(),
            sign_in: Some(SignIn::new(Arc::new(Verifier::new(config, fetch).unwrap()))),
        }
    }

    fn message(kind: FrameKind, payload: &[u8]) -> Message {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, kind, payload).unwrap();
        Message::binary(bytes)
    }

    #[test]
    fn a_token_that_cannot_be_checked_is_not_refused() {
        let token = SigningKey::ec("k").token(&claims("user-1", 60));
        let command = serde_json::to_vec(&Command::Authenticate { token }).unwrap();
        let reply = client().receive(message(FrameKind::Command, &command));
        assert_eq!(reply, Reply::HangUp, "the provider's keys never arrived");
    }

    #[test]
    fn malformed_commands_do_not_fill_the_log() {
        let mut client = client();
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..100 {
                let reply = client.receive(message(FrameKind::Command, b"{"));
                assert_eq!(reply, Reply::Continue);
            }
            assert_eq!(lock(&log.0).len(), 0);
            // A frame that ends the connection is still logged.
            let reply = client.receive(message(FrameKind::Hello, b"{}"));
            assert_eq!(reply, Reply::Close);
            assert_ne!(lock(&log.0).len(), 0);
        });
    }
}
