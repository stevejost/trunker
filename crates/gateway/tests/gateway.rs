//! The gateway end to end in one process: a fake engine and wire clients
//! on loopback WebSockets. Unit IDs are synthetic and the credential is a
//! throwaway made per test.

use std::hash::{BuildHasher, RandomState};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use trunker_gateway::app::AppFiles;
use trunker_gateway::{GatewayConfig, RunningGateway, lock, start};
use trunker_wire::engine_link::EngineCredential;
use trunker_wire::{
    AudioFormat, AudioPacket, CallEndReason, CallId, Command, Event, Frame, FrameKind, Hello,
    InvestigateInfo, InvestigateReply, PROTOCOL_NAME, PROTOCOL_VERSION, Patch, SignalEvent,
    SignalRefusal, SystemInfo, TalkgroupInfo, Talkgroups, Target, write_frame,
};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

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
    let credential = throwaway_credential();
    let gateway = start(GatewayConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        credential: credential.clone(),
        app: AppFiles::default(),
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
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response.lines().next().unwrap_or_default().to_owned()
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
        });
        assert!(refused.is_err(), "{address}");
    }
}
