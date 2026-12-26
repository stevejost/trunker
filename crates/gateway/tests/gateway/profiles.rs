//! Profiles and stored roles (#260), end to end. The ignored tests need
//! the throwaway database of tools/gateway_store_tests.py, which runs them
//! one at a time, as some stop it. The others make do with one that is
//! down. Subjects and settings are made up.

use std::io;
use std::net::TcpListener;
use std::process;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde_json::{Value, json};
use trunker_gateway::profiles::ROLE_TIMEOUT;
use trunker_gateway::store::{CALL_TIMEOUT, MAX_SETTINGS_BYTES};
use trunker_wire::{Profile, UserInfo};

use super::*;

/// Time between audio packets; the client's queue holds 1.2 s of them.
const PACKET_INTERVAL: Duration = Duration::from_millis(5);

/// Longest a client may go without audio while packets are sent. Well
/// under any wait for a database that does not answer.
const LONGEST_PAUSE: Duration = Duration::from_millis(700);

/// Longest the container may take to start or stop.
const CONTAINER_TIMEOUT: Duration = Duration::from_secs(60);

fn setup_with_store(key: &SigningKey, url: &str) -> Setup {
    setup_with(Some(verifier(key)), Some(Store::new(url).unwrap()))
}

fn profile(version: u64, settings: Value) -> Event {
    Event::Profile(Profile { version, settings })
}

fn put(base_version: u64, settings: Value) -> Command {
    Command::ProfilePut {
        base_version,
        settings,
    }
}

fn user_get(user: &str) -> Command {
    Command::UserProfileGet { user: user.into() }
}

fn user_put(user: &str, base_version: u64, settings: Value) -> Command {
    Command::UserProfilePut {
        user: user.into(),
        base_version,
        settings,
    }
}

fn user_profile(user: &str, version: u64, settings: Value) -> Event {
    Event::UserProfile {
        user: user.into(),
        profile: Profile { version, settings },
    }
}

/// Settings of exactly `length` bytes of JSON.
fn settings_of(length: usize) -> Value {
    Value::String("x".repeat(length - 2))
}

/// Whether trying again may help, from a `profile_failed`.
fn retry(event: &Event) -> bool {
    match event {
        Event::ProfileFailed { retry, .. } => *retry,
        other => panic!("expected a failure, got {other:?}"),
    }
}

impl Setup {
    /// A client signed in as `subject`, with the role it was given.
    pub(super) fn signed_in(&self, key: &SigningKey, subject: &str) -> (Peer, Role) {
        let mut client = self.client();
        client.next();
        let role = client.sign_in(key, subject);
        (client, role)
    }
}

impl Peer {
    pub(super) fn sign_in(&mut self, key: &SigningKey, subject: &str) -> Role {
        self.authenticate(key.token(&claims(subject, 600)));
        match self.event() {
            Event::SignedIn { role } => role,
            other => panic!("expected to be signed in, got {other:?}"),
        }
    }

    fn ask(&mut self, command: &Command) -> Event {
        self.send_command(command);
        self.event()
    }

    /// Read `count` events other than calls while audio is streamed, which
    /// must arrive whole and without a pause.
    fn events_during_audio(&mut self, count: usize) -> Vec<Event> {
        let mut events = Vec::new();
        let mut last_packet: Option<u32> = None;
        let mut last_heard = Instant::now();
        while events.len() < count {
            let frame = self.next().expect("connection open");
            if frame.kind != FrameKind::Audio {
                match frame.json(FrameKind::Event).unwrap() {
                    Event::CallStart { .. } => {}
                    event => events.push(event),
                }
                continue;
            }
            let sequence = AudioPacket::from_payload(&frame.payload).unwrap().sequence;
            if let Some(last) = last_packet {
                assert_eq!(sequence, last + 1, "no packet is lost");
            }
            last_packet = Some(sequence);
            let pause = last_heard.elapsed();
            assert!(pause < LONGEST_PAUSE, "audio paused for {pause:?}");
            last_heard = Instant::now();
        }
        events
    }
}

/// An engine that streams a call's audio until dropped.
struct Stream {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Stream {
    fn start(mut engine: Peer) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::spawn(move || {
            engine.send_event(&call_start(1, 100));
            for sequence in 0.. {
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                engine.send_audio(1, sequence, vec![1; 20]);
                thread::sleep(PACKET_INTERVAL);
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The URL of a database that refuses connections.
fn refusing_database() -> String {
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    format!("postgres://gateway:none@{address}/db")
}

/// The URL of a database that accepts connections and never answers, for
/// as long as the listener lives.
fn silent_database() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    (listener, format!("postgres://gateway:none@{address}/db"))
}

#[test]
fn without_a_store_a_signed_in_users_profile_commands_are_unsupported() {
    let key = SigningKey::ec("k");
    let setup = setup_with_sign_in(&key);
    let _engine = setup.engine(&hello(false));
    let (mut client, _) = setup.signed_in(&key, "user-1");
    for (command, name) in [
        (Command::ProfileGet, "profile_get"),
        (put(0, json!({})), "profile_put"),
        (Command::UsersGet, "users_get"),
        (user_get("user-2"), "user_profile_get"),
    ] {
        let expected = Event::Unsupported {
            command: name.into(),
        };
        assert_eq!(client.ask(&command), expected);
    }
    setup.gateway.shutdown();
}

#[test]
fn with_the_database_down_users_sign_in_and_requests_fail() {
    let key = SigningKey::ec("k");
    let setup = setup_with_store(&key, &refusing_database());
    let _engine = setup.engine(&hello(false));
    let (mut client, role) = setup.signed_in(&key, "user-1");
    assert_eq!(role, Role::Listener);
    assert_eq!(setup.signed_in(&key, "admin-1").1, Role::Admin);
    assert!(retry(&client.ask(&Command::ProfileGet)));
    assert!(retry(&client.ask(&put(0, json!({})))));
    let too_large = client.ask(&put(0, settings_of(MAX_SETTINGS_BYTES + 1)));
    assert!(!retry(&too_large));
    assert!(!retry(&client.ask(&put(0, json!("a\0b")))));
    assert_eq!(client.sign_in(&key, "user-1"), Role::Listener, "again");
    setup.gateway.shutdown();
}

#[test]
fn a_silent_database_holds_up_neither_audio_nor_signing_in() {
    let key = SigningKey::ec("k");
    let (_listener, url) = silent_database();
    let setup = setup_with_store(&key, &url);
    let engine = setup.engine(&hello(false));
    let started = Instant::now();
    let (mut client, role) = setup.signed_in(&key, "user-1");
    assert_eq!(role, Role::Listener);
    let waited = started.elapsed();
    assert!(waited < ROLE_TIMEOUT + LONGEST_PAUSE, "{waited:?}");

    let _stream = Stream::start(engine);
    client.send_command(&Command::ProfileGet);
    // Needs no database, but is answered in its turn. So is the token.
    client.send_command(&put(0, settings_of(MAX_SETTINGS_BYTES + 1)));
    client.authenticate(key.token(&claims("user-1", 600)));
    let started = Instant::now();
    let answers = client.events_during_audio(3);
    let waited = started.elapsed();
    let longest = CALL_TIMEOUT + ROLE_TIMEOUT + LONGEST_PAUSE;
    assert!(waited < longest, "{waited:?}");
    assert!(retry(&answers[0]), "the store did not answer");
    assert!(!retry(&answers[1]), "the settings are too large");
    let listener = Event::SignedIn {
        role: Role::Listener,
    };
    assert_eq!(answers[2], listener);
    setup.gateway.shutdown();
}

#[test]
fn a_client_whose_role_is_being_read_is_not_pushed_out_by_unsigned_ones() {
    let key = SigningKey::ec("k");
    let (database, url) = silent_database();
    let setup = setup_with_store(&key, &url);
    let mut engine = setup.engine(&hello(false));
    let mut client = setup.client();
    client.next();
    client.authenticate(key.token(&claims("user-1", 600)));
    let _lookup = database.accept().unwrap();

    engine.send_event(&call_start(1, 100));
    let _flood = unsigned_clients(&setup, 2 * MAX_UNSIGNED_CLIENTS);
    let clients = lock(setup.gateway.state()).client_count();
    assert_eq!(clients, MAX_UNSIGNED_CLIENTS + 1);
    let role = Role::Listener;
    assert_eq!(client.event(), Event::SignedIn { role }, "before any call");
    assert_eq!(client.event(), listener_call_start(1, 100));
    setup.gateway.shutdown();
}

#[test]
fn a_client_that_asks_in_a_loop_is_refused_and_then_dropped_alone() {
    let key = SigningKey::ec("k");
    let (_listener, url) = silent_database();
    let setup = setup_with_store(&key, &url);
    let mut engine = setup.engine(&hello(false));
    let (mut looping, _) = setup.signed_in(&key, "user-1");
    let (mut other, _) = setup.signed_in(&key, "user-1");
    for _ in 0..100 {
        looping.send_command(&Command::ProfileGet);
    }
    assert!(looping.next().is_none(), "closed");
    engine.send_event(&call_start(1, 100));
    assert_eq!(other.event(), listener_call_start(1, 100));

    let mut signing_in = other;
    for _ in 0..100 {
        signing_in.authenticate(key.token(&claims("user-1", 600)));
    }
    while signing_in.next().is_some() {}
    setup.gateway.shutdown();
}

/// The test database, and a schema in it for one test. The container goes
/// at the end of the run, so nothing is cleaned up here.
struct Database {
    container: String,
    schema: String,
    url: String,
}

impl Database {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let variable = |name| {
            std::env::var(name)
                .unwrap_or_else(|_| panic!("{name} is not set: run tools/gateway_store_tests.py"))
        };
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let schema = format!("gateway_test_{}_{number}", process::id());
        let base = variable("TRUNKER_TEST_DATABASE_URL");
        let database = Self {
            container: variable("TRUNKER_TEST_DATABASE_CONTAINER"),
            url: format!("{base}&options=-csearch_path%3D{schema}"),
            schema,
        };
        database.sql(&format!("CREATE SCHEMA {}", database.schema));
        database
    }

    /// Run a statement as an operator would, with psql.
    fn sql(&self, statement: &str) -> String {
        let search_path = format!("SET search_path = {}", self.schema);
        let output = process::Command::new("docker")
            .args(["exec", &self.container, "psql", "-U", "postgres", "-qtA"])
            .args(["-v", "ON_ERROR_STOP=1", "-c", &search_path, "-c", statement])
            .output()
            .unwrap();
        assert!(output.status.success(), "{statement}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// Stop the server: connections are refused.
    fn stop(&self) -> Outage<'_> {
        self.docker("stop");
        Outage {
            database: self,
            end: "start",
        }
    }

    /// Freeze the server: connections stay up, and nothing answers.
    fn freeze(&self) -> Outage<'_> {
        self.docker("pause");
        Outage {
            database: self,
            end: "unpause",
        }
    }

    /// Run a docker command on this run's own container.
    fn docker(&self, command: &str) {
        let status = process::Command::new("docker")
            .args([command, &self.container])
            .stdout(process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "docker {command}");
    }

    fn is_ready(&self) -> bool {
        process::Command::new("docker")
            .args(["exec", &self.container])
            .args(["pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"])
            .stderr(process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }
}

/// An outage of the database, which ends when this is dropped, even by a
/// failed test.
struct Outage<'a> {
    database: &'a Database,
    end: &'static str,
}

impl Drop for Outage<'_> {
    fn drop(&mut self) {
        self.database.docker(self.end);
        let deadline = Instant::now() + CONTAINER_TIMEOUT;
        while !self.database.is_ready() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
        }
    }
}

#[test]
#[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
fn two_connections_of_a_user_share_a_profile_and_another_user_does_not() {
    let database = Database::new();
    let key = SigningKey::ec("k");
    let setup = setup_with_store(&key, &database.url);
    let _engine = setup.engine(&hello(false));
    let (mut phone, _) = setup.signed_in(&key, "user-1");
    let (mut desk, _) = setup.signed_in(&key, "user-1");
    let (mut stranger, _) = setup.signed_in(&key, "user-2");
    assert_eq!(phone.ask(&Command::ProfileGet), profile(0, Value::Null));

    let first = json!({"lists": ["Fire"], "volume": 0.5});
    let saved = phone.ask(&put(0, first.clone()));
    assert_eq!(saved, Event::ProfileSaved { version: 1 });
    assert_eq!(desk.event(), profile(1, first.clone()), "pushed");

    // The desk had an edit of its own, based on nothing stored.
    let stale = desk.ask(&put(0, json!("lost")));
    assert_eq!(stale, profile(1, first.clone()), "a conflict");
    let merged = json!({"lists": ["Fire", "Law"], "volume": 0.5});
    let saved = desk.ask(&put(1, merged.clone()));
    assert_eq!(saved, Event::ProfileSaved { version: 2 });
    assert_eq!(phone.event(), profile(2, merged.clone()), "pushed");
    assert_eq!(phone.ask(&Command::ProfileGet), profile(2, merged.clone()));

    assert!(stranger.hears_nothing());
    assert_eq!(stranger.ask(&Command::ProfileGet), profile(0, Value::Null));
    let saved = stranger.ask(&put(0, json!("theirs")));
    assert_eq!(saved, Event::ProfileSaved { version: 1 });
    assert!(phone.hears_nothing() && desk.hears_nothing());
    assert_eq!(phone.ask(&Command::ProfileGet), profile(2, merged));
    setup.gateway.shutdown();
}

#[test]
#[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
fn an_admin_names_users_and_edits_their_profiles() {
    let database = Database::new();
    let key = SigningKey::ec("k");
    let setup = setup_with_store(&key, &database.url);
    let _engine = setup.engine(&hello(false));
    let (mut phone, _) = setup.signed_in(&key, "user-1");
    let (mut admin, role) = setup.signed_in(&key, "admin-1");
    assert_eq!(role, Role::Admin);
    let users = |name: Option<&str>| Event::Users {
        users: vec![UserInfo {
            user: "user-1".into(),
            name: name.map(Into::into),
        }],
    };
    assert_eq!(admin.ask(&Command::UsersGet), users(None), "not the admin");
    let name = Command::UserName {
        user: "user-1".into(),
        name: " Kitchen ".into(),
    };
    assert_eq!(admin.ask(&name), users(Some("Kitchen")));

    phone.ask(&put(0, json!("theirs")));
    let read = admin.ask(&user_get("user-1"));
    assert_eq!(read, user_profile("user-1", 1, json!("theirs")));
    let saved = admin.ask(&user_put("user-1", 1, json!("the admin's")));
    let expected = Event::UserProfileSaved {
        user: "user-1".into(),
        version: 2,
    };
    assert_eq!(saved, expected);
    assert_eq!(phone.event(), profile(2, json!("the admin's")), "pushed");
    let stale = admin.ask(&user_put("user-1", 1, json!("stale")));
    assert_eq!(stale, user_profile("user-1", 2, json!("the admin's")));

    for command in [
        user_put("nobody", 0, json!({})),
        user_put("user-1", 2, json!("a\0b")),
    ] {
        assert!(matches!(admin.ask(&command), Event::UserFailed { .. }));
    }
    assert_eq!(admin.ask(&Command::ProfileGet), profile(0, Value::Null));
    assert!(phone.hears_nothing());
    setup.gateway.shutdown();
}

#[test]
#[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
fn only_an_admin_reaches_other_users() {
    let database = Database::new();
    let key = SigningKey::ec("k");
    let setup = setup_with_store(&key, &database.url);
    let _engine = setup.engine(&hello(false));
    let (mut victim, _) = setup.signed_in(&key, "user-1");
    victim.ask(&put(0, json!("private")));
    setup.signed_in(&key, "user-2");
    let commands = || {
        [
            Command::UsersGet,
            Command::UserName {
                user: "user-1".into(),
                name: "x".into(),
            },
            user_get("user-1"),
            user_get("user-2"),
            user_put("user-1", 1, json!("changed")),
        ]
    };
    let refused = Event::UserFailed {
        reason: "only an admin can do this".into(),
    };
    for role in ["listener", "operator"] {
        database.sql(&format!(
            "UPDATE users SET role = '{role}' WHERE subject = 'user-2'"
        ));
        let (mut client, _) = setup.signed_in(&key, "user-2");
        for command in commands() {
            assert_eq!(client.ask(&command), refused, "{role}");
        }
    }
    // One who loses the role loses this with their next token.
    database.sql("UPDATE users SET role = 'admin' WHERE subject = 'user-2'");
    let (mut client, role) = setup.signed_in(&key, "user-2");
    assert_eq!(role, Role::Admin);
    let read = client.ask(&user_get("user-1"));
    assert_eq!(read, user_profile("user-1", 1, json!("private")));
    database.sql("UPDATE users SET role = 'listener' WHERE subject = 'user-2'");
    assert_eq!(client.sign_in(&key, "user-2"), Role::Listener);
    assert_eq!(client.ask(&user_get("user-1")), refused);

    assert!(victim.hears_nothing());
    assert_eq!(
        victim.ask(&Command::ProfileGet),
        profile(1, json!("private"))
    );
    setup.gateway.shutdown();
}

#[test]
#[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
fn settings_that_cannot_be_stored_change_nothing() {
    let database = Database::new();
    let key = SigningKey::ec("k");
    let setup = setup_with_store(&key, &database.url);
    let _engine = setup.engine(&hello(false));
    let (mut client, _) = setup.signed_in(&key, "user-1");
    let (mut other, _) = setup.signed_in(&key, "user-1");
    let largest = settings_of(MAX_SETTINGS_BYTES);
    let saved = client.ask(&put(0, largest.clone()));
    assert_eq!(saved, Event::ProfileSaved { version: 1 });
    assert!(other.event() == profile(1, largest.clone()), "pushed");
    for settings in [settings_of(MAX_SETTINGS_BYTES + 1), json!("a\0b")] {
        assert!(!retry(&client.ask(&put(1, settings))));
    }
    assert!(client.ask(&Command::ProfileGet) == profile(1, largest));
    assert!(other.hears_nothing());
    setup.gateway.shutdown();
}

#[test]
#[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
fn a_save_sent_just_before_leaving_is_stored() {
    let database = Database::new();
    let key = SigningKey::ec("k");
    let setup = setup_with_store(&key, &database.url);
    let _engine = setup.engine(&hello(false));
    let (mut stays, _) = setup.signed_in(&key, "user-1");
    let (mut leaves, _) = setup.signed_in(&key, "user-1");
    leaves.send_command(&put(0, json!("an edit")));
    leaves.send_command(&Command::ProfileGet);
    leaves.send_command(&put(1, json!("last edit")));
    leaves.socket.close(None).unwrap();
    assert_eq!(stays.event(), profile(1, json!("an edit")));
    assert_eq!(stays.event(), profile(2, json!("last edit")));
    setup.gateway.shutdown();
}

/// A TCP proxy in front of the database, to break its connections without
/// the server noticing before it has finished what it was asked.
struct Proxy {
    url: String,
    connections: Arc<Mutex<Vec<TcpStream>>>,
}

impl Proxy {
    fn new(database: &Database) -> Self {
        let (credentials, rest) = database.url.split_once('@').unwrap();
        let (server, path) = rest.split_once('/').unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(Mutex::new(Vec::new()));
        let (accepted, server) = (Arc::clone(&connections), server.to_owned());
        thread::spawn(move || {
            for client in listener.incoming() {
                let client = client.unwrap();
                let server = TcpStream::connect(&server).unwrap();
                accepted.lock().unwrap().push(client.try_clone().unwrap());
                for (from, to) in [(&client, &server), (&server, &client)] {
                    let (mut from, mut to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                    thread::spawn(move || {
                        let _ = io::copy(&mut from, &mut to);
                        let _ = to.shutdown(Shutdown::Write);
                    });
                }
            }
        });
        Self {
            url: format!("{credentials}@localhost:{port}/{path}"),
            connections,
        }
    }

    /// Break the connections made so far; new ones work.
    fn cut(&self) {
        for connection in self.connections.lock().unwrap().drain(..) {
            connection.shutdown(Shutdown::Both).unwrap();
        }
    }
}

#[test]
#[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
fn a_save_whose_answer_was_lost_reaches_the_other_connections() {
    let database = Database::new();
    let proxy = Proxy::new(&database);
    let key = SigningKey::ec("k");
    let setup = setup_with_store(&key, &proxy.url);
    let _engine = setup.engine(&hello(false));
    let (mut saver, _) = setup.signed_in(&key, "user-1");
    let (mut other, _) = setup.signed_in(&key, "user-1");
    // Saves take a second, in which the connection breaks.
    database.sql(
        "CREATE FUNCTION wait() RETURNS trigger LANGUAGE plpgsql
         AS 'BEGIN PERFORM pg_sleep(1); RETURN NULL; END';
         CREATE TRIGGER wait AFTER INSERT ON profiles EXECUTE FUNCTION wait()",
    );
    saver.send_command(&put(0, json!("edit")));
    let deadline = Instant::now() + TIMEOUT;
    let sleeping = "SELECT count(*) FROM pg_stat_activity WHERE wait_event = 'PgSleep'";
    while database.sql(sleeping) != "1" {
        assert!(Instant::now() < deadline, "the save never started");
    }
    proxy.cut();
    assert!(retry(&saver.event()), "the answer was lost");

    // The first answers may come before the save is stored.
    while saver.ask(&Command::ProfileGet) != profile(1, json!("edit")) {
        assert!(Instant::now() < deadline, "the save was not stored");
        thread::sleep(QUIET);
    }
    assert_eq!(other.event(), profile(1, json!("edit")), "pushed");
    // Once is enough.
    assert_eq!(saver.ask(&Command::ProfileGet), profile(1, json!("edit")));
    assert!(other.hears_nothing());
    setup.gateway.shutdown();
}

#[test]
#[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
fn roles_come_from_the_store_except_for_configured_admins() {
    let database = Database::new();
    let key = SigningKey::ec("k");
    let setup = setup_with_store(&key, &database.url);
    let mut engine = setup.engine(&hello(true));
    let stored = |subject: &str| {
        database.sql(&format!(
            "SELECT role FROM users WHERE subject = '{subject}'"
        ))
    };
    let (mut user, role) = setup.signed_in(&key, "user-1");
    assert_eq!(role, Role::Listener);
    assert_eq!(stored("user-1"), "listener", "recorded");
    let (_admin, role) = setup.signed_in(&key, "admin-1");
    assert_eq!(role, Role::Admin);
    // So that taking the option away takes the role away.
    assert_eq!(stored("admin-1"), "listener");

    // The unit ID (#258) follows the role, on the open connection too.
    engine.send_event(&call_start(1, 100));
    assert_eq!(user.event(), listener_call_start(1, 100));
    engine.send_event(&call_end(1));
    assert_eq!(user.event(), call_end(1));
    for (name, role) in [("operator", Role::Operator), ("admin", Role::Admin)] {
        database.sql(&format!(
            "UPDATE users SET role = '{name}' WHERE subject = 'user-1'"
        ));
        assert_eq!(user.sign_in(&key, "user-1"), role, "with a fresh token");
        engine.send_event(&call_start(2, 100));
        assert_eq!(user.event(), call_start(2, 100));
        engine.send_event(&call_end(2));
        assert_eq!(user.event(), call_end(2));
        assert_eq!(setup.signed_in(&key, "user-1").1, role);
    }
    let investigate = Command::Investigate { call_id: CallId(5) };
    user.send_command(&investigate);
    assert_eq!(engine.command(), investigate, "a stored admin may");

    let outage = database.stop();
    assert_eq!(setup.signed_in(&key, "user-1").1, Role::Listener);
    assert_eq!(setup.signed_in(&key, "admin-1").1, Role::Admin);
    drop(outage);
    assert_eq!(setup.signed_in(&key, "user-1").1, Role::Admin);

    database.sql("UPDATE users SET role = 'listener' WHERE subject = 'user-1'");
    let (mut demoted, role) = setup.signed_in(&key, "user-1");
    assert_eq!(role, Role::Listener);
    engine.send_event(&call_start(3, 100));
    assert_eq!(demoted.event(), listener_call_start(3, 100));
    setup.gateway.shutdown();
}

#[test]
#[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
fn a_database_that_stops_and_returns_never_stops_the_audio() {
    let database = Database::new();
    let key = SigningKey::ec("k");
    let setup = setup_with_store(&key, &database.url);
    let _stream = Stream::start(setup.engine(&hello(false)));
    let (mut client, _) = setup.signed_in(&key, "user-1");
    client.send_command(&put(0, json!("before")));
    let saved = client.events_during_audio(1);
    assert_eq!(saved, [Event::ProfileSaved { version: 1 }]);

    for outage in [Database::stop, Database::freeze] {
        let outage = outage(&database);
        client.send_command(&put(1, json!("during")));
        client.send_command(&Command::ProfileGet);
        assert!(client.events_during_audio(2).iter().all(retry));
        drop(outage);
        client.send_command(&Command::ProfileGet);
        assert_eq!(client.events_during_audio(1), [profile(1, json!("before"))]);
    }
    setup.gateway.shutdown();
}

#[test]
#[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
fn a_gateway_and_a_user_who_come_before_the_database_get_a_profile_later() {
    let database = Database::new();
    let outage = database.stop();
    let key = SigningKey::ec("k");
    let setup = setup_with_store(&key, &database.url);
    let _engine = setup.engine(&hello(false));
    let (mut client, role) = setup.signed_in(&key, "user-1");
    assert_eq!(role, Role::Listener);
    assert!(retry(&client.ask(&Command::ProfileGet)));
    drop(outage);
    let saved = client.ask(&put(0, json!("first")));
    assert_eq!(saved, Event::ProfileSaved { version: 1 });
    assert_eq!(database.sql("SELECT role FROM users"), "listener");
    setup.gateway.shutdown();
}
