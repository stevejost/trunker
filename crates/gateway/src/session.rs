//! What each kind of connection does with its peer's messages: one wire
//! frame per binary message, handed to the gateway's state.
//!
//! A text message, or a binary one that is not exactly one frame, breaks
//! the protocol and closes the connection, as on `p25 --web`'s `/wire`.

use std::sync::{Arc, Mutex};

use trunker_wire::{Command, Frame, FrameKind};
use tungstenite::Message;

use crate::socket::{Protocol, Reply};
use crate::state::{ClientId, EngineId, Gateway};
use crate::{SharedFrame, lock};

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
                Ok(command) => lock(&self.gateway).client_command(self.id, command),
                Err(error) => tracing::warn!(peer, %error, "ignoring a malformed command"),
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
