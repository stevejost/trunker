//! trunker-wire over WebSocket, at `--web`'s `/wire`.
//!
//! Each binary message carries exactly one wire frame, byte for byte the
//! frame `--serve` writes on TCP: the client's hub is the wire feed's, so
//! the very same encoded frames reach both transports. Everything a TCP
//! wire client gets, a `/wire` client gets too: the hello, the replay of
//! open patches, alerts and calls, every event, audio by subscription, a
//! bounded queue that drops it when it lags, and a heartbeat frame when
//! the connection is idle. Its commands arrive one per binary message and
//! are applied by [`hub::apply_frame`], as on TCP. A text message, or a
//! binary one that is not exactly one frame, breaks the protocol and
//! closes the connection.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use trunker_wire::{Frame, FrameKind, write_frame};
use tungstenite::{Bytes, Message};

use super::client::{Protocol, Reply};
use crate::hub::{self, Applied, HEARTBEAT_INTERVAL, SharedFrame, Subscriptions};

/// One `/wire` connection's side of the protocol.
pub struct WireSession {
    /// The client's subscriptions, shared with its hub entry.
    subscriptions: Arc<Subscriptions>,
    /// The peer, for logging.
    peer: SocketAddr,
    /// The heartbeat frame sent on an idle connection.
    heartbeat: Bytes,
}

impl WireSession {
    /// A session whose commands set `subscriptions`.
    pub fn new(subscriptions: Arc<Subscriptions>, peer: SocketAddr) -> Self {
        let mut heartbeat = Vec::new();
        // An empty payload is within MAX_FRAME_LENGTH, and writing to a
        // Vec cannot fail.
        write_frame(&mut heartbeat, FrameKind::Heartbeat, &[])
            .expect("an empty frame always encodes");
        Self {
            subscriptions,
            peer,
            heartbeat: Bytes::from(heartbeat),
        }
    }
}

impl Protocol for WireSession {
    type Item = SharedFrame;

    /// The frame's bytes as one binary message, without copying them.
    fn message(&self, frame: SharedFrame) -> Message {
        Message::Binary(Bytes::from_owner(frame))
    }

    fn receive(&mut self, message: Message) -> Reply {
        let peer = self.peer;
        let Message::Binary(bytes) = message else {
            tracing::warn!(%peer, "wire client sent a text message; disconnecting");
            return Reply::Close;
        };
        match Frame::from_message(&bytes) {
            Ok(frame) => match hub::apply_frame(&frame, &self.subscriptions, peer) {
                Applied::Continue(events) if events.is_empty() => Reply::Nothing,
                Applied::Continue(events) => Reply::SendAll(
                    events
                        .iter()
                        .filter_map(hub::signal_event_frame)
                        .map(|frame| self.message(frame))
                        .collect(),
                ),
                Applied::Disconnect => Reply::Close,
            },
            Err(error) => {
                tracing::warn!(%peer, %error, "wire client sent a malformed frame; disconnecting");
                Reply::Close
            }
        }
    }

    fn heartbeat(&self) -> Option<(Duration, Message)> {
        Some((HEARTBEAT_INTERVAL, Message::Binary(self.heartbeat.clone())))
    }
}

#[cfg(test)]
mod tests {
    use trunker_wire::{Command, Target};

    use super::*;
    use crate::hub::AudioFilter;
    use crate::lock;

    fn frame(kind: FrameKind, payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, kind, payload).unwrap();
        bytes
    }

    fn session() -> (WireSession, Arc<Subscriptions>) {
        let subscriptions = Arc::new(Subscriptions::new(None));
        let peer = SocketAddr::from(([127, 0, 0, 1], 0));
        (
            WireSession::new(Arc::clone(&subscriptions), peer),
            subscriptions,
        )
    }

    #[test]
    fn a_queued_frame_is_one_binary_message_of_the_same_bytes() {
        let (session, _) = session();
        let bytes = frame(FrameKind::Event, b"{}");
        let message = session.message(SharedFrame::from(bytes.clone()));
        assert_eq!(message, Message::binary(bytes));
    }

    #[test]
    fn a_command_message_sets_the_subscription() {
        let (mut session, filter) = session();
        let targets = vec![Target {
            system: "srrcs".into(),
            talkgroup: 200,
        }];
        let command = serde_json::to_vec(&Command::Subscribe {
            targets: targets.clone(),
        })
        .unwrap();
        let reply = session.receive(Message::binary(frame(FrameKind::Command, &command)));
        assert!(matches!(reply, Reply::Nothing));
        assert_eq!(*lock(&filter.audio), AudioFilter::Targets(targets));
    }

    #[test]
    fn a_signal_subscribe_is_answered_on_the_same_connection() {
        let (mut session, filter) = session();
        let command = br#"{"type":"signal_subscribe","window":"5m"}"#;
        let reply = session.receive(Message::binary(frame(FrameKind::Command, command)));
        let Reply::SendAll(messages) = reply else {
            panic!("{reply:?}");
        };
        let refused = br#"{"type":"refused","reason":"not_enabled"}"#;
        assert_eq!(
            messages,
            [Message::binary(frame(FrameKind::SignalEvent, refused))]
        );
        assert_eq!(*lock(&filter.audio), AudioFilter::All, "audio kept");
    }

    #[test]
    fn heartbeats_and_unknown_kinds_are_skipped_and_anything_else_closes() {
        let (mut session, filter) = session();
        let future = Message::binary(frame(FrameKind::Unknown(0x7F), b"x"));
        assert!(matches!(session.receive(future), Reply::Nothing));
        let heartbeat = Message::binary(frame(FrameKind::Heartbeat, &[]));
        assert!(matches!(session.receive(heartbeat), Reply::Nothing));
        let mut two = frame(FrameKind::Command, br#"{"type":"subscribe_all"}"#);
        two.extend(frame(FrameKind::Heartbeat, &[]));
        for message in [
            Message::text(r#"{"type":"subscribe_all"}"#),
            Message::binary(two),
            Message::binary(vec![0, 0, 0, 9, 4]),
            Message::binary(frame(FrameKind::Audio, &[0; 12])),
        ] {
            assert!(
                matches!(session.receive(message.clone()), Reply::Close),
                "{message:?}"
            );
        }
        assert_eq!(*lock(&filter.audio), AudioFilter::All, "nothing applied");
    }

    #[test]
    fn the_heartbeat_is_the_wire_heartbeat_frame_at_the_wire_interval() {
        let (session, _) = session();
        let (interval, message) = session.heartbeat().unwrap();
        assert_eq!(interval, HEARTBEAT_INTERVAL);
        assert_eq!(message, Message::binary(frame(FrameKind::Heartbeat, &[])));
    }
}
