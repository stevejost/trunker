//! A signed-in client's roles and profile (#260): what it asks of the
//! profile store, done on a thread of its own.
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
//! [`MAX_QUEUED_JOBS`] wait is hung up on. The thread ends once the client
//! has gone and what it had queued is done, so its last save is not lost.

use std::io;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded};
use serde_json::Value;
use trunker_wire::{Event, Profile, Role};

use crate::socket::Reply;
use crate::state::{ClientId, Gateway};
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
    /// Answer a command that was over a limit.
    Refuse,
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

    fn command(&mut self, job: Job) -> Reply {
        if self.jobs.len() < MAX_QUEUED_CALLS && self.commands.allow(Instant::now()) {
            self.queue(job)
        } else {
            self.queue(Job::Refuse)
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
    /// The profile store.
    pub store: Arc<Store>,
    /// The gateway's state.
    pub gateway: Arc<Mutex<Gateway>>,
    /// The client.
    pub id: ClientId,
    /// The peer, for logging.
    pub peer: String,
    /// The client's user, for as long as it is connected.
    pub subject: String,
}

impl ProfileWorker {
    /// Sign the client in for the first time, waiting up to
    /// [`ROLE_TIMEOUT`] for its stored role, and start its thread. The
    /// caller may wait: until this is done the client gets no calls.
    pub fn start(self, known_role: Role) -> io::Result<ProfileQueue> {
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

    /// Do the client's jobs until it has gone and none are left.
    fn run(&self, queue: &Receiver<Job>) {
        for job in queue {
            match job {
                Job::SignIn(known_role) => self.sign_in(known_role),
                Job::Get => self.get(),
                Job::Put {
                    base_version,
                    settings,
                } => self.put(base_version, settings),
                Job::Refuse => self.fail("too many requests; try again later".into(), true),
            }
        }
    }

    /// Sign the client in with its stored role, or with `known_role` if
    /// that is admin, which the configuration decides, or if the store
    /// does not answer.
    fn sign_in(&self, known_role: Role) {
        // Asked for an admin too, as this adds a new user.
        let role = match self.store.sign_in(&self.subject, ROLE_TIMEOUT) {
            Ok(stored) if known_role != Role::Admin => stored,
            Ok(_) => known_role,
            Err(error) => {
                tracing::warn!(peer = self.peer, %error, role = ?known_role,
                    "cannot read a user's stored role; signing them in without it");
                known_role
            }
        };
        lock(&self.gateway).sign_in(self.id, &self.subject, role);
    }

    fn get(&self) {
        match self.store.profile(&self.subject) {
            Ok(profile) => self.reply(&Event::Profile(profile)),
            Err(error) => self.store_failed("your settings cannot be read now", &error),
        }
    }

    fn put(&self, base_version: u64, settings: Value) {
        let save = || {
            self.store
                .put_profile(&self.subject, base_version, settings.clone())
        };
        let outcome = match save() {
            // They signed in while the database was down.
            Err(StoreError::UnknownUser) => self
                .store
                .sign_in(&self.subject, CALL_TIMEOUT)
                .and_then(|_| save()),
            outcome => outcome,
        };
        match outcome {
            Ok(PutOutcome::Saved(version)) => {
                self.reply(&Event::ProfileSaved { version });
                if let Some(frame) = event_frame(&Event::Profile(Profile { version, settings })) {
                    lock(&self.gateway).push_profile(self.id, &self.subject, &frame);
                }
            }
            Ok(PutOutcome::Conflict(stored)) => self.reply(&Event::Profile(stored)),
            Err(error) => self.store_failed("your settings may not have been saved", &error),
        }
    }

    /// Tell the client that the store failed: why, if it is the settings'
    /// fault, or else `what`.
    fn store_failed(&self, what: &str, error: &StoreError) {
        tracing::warn!(peer = self.peer, %error, "a profile request failed");
        match error {
            StoreError::SettingsTooLarge { .. } | StoreError::NulCharacter => {
                self.fail(error.to_string(), false);
            }
            _ => self.fail(format!("{what}; try again later"), true),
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

#[cfg(test)]
mod tests {
    use super::*;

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
