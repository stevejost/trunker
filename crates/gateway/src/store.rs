//! Users' roles and profiles in PostgreSQL (#260).
//!
//! A user is the sign-in provider's subject and a role; a profile is the
//! user's settings with a version. Nothing else personal is stored.
//! Backups are `pg_dump`'s job.
//!
//! **One connection, on its own thread.** Profile calls are rare and take
//! milliseconds, so a pool would only add parts. The `postgres` client
//! cannot bound its own wait on a server that accepts a connection and
//! then goes silent, so a thread owns it and callers wait for the answer
//! with a deadline ([`CALL_TIMEOUT`]); behind a mutex they would hang with
//! it, one after another.
//!
//! **Database restarts.** The connection is checked before each call and
//! replaced if it is dead, so nothing is ever retried: a call that breaks
//! halfway fails with [`StoreError::Interrupted`], as a write may or may
//! not have been applied. The caller reads the profile to find out.
//!
//! **TLS** follows the URL's `sslmode`: `disable`, `prefer` (the default;
//! falls back to plain text if the server has no TLS) or `require`.
//! Whenever TLS is used the certificate and host name are verified against
//! the system's trust store (or `SSL_CERT_FILE`), so `require` is as strict
//! as libpq's `verify-full`.
//!
//! **Nothing private in logs.** Errors carry no URL, subject or settings,
//! and of a server error only its SQLSTATE, because the server's text can
//! quote values. Query parameters go in [`Redacted`].

use std::error::Error as _;
use std::fmt;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use crossbeam_channel::{Receiver, RecvTimeoutError, SendTimeoutError, Sender, bounded};
use postgres::config::SslMode;
use postgres::error::{Severity, SqlState};
use postgres::types::{IsNull, ToSql, Type, to_sql_checked};
use postgres::{Client, Config};
use serde_json::Value;
use tokio_postgres_rustls::MakeRustlsConnect;
use trunker_wire::{MAX_FRAME_LENGTH, Profile, Role};

/// Room kept in a wire frame for what surrounds the settings: the frame
/// kind and the message's own fields.
const FRAME_RESERVE_BYTES: usize = 4 * 1024;

/// Largest settings accepted, in bytes of compact JSON, so that a profile
/// always fits one wire frame.
pub const MAX_SETTINGS_BYTES: usize = MAX_FRAME_LENGTH as usize - FRAME_RESERVE_BYTES;

/// Longest a caller waits for any call, connecting included. It is under
/// the 10 s a client has to sign in.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(8);

/// Longest wait for a TCP connection to one of the database's addresses.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Longest wait for the check that the connection still works.
const CHECK_TIMEOUT: Duration = Duration::from_secs(1);

/// Longest the server may work on one statement, waiting for locks
/// included.
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(3);

/// When the operating system gives up on a peer that has vanished:
/// unacknowledged data waits this long, and a connection idle this long is
/// probed.
const DEAD_PEER_TIMEOUT: Duration = Duration::from_secs(10);

/// Calls waiting for the connection before more have to wait to queue.
const QUEUED_CALLS: usize = 64;

/// The schema's migrations, oldest first; a schema's version is how many
/// have been applied. Append only: never edit one that has been released.
const MIGRATIONS: &[&str] = &[include_str!("../migrations/0001_users_and_profiles.sql")];

/// Advisory lock that makes gateways starting together migrate in turn.
/// An arbitrary number, the same in every version.
const MIGRATION_LOCK: i64 = 0x7472_756e_6b65_7200;

/// Why a store call failed. Safe to log: it never holds the URL, the
/// password, a subject or settings.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The connection URL cannot be parsed. The parser's own message can
    /// quote parts of the URL, so it is not repeated.
    #[error(
        "invalid database URL: expected postgres://USER:PASSWORD@HOST:PORT/DATABASE, special \
         characters percent-encoded, with sslmode (if given) disable, prefer or require"
    )]
    InvalidUrl,
    /// TLS or the store's thread could not be set up.
    #[error("cannot set up the profile store: {0}")]
    Setup(String),
    /// No connection to the database; nothing was sent.
    #[error("cannot connect to the database: {0}")]
    Unavailable(String),
    /// The connection broke during the call. A write may or may not have
    /// been applied.
    #[error("lost the database connection during the call: {0}")]
    Interrupted(String),
    /// No answer in time. A write may or may not have been applied.
    #[error("no answer from the database within {} s", CALL_TIMEOUT.as_secs())]
    Timeout,
    /// The server refused a statement, which had no effect.
    #[error("the database refused a statement: SQLSTATE {0}")]
    Refused(String),
    /// The database's schema was made by a newer gateway.
    #[error(
        "the database schema is version {found}, but this gateway knows only up to {supported}"
    )]
    NewerSchema {
        /// Version in the database.
        found: i32,
        /// Newest version this build has.
        supported: i32,
    },
    /// The database holds, or the client library returned, something this
    /// module never writes.
    #[error("unexpected data from the database: {0}")]
    UnexpectedData(String),
    /// Settings too large to save.
    #[error("the settings are {length} bytes of JSON, over the limit of {maximum}")]
    SettingsTooLarge {
        /// Size of the refused settings, in bytes of compact JSON.
        length: usize,
        /// [`MAX_SETTINGS_BYTES`].
        maximum: usize,
    },
    /// PostgreSQL's `jsonb` cannot store the NUL character.
    #[error("the settings contain a NUL character (\\u0000), which cannot be stored")]
    NulCharacter,
    /// A profile needs its user first: see [`Store::set_role`].
    #[error("cannot save a profile for a user without a role")]
    UnknownUser,
    /// [`Role::Unknown`] is for reading newer messages, not for storing.
    #[error("cannot store an unknown role")]
    UnknownRole,
}

impl From<postgres::Error> for StoreError {
    /// A failed statement. An `ERROR` leaves the connection usable and the
    /// statement without effect; anything else means the connection is
    /// gone.
    fn from(error: postgres::Error) -> Self {
        match error.as_db_error() {
            Some(server) if server.parsed_severity() == Some(Severity::Error) => {
                Self::Refused(server.code().code().to_owned())
            }
            _ => Self::Interrupted(describe(&error)),
        }
    }
}

/// An error's text without anything the server wrote except its SQLSTATE.
fn describe(error: &postgres::Error) -> String {
    match (error.as_db_error(), error.source()) {
        (Some(server), _) => format!("SQLSTATE {}", server.code().code()),
        (None, Some(source)) => format!("{error}: {source}"),
        (None, None) => error.to_string(),
    }
}

/// What came of [`Store::put_profile`].
#[derive(Clone, PartialEq, Eq)]
pub enum PutOutcome {
    /// Saved, as this new version.
    Saved(u64),
    /// Not saved, because the stored version is not the one the change was
    /// based on. Holds what is stored, for the client to merge.
    Conflict(Profile),
}

impl fmt::Debug for PutOutcome {
    /// Without the settings, so that it can be logged.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Saved(version) => write!(formatter, "Saved({version})"),
            Self::Conflict(stored) => write!(formatter, "Conflict(version {})", stored.version),
        }
    }
}

/// A query parameter whose `Debug` hides the value: the client library
/// logs parameters with `Debug` at debug level.
struct Redacted<T>(T);

impl<T> fmt::Debug for Redacted<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

impl<T: ToSql> ToSql for Redacted<T> {
    fn to_sql(
        &self,
        kind: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        self.0.to_sql(kind, out)
    }

    fn accepts(kind: &Type) -> bool {
        T::accepts(kind)
    }

    to_sql_checked!();
}

/// Work for the thread that owns the connection.
type Job = Box<dyn FnOnce(&mut Database) + Send>;

/// The profile store. Shared by reference between the gateway's threads;
/// dropping it ends its thread and closes the connection.
pub struct Store {
    jobs: Sender<Job>,
}

impl Store {
    /// Connect to the database at `url` and bring its schema up to date.
    pub fn open(url: &str) -> Result<Self, StoreError> {
        let mut database = Database::new(url)?;
        let (jobs, queue): (Sender<Job>, Receiver<Job>) = bounded(QUEUED_CALLS);
        thread::Builder::new()
            .name("profile-store".into())
            .spawn(move || queue.iter().for_each(|job| job(&mut database)))
            .map_err(|error| StoreError::Setup(error.to_string()))?;
        let store = Self { jobs };
        store.call(migrate)?;
        Ok(store)
    }

    /// The user's profile; version 0 with null settings if none is saved.
    pub fn profile(&self, subject: &str) -> Result<Profile, StoreError> {
        let subject = subject.to_owned();
        self.call(move |client| read_profile(client, &subject))
    }

    /// Save `settings` if the stored version is still `base_version` (0 if
    /// there was no profile). The user must have a role: saving does not
    /// create a user, as that would grant one.
    pub fn put_profile(
        &self,
        subject: &str,
        base_version: u64,
        settings: Value,
    ) -> Result<PutOutcome, StoreError> {
        check_settings(&settings)?;
        let subject = subject.to_owned();
        self.call(move |client| write_profile(client, &subject, base_version, &settings))
    }

    /// The user's role, or `None` for a user the store does not know.
    pub fn role(&self, subject: &str) -> Result<Option<Role>, StoreError> {
        let subject = subject.to_owned();
        self.call(move |client| {
            let row = client.query_opt(
                "SELECT role FROM users WHERE subject = $1",
                &[&Redacted(&subject)],
            )?;
            row.map(|row| role_from_name(column(&row, 0)?)).transpose()
        })
    }

    /// Give the user `role`, adding the user if the store does not know
    /// them.
    pub fn set_role(&self, subject: &str, role: Role) -> Result<(), StoreError> {
        let name = role_name(role)?;
        let subject = subject.to_owned();
        self.call(move |client| {
            client.execute(
                "INSERT INTO users (subject, role) VALUES ($1, $2)
                 ON CONFLICT (subject) DO UPDATE SET role = EXCLUDED.role",
                &[&Redacted(&subject), &name],
            )?;
            Ok(())
        })
    }

    /// Run `work` on the connection's thread and wait for its result, for
    /// at most [`CALL_TIMEOUT`].
    fn call<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Client) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let deadline = Instant::now() + CALL_TIMEOUT;
        let (reply, answer) = bounded(1);
        let job: Job = Box::new(move |database| {
            // Nobody waits for a job that is this late: do not start it.
            if Instant::now() < deadline {
                // The caller may still give up during the work.
                let _ = reply.send(database.client().and_then(work));
            }
        });
        let stopped = || StoreError::Setup("the store's thread has stopped".into());
        self.jobs
            .send_deadline(job, deadline)
            .map_err(|error| match error {
                SendTimeoutError::Timeout(_) => StoreError::Timeout,
                SendTimeoutError::Disconnected(_) => stopped(),
            })?;
        match answer.recv_deadline(deadline) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(StoreError::Timeout),
            // The job was dropped unanswered: too late, or a panic.
            Err(RecvTimeoutError::Disconnected) if Instant::now() >= deadline => {
                Err(StoreError::Timeout)
            }
            Err(RecvTimeoutError::Disconnected) => Err(stopped()),
        }
    }
}

/// How to reach the database, and the connection while there is one.
struct Database {
    config: Config,
    tls: MakeRustlsConnect,
    client: Option<Client>,
}

impl Database {
    fn new(url: &str) -> Result<Self, StoreError> {
        let mut config: Config = url.parse().map_err(|_| StoreError::InvalidUrl)?;
        config
            .connect_timeout(CONNECT_TIMEOUT)
            .tcp_user_timeout(DEAD_PEER_TIMEOUT)
            .keepalives_idle(DEAD_PEER_TIMEOUT)
            // The library logs notices, which the server words.
            .notice_callback(|_| {});
        let tls = tls_connector(config.get_ssl_mode())?;
        Ok(Self {
            config,
            tls,
            client: None,
        })
    }

    /// A connection that worked a moment ago, a new one if need be.
    fn client(&mut self) -> Result<&mut Client, StoreError> {
        let usable = self
            .client
            .take()
            .and_then(|mut client| client.is_valid(CHECK_TIMEOUT).is_ok().then_some(client));
        let client = match usable {
            Some(client) => client,
            None => self.connect()?,
        };
        Ok(self.client.insert(client))
    }

    fn connect(&self) -> Result<Client, StoreError> {
        let unavailable = |error| StoreError::Unavailable(describe(&error));
        let mut client = self.config.connect(self.tls.clone()).map_err(unavailable)?;
        client
            .batch_execute(&format!(
                "SET statement_timeout = {}",
                STATEMENT_TIMEOUT.as_millis()
            ))
            .map_err(unavailable)?;
        Ok(client)
    }
}

/// rustls with the system's trusted certificates, which are read only if
/// `mode` can use them.
fn tls_connector(mode: SslMode) -> Result<MakeRustlsConnect, StoreError> {
    let mut roots = rustls::RootCertStore::empty();
    if mode != SslMode::Disable {
        let found = rustls_native_certs::load_native_certs();
        for error in &found.errors {
            tracing::warn!(%error, "cannot read some trusted certificates");
        }
        roots.add_parsable_certificates(found.certs);
    }
    // The provider is named because rustls panics when it has to guess
    // between two that other crates enabled.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| StoreError::Setup(error.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(MakeRustlsConnect::new(config))
}

/// Apply the migrations the database does not have yet, all or none.
fn migrate(client: &mut Client) -> Result<(), StoreError> {
    let mut transaction = client.transaction()?;
    // Held until the transaction ends.
    transaction.execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK])?;
    transaction.batch_execute(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version integer PRIMARY KEY,
             applied_at timestamptz NOT NULL DEFAULT now()
         )",
    )?;
    let row = transaction.query_one(
        "SELECT coalesce(max(version), 0) FROM schema_migrations",
        &[],
    )?;
    let found: i32 = column(&row, 0)?;
    let mut supported = 0;
    for (version, migration) in (1..).zip(MIGRATIONS) {
        supported = version;
        if version > found {
            transaction.batch_execute(migration)?;
            transaction.execute(
                "INSERT INTO schema_migrations (version) VALUES ($1)",
                &[&version],
            )?;
        }
    }
    if found > supported {
        return Err(StoreError::NewerSchema { found, supported });
    }
    Ok(transaction.commit()?)
}

fn read_profile(client: &mut Client, subject: &str) -> Result<Profile, StoreError> {
    let row = client.query_opt(
        "SELECT version, settings FROM profiles WHERE subject = $1",
        &[&Redacted(subject)],
    )?;
    match row {
        Some(row) => Ok(Profile {
            version: version_column(&row, 0)?,
            settings: column(&row, 1)?,
        }),
        None => Ok(Profile {
            version: 0,
            settings: Value::Null,
        }),
    }
}

/// The compare-and-swap: one statement, so the database decides between
/// two writers, the first insert included.
fn write_profile(
    client: &mut Client,
    subject: &str,
    base_version: u64,
    settings: &Value,
) -> Result<PutOutcome, StoreError> {
    let subject_value = Redacted(subject);
    let settings = Redacted(settings);
    let saved = if base_version == 0 {
        client.query_opt(
            "INSERT INTO profiles (subject, version, settings) VALUES ($1, 1, $2)
             ON CONFLICT (subject) DO NOTHING
             RETURNING version",
            &[&subject_value, &settings],
        )
    } else {
        // A version beyond bigint was never stored, and neither was -1.
        let base_version = i64::try_from(base_version).unwrap_or(-1);
        client.query_opt(
            "UPDATE profiles SET version = version + 1, settings = $2
             WHERE subject = $1 AND version = $3
             RETURNING version",
            &[&subject_value, &settings, &base_version],
        )
    };
    let saved = saved.map_err(|error| match error.code() {
        Some(code) if *code == SqlState::FOREIGN_KEY_VIOLATION => StoreError::UnknownUser,
        _ => error.into(),
    })?;
    match saved {
        Some(row) => Ok(PutOutcome::Saved(version_column(&row, 0)?)),
        None => read_profile(client, subject).map(PutOutcome::Conflict),
    }
}

/// Refuse settings that would not fit a frame, or that `jsonb` refuses.
fn check_settings(settings: &Value) -> Result<(), StoreError> {
    let length = settings.to_string().len();
    if length > MAX_SETTINGS_BYTES {
        return Err(StoreError::SettingsTooLarge {
            length,
            maximum: MAX_SETTINGS_BYTES,
        });
    }
    if contains_nul(settings) {
        return Err(StoreError::NulCharacter);
    }
    Ok(())
}

/// Whether any string or key in `value` has a NUL character.
fn contains_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\0'),
        Value::Array(items) => items.iter().any(contains_nul),
        Value::Object(fields) => fields
            .iter()
            .any(|(key, value)| key.contains('\0') || contains_nul(value)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn role_name(role: Role) -> Result<&'static str, StoreError> {
    match role {
        Role::Listener => Ok("listener"),
        Role::Operator => Ok("operator"),
        Role::Admin => Ok("admin"),
        Role::Unknown => Err(StoreError::UnknownRole),
    }
}

fn role_from_name(name: &str) -> Result<Role, StoreError> {
    match name {
        "listener" => Ok(Role::Listener),
        "operator" => Ok(Role::Operator),
        "admin" => Ok(Role::Admin),
        _ => Err(StoreError::UnexpectedData(format!("role {name:?}"))),
    }
}

/// A column's value, without the panic of `Row::get`.
fn column<'a, T: postgres::types::FromSql<'a>>(
    row: &'a postgres::Row,
    index: usize,
) -> Result<T, StoreError> {
    row.try_get(index)
        .map_err(|error| StoreError::UnexpectedData(error.to_string()))
}

fn version_column(row: &postgres::Row, index: usize) -> Result<u64, StoreError> {
    let version: i64 = column(row, index)?;
    u64::try_from(version)
        .map_err(|_| StoreError::UnexpectedData(format!("profile version {version}")))
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicU32, Ordering};

    use serde_json::json;
    use trunker_wire::Event;

    use super::*;

    const USER: &str = "user_test_1";
    const OTHER_USER: &str = "user_test_2";

    /// A schema of its own in the test database, dropped with this value.
    struct TestSchema {
        name: String,
        url: String,
        admin: Client,
    }

    impl TestSchema {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let base = std::env::var("TRUNKER_TEST_DATABASE_URL")
                .expect("TRUNKER_TEST_DATABASE_URL is set: see tools/gateway_store_tests.py");
            let name = format!(
                "store_test_{}_{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let mut admin = Database::new(&base).unwrap().connect().unwrap();
            admin
                .batch_execute(&format!("CREATE SCHEMA {name}"))
                .unwrap();
            let separator = if base.contains('?') { '&' } else { '?' };
            let url =
                format!("{base}{separator}application_name={name}&options=-csearch_path%3D{name}");
            admin
                .batch_execute(&format!("SET search_path = {name}"))
                .unwrap();
            Self { name, url, admin }
        }

        fn store(&self) -> Store {
            Store::open(&self.url).unwrap()
        }

        /// Drop the store's connections from the server's side.
        fn terminate_connections(&mut self) {
            let ended = self
                .admin
                .execute(
                    "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity
                     WHERE application_name = $1",
                    &[&self.name],
                )
                .unwrap();
            assert!(ended > 0, "no connection to terminate");
        }

        /// Wait until a statement of the store waits for a lock.
        fn wait_for_blocked_statement(&mut self) {
            for _ in 0..200 {
                let row = self
                    .admin
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE application_name = $1 AND wait_event_type = 'Lock'",
                        &[&self.name],
                    )
                    .unwrap();
                if row.get::<_, i64>(0) > 0 {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("no statement blocked within 2 s");
        }
    }

    impl Drop for TestSchema {
        fn drop(&mut self) {
            let _ = self
                .admin
                .batch_execute(&format!("ROLLBACK; DROP SCHEMA {} CASCADE", self.name));
        }
    }

    /// Settings of exactly `length` bytes of compact JSON.
    fn settings_of(length: usize) -> Value {
        Value::String("x".repeat(length - 2))
    }

    fn assert_hides(error: &StoreError, secret: &str) {
        for text in [format!("{error}"), format!("{error:?}")] {
            assert!(!text.contains(secret), "leaked in: {text}");
        }
    }

    #[test]
    fn the_largest_settings_fit_a_frame() {
        let settings = settings_of(MAX_SETTINGS_BYTES);
        assert!(check_settings(&settings).is_ok());
        let event = Event::Profile(Profile {
            version: u64::MAX,
            settings,
        });
        assert!(crate::event_frame(&event).is_some());
    }

    #[test]
    fn oversized_settings_are_refused_with_the_sizes() {
        let error = check_settings(&settings_of(MAX_SETTINGS_BYTES + 1)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the settings are 61441 bytes of JSON, over the limit of 61440"
        );
    }

    #[test]
    fn nul_is_found_in_strings_and_keys_only() {
        for settings in [json!("a\0b"), json!({"a": [1, "\0"]}), json!({"a\0": 1})] {
            assert!(matches!(
                check_settings(&settings),
                Err(StoreError::NulCharacter)
            ));
        }
        // An escaped backslash, not a NUL.
        assert!(check_settings(&json!("\\u0000")).is_ok());
    }

    #[test]
    fn unknown_role_has_no_stored_name() {
        assert!(matches!(
            role_name(Role::Unknown),
            Err(StoreError::UnknownRole)
        ));
    }

    #[test]
    fn debug_output_hides_parameters_and_settings() {
        assert_eq!(format!("{:?}", Redacted(USER)), "<redacted>");
        let conflict = PutOutcome::Conflict(Profile {
            version: 3,
            settings: json!("private"),
        });
        assert_eq!(format!("{conflict:?}"), "Conflict(version 3)");
    }

    #[test]
    fn a_bad_url_is_refused_without_repeating_it() {
        for url in [
            "postgres://gateway:hunter2@localhost:notaport/db",
            // An unescaped @ in the password: the rest reads as the host.
            "postgres://gateway:p@hunter2:x@localhost/db",
            "postgres://gateway:hunter2@localhost/db?hunter2=1",
            "postgres://gateway:hunter2@localhost/db?sslmode=hunter2",
            "hunter2",
        ] {
            let error = Store::open(url).err().unwrap();
            assert!(matches!(error, StoreError::InvalidUrl), "{error}");
            assert_hides(&error, "hunter2");
        }
    }

    #[test]
    fn an_unreachable_database_is_an_error_without_the_password() {
        // Bound, then closed: nothing listens there.
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let error = Store::open(&format!("postgres://gateway:hunter2@{address}/db"))
            .err()
            .unwrap();
        assert!(matches!(error, StoreError::Unavailable(_)), "{error}");
        assert_hides(&error, "hunter2");
    }

    #[test]
    fn a_silent_server_holds_a_caller_only_until_the_timeout() {
        // The kernel accepts the connection; nobody ever answers on it.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let started = Instant::now();
        let error = Store::open(&format!("postgres://gateway:hunter2@{address}/db"))
            .err()
            .unwrap();
        assert!(matches!(error, StoreError::Timeout), "{error}");
        assert!(started.elapsed() < CALL_TIMEOUT + Duration::from_secs(2));
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn a_profile_survives_reopening_the_store() {
        let schema = TestSchema::new();
        let settings = json!({"lists": [{"name": "Fire", "talkgroups": [4101]}], "skip_s": 2.5});
        {
            let store = schema.store();
            store.set_role(USER, Role::Listener).unwrap();
            let none = store.profile(USER).unwrap();
            assert_eq!((none.version, none.settings), (0, Value::Null));
            let saved = store.put_profile(USER, 0, settings.clone()).unwrap();
            assert_eq!(saved, PutOutcome::Saved(1));
        }
        let store = schema.store();
        let stored = store.profile(USER).unwrap();
        assert_eq!((stored.version, &stored.settings), (1, &settings));
        assert_eq!(
            store.put_profile(USER, 1, Value::Null).unwrap(),
            PutOutcome::Saved(2)
        );
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn a_stale_base_version_is_a_conflict_with_the_stored_profile() {
        let schema = TestSchema::new();
        let store = schema.store();
        store.set_role(USER, Role::Listener).unwrap();
        let put = |base, settings| store.put_profile(USER, base, settings).unwrap();
        let nothing_stored = PutOutcome::Conflict(Profile {
            version: 0,
            settings: Value::Null,
        });
        assert!(put(4, json!("early")) == nothing_stored);
        assert_eq!(put(0, json!("first")), PutOutcome::Saved(1));
        assert_eq!(put(1, json!("second")), PutOutcome::Saved(2));
        for stale in [0, 1, 3, u64::MAX] {
            let expected = PutOutcome::Conflict(Profile {
                version: 2,
                settings: json!("second"),
            });
            assert!(put(stale, json!("lost")) == expected, "base {stale}");
        }
    }

    /// Two gateways' stores put on `base_version` at once, many times.
    fn race(base_version: u64) {
        let schema = TestSchema::new();
        let stores = [schema.store(), schema.store()];
        for round in 0..20 {
            let subject = format!("user_test_race_{round}");
            stores[0].set_role(&subject, Role::Listener).unwrap();
            for base in 0..base_version {
                stores[0].put_profile(&subject, base, json!("old")).unwrap();
            }
            let barrier = Barrier::new(2);
            let outcomes = thread::scope(|scope| {
                [0, 1]
                    .map(|writer: usize| {
                        let (store, subject, barrier) = (&stores[writer], &subject, &barrier);
                        scope.spawn(move || {
                            barrier.wait();
                            store
                                .put_profile(subject, base_version, json!(writer))
                                .unwrap()
                        })
                    })
                    .map(|thread| thread.join().unwrap())
            });
            let saved = PutOutcome::Saved(base_version + 1);
            let winner = outcomes.iter().position(|outcome| *outcome == saved);
            let winner = winner.expect("one writer wins");
            let expected = PutOutcome::Conflict(Profile {
                version: base_version + 1,
                settings: json!(winner),
            });
            assert!(outcomes[1 - winner] == expected, "{outcomes:?}");
        }
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn one_of_two_racing_updates_wins() {
        race(1);
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn one_of_two_racing_first_inserts_wins() {
        race(0);
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn unstorable_settings_change_nothing() {
        let schema = TestSchema::new();
        let store = schema.store();
        store.set_role(USER, Role::Listener).unwrap();
        assert!(matches!(
            store.put_profile(USER, 0, settings_of(MAX_SETTINGS_BYTES + 1)),
            Err(StoreError::SettingsTooLarge { .. })
        ));
        assert!(matches!(
            store.put_profile(USER, 0, json!({"name": "a\0b"})),
            Err(StoreError::NulCharacter)
        ));
        assert_eq!(store.profile(USER).unwrap().version, 0);
        let largest = settings_of(MAX_SETTINGS_BYTES);
        store.put_profile(USER, 0, largest.clone()).unwrap();
        assert!(store.profile(USER).unwrap().settings == largest);
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn roles_are_stored_and_checked_by_the_database() {
        let mut schema = TestSchema::new();
        let store = schema.store();
        assert_eq!(store.role(USER).unwrap(), None);
        for role in [Role::Listener, Role::Operator, Role::Admin] {
            store.set_role(USER, role).unwrap();
            assert_eq!(store.role(USER).unwrap(), Some(role));
        }
        assert!(matches!(
            store.set_role(USER, Role::Unknown),
            Err(StoreError::UnknownRole)
        ));
        assert_eq!(store.role(USER).unwrap(), Some(Role::Admin));
        let error = schema
            .admin
            .execute("UPDATE users SET role = 'unknown'", &[])
            .unwrap_err();
        assert_eq!(error.code(), Some(&SqlState::CHECK_VIOLATION));
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn a_profile_needs_a_known_user() {
        let schema = TestSchema::new();
        let store = schema.store();
        assert!(matches!(
            store.put_profile(USER, 0, json!(1)),
            Err(StoreError::UnknownUser)
        ));
        assert_eq!(store.role(USER).unwrap(), None);
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn users_never_see_each_others_data() {
        let schema = TestSchema::new();
        let store = schema.store();
        store.set_role(USER, Role::Admin).unwrap();
        store.set_role(OTHER_USER, Role::Listener).unwrap();
        store.put_profile(USER, 0, json!("mine")).unwrap();
        assert_eq!(store.profile(OTHER_USER).unwrap().version, 0);
        assert_eq!(store.role(OTHER_USER).unwrap(), Some(Role::Listener));

        // A conflict shows a user their own profile, not the other's.
        let conflict = store.put_profile(OTHER_USER, 1, json!("theirs")).unwrap();
        assert_eq!(format!("{conflict:?}"), "Conflict(version 0)");
        store.put_profile(OTHER_USER, 0, json!("theirs")).unwrap();
        assert_eq!(store.profile(USER).unwrap().settings, json!("mine"));
        assert_eq!(store.profile(OTHER_USER).unwrap().settings, json!("theirs"));

        // A subject is a value, never SQL.
        let hostile = "x' OR '1'='1";
        assert_eq!(store.profile(hostile).unwrap().version, 0);
        assert_eq!(store.role(hostile).unwrap(), None);
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn a_newer_schema_is_refused() {
        let mut schema = TestSchema::new();
        drop(schema.store());
        schema
            .admin
            .execute("INSERT INTO schema_migrations (version) VALUES (999)", &[])
            .unwrap();
        let error = Store::open(&schema.url).err().unwrap();
        assert_eq!(
            error.to_string(),
            "the database schema is version 999, but this gateway knows only up to 1"
        );
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn gateways_starting_together_migrate_once() {
        let mut schema = TestSchema::new();
        let (barrier, url) = (Barrier::new(4), &schema.url);
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    barrier.wait();
                    Store::open(url).unwrap()
                });
            }
        });
        let row = schema
            .admin
            .query_one("SELECT count(*) FROM schema_migrations", &[])
            .unwrap();
        assert_eq!(row.get::<_, i64>(0), MIGRATIONS.len() as i64);
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn the_next_call_reconnects_after_the_server_drops_the_connection() {
        let mut schema = TestSchema::new();
        let store = schema.store();
        store.set_role(USER, Role::Operator).unwrap();
        schema.terminate_connections();
        assert_eq!(
            store.put_profile(USER, 0, json!("saved")).unwrap(),
            PutOutcome::Saved(1)
        );
        schema.terminate_connections();
        assert_eq!(store.profile(USER).unwrap().version, 1);
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn a_write_cut_off_by_the_server_is_not_retried() {
        let mut schema = TestSchema::new();
        let store = schema.store();
        store.set_role(USER, Role::Listener).unwrap();
        store.put_profile(USER, 0, json!("before")).unwrap();
        schema
            .admin
            .batch_execute("BEGIN; LOCK TABLE profiles")
            .unwrap();
        let result = thread::scope(|scope| {
            let put = scope.spawn(|| store.put_profile(USER, 1, json!("after")));
            schema.wait_for_blocked_statement();
            schema.terminate_connections();
            put.join().unwrap()
        });
        assert!(
            matches!(result, Err(StoreError::Interrupted(_))),
            "{result:?}"
        );
        schema.admin.batch_execute("ROLLBACK").unwrap();
        let stored = store.profile(USER).unwrap();
        assert_eq!((stored.version, stored.settings), (1, json!("before")));
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn a_blocked_statement_times_out_and_the_store_goes_on() {
        let mut schema = TestSchema::new();
        let store = schema.store();
        store.set_role(USER, Role::Listener).unwrap();
        schema
            .admin
            .batch_execute("BEGIN; LOCK TABLE profiles")
            .unwrap();
        let error = store.put_profile(USER, 0, json!(1)).unwrap_err();
        let query_canceled = SqlState::QUERY_CANCELED.code();
        assert!(
            matches!(&error, StoreError::Refused(code) if code == query_canceled),
            "{error}"
        );
        schema.admin.batch_execute("ROLLBACK").unwrap();
        assert_eq!(store.profile(USER).unwrap().version, 0);
    }

    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn a_refused_password_is_not_in_the_error() {
        let schema = TestSchema::new();
        let password = "hunter2";
        let (credentials, address) = schema.url.split_once('@').unwrap();
        let (user, _) = credentials.rsplit_once(':').unwrap();
        let error = Store::open(&format!("{user}:{password}@{address}"))
            .err()
            .unwrap();
        let invalid_password = SqlState::INVALID_PASSWORD.code();
        assert!(error.to_string().contains(invalid_password), "{error}");
        assert_hides(&error, password);
    }

    /// The test server's certificate names `localhost` only.
    #[test]
    #[ignore = "needs PostgreSQL: run tools/gateway_store_tests.py"]
    fn a_certificate_for_another_host_is_refused() {
        let schema = TestSchema::new();
        assert!(schema.url.contains("sslmode=require"), "a TLS test server");
        let url = schema.url.replace("@localhost:", "@127.0.0.1:");
        let error = Store::open(&url).err().unwrap();
        assert!(matches!(error, StoreError::Unavailable(_)), "{error}");
        assert!(error.to_string().contains("certificate"), "{error}");
    }
}
