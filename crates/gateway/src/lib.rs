//! The trunker gateway (#257): the mid-point between an engine and thin
//! clients.
//!
//! An engine (`p25 trunk --gateway ws://HOST:PORT/engine`) connects out
//! to the gateway and authenticates with its credential (see
//! [`trunker_wire::engine_link`]). Clients connect to `/wire` and speak
//! trunker-wire exactly as to `p25 --web`'s `/wire`: the engine's hello
//! and talkgroup table, the replay of what is open, then every event, and
//! audio for what each subscribes to. The gateway relays the engine's
//! audio byte for byte, so it is encoded once, by the engine; so are
//! events, except to listeners, who never get unit IDs ([`content`], #258).
//!
//! What the gateway keeps for clients that join late, and how it ends
//! calls when the engine goes away, is in [`state`]; the open calls,
//! patches and alerts are its [`book`]. Commands the engine answers
//! (`investigate`) go to the engine and the reply to the client that
//! asked; the signal feed is refused.
//!
//! With an OIDC provider configured, clients sign in with an access token
//! ([`auth`], #204) and get only a hello with the systems' names before;
//! their role says what they may do. Without one (`--no-sign-in`), everyone who can reach the
//! gateway may do everything.
//!
//! With a PostgreSQL database too, the gateway keeps each user's role and
//! profile ([`store`], #260) and answers the profile commands
//! ([`profiles`]); otherwise they are `unsupported`. Calls and audio never
//! depend on the database.
//!
//! An admin can ask who is connected and what is sent (`usage`), and for
//! the last day's counts (`history`): kept in memory, and written nowhere.
//! [`metrics`] gives the totals to Prometheus.
//!
//! The gateway's own port is plain HTTP, for the engine and for a TLS proxy
//! that serves the public. So it listens only on loopback or private
//! addresses. Its limits are listed in README.md.
//!
//! Threads, not async, as in `p25`: one per connection, each writing its
//! bounded queue and polling its socket ([`socket`]), and one per
//! signed-in client for its store calls.

pub mod app;
pub mod auth;
pub mod book;
pub mod content;
mod history;
pub mod http;
pub mod metrics;
pub mod profiles;
pub mod server;
pub mod session;
pub mod socket;
pub mod state;
pub mod store;
#[cfg(test)]
#[path = "../tests/support/tokens.rs"]
mod tokens;
mod usage;

use std::sync::{Arc, Mutex, MutexGuard};

use trunker_wire::{Event, FrameKind, write_frame};

pub use server::{GatewayConfig, RunningGateway, StartError, start};

/// A complete wire frame (length prefix, kind and payload), shared by
/// every connection it is queued for.
pub type SharedFrame = Arc<[u8]>;

/// Lock a mutex, taking the data even if a thread panicked holding it:
/// the state stays consistent between calls, so one broken connection
/// must not stop the gateway.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// An event as a complete frame, or `None` (logged) if it cannot be
/// encoded.
pub fn event_frame(event: &Event) -> Option<SharedFrame> {
    encode(FrameKind::Event, event)
}

/// A JSON message as a complete frame of `kind`, or `None` (logged) if it
/// cannot be encoded.
pub fn encode(kind: FrameKind, message: &impl serde::Serialize) -> Option<SharedFrame> {
    let mut bytes = Vec::new();
    let written = serde_json::to_vec(message)
        .map_err(trunker_wire::WireError::from)
        .and_then(|payload| write_frame(&mut bytes, kind, &payload));
    match written {
        Ok(()) => Some(SharedFrame::from(bytes)),
        Err(error) => {
            tracing::warn!(?kind, %error, "cannot encode a frame");
            None
        }
    }
}
