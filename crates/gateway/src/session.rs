//! What each kind of connection does with its peer's messages: one wire
//! frame per binary message, handed to the gateway's state.
//!
//! A text message, or a binary one that is not exactly one frame, breaks
//! the protocol and closes the connection, as on `p25 --web`'s `/wire`.
//!
//! A client's session also signs it in (#204): it checks each
//! `authenticate` token on the connection's own thread, without the
//! gateway's lock, and ends the connection when no token comes in time or
//! the last one expires. Where there is a profile store, the stored role
//! and the profile commands go through [`crate::profiles`].

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use thiserror::Error;
use trunker_wire::{Command, Event, Frame, FrameKind, Role, WireError};
use tungstenite::Message;

use crate::auth::{Refusal, User, Verifier};
use crate::profiles::{AdminJob, ProfileQueue, ProfileWorker, RateLimit, SharedStore};
use crate::socket::{Protocol, Reply};
use crate::state::{ClientId, EngineId, Gateway, unix_millis};
use crate::{SharedFrame, event_frame, lock};

/// How long a client may take to sign in after connecting. Clients have
/// their token before they connect and send it on the hello, so this is a
/// round trip, plus time for a poor mobile network to lose the same packet
/// twice (sent again after 1 s, then 2 s: RFC 6298 §2).
pub const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5);

/// Commands of any kind, tokens included, that one connection may send per
/// [`RATE_WINDOW`](crate::profiles::RATE_WINDOW). The apps send a few when a
/// person does something; this is far more, so that the profile commands'
/// own, gentler limit comes first.
pub const COMMAND_LIMIT: u32 = 100;

/// Tokens one connection may send per
/// [`RATE_WINDOW`](crate::profiles::RATE_WINDOW): each costs a signature
/// check, and a look at the store if there is one.
const TOKEN_LIMIT: u32 = 10;

/// The engine's side of its link.
pub struct EngineSession {
    /// The gateway's state.
    pub gateway: Arc<Mutex<Gateway>>,
    /// This connection's engine id.
    pub id: EngineId,
}

impl Protocol for EngineSession {
    fn receive(&mut self, message: Message) -> Reply {
        let (frame, bytes) = match wire_frame(message) {
            Ok(received) => received,
            Err(violation) => {
                tracing::warn!(%violation, "the engine broke the protocol; disconnecting it");
                return Reply::Close;
            }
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
    /// Its commands, at most [`COMMAND_LIMIT`].
    pub commands: RateLimit,
}

/// How a peer broke the protocol, which ends its connection.
#[derive(Debug, Error)]
enum Violation {
    /// Only binary messages carry frames.
    #[error("a text message")]
    Text,
    /// Not exactly one frame.
    #[error("a malformed frame: {0}")]
    Malformed(#[from] WireError),
    /// A client sent what only a server may.
    #[error("a server-only frame: {0:?}")]
    ServerOnly(FrameKind),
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
    tokens: RateLimit,
    /// The user of the last token accepted.
    user: Option<User>,
    /// Users' roles and profiles, if they are kept.
    store: Option<Arc<SharedStore>>,
    /// Set at the first sign-in where there is a store.
    profiles: Option<ProfileQueue>,
}

impl SignIn {
    /// The state of a client that connects now, to be checked by
    /// `verifier`.
    pub fn new(verifier: Arc<Verifier>, store: Option<Arc<SharedStore>>) -> Self {
        let now = Instant::now();
        Self {
            verifier,
            connected: now,
            tokens: RateLimit::new(TOKEN_LIMIT, now),
            user: None,
            store,
            profiles: None,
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
            // Anyone can send refused tokens without end, except on a
            // connection that is signed in.
            if self.user.is_some() {
                tracing::warn!(peer, %refusal, "sign-in refused");
            } else {
                tracing::debug!(peer, %refusal, "sign-in refused");
            }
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
        let Some(sign_in) = &mut self.sign_in else {
            lock(&self.gateway).client_command(self.id, command);
            return Reply::Continue;
        };
        match (command, &mut sign_in.profiles) {
            (Command::Authenticate { .. }, _) if !sign_in.tokens.allow(Instant::now()) => {
                Reply::HangUp
            }
            (Command::Authenticate { token }, _) => match sign_in.accept(&token, &self.peer) {
                Ok(user) => {
                    let (subject, role) = (user.subject.clone(), user.role);
                    self.signed_in(subject, role)
                }
                Err(NotAccepted::Refused(reason)) => self.finish(&Event::AuthFailed {
                    reason: reason.into(),
                }),
                Err(NotAccepted::Unchecked) => Reply::HangUp,
            },
            (Command::ProfileGet, Some(profiles)) => profiles.get(),
            (
                Command::ProfilePut {
                    base_version,
                    settings,
                },
                Some(profiles),
            ) => profiles.put(base_version, settings),
            (Command::UsersGet, Some(profiles)) => profiles.admin(AdminJob::Users),
            (Command::UserName { user, name }, Some(profiles)) => {
                profiles.admin(AdminJob::Name { user, name })
            }
            (Command::UserProfileGet { user }, Some(profiles)) => {
                profiles.admin(AdminJob::Get { user })
            }
            (
                Command::UserProfilePut {
                    user,
                    base_version,
                    settings,
                },
                Some(profiles),
            ) => profiles.admin(AdminJob::Put {
                user,
                base_version,
                settings,
            }),
            (command, _) => {
                lock(&self.gateway).client_command(self.id, command);
                Reply::Continue
            }
        }
    }

    /// A token for `subject` was accepted; `role` is what is known of
    /// their role without the store.
    fn signed_in(&mut self, subject: String, role: Role) -> Reply {
        let Some(sign_in) = &mut self.sign_in else {
            return Reply::Continue;
        };
        match (&mut sign_in.profiles, &sign_in.store) {
            (Some(profiles), _) => profiles.sign_in_again(role),
            (None, Some(store)) => {
                // Before the store is asked, which can take a while. If
                // there is no room, the gateway has closed the connection.
                if !lock(&self.gateway).token_accepted(self.id, &subject) {
                    return Reply::Continue;
                }
                let Some(slot) = store.slot() else {
                    tracing::warn!(peer = self.peer, "too many profile threads; not signing in");
                    return Reply::HangUp;
                };
                let worker = ProfileWorker {
                    slot,
                    gateway: Arc::clone(&self.gateway),
                    id: self.id,
                    peer: self.peer.clone(),
                    subject,
                    role,
                    unconfirmed_base: None,
                };
                match worker.start(role) {
                    Ok(profiles) => {
                        sign_in.profiles = Some(profiles);
                        Reply::Continue
                    }
                    Err(error) => {
                        tracing::warn!(peer = self.peer, %error, "cannot start a profile thread");
                        Reply::HangUp
                    }
                }
            }
            (None, None) => {
                lock(&self.gateway).sign_in(self.id, &subject, role);
                Reply::Continue
            }
        }
    }

    /// Close the connection of a client that broke the protocol. Before
    /// signing in that is logged only for debugging, as anyone can do it
    /// without end; the gateway counts those connections.
    fn violated(&self, violation: &Violation) -> Reply {
        let peer = &self.peer;
        let unsigned = |sign_in: &SignIn| sign_in.user.is_none();
        if self.sign_in.as_ref().is_some_and(unsigned) {
            tracing::debug!(peer, %violation, "client broke the protocol; disconnecting");
        } else {
            tracing::warn!(peer, %violation, "client broke the protocol; disconnecting");
        }
        Reply::Close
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
    /// JSON does not parse is ignored, but counts towards
    /// [`COMMAND_LIMIT`]; going over that, or a server-only kind, closes
    /// the connection.
    fn receive(&mut self, message: Message) -> Reply {
        let frame = match wire_frame(message) {
            Ok((frame, _)) => frame,
            Err(violation) => return self.violated(&violation),
        };
        let peer = &self.peer;
        match frame.kind {
            FrameKind::Command if !self.commands.allow(Instant::now()) => {
                tracing::debug!(peer, "too many commands; disconnecting");
                return Reply::Refuse("too many commands");
            }
            FrameKind::Command => match frame.json::<Command>(FrameKind::Command) {
                Ok(command) => return self.command(command),
                // Not the error, which may quote a token; and only for
                // debugging, as anyone can send these without end.
                Err(_) => tracing::debug!(peer, "ignoring a malformed command"),
            },
            FrameKind::Heartbeat | FrameKind::Unknown(_) => {}
            kind => return self.violated(&Violation::ServerOnly(kind)),
        }
        Reply::Continue
    }

    fn check(&mut self) -> Reply {
        let Some(sign_in) = self.sign_in.as_ref().filter(|sign_in| sign_in.overdue()) else {
            return Reply::Continue;
        };
        if sign_in.user.is_some() {
            tracing::info!(peer = self.peer, "the client's token expired");
            self.finish(&Event::AuthExpired)
        } else {
            tracing::debug!(peer = self.peer, "the client's time to sign in ran out");
            // No token was refused, so no `auth_failed`.
            Reply::HangUp
        }
    }
}

/// The one frame a binary message holds, with its bytes.
fn wire_frame(message: Message) -> Result<(Frame, SharedFrame), Violation> {
    let Message::Binary(bytes) = message else {
        return Err(Violation::Text);
    };
    let frame = Frame::from_message(&bytes)?;
    Ok((frame, SharedFrame::from(&bytes[..])))
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use crossbeam_channel::{Receiver, TryRecvError, bounded};
    use trunker_wire::{
        AudioFormat, CallId, Hello, PROTOCOL_NAME, PROTOCOL_VERSION, Target, write_frame,
    };

    use super::*;
    use crate::auth::{AuthConfig, FetchError};
    use crate::encode;
    use crate::state::{MAX_CLIENTS_PER_USER, MAX_UNSIGNED_CLIENTS, Outlet};
    use crate::store::Store;
    use crate::test_log::with_log;
    use crate::tokens::{AUDIENCE, ISSUER, SigningKey, claims};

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

    /// A gateway state whose engine has said hello.
    fn greeted_gateway() -> Gateway {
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
        gateway
    }

    /// A client that has connected and not signed in.
    fn client() -> ClientSession {
        let mut gateway = greeted_gateway();
        let (outlet, _queue) = outlet();
        let id = gateway.add_client(outlet, None).unwrap();
        let config = AuthConfig {
            issuer: ISSUER.into(),
            client_id: "app".into(),
            audience: AUDIENCE.into(),
            admin_subjects: Vec::new(),
            token_template: None,
        };
        let fetch = Box::new(|_: &str| Err(FetchError::Status(503)));
        ClientSession {
            gateway: Arc::new(Mutex::new(gateway)),
            id,
            peer: "peer".into(),
            sign_in: Some(SignIn::new(
                Arc::new(Verifier::new(config, fetch).unwrap()),
                None,
            )),
            commands: RateLimit::new(COMMAND_LIMIT, Instant::now()),
        }
    }

    fn message(kind: FrameKind, payload: &[u8]) -> Message {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, kind, payload).unwrap();
        Message::binary(bytes)
    }

    #[test]
    fn a_saved_profile_is_pushed_to_the_users_other_connections_alone() {
        let mut gateway = greeted_gateway();
        let mut connect = |subject: Option<&str>| {
            let (outlet, queue) = outlet();
            let id = gateway.add_client(outlet, None).unwrap();
            if let Some(subject) = subject {
                gateway.sign_in(id, subject, Role::Listener);
            }
            while queue.try_recv().is_ok() {}
            (id, queue)
        };
        let (saver, saver_queue) = connect(Some("user-1"));
        let (_, same_user) = connect(Some("user-1"));
        let (_, other_user) = connect(Some("user-2"));
        let (_, not_signed_in) = connect(None);
        let frame = event_frame(&Event::ProfileSaved { version: 1 }).unwrap();
        gateway.push_profile(saver, "user-1", &frame);
        assert_eq!(same_user.try_recv().unwrap(), frame);
        for queue in [saver_queue, other_user, not_signed_in] {
            assert!(queue.try_recv().is_err());
        }

        // One that does not read is dropped, and holds nobody up.
        for _ in 0..=same_user.capacity().unwrap() {
            gateway.push_profile(saver, "user-1", &frame);
        }
        assert_eq!(gateway.client_count(), 3);
    }

    #[test]
    fn a_client_whose_role_is_being_read_has_a_place_and_nothing_else() {
        let mut gateway = greeted_gateway();
        let mut connect = |accepted: bool| {
            let (outlet, queue) = outlet();
            let id = gateway.add_client(outlet, None).unwrap();
            assert_eq!(queue.try_iter().count(), 1, "the hello");
            assert_eq!(gateway.token_accepted(id, "user-1"), accepted);
            (id, queue)
        };
        let waiting: Vec<_> = (0..MAX_CLIENTS_PER_USER).map(|_| connect(true)).collect();
        let (_, refused) = connect(false);
        assert_eq!(refused.try_recv(), Err(TryRecvError::Disconnected));

        let (id, queue) = &waiting[0];
        let call_id = CallId(5);
        gateway.client_command(*id, Command::Investigate { call_id });
        let frame = event_frame(&Event::ProfileSaved { version: 1 }).unwrap();
        gateway.push_profile(waiting[1].0, "user-1", &frame);
        assert_eq!(queue.try_recv(), Err(TryRecvError::Empty));

        gateway.sign_in(*id, "user-1", Role::Listener);
        assert_eq!(queue.try_iter().count(), 1, "signed in");
    }

    /// A store whose database closes every connection, and the count of
    /// those.
    fn broken_store() -> (Arc<SharedStore>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&connections);
        thread::spawn(move || {
            for _connection in listener.incoming() {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        });
        let url = format!("postgres://gateway@{address}/db?sslmode=disable");
        let store = SharedStore::new(Store::new(&url).unwrap());
        (Arc::new(store), connections)
    }

    #[test]
    fn a_client_that_has_gone_costs_a_broken_database_one_more_call() {
        let (store, connections) = broken_store();
        let mut client = client();
        client.sign_in.as_mut().unwrap().store = Some(Arc::clone(&store));
        let reply = client.signed_in("user-1".into(), Role::Listener);
        assert_eq!(reply, Reply::Continue);
        lock(&client.gateway).remove_client(client.id);
        let mut profiles = client.sign_in.take().unwrap().profiles.unwrap();
        profiles.get();
        for _ in 0..3 {
            profiles.put(0, "last edit".into());
        }
        drop(profiles);
        // Its thread holds the only other reference to the store.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&store) > 1 {
            assert!(Instant::now() < deadline, "the thread goes on");
            thread::sleep(Duration::from_millis(5));
        }
        let calls = connections.load(Ordering::SeqCst);
        assert_eq!(calls, 2, "signing in and the first save");
    }

    #[test]
    fn signing_in_is_put_off_while_there_are_too_many_profile_threads() {
        let (store, connections) = broken_store();
        let mut client = client();
        client.sign_in.as_mut().unwrap().store = Some(Arc::clone(&store));
        let slots: Vec<_> = std::iter::from_fn(|| store.slot()).collect();
        let reply = client.signed_in("user-1".into(), Role::Listener);
        assert_eq!(reply, Reply::HangUp);
        assert_eq!(connections.load(Ordering::SeqCst), 0);
        drop(slots);
        let reply = client.signed_in("user-1".into(), Role::Listener);
        assert_eq!(reply, Reply::Continue);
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
        with_log(|log| {
            for _ in 0..COMMAND_LIMIT {
                let reply = client.receive(message(FrameKind::Command, b"{"));
                assert_eq!(reply, Reply::Continue);
            }
            assert_eq!(log.text(), "");
        });
    }

    #[test]
    fn breaking_the_protocol_is_logged_one_by_one_only_once_signed_in() {
        let violations = || {
            [
                (Message::text("{}"), "a text message"),
                (Message::binary(vec![0]), "a malformed frame"),
                (message(FrameKind::Hello, b"{}"), "a server-only frame"),
            ]
        };
        let mut client = client();
        with_log(|log| {
            for (message, _) in violations() {
                assert_eq!(client.receive(message), Reply::Close);
            }
            lock(&client.gateway).remove_client(client.id);
            assert_eq!(log.text(), "");
            lock(&client.gateway).sample();
            assert!(log.text().contains("clients=1"), "{}", log.text());
        });

        client.sign_in.as_mut().unwrap().user = Some(User {
            subject: "user-1".into(),
            role: Role::Listener,
            expires_at: u64::MAX,
        });
        with_log(|log| {
            for (message, what) in violations() {
                assert_eq!(client.receive(message), Reply::Close);
                assert!(log.text().contains(what), "{what}: {}", log.text());
            }
        });
    }

    #[test]
    fn a_subscription_is_logged_as_a_count_and_a_refused_investigation_is_not() {
        let mut gateway = greeted_gateway();
        let (outlet, queue) = outlet();
        let id = gateway.add_client(outlet, Some(Role::Listener)).unwrap();
        with_log(|log| {
            gateway.client_command(id, Command::Investigate { call_id: CallId(5) });
            assert_eq!(log.text(), "");
            assert_eq!(queue.len(), 2, "the hello and the refusal");
            let target = |talkgroup| Target {
                system: "demo".into(),
                talkgroup,
            };
            let targets = vec![target(4101), target(4102)];
            gateway.client_command(id, Command::Subscribe { targets });
            let text = log.text();
            assert!(text.contains("changed audio subscription"), "{text}");
            assert!(
                text.contains("targets=2") && !text.contains("4101"),
                "{text}"
            );
        });
    }

    #[test]
    fn clients_that_never_sign_in_are_logged_as_a_count() {
        let mut client = client();
        with_log(|log| {
            let sign_in = client.sign_in.as_mut().unwrap();
            sign_in.connected = Instant::now().checked_sub(SIGN_IN_TIMEOUT).unwrap();
            assert_eq!(client.check(), Reply::HangUp);
            let mut gateway = lock(&client.gateway);
            gateway.remove_client(client.id);
            for _ in 0..=MAX_UNSIGNED_CLIENTS {
                gateway.add_client(outlet().0, None).unwrap();
            }
            assert_eq!(log.text(), "");
            gateway.sample();
            assert!(log.text().contains("clients=2"), "{}", log.text());
            let logged = log.text();
            gateway.sample();
            assert_eq!(log.text(), logged, "nothing new");
        });
    }
}
