//! A signed-in client's roles and profile (#260), and what an admin does
//! with other users' profiles: what it asks of the profile store, done on
//! a thread of its own.
//!
//! A store call can take [`CALL_TIMEOUT`],
//! while the connection's thread must keep writing the client's audio. So
//! the connection's thread only queues jobs, and the client's profile
//! thread does them one by one and queues the answers. The gateway's lock
//! is taken only for that, never during a store call.
//!
//! One thread per client also keeps the client's answers in the order of
//! its commands, refusals included. The wire's `profile_failed` does not
//! say what failed, so the order is all a client has to go by.
//!
//! **Bounds.** A client may have [`MAX_QUEUED_CALLS`] commands waiting for
//! the store and send [`RATE_LIMIT`] per [`RATE_WINDOW`]; more are refused
//! in their turn. One that goes on without reading the refusals until
//! [`MAX_QUEUED_JOBS`] wait is hung up on.
//!
//! The thread outlives its connection to finish the saves it had queued,
//! so the last one is not lost, but does nothing else and gives up at the
//! first the store fails. As reconnecting makes a new thread, there may be
//! only [`MAX_WORKERS`] in all; past that, signing in is put off.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded};
use serde_json::Value;
use trunker_wire::{Event, Profile, Role};

use crate::socket::Reply;
use crate::state::{ClientId, Gateway, MAX_CLIENTS};
use crate::store::{CALL_TIMEOUT, PutOutcome, Store, StoreError};
use crate::{event_frame, lock};

/// Longest signing in waits for the user's stored role. Enough to replace
/// a connection that has gone silent, which takes the store 1 s to notice.
pub const ROLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Commands of one client that may wait for the store, besides the one it
/// is busy with; each holds up to a frame of settings.
const MAX_QUEUED_CALLS: usize = 4;

/// Jobs of one client that may wait in all, refusals included.
const MAX_QUEUED_JOBS: usize = 64;

/// Profile commands one connection may send per [`RATE_WINDOW`], and,
/// counted apart, fresh tokens.
const RATE_LIMIT: u32 = 10;

/// See [`RATE_LIMIT`].
const RATE_WINDOW: Duration = Duration::from_secs(10);

/// Most profile threads at once: one for every client, and as many again
/// that finish the saves of clients who have gone.
const MAX_WORKERS: usize = 2 * MAX_CLIENTS;

/// The profile store, and how many profile threads use it.
pub struct SharedStore {
    store: Store,
    workers: AtomicUsize,
}

impl SharedStore {
    /// `store`, with no threads yet.
    pub fn new(store: Store) -> Self {
        Self {
            store,
            workers: AtomicUsize::new(0),
        }
    }

    /// A place for one more profile thread, or `None` if there are
    /// [`MAX_WORKERS`].
    pub fn slot(self: &Arc<Self>) -> Option<WorkerSlot> {
        // Counted first; dropping the slot uncounts it.
        let slot = WorkerSlot(Arc::clone(self));
        (self.workers.fetch_add(1, Ordering::Relaxed) < MAX_WORKERS).then_some(slot)
    }
}

/// A profile thread's place, given back when dropped.
pub struct WorkerSlot(Arc<SharedStore>);

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        self.0.workers.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Counts what a connection asks for in windows of [`RATE_WINDOW`].
struct RateLimit {
    window_started: Instant,
    used: u32,
}

impl RateLimit {
    fn new(now: Instant) -> Self {
        Self {
            window_started: now,
            used: 0,
        }
    }

    /// Whether one more is allowed at `now`; counts it if so.
    fn allow(&mut self, now: Instant) -> bool {
        if now.duration_since(self.window_started) >= RATE_WINDOW {
            *self = Self::new(now);
        }
        let allowed = self.used < RATE_LIMIT;
        if allowed {
            self.used += 1;
        }
        allowed
    }
}

/// Work for a client's profile thread.
enum Job {
    /// A fresh token was accepted; the role is the one known without the
    /// store.
    SignIn(Role),
    Get,
    Put {
        base_version: u64,
        settings: Value,
    },
    Admin(AdminJob),
    /// Answer a command that was over a limit; `admin` says which kind.
    Refuse {
        admin: bool,
    },
}

/// What only an admin may ask: other users and their profiles.
pub enum AdminJob {
    /// List the users.
    Users,
    /// Name a user.
    Name {
        /// The user's subject.
        user: String,
        /// The name; empty for none.
        name: String,
    },
    /// Read a user's profile.
    Get {
        /// The user's subject.
        user: String,
    },
    /// Save a user's profile.
    Put {
        /// The user's subject.
        user: String,
        /// The version the settings were edited from.
        base_version: u64,
        /// The settings.
        settings: Value,
    },
}

/// The connection's end of a client's profile thread.
pub struct ProfileQueue {
    jobs: Sender<Job>,
    commands: RateLimit,
    sign_ins: RateLimit,
}

impl ProfileQueue {
    /// Look the user's role up again after a fresh token, for which
    /// `known_role` is the role known without the store.
    pub fn sign_in_again(&mut self, known_role: Role) -> Reply {
        if self.sign_ins.allow(Instant::now()) {
            self.queue(Job::SignIn(known_role))
        } else {
            Reply::HangUp
        }
    }

    /// Answer a `profile_get`.
    pub fn get(&mut self) -> Reply {
        self.command(Job::Get)
    }

    /// Answer a `profile_put`.
    pub fn put(&mut self, base_version: u64, settings: Value) -> Reply {
        self.command(Job::Put {
            base_version,
            settings,
        })
    }

    /// Answer an admin's command about users; anyone else's is refused.
    pub fn admin(&mut self, job: AdminJob) -> Reply {
        self.command(Job::Admin(job))
    }

    fn command(&mut self, job: Job) -> Reply {
        let admin = matches!(job, Job::Admin(_));
        if self.jobs.len() < MAX_QUEUED_CALLS && self.commands.allow(Instant::now()) {
            self.queue(job)
        } else {
            self.queue(Job::Refuse { admin })
        }
    }

    fn queue(&self, job: Job) -> Reply {
        match self.jobs.try_send(job) {
            Ok(()) => Reply::Continue,
            Err(_) => Reply::HangUp,
        }
    }
}

/// What a client's profile thread works with.
pub struct ProfileWorker {
    /// Its place among the threads that use the profile store.
    pub slot: WorkerSlot,
    /// The gateway's state.
    pub gateway: Arc<Mutex<Gateway>>,
    /// The client.
    pub id: ClientId,
    /// The peer, for logging.
    pub peer: String,
    /// The client's user, for as long as it is connected.
    pub subject: String,
    /// What the user may do, as of the last token.
    pub role: Role,
    /// The lowest version a save was based on that may have been stored
    /// without an answer, so that nobody was told of it.
    pub unconfirmed_base: Option<u64>,
}

impl ProfileWorker {
    fn store(&self) -> &Store {
        &self.slot.0.store
    }

    /// Sign the client in for the first time, waiting up to
    /// [`ROLE_TIMEOUT`] for its stored role, and start its thread. The
    /// caller may wait: until this is done the client gets no calls.
    pub fn start(mut self, known_role: Role) -> io::Result<ProfileQueue> {
        self.sign_in(known_role);
        let (jobs, queue) = bounded(MAX_QUEUED_JOBS);
        thread::Builder::new()
            .name(format!("gateway-profile-{}", self.peer))
            .spawn(move || self.run(&queue))?;
        let now = Instant::now();
        Ok(ProfileQueue {
            jobs,
            commands: RateLimit::new(now),
            sign_ins: RateLimit::new(now),
        })
    }

    /// Do the client's jobs until it has gone and none are left. Once it
    /// has gone only saves matter, until the store fails one.
    fn run(&mut self, queue: &Receiver<Job>) {
        for job in queue {
            let connected = lock(&self.gateway).is_connected(self.id);
            match job {
                Job::Put {
                    base_version,
                    settings,
                } => {
                    if !self.put(base_version, settings) && !connected {
                        return;
                    }
                }
                // An admin's last save counts like any other.
                Job::Admin(job @ AdminJob::Put { .. }) if !connected => self.admin(job),
                _ if !connected => {}
                Job::SignIn(known_role) => self.sign_in(known_role),
                Job::Get => self.get(),
                Job::Admin(job) => self.admin(job),
                Job::Refuse { admin: true } => self.user_failed("too many requests; try again"),
                Job::Refuse { admin: false } => {
                    self.fail("too many requests; try again later".into(), true);
                }
            }
        }
    }

    /// Sign the client in with its stored role, or with `known_role` if
    /// that is admin, which the configuration decides, or if the store
    /// does not answer.
    fn sign_in(&mut self, known_role: Role) {
        // Asked for an admin too, as this adds a new user.
        let role = match self.store().sign_in(&self.subject, ROLE_TIMEOUT) {
            Ok(stored) if known_role != Role::Admin => stored,
            Ok(_) => known_role,
            Err(error) => {
                tracing::warn!(peer = self.peer, %error, role = ?known_role,
                    "cannot read a user's stored role; signing them in without it");
                known_role
            }
        };
        self.role = role;
        lock(&self.gateway).sign_in(self.id, &self.subject, role);
    }

    fn get(&mut self) {
        match self.store().profile(&self.subject) {
            Ok(stored) => self.reply_stored(stored),
            Err(error) => self.store_failed("your settings cannot be read now", &error),
        }
    }

    /// Save `settings`. False if the store failed, which is not when it
    /// refuses the settings or finds a conflict.
    fn put(&mut self, base_version: u64, settings: Value) -> bool {
        let save = || {
            self.store()
                .put_profile(&self.subject, base_version, settings.clone())
        };
        let outcome = match save() {
            // They signed in while the database was down.
            Err(StoreError::UnknownUser) => self
                .store()
                .sign_in(&self.subject, CALL_TIMEOUT)
                .and_then(|_| save()),
            outcome => outcome,
        };
        match outcome {
            Ok(PutOutcome::Saved(version)) => {
                self.reply(&Event::ProfileSaved { version });
                self.push(&Event::Profile(Profile { version, settings }));
                true
            }
            Ok(PutOutcome::Conflict(stored)) => {
                self.reply_stored(stored);
                true
            }
            Err(error) => {
                if matches!(error, StoreError::Timeout | StoreError::Interrupted(_)) {
                    let base = self.unconfirmed_base.unwrap_or(base_version);
                    self.unconfirmed_base = Some(base.min(base_version));
                }
                self.store_failed("your settings may not have been saved", &error);
                is_settings_fault(&error)
            }
        }
    }

    /// Do an admin's job. The role is checked here, on every one: it can
    /// change with each token.
    fn admin(&mut self, job: AdminJob) {
        if self.role != Role::Admin {
            tracing::warn!(
                peer = self.peer,
                "refused a command that only an admin may send"
            );
            return self.user_failed("only an admin can do this");
        }
        let done = match job {
            AdminJob::Users => self.users(),
            AdminJob::Name { user, name } => self
                .store()
                .set_name(&user, name.trim())
                .and_then(|()| self.users()),
            AdminJob::Get { user } => self
                .store()
                .profile(&user)
                .map(|profile| Event::UserProfile { user, profile }),
            AdminJob::Put {
                user,
                base_version,
                settings,
            } => self.put_for(user, base_version, settings),
        };
        match done {
            Ok(event) => self.reply(&event),
            Err(error) => {
                tracing::warn!(peer = self.peer, %error, "an admin's request failed");
                match error {
                    StoreError::BadName | StoreError::NoSuchUser => {
                        self.user_failed(&error.to_string());
                    }
                    error if is_settings_fault(&error) => self.user_failed(&error.to_string()),
                    _ => self.user_failed("the server's database did not answer; try again"),
                }
            }
        }
    }

    /// Every user but the client's own.
    fn users(&self) -> Result<Event, StoreError> {
        let mut users = self.store().users()?;
        users.retain(|other| other.user != self.subject);
        Ok(Event::Users { users })
    }

    /// Save another user's profile, and tell that user's connections. They
    /// merge it with their own edits, as a save from another device.
    ///
    /// After a save the store did not confirm they are not told, and learn
    /// of it when they next save or connect.
    fn put_for(
        &self,
        user: String,
        base_version: u64,
        settings: Value,
    ) -> Result<Event, StoreError> {
        match self
            .store()
            .put_profile(&user, base_version, settings.clone())
        {
            Ok(PutOutcome::Saved(version)) => {
                tracing::info!(peer = self.peer, "an admin saved another user's profile");
                if let Some(frame) = event_frame(&Event::Profile(Profile { version, settings })) {
                    lock(&self.gateway).push_profile(self.id, &user, &frame);
                }
                Ok(Event::UserProfileSaved { user, version })
            }
            Ok(PutOutcome::Conflict(profile)) => Ok(Event::UserProfile { user, profile }),
            Err(StoreError::UnknownUser) => Err(StoreError::NoSuchUser),
            Err(error) => Err(error),
        }
    }

    /// Answer an admin's command that failed.
    fn user_failed(&self, reason: &str) {
        self.reply(&Event::UserFailed {
            reason: reason.into(),
        });
    }

    /// Tell the client what is stored. If that may be a save of its own
    /// that got no answer, the user's other connections learn of it now:
    /// the client has no reason to save it again.
    fn reply_stored(&mut self, stored: Profile) {
        let push = self
            .unconfirmed_base
            .is_some_and(|base| stored.version > base);
        let event = Event::Profile(stored);
        self.reply(&event);
        if push {
            self.push(&event);
        }
    }

    /// Send the stored profile to the user's other connections.
    fn push(&mut self, profile: &Event) {
        self.unconfirmed_base = None;
        if let Some(frame) = event_frame(profile) {
            lock(&self.gateway).push_profile(self.id, &self.subject, &frame);
        }
    }

    /// Tell the client that the store failed: why, if it is the settings'
    /// fault, or else `what`.
    fn store_failed(&self, what: &str, error: &StoreError) {
        tracing::warn!(peer = self.peer, %error, "a profile request failed");
        if is_settings_fault(error) {
            self.fail(error.to_string(), false);
        } else {
            self.fail(format!("{what}; try again later"), true);
        }
    }

    fn fail(&self, reason: String, retry: bool) {
        self.reply(&Event::ProfileFailed { reason, retry });
    }

    fn reply(&self, event: &Event) {
        if let Some(frame) = event_frame(event) {
            lock(&self.gateway).profile_reply(self.id, &frame);
        }
    }
}

/// Whether the settings cannot be stored, however often it is tried.
fn is_settings_fault(error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::SettingsTooLarge { .. } | StoreError::NulCharacter
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_slot_is_free_again_once_dropped() {
        let store = Store::new("postgres://gateway@localhost/db?sslmode=disable").unwrap();
        let shared = Arc::new(SharedStore::new(store));
        let mut slots: Vec<_> = (0..MAX_WORKERS).map(|_| shared.slot().unwrap()).collect();
        assert!(shared.slot().is_none());
        assert!(shared.slot().is_none(), "a refusal takes no place");
        slots.pop();
        assert!(shared.slot().is_some());
    }

    #[test]
    fn a_rate_limit_counts_per_window() {
        let start = Instant::now();
        let mut limit = RateLimit::new(start);
        for _ in 0..RATE_LIMIT {
            assert!(limit.allow(start));
        }
        let end = start + RATE_WINDOW;
        assert!(!limit.allow(end - Duration::from_millis(1)));
        assert!(limit.allow(end));
    }

    #[test]
    fn commands_over_the_queues_bounds_are_refused_then_hung_up_on() {
        let (jobs, queue) = bounded(MAX_QUEUED_JOBS);
        let now = Instant::now();
        let mut client = ProfileQueue {
            jobs,
            commands: RateLimit::new(now),
            sign_ins: RateLimit::new(now),
        };
        for _ in 0..MAX_QUEUED_JOBS {
            assert_eq!(client.get(), Reply::Continue);
        }
        assert_eq!(client.get(), Reply::HangUp);
        let calls = queue
            .try_iter()
            .take_while(|job| matches!(job, Job::Get))
            .count();
        assert_eq!(calls, MAX_QUEUED_CALLS);
    }
}
