//! The gateway end to end in one process: a fake engine and wire clients
//! on loopback WebSockets. Unit IDs are synthetic and the credential is a
//! throwaway made per test.

use std::hash::{BuildHasher, RandomState};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use tokens::{AUDIENCE, FakeProvider, ISSUER, SigningKey, claims};
use trunker_gateway::app::AppFiles;
use trunker_gateway::auth::{AuthConfig, FetchError, LEEWAY_S, Verifier};
use trunker_gateway::session::{COMMAND_LIMIT, SIGN_IN_TIMEOUT};
use trunker_gateway::state::{
    MAX_CLIENTS, MAX_CLIENTS_PER_USER, MAX_SUBSCRIBE_TARGETS, MAX_UNSIGNED_CLIENTS,
};
use trunker_gateway::store::Store;
use trunker_gateway::{GatewayConfig, RunningGateway, lock, metrics, start};
use trunker_wire::engine_link::EngineCredential;
use trunker_wire::{
    AudioFormat, AudioPacket, CallEndReason, CallId, ClearTheAir, Command, Event, Frame, FrameKind,
    Hello, InvestigateInfo, InvestigateReply, PROTOCOL_NAME, PROTOCOL_VERSION, Patch, Role,
    SignalEvent, SignalRefusal, SystemInfo, TalkgroupInfo, Talkgroups, Target, write_frame,
};
use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, WebSocket};

#[path = "gateway/profiles.rs"]
mod profiles;
#[path = "support/tokens.rs"]
mod tokens;

/// Longest a test waits for anything.
const TIMEOUT: Duration = Duration::from_secs(5);

/// How long a test waits to be sure something does not arrive.
const QUIET: Duration = Duration::from_millis(300);

/// A synthetic unit ID, never a real radio's.
const UNIT: u32 = 7_000_001;

/// A credential made for one test and thrown away.
fn throwaway_credential() -> EngineCredential {
    let state = RandomState::new();
    let text: String = (0..4)
        .map(|part| format!("{:016x}", state.hash_one(part)))
        .collect();
    EngineCredential::new(&text).unwrap()
}

/// A gateway on a loopback port, and the credential its engine needs.
struct Setup {
    gateway: RunningGateway,
    address: SocketAddr,
    credential: EngineCredential,
}

fn setup() -> Setup {
    setup_with(None, None)
}

/// A gateway whose clients sign in with tokens signed by `key`.
fn setup_with_sign_in(key: &SigningKey) -> Setup {
    setup_with(Some(verifier(key)), None)
}

/// Accepts tokens signed by `key`; `admin-1` is an admin.
fn verifier(key: &SigningKey) -> Verifier {
    let provider = FakeProvider::with(&[key]);
    let fetch = move |url: &str| {
        let provider: &Arc<FakeProvider> = &provider;
        provider.respond(url).ok_or(FetchError::Status(503))
    };
    let config = AuthConfig {
        issuer: ISSUER.into(),
        client_id: "app".into(),
        audience: AUDIENCE.into(),
        admin_subjects: vec!["admin-1".into()],
        token_template: None,
    };
    Verifier::new(config, Box::new(fetch)).unwrap()
}

fn setup_with(auth: Option<Verifier>, store: Option<Store>) -> Setup {
    let credential = throwaway_credential();
    let gateway = start(GatewayConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        credential: credential.clone(),
        app: AppFiles::default(),
        auth,
        store,
    })
    .unwrap();
    let address = gateway.local_addr().unwrap();
    Setup {
        gateway,
        address,
        credential,
    }
}

impl Setup {
    /// Wait until `ready` holds of the gateway's state.
    fn wait_for(&self, what: &str, ready: impl Fn(&trunker_gateway::state::Gateway) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !ready(&lock(self.gateway.state())) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// An engine linked and greeted with `hello`.
    fn engine(&self, hello: &Hello) -> Peer {
        let mut engine = Peer::engine(self.address, &self.credential).unwrap();
        engine.send(FrameKind::Hello, &serde_json::to_vec(hello).unwrap());
        self.wait_for("the engine's hello", |state| state.engine_ready());
        engine
    }

    /// A client connected and registered.
    fn client(&self) -> Peer {
        let before = lock(self.gateway.state()).client_count();
        let client = Peer::client(self.address).unwrap();
        self.wait_for("the client", |state| state.client_count() > before);
        client
    }
}

fn hello(investigate: bool) -> Hello {
    Hello {
        protocol: PROTOCOL_NAME.into(),
        version: PROTOCOL_VERSION,
        audio: AudioFormat::v1(),
        systems: vec![SystemInfo {
            name: "demo".into(),
            investigate: investigate.then_some(InvestigateInfo { window_s: 120 }),
        }],
    }
}

fn call_start(call_id: u64, talkgroup: u32) -> Event {
    Event::CallStart {
        call_id: CallId(call_id),
        system: "demo".into(),
        talkgroup,
        source: Some(UNIT),
        frequency_hz: 851_012_500,
        slot: None,
        timestamp_ms: 1_000,
        encrypted: false,
        emergency: false,
        priority: None,
        patched_talkgroups: Vec::new(),
    }
}

/// [`call_start`] as a listener gets it: without the unit ID.
fn listener_call_start(call_id: u64, talkgroup: u32) -> Event {
    let mut start = call_start(call_id, talkgroup);
    if let Event::CallStart { source, .. } = &mut start {
        *source = None;
    }
    start
}

fn call_end(call_id: u64) -> Event {
    Event::CallEnd {
        call_id: CallId(call_id),
        reason: CallEndReason::Terminator,
        frame_count: 10,
        timestamp_ms: 2_000,
    }
}

fn patch() -> Patch {
    Patch {
        system: "demo".into(),
        supergroup: 100,
        members: vec![100, 200],
        timestamp_ms: 500,
    }
}

fn frame_bytes(kind: FrameKind, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_frame(&mut bytes, kind, payload).unwrap();
    bytes
}

/// One end of a WebSocket to the gateway: the fake engine or a client.
struct Peer {
    socket: WebSocket<TcpStream>,
}

impl Peer {
    /// Connect to `path`, with an `Authorization` header when given.
    fn connect(
        address: SocketAddr,
        path: &str,
        authorization: Option<String>,
    ) -> tungstenite::Result<Self> {
        let mut request = format!("ws://{address}{path}").into_client_request()?;
        if let Some(value) = authorization {
            let value = value.parse().unwrap();
            request.headers_mut().insert("Authorization", value);
        }
        let stream = TcpStream::connect(address)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        let (socket, _) = tungstenite::client(request, stream).map_err(|error| match error {
            tungstenite::HandshakeError::Failure(error) => error,
            tungstenite::HandshakeError::Interrupted(_) => panic!("blocking handshake"),
        })?;
        Ok(Self { socket })
    }

    fn engine(address: SocketAddr, credential: &EngineCredential) -> tungstenite::Result<Self> {
        Self::connect(address, "/engine", Some(credential.authorization()))
    }

    fn client(address: SocketAddr) -> tungstenite::Result<Self> {
        Self::connect(address, "/wire", None)
    }

    fn send(&mut self, kind: FrameKind, payload: &[u8]) {
        self.socket
            .send(Message::binary(frame_bytes(kind, payload)))
            .unwrap();
    }

    fn send_event(&mut self, event: &Event) {
        self.send(FrameKind::Event, &serde_json::to_vec(event).unwrap());
    }

    fn send_command(&mut self, command: &Command) {
        self.send(FrameKind::Command, &serde_json::to_vec(command).unwrap());
    }

    fn authenticate(&mut self, token: String) {
        self.send_command(&Command::Authenticate { token });
    }

    fn send_audio(&mut self, call_id: u64, sequence: u32, data: Vec<u8>) {
        let packet = AudioPacket {
            call_id: CallId(call_id),
            sequence,
            data,
        };
        self.send(FrameKind::Audio, &packet.to_payload());
    }

    /// The next frame that is not a heartbeat, or `None` once the
    /// connection closes.
    fn next(&mut self) -> Option<Frame> {
        loop {
            match self.socket.read() {
                Ok(Message::Binary(bytes)) => {
                    let frame = Frame::from_message(&bytes).unwrap();
                    if frame.kind != FrameKind::Heartbeat {
                        return Some(frame);
                    }
                }
                Ok(Message::Close(_)) => return None,
                Ok(_) => {}
                Err(tungstenite::Error::Io(error))
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    panic!("nothing arrived within {TIMEOUT:?}")
                }
                Err(_) => return None,
            }
        }
    }

    /// Read until the connection closes, and return the close code, if one
    /// came.
    fn close_code(&mut self) -> Option<CloseCode> {
        loop {
            match self.socket.read() {
                Ok(Message::Close(close)) => return close.map(|close| close.code),
                Ok(_) => {}
                Err(error) => panic!("no close arrived: {error}"),
            }
        }
    }

    fn event(&mut self) -> Event {
        let frame = self.next().expect("connection open");
        frame.json(FrameKind::Event).unwrap()
    }

    fn audio(&mut self) -> AudioPacket {
        let frame = self.next().expect("connection open");
        assert_eq!(frame.kind, FrameKind::Audio);
        AudioPacket::from_payload(&frame.payload).unwrap()
    }

    fn command(&mut self) -> Command {
        let frame = self.next().expect("connection open");
        frame.json(FrameKind::Command).unwrap()
    }

    /// Whether anything but heartbeats arrives within [`QUIET`].
    fn hears_nothing(&mut self) -> bool {
        self.socket.get_ref().set_read_timeout(Some(QUIET)).unwrap();
        let heard = loop {
            match self.socket.read() {
                Ok(Message::Binary(bytes)) => {
                    let frame = Frame::from_message(&bytes).unwrap();
                    if frame.kind != FrameKind::Heartbeat {
                        break true;
                    }
                }
                Ok(Message::Close(_)) => break true,
                Ok(_) => {}
                Err(_) => break false,
            }
        };
        self.socket
            .get_ref()
            .set_read_timeout(Some(TIMEOUT))
            .unwrap();
        !heard
    }

    /// Send a command the gateway answers at once, and wait for the
    /// answer: every command sent before it has then been applied.
    fn sync(&mut self) {
        self.send_command(&Command::ProfileGet);
        loop {
            if let Event::Unsupported { command } = self.event() {
                assert_eq!(command, "profile_get");
                return;
            }
        }
    }
}

/// The HTTP status line a plain GET or upgrade attempt gets.
fn status_line(address: SocketAddr, request: &str) -> String {
    let response = response(address, request);
    response.lines().next().unwrap_or_default().to_owned()
}

/// The whole HTTP response to `request`.
fn response(address: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
}

fn upgrade_request(path: &str, extra: &str) -> String {
    format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{extra}\r\n"
    )
}

#[test]
fn an_engine_without_the_credential_is_refused() {
    let setup = setup();
    let wrong = throwaway_credential();
    let refused = Peer::engine(setup.address, &wrong).err().unwrap();
    let tungstenite::Error::Http(response) = refused else {
        panic!("{refused}");
    };
    assert_eq!(response.status(), 401);
    let missing = status_line(setup.address, &upgrade_request("/engine", ""));
    assert_eq!(missing, "HTTP/1.1 401 Unauthorized");
    assert!(!lock(setup.gateway.state()).engine_ready());
    setup.gateway.shutdown();
}

#[test]
fn a_client_before_any_engine_is_told_to_come_back() {
    let setup = setup();
    let line = status_line(setup.address, &upgrade_request("/wire", ""));
    assert_eq!(line, "HTTP/1.1 503 Service Unavailable");
    setup.gateway.shutdown();
}

#[test]
fn a_late_joiner_gets_the_hello_the_table_and_what_is_open() {
    let setup = setup();
    let hello = hello(false);
    let mut engine = setup.engine(&hello);
    let mut observer = setup.client();
    observer.next();
    let table = Talkgroups {
        system: "demo".into(),
        part: 0,
        parts: 1,
        talkgroups: vec![TalkgroupInfo {
            talkgroup: 100,
            alpha_tag: "Dispatch".into(),
            description: String::new(),
            tag: String::new(),
            category: String::new(),
            mode: "D".into(),
        }],
    };
    engine.send_event(&Event::Talkgroups(table.clone()));
    engine.send_event(&call_start(1, 100));
    engine.send_event(&call_start(2, 200));
    engine.send_event(&call_end(2));
    engine.send_event(&Event::PatchStarted(patch()));
    // Once the observer has the patch, the gateway has seen it all.
    while observer.event() != Event::PatchStarted(patch()) {}

    let mut client = setup.client();
    let greeting = client.next().unwrap();
    assert_eq!(greeting.json::<Hello>(FrameKind::Hello).unwrap(), hello);
    assert_eq!(client.event(), Event::Talkgroups(table));
    assert_eq!(client.event(), Event::PatchStarted(patch()));
    assert_eq!(client.event(), call_start(1, 100));
    assert!(client.hears_nothing(), "the ended call is not replayed");
    setup.gateway.shutdown();
}

#[test]
fn events_go_to_every_client_and_audio_by_subscription() {
    let setup = setup();
    let mut engine = setup.engine(&hello(false));
    let mut everything = setup.client();
    let mut one_talkgroup = setup.client();
    everything.next();
    one_talkgroup.next();
    one_talkgroup.send_command(&Command::Subscribe {
        targets: vec![Target {
            system: "demo".into(),
            talkgroup: 100,
        }],
    });
    one_talkgroup.sync();

    engine.send_event(&call_start(1, 100));
    engine.send_event(&call_start(2, 200));
    engine.send_audio(2, 0, vec![2; 20]);
    engine.send_audio(1, 0, vec![1; 20]);
    for client in [&mut everything, &mut one_talkgroup] {
        assert_eq!(client.event(), call_start(1, 100));
        assert_eq!(client.event(), call_start(2, 200));
    }
    assert_eq!(everything.audio().call_id, CallId(2));
    let packet = everything.audio();
    assert_eq!((packet.call_id, packet.data), (CallId(1), vec![1; 20]));
    assert_eq!(one_talkgroup.audio().call_id, CallId(1));
    assert!(one_talkgroup.hears_nothing());
    setup.gateway.shutdown();
}

#[test]
fn encrypted_calls_and_unknown_calls_carry_no_audio() {
    let setup = setup();
    let mut engine = setup.engine(&hello(false));
    let mut client = setup.client();
    client.next();
    let mut encrypted = call_start(3, 300);
    if let Event::CallStart {
        encrypted: flag, ..
    } = &mut encrypted
    {
        *flag = true;
    }
    engine.send_event(&encrypted);
    engine.send_audio(3, 0, vec![3; 20]);
    engine.send_audio(9, 0, vec![9; 20]);
    assert_eq!(client.event(), encrypted);
    assert!(client.hears_nothing());
    setup.gateway.shutdown();
}

#[test]
fn engine_loss_ends_open_calls_and_clients_stay_for_its_return() {
    let setup = setup();
    let hello = hello(false);
    let mut engine = setup.engine(&hello);
    let mut client = setup.client();
    client.next();
    engine.send_event(&Event::PatchStarted(patch()));
    engine.send_event(&call_start(1, 100));
    engine.send_audio(1, 0, vec![1; 20]);
    assert!(matches!(client.event(), Event::PatchStarted(_)));
    assert!(matches!(client.event(), Event::CallStart { .. }));
    client.audio();

    drop(engine);
    assert!(matches!(client.event(), Event::PatchEnded(_)));
    let Event::CallEnd {
        call_id,
        reason,
        frame_count,
        ..
    } = client.event()
    else {
        panic!("expected the call to end");
    };
    assert_eq!(
        (call_id, reason, frame_count),
        (CallId(1), CallEndReason::Timeout, 1)
    );

    // While the engine is away, a new client is still greeted.
    let mut waiting = setup.client();
    assert_eq!(waiting.next().unwrap().kind, FrameKind::Hello);
    assert!(waiting.hears_nothing(), "nothing is open");

    let mut engine = setup.engine(&hello);
    engine.send_event(&call_start(1, 100));
    assert_eq!(client.event(), call_start(1, 100), "the same connection");
    assert_eq!(waiting.event(), call_start(1, 100));
    setup.gateway.shutdown();
}

#[test]
fn an_engine_with_a_new_hello_closes_clients_to_greet_them_again() {
    let setup = setup();
    let engine = setup.engine(&hello(false));
    let mut client = setup.client();
    client.next();
    drop(engine);
    let _engine = setup.engine(&hello(true));
    assert!(client.next().is_none(), "closed");
    let mut again = setup.client();
    let greeting = again.next().unwrap();
    assert_eq!(
        greeting.json::<Hello>(FrameKind::Hello).unwrap(),
        hello(true)
    );
    setup.gateway.shutdown();
}

#[test]
fn a_second_engine_replaces_the_first() {
    let setup = setup();
    let mut first = setup.engine(&hello(false));
    let mut client = setup.client();
    client.next();
    first.send_event(&call_start(1, 100));
    assert!(matches!(client.event(), Event::CallStart { .. }));
    let mut second = setup.engine(&hello(false));
    assert!(matches!(client.event(), Event::CallEnd { .. }));
    assert!(first.next().is_none(), "the first engine is cut off");
    second.send_event(&call_start(2, 100));
    assert_eq!(client.event(), call_start(2, 100));
    setup.gateway.shutdown();
}

#[test]
fn a_slow_client_is_dropped_without_stalling_the_others() {
    let setup = setup();
    let mut engine = setup.engine(&hello(false));
    let mut slow = setup.client();
    slow.next();
    let mut fast = setup.client();
    fast.next();
    engine.send_event(&call_start(1, 100));
    // Far more than the slow client's queue and socket buffers hold, in
    // bursts the fast client reads before the next.
    const BURSTS: u32 = 10;
    const BURST_PACKETS: u32 = 100;
    const PACKET_BYTES: usize = 32 * 1024;
    let (progress, bursts_read) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        assert!(matches!(fast.event(), Event::CallStart { .. }));
        for sequence in 0..BURSTS * BURST_PACKETS {
            assert_eq!(fast.audio().sequence, sequence, "every packet, in order");
            if (sequence + 1) % BURST_PACKETS == 0 {
                progress.send(()).unwrap();
            }
        }
    });
    for burst in 0..BURSTS {
        for packet in 0..BURST_PACKETS {
            let sequence = burst * BURST_PACKETS + packet;
            engine.send_audio(1, sequence, vec![0; PACKET_BYTES]);
        }
        bursts_read
            .recv_timeout(TIMEOUT)
            .expect("the fast client keeps up");
    }
    reader.join().unwrap();
    setup.wait_for("the slow client to be dropped", |state| {
        state.client_count() == 1
    });
    drop(slow);
    setup.gateway.shutdown();
}

#[test]
fn unknown_frames_and_events_are_skipped() {
    let setup = setup();
    let mut engine = setup.engine(&hello(false));
    let mut client = setup.client();
    client.next();
    engine.send(FrameKind::Unknown(0x7F), b"from the future");
    engine.send(FrameKind::Event, br#"{"type":"from_the_future","x":1}"#);
    engine.send(FrameKind::SignalEvent, br#"{"type":"log"}"#);
    engine.send(FrameKind::Heartbeat, &[]);
    client.send(FrameKind::Unknown(0x7F), b"from the future");
    client.send(FrameKind::Heartbeat, &[]);
    client.send(FrameKind::Command, br#"{"type":"from_the_future"}"#);
    engine.send_event(&call_start(1, 100));
    assert_eq!(client.event(), call_start(1, 100), "nothing before it");
    client.sync();
    assert_eq!(lock(setup.gateway.state()).client_count(), 1);
    setup.gateway.shutdown();
}

#[test]
fn a_client_sending_a_server_frame_is_closed() {
    let setup = setup();
    let _engine = setup.engine(&hello(false));
    let mut client = setup.client();
    client.next();
    client.send_event(&call_start(1, 100));
    assert!(client.next().is_none());
    setup.gateway.shutdown();
}

#[test]
fn an_investigation_goes_to_the_engine_and_its_reply_to_the_asker_alone() {
    let setup = setup();
    let mut engine = setup.engine(&hello(true));
    let mut asker = setup.client();
    let mut other = setup.client();
    asker.next();
    other.next();
    asker.send_command(&Command::Investigate { call_id: CallId(5) });
    assert_eq!(
        engine.command(),
        Command::Investigate { call_id: CallId(5) }
    );
    let reply = InvestigateReply {
        call_id: CallId(5),
        accepted: true,
        bundle: Some("bundle-1".into()),
        talkgroup: Some(100),
        reason: None,
    };
    engine.send_event(&Event::InvestigateReply(reply.clone()));
    assert_eq!(asker.event(), Event::InvestigateReply(reply));
    assert!(other.hears_nothing());

    asker.send_command(&Command::Investigate { call_id: CallId(6) });
    assert_eq!(
        engine.command(),
        Command::Investigate { call_id: CallId(6) }
    );
    drop(engine);
    let Event::InvestigateReply(refused) = asker.event() else {
        panic!("expected a refusal");
    };
    assert!(!refused.accepted);
    assert_eq!(refused.reason.as_deref(), Some("the receiver disconnected"));
    setup.gateway.shutdown();
}

#[test]
fn an_investigation_the_engine_does_not_offer_is_refused_at_once() {
    let setup = setup();
    let _engine = setup.engine(&hello(false));
    let mut client = setup.client();
    client.next();
    client.send_command(&Command::Investigate { call_id: CallId(5) });
    let Event::InvestigateReply(refused) = client.event() else {
        panic!("expected a refusal");
    };
    assert_eq!(refused.call_id, CallId(5));
    assert!(!refused.accepted);
    setup.gateway.shutdown();
}

#[test]
fn reserved_commands_are_unsupported_and_the_signal_feed_refused() {
    let setup = setup();
    let _engine = setup.engine(&hello(false));
    let mut client = setup.client();
    client.next();
    client.send_command(&Command::Authenticate {
        token: "not-a-real-token".into(),
    });
    assert_eq!(
        client.event(),
        Event::Unsupported {
            command: "authenticate".into()
        }
    );
    client.send(
        FrameKind::Command,
        br#"{"type":"signal_subscribe","window":"5m"}"#,
    );
    let frame = client.next().unwrap();
    let refused: SignalEvent = frame.json(FrameKind::SignalEvent).unwrap();
    assert_eq!(
        refused,
        SignalEvent::Refused {
            reason: SignalRefusal::NotEnabled
        }
    );
    let signal = status_line(setup.address, &upgrade_request("/wire/signal", ""));
    assert_eq!(signal, "HTTP/1.1 404 Not Found");
    setup.gateway.shutdown();
}

#[test]
fn an_engine_that_skips_its_hello_is_disconnected() {
    let setup = setup();
    let mut engine = Peer::engine(setup.address, &setup.credential).unwrap();
    engine.send_event(&call_start(1, 100));
    assert!(engine.next().is_none());
    assert!(!lock(setup.gateway.state()).engine_ready());
    setup.gateway.shutdown();
}

#[test]
fn a_public_or_every_interface_address_is_refused() {
    for address in ["0.0.0.0:7360", "[::]:7360", "8.8.8.8:7360"] {
        let refused = start(GatewayConfig {
            listen: address.parse().unwrap(),
            credential: throwaway_credential(),
            app: AppFiles::default(),
            auth: None,
            store: None,
        });
        assert!(refused.is_err(), "{address}");
    }
}

/// A talkgroup table with one entry.
fn table() -> Event {
    Event::Talkgroups(Talkgroups {
        system: "demo".into(),
        part: 0,
        parts: 1,
        talkgroups: Vec::new(),
    })
}

#[test]
fn nothing_but_the_hello_comes_before_signing_in_and_then_everything_once() {
    let key = SigningKey::rsa("k");
    let setup = setup_with_sign_in(&key);
    let mut engine = setup.engine(&hello(true));
    let mut observer = setup.client();
    observer.next();
    observer.authenticate(key.token(&claims("user-2", 60)));
    let listener = Event::SignedIn {
        role: Role::Listener,
    };
    assert_eq!(observer.event(), listener);

    let mut client = setup.client();
    assert_eq!(client.next().unwrap().kind, FrameKind::Hello);
    engine.send_event(&table());
    engine.send_event(&Event::PatchStarted(patch()));
    engine.send_event(&call_start(1, 100));
    engine.send_audio(1, 0, vec![1; 20]);
    engine.send_event(&call_start(2, 200));
    engine.send_event(&call_end(2));
    while observer.next().unwrap().kind != FrameKind::Audio {}
    while observer.event() != call_end(2) {}
    // Ignored, not answered, before signing in.
    client.send_command(&Command::ProfileGet);
    client.send_command(&Command::Investigate { call_id: CallId(1) });
    client.send_command(&Command::Subscribe {
        targets: Vec::new(),
    });
    assert!(client.hears_nothing());
    assert!(engine.hears_nothing());

    client.authenticate(key.token(&claims("user-1", 60)));
    assert_eq!(client.event(), listener);
    assert_eq!(client.event(), table());
    assert_eq!(client.event(), Event::PatchStarted(patch()));
    assert_eq!(client.event(), listener_call_start(1, 100));
    engine.send_audio(1, 1, vec![1; 20]);
    assert_eq!(client.audio().sequence, 1, "the early subscribe is ignored");
    client.sync();
    setup.gateway.shutdown();
}

#[test]
fn signing_in_during_a_stream_of_calls_misses_and_repeats_nothing() {
    const CALLS: u64 = 150;
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let mut engine = setup.engine(&hello(false));
    let mut client = setup.client();
    client.next();
    client.authenticate(key.token(&claims("user-1", 60)));
    let sender = thread::spawn(move || {
        for call_id in 0..CALLS {
            engine.send_event(&call_start(call_id, 100));
            thread::sleep(Duration::from_millis(1));
        }
        engine
    });
    assert!(matches!(client.event(), Event::SignedIn { .. }));
    for call_id in 0..CALLS {
        assert_eq!(client.event(), listener_call_start(call_id, 100));
    }
    drop(sender.join().unwrap());
    setup.gateway.shutdown();
}

#[test]
fn a_refused_token_is_told_and_closed_without_detail() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let _engine = setup.engine(&hello(false));
    let expired = key.token(&claims("user-1", -120));
    let impostor = SigningKey::ec("k").token(&claims("user-1", 60));
    let mut reasons = Vec::new();
    for token in [expired, impostor, "garbage".into()] {
        let mut client = setup.client();
        client.next();
        client.authenticate(token);
        // Unread input must not cost the client the reason.
        for _ in 0..20 {
            client.send_command(&Command::SubscribeAll);
        }
        let Event::AuthFailed { reason } = client.event() else {
            panic!("expected a refusal");
        };
        reasons.push(reason);
        assert!(client.next().is_none(), "closed");
    }
    reasons.dedup();
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    setup.wait_for("the clients to go", |state| state.client_count() == 0);
    setup.gateway.shutdown();
}

#[test]
fn a_client_that_does_not_sign_in_is_closed() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let _engine = setup.engine(&hello(false));
    let mut client = setup.client();
    let connected = Instant::now();
    client.next();
    let stream = client.socket.get_ref();
    stream
        .set_read_timeout(Some(SIGN_IN_TIMEOUT + TIMEOUT))
        .unwrap();
    assert!(client.next().is_none(), "closed with no auth_failed");
    let waited = connected.elapsed();
    assert!(waited > SIGN_IN_TIMEOUT - QUIET, "{waited:?}");
    setup.gateway.shutdown();
}

#[test]
fn a_subscription_to_too_many_targets_is_refused_and_changes_nothing() {
    let setup = setup();
    let mut engine = setup.engine(&hello(false));
    let mut client = setup.client();
    client.next();
    let subscribe = |count: usize| Command::Subscribe {
        targets: (1000..)
            .take(count)
            .map(|talkgroup| Target {
                system: "demo".into(),
                talkgroup,
            })
            .collect(),
    };
    client.send_command(&subscribe(MAX_SUBSCRIBE_TARGETS));
    client.send_command(&subscribe(MAX_SUBSCRIBE_TARGETS + 1));
    let refused = Event::Unsupported {
        command: "subscribe".into(),
    };
    assert_eq!(client.event(), refused);

    // Still the first list: its last target, and not the one after.
    let last = 1000 + u32::try_from(MAX_SUBSCRIBE_TARGETS).unwrap() - 1;
    engine.send_event(&call_start(1, last + 1));
    engine.send_event(&call_start(2, last));
    engine.send_audio(1, 0, vec![1; 20]);
    engine.send_audio(2, 0, vec![1; 20]);
    client.event();
    client.event();
    assert_eq!(client.audio().call_id, CallId(2));
    setup.gateway.shutdown();
}

#[test]
fn a_connection_over_the_command_rate_is_closed_alone() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let mut engine = setup.engine(&hello(false));
    let (mut looping, _) = setup.signed_in(&key, "user-1");
    let (mut other, _) = setup.signed_in(&key, "user-1");
    // With the token before them, one too many.
    for _ in 0..COMMAND_LIMIT {
        looping.send_command(&Command::SubscribeAll);
    }
    assert_eq!(looping.close_code(), Some(CloseCode::Policy));
    engine.send_event(&call_start(1, 100));
    assert_eq!(other.event(), listener_call_start(1, 100));
    setup.gateway.shutdown();
}

#[test]
fn fresh_tokens_are_limited_without_a_store_too() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let _engine = setup.engine(&hello(false));
    let (mut client, _) = setup.signed_in(&key, "user-1");
    for _ in 0..10 {
        client.authenticate(key.token(&claims("user-1", 600)));
    }
    assert_eq!(client.close_code(), Some(CloseCode::Again));
    setup.gateway.shutdown();
}

/// Connections that have the hello and never sign in.
fn unsigned_clients(setup: &Setup, count: usize) -> Vec<Peer> {
    let connect = |_| {
        let mut client = Peer::client(setup.address).unwrap();
        assert_eq!(client.next().unwrap().kind, FrameKind::Hello);
        client
    };
    (0..count).map(connect).collect()
}

#[test]
fn clients_that_never_sign_in_do_not_keep_others_out() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let mut engine = setup.engine(&hello(false));
    let (mut earlier, _) = setup.signed_in(&key, "user-1");
    let _idle = unsigned_clients(&setup, MAX_CLIENTS);
    let clients = lock(setup.gateway.state()).client_count();
    assert_eq!(clients, MAX_UNSIGNED_CLIENTS + 1);

    // Not `Setup::client`: this takes the place of an idle one.
    let mut client = unsigned_clients(&setup, 1).remove(0);
    client.sign_in(&key, "user-2");
    engine.send_event(&call_start(1, 100));
    engine.send_audio(1, 0, vec![1; 20]);
    for client in [&mut earlier, &mut client] {
        assert_eq!(client.event(), listener_call_start(1, 100));
        assert_eq!(client.audio().sequence, 0);
    }
    setup.gateway.shutdown();
}

#[test]
fn one_user_has_a_few_connections_and_the_oldest_ones_stay() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let mut engine = setup.engine(&hello(false));
    let mut devices: Vec<_> = (0..MAX_CLIENTS_PER_USER)
        .map(|_| setup.signed_in(&key, "user-1").0)
        .collect();
    let mut refused = setup.client();
    refused.next();
    refused.authenticate(key.token(&claims("user-1", 600)));
    let answer = refused.socket.read().unwrap();
    assert!(
        matches!(&answer, Message::Close(Some(close)) if close.code == CloseCode::Away),
        "closed (1001) with nothing said, not {answer:?}"
    );
    let (mut other, _) = setup.signed_in(&key, "user-2");
    // A fresh token is not one more connection.
    devices[0].sign_in(&key, "user-1");

    engine.send_event(&call_start(1, 100));
    for client in devices.iter_mut().chain([&mut other]) {
        assert_eq!(client.event(), listener_call_start(1, 100));
    }

    devices.pop();
    setup.wait_for("the device to go", |state| {
        state.client_count() == MAX_CLIENTS_PER_USER
    });
    setup.signed_in(&key, "user-1");
    setup.gateway.shutdown();
}

#[test]
fn a_client_past_the_limit_of_signed_in_ones_is_told_to_come_back() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let _engine = setup.engine(&hello(false));
    let mut late = setup.client();
    late.next();
    let _clients: Vec<_> = (0..MAX_CLIENTS)
        .map(|user| setup.signed_in(&key, &format!("user-{user}")))
        .collect();
    let line = status_line(setup.address, &upgrade_request("/wire", ""));
    assert_eq!(line, "HTTP/1.1 503 Service Unavailable");
    late.authenticate(key.token(&claims("late", 600)));
    assert!(late.next().is_none(), "closed");
    setup.gateway.shutdown();
}

/// A WebSocket frame as a client sends it, masked with zeros. `head` is
/// the first byte: FIN and the opcode (RFC 6455 §5.2).
fn client_frame(head: u8, payload: &[u8]) -> Vec<u8> {
    let length = u8::try_from(payload.len()).unwrap();
    assert!(length < 126, "a short frame");
    [&[head, 0x80 | length, 0, 0, 0, 0], payload].concat()
}

/// Send `first`, then `repeated` without pause until the gateway closes
/// the connection or falls silent, and return all it sent meanwhile. Its
/// frames are not masked, so JSON can be looked for in the bytes.
fn flood(client: &Peer, first: &[u8], repeated: &[u8]) -> String {
    let mut stream = client.socket.get_ref().try_clone().unwrap();
    let mut writer = stream.try_clone().unwrap();
    writer.write_all(first).unwrap();
    let batch = repeated.repeat(4096);
    let flooding = thread::spawn(move || while writer.write_all(&batch).is_ok() {});
    stream
        .set_read_timeout(Some(SIGN_IN_TIMEOUT + TIMEOUT))
        .unwrap();
    let mut received = Vec::new();
    // Ends with a reset, as the flood is left unread.
    let _ = stream.read_to_end(&mut received);
    let _ = stream.shutdown(Shutdown::Both);
    flooding.join().unwrap();
    String::from_utf8_lossy(&received).into_owned()
}

#[test]
fn a_flood_of_messages_does_not_put_off_the_sign_in_deadline() {
    let setup = setup_with_sign_in(&SigningKey::ec("k"));
    let _engine = setup.engine(&hello(false));
    let mut client = setup.client();
    let connected = Instant::now();
    client.next();
    let heartbeat = client_frame(0x82, &frame_bytes(FrameKind::Heartbeat, &[]));
    flood(&client, &[], &heartbeat);
    let waited = connected.elapsed();
    assert!(waited < SIGN_IN_TIMEOUT + TIMEOUT / 2, "{waited:?}");
    setup.wait_for("the client to go", |state| state.client_count() == 0);
    setup.gateway.shutdown();
}

#[test]
fn a_message_that_never_ends_does_not_put_off_expiry() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let _engine = setup.engine(&hello(false));
    let mut client = setup.client();
    client.next();
    client.authenticate(key.token(&expiring_in("user-1", 2)));
    assert!(matches!(client.event(), Event::SignedIn { .. }));
    // A binary message's first fragment, then empty continuations.
    let received = flood(&client, &client_frame(0x02, &[]), &client_frame(0x00, &[]));
    assert!(received.contains("auth_expired"), "{received:?}");
    setup.gateway.shutdown();
}

/// Claims for a token that the gateway stops accepting in about
/// `seconds`.
fn expiring_in(subject: &str, seconds: i64) -> serde_json::Value {
    claims(subject, seconds - i64::try_from(LEEWAY_S).unwrap())
}

#[test]
fn an_expired_token_ends_the_connection_and_a_fresh_one_extends_it() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let mut engine = setup.engine(&hello(false));
    engine.send_event(&call_start(1, 100));
    let mut lapsing = setup.client();
    let mut refreshed = setup.client();
    for client in [&mut lapsing, &mut refreshed] {
        client.next();
        client.authenticate(key.token(&expiring_in("user-1", 2)));
        assert!(matches!(client.event(), Event::SignedIn { .. }));
        assert_eq!(client.event(), listener_call_start(1, 100));
    }
    refreshed.authenticate(key.token(&claims("user-1", 60)));
    assert!(matches!(refreshed.event(), Event::SignedIn { .. }));

    assert_eq!(lapsing.event(), Event::AuthExpired);
    assert!(lapsing.next().is_none(), "closed");
    assert!(refreshed.hears_nothing(), "no second greeting or replay");
    engine.send_event(&call_end(1));
    assert_eq!(refreshed.event(), call_end(1));
    setup.gateway.shutdown();
}

#[test]
fn a_fresh_token_for_another_user_is_refused() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let _engine = setup.engine(&hello(false));
    let mut client = setup.client();
    client.next();
    client.authenticate(key.token(&claims("user-1", 60)));
    assert!(matches!(client.event(), Event::SignedIn { .. }));
    client.authenticate(key.token(&claims("admin-1", 60)));
    assert!(matches!(client.event(), Event::AuthFailed { .. }));
    assert!(client.next().is_none(), "closed");
    setup.gateway.shutdown();
}

/// `event` as an engine newer than the gateway might send it, with the unit
/// ID in a field the gateway does not know as well.
fn with_unknown_field(event: &Event) -> Vec<u8> {
    let mut json = serde_json::to_value(event).unwrap();
    json["talker"] = UNIT.into();
    serde_json::to_vec(&json).unwrap()
}

#[test]
fn a_listener_never_receives_a_unit_id_and_an_admin_does() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let mut engine = setup.engine(&hello(false));
    let update = |call_id, source, encrypted| Event::CallUpdate {
        call_id: CallId(call_id),
        source,
        emergency: None,
        encrypted,
    };
    let alert = Event::ClearTheAirStarted(ClearTheAir {
        system: "demo".into(),
        talkgroup: 300,
        beeps: 1,
        timestamp_ms: 900,
    });
    // Open before the clients come: replayed.
    engine.send(FrameKind::Event, &with_unknown_field(&table()));
    engine.send(FrameKind::Event, &with_unknown_field(&alert));
    engine.send(FrameKind::Event, &with_unknown_field(&call_start(1, 100)));
    engine.send_event(&update(1, Some(UNIT + 1), None));

    let sign_in = |subject| {
        let mut client = setup.client();
        client.next();
        client.authenticate(key.token(&claims(subject, 60)));
        assert!(matches!(client.event(), Event::SignedIn { .. }));
        client
    };
    let mut admin = sign_in("admin-1");
    let mut listener = sign_in("user-1");
    let mut replayed = call_start(1, 100);
    if let Event::CallStart { source, .. } = &mut replayed {
        *source = Some(UNIT + 1);
    }

    // Then live: a start, a new talker, a new talker on a call that turns
    // encrypted, and an end.
    let live = [
        call_start(2, 200),
        update(2, Some(UNIT + 1), None),
        update(2, Some(UNIT + 1), Some(true)),
        call_end(2),
    ];
    for event in &live {
        engine.send(FrameKind::Event, &with_unknown_field(event));
    }

    for expected in [&[table(), alert.clone(), replayed], &live[..]].concat() {
        assert_eq!(admin.event(), expected);
    }
    let expected = [
        table(),
        alert,
        listener_call_start(1, 100),
        listener_call_start(2, 200),
        update(2, None, Some(true)),
        call_end(2),
    ];
    for expected in expected {
        let frame = listener.next().expect("connection open");
        let text = String::from_utf8(frame.payload.to_vec()).unwrap();
        for unit in [UNIT, UNIT + 1] {
            assert!(!text.contains(&unit.to_string()), "{text}");
        }
        assert_eq!(frame.json::<Event>(FrameKind::Event).unwrap(), expected);
    }
    assert!(listener.hears_nothing());
    setup.gateway.shutdown();
}

#[test]
fn only_an_admin_may_investigate() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let mut engine = setup.engine(&hello(true));
    let investigate = Command::Investigate { call_id: CallId(5) };

    let mut listener = setup.client();
    listener.next();
    listener.authenticate(key.token(&claims("user-1", 60)));
    assert!(matches!(listener.event(), Event::SignedIn { .. }));
    listener.send_command(&investigate);
    let Event::InvestigateReply(refused) = listener.event() else {
        panic!("expected a refusal");
    };
    assert!(!refused.accepted);
    assert_eq!(
        refused.reason.as_deref(),
        Some("only an admin can save conversations")
    );
    assert!(engine.hears_nothing());

    let mut admin = setup.client();
    admin.next();
    admin.authenticate(key.token(&claims("admin-1", 60)));
    assert_eq!(admin.event(), Event::SignedIn { role: Role::Admin });
    admin.send_command(&investigate);
    assert_eq!(engine.command(), investigate);
    setup.gateway.shutdown();
}

#[test]
fn the_auth_config_is_public_where_clients_sign_in() {
    let get = "GET /auth/config HTTP/1.1\r\nOrigin: https://app.example\r\n\r\n";
    let open = setup();
    assert_eq!(status_line(open.address, get), "HTTP/1.1 404 Not Found");
    let _engine = open.engine(&hello(false));
    let foreign = upgrade_request("/wire", "Origin: https://app.example\r\n");
    let refused = status_line(open.address, &foreign);
    assert_eq!(refused, "HTTP/1.1 403 Forbidden");
    open.gateway.shutdown();

    let setup = setup_with_sign_in(&SigningKey::ec("k"));
    let response = response(setup.address, get);
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(head.contains("Content-Type: application/json"), "{head}");
    assert!(head.contains("Access-Control-Allow-Origin: *"), "{head}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(body).unwrap(),
        serde_json::json!({"issuer": ISSUER, "client_id": "app", "resource": AUDIENCE})
    );
    setup.gateway.shutdown();
}

#[test]
fn an_admin_sees_who_is_connected_and_what_is_sent() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let mut engine = setup.engine(&hello(false));
    let sign_in = |subject: &str| {
        let mut client = setup.client();
        client.next();
        client.authenticate(key.token(&claims(subject, 60)));
        assert!(matches!(client.event(), Event::SignedIn { .. }));
        client
    };
    let status = |admin: &mut Peer| {
        admin.send_command(&Command::GatewayStatusGet);
        match admin.event() {
            Event::GatewayStatus(status) => status,
            other => panic!("expected the status, got {other:?}"),
        }
    };
    let mut admin = sign_in("admin-1");
    let silent = Command::Subscribe { targets: vec![] };
    admin.send_command(&silent);
    let mut listener = sign_in("user-2");
    engine.send_event(&call_start(1, 4101));
    admin.event();
    listener.event();

    let before = status(&mut admin);
    assert_eq!(before.user.as_deref(), Some("admin-1"));
    assert_eq!(before.most_connections, 2);
    assert!(
        before
            .engine
            .is_some_and(|engine| engine.received_bytes > 0)
    );
    let seen: Vec<_> = before
        .connections
        .iter()
        .map(|connection| (connection.user.as_deref(), connection.audio))
        .collect();
    assert_eq!(seen, [(Some("admin-1"), false), (Some("user-2"), true)]);

    engine.send_audio(1, 0, vec![1; 30]);
    listener.audio();
    let after = status(&mut admin);
    // Length prefix, kind, call id, sequence and the 30 bytes; then the
    // network's 76 (`usage::MESSAGE_OVERHEAD_BYTES`).
    let sent = after.connections[1].sent_bytes - before.connections[1].sent_bytes;
    assert_eq!(sent, 4 + 1 + 8 + 4 + 30 + 76);

    // What a user came to outlives the connection.
    drop(listener);
    setup.wait_for("the listener to go", |state| state.client_count() == 1);
    let gone = status(&mut admin);
    assert_eq!(gone.connections.len(), 1);
    assert_eq!(gone.usage.len(), 2);
    assert_eq!(gone.usage[1].user, "user-2");
    assert_eq!(gone.usage[1].sent_bytes, after.connections[1].sent_bytes);
    assert_eq!(gone.most_connections, 2);

    let mut listener = sign_in("user-2");
    listener.event(); // the call that is open
    listener.send_command(&Command::GatewayStatusGet);
    let refused = Event::Unsupported {
        command: "gateway_status_get".into(),
    };
    assert_eq!(listener.event(), refused);
    setup.gateway.shutdown();
}

#[test]
fn an_admin_gets_the_history_and_nobody_else() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let _engine = setup.engine(&hello(false));
    let mut clients = ["admin-1", "user-2"].map(|subject| {
        let mut client = setup.client();
        client.next();
        client.authenticate(key.token(&claims(subject, 60)));
        assert!(matches!(client.event(), Event::SignedIn { .. }));
        client
    });
    let [admin, listener] = &mut clients;
    lock(setup.gateway.state()).sample();
    listener.send_command(&Command::Subscribe { targets: vec![] });
    listener.send_command(&Command::GatewayHistoryGet);
    let refused = Event::Unsupported {
        command: "gateway_history_get".into(),
    };
    assert_eq!(listener.event(), refused);
    lock(setup.gateway.state()).sample();
    admin.send_command(&Command::GatewayHistoryGet);
    let Event::GatewayHistory(history) = admin.event() else {
        panic!("expected the history");
    };
    assert_eq!(history.connections, [2, 2]);
    assert_eq!(history.audio, [2, 1]);
    assert!(history.sent_bytes.iter().all(|sent| *sent > 0));
    setup.gateway.shutdown();
}

#[test]
fn metrics_have_a_port_of_their_own() {
    let setup = setup();
    let _engine = setup.engine(&hello(false));
    let _client = setup.client();
    let state = Arc::clone(setup.gateway.state());
    let address = metrics::serve("127.0.0.1:0".parse().unwrap(), state).unwrap();
    let get = |address: SocketAddr, path: &str| {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(stream, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    let answer = get(address, "/metrics");
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    assert!(answer.contains("Content-Type: text/plain; version=0.0.4"));
    assert!(answer.contains("\ntrunker_gateway_connections 1\n"));
    assert!(answer.contains("\ntrunker_gateway_engine_linked 1\n"));
    assert!(get(address, "/").starts_with("HTTP/1.1 404"));
    assert!(get(setup.address, "/metrics").starts_with("HTTP/1.1 404"));
    let everywhere = "0.0.0.0:0".parse().unwrap();
    assert!(metrics::serve(everywhere, Arc::clone(setup.gateway.state())).is_err());
    setup.gateway.shutdown();
}
