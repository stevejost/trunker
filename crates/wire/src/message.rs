//! Message types carried inside wire frames.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{Frame, FrameKind, WireError};

/// Protocol name sent in [`Hello`]; clients reject any other value.
pub const PROTOCOL_NAME: &str = "trunker";

/// Protocol version sent in [`Hello`].
///
/// Bump only for incompatible changes. Adding optional JSON fields, event
/// types, call end reasons or frame kinds is compatible: receivers ignore
/// what they do not know ([`Event::Unknown`], [`CallEndReason::Unknown`],
/// [`FrameKind::Unknown`]).
///
/// Still 1 after `call_start` gained `encrypted`, `emergency` and
/// `priority` and `call_update`'s fields became optional (#161): new
/// receivers default the missing fields from old senders, and old
/// receivers ignore the new fields. An old receiver rejects a
/// `call_update` that carries no `source` as malformed, which `p25 listen`
/// logs and skips; it needs the update for nothing, so it keeps playing.
///
/// Still 1 after supergroup patches (#174) added `call_start`'s
/// `patched_talkgroups` and the `patch_started`, `patch_updated` and
/// `patch_ended` events: old receivers ignore both, and new receivers
/// default the field to empty for old senders.
///
/// Still 1 after the `clear_the_air_started` and `clear_the_air_ended`
/// events (#176): they are new event types, which old receivers ignore.
///
/// Still 1 after the signal debugger (#203): frame kinds 6 and 7, which
/// old receivers skip, and the `signal_subscribe` and
/// `signal_unsubscribe` commands, which a server sends nothing for until
/// a client asks. An old server logs them as malformed and keeps the
/// connection; a new one ignores any command it does not know.
///
/// Still 1 after the signal-only endpoint (#280): `/wire/signal` speaks
/// this protocol unchanged and only leaves frames out (no events, no
/// audio), as a server on a quiet system would; and `info`'s `system`
/// and the control row's `nac` are optional fields, which old clients
/// ignore and new ones default.
///
/// Still 1 after the convergence with web protocol v1 (#251). `Hello`'s
/// `systems` is an optional field: old clients ignore it, and new ones
/// read its absence as an older server's, with no system named and no
/// investigate buffer. The `talkgroups`, `investigate_reply`,
/// `unsupported`, sign-in and profile events are new event
/// types, which old clients skip; the `investigate`, `authenticate` and
/// profile commands are new commands, which an old server ignores, as it
/// ignores any command it does not know. A client that asks an old server
/// to investigate gets no reply, as from a server whose hello offers no
/// investigate buffer, which is why a client asks only when it does.
///
/// Still 1 after the engine link (#257): an engine connecting out to a
/// gateway speaks this protocol unchanged, as the server of a `/wire`
/// connection; the link adds only a WebSocket path and the credential in
/// the upgrade's `Authorization` header ([`crate::engine_link`]).
///
/// Still 1 after an admin's commands about users: new commands and events
/// again, and an old gateway's silence means that it has none. So too with
/// `gateway_status_get` and `gateway_history_get`.
pub const PROTOCOL_VERSION: u32 = 1;

/// How long a server lets a connection go without a frame before it sends
/// a heartbeat, in milliseconds.
pub const HEARTBEAT_INTERVAL_MS: u64 = 15_000;

/// Size of the call id at the start of an audio payload, in bytes.
const CALL_ID_BYTES: usize = 8;

/// Size of the sequence number after the call id, in bytes.
const SEQUENCE_BYTES: usize = 4;

/// Size of the fixed audio header: call id + sequence.
const AUDIO_HEADER_BYTES: usize = CALL_ID_BYTES + SEQUENCE_BYTES;

/// Codec of protocol v1 audio packets.
pub const AUDIO_CODEC: &str = "opus";

/// Sample rate of protocol v1 audio in hertz (the IMBE vocoder's output).
pub const AUDIO_SAMPLE_RATE_HZ: u32 = 8_000;

/// Channel count of protocol v1 audio: each call is mono.
pub const AUDIO_CHANNELS: u8 = 1;

/// Duration of one protocol v1 audio packet in milliseconds (one IMBE
/// voice frame).
pub const AUDIO_FRAME_MS: u32 = 20;

/// Milliseconds in one second.
const MILLISECONDS_PER_SECOND: u32 = 1_000;

/// Samples in one protocol v1 audio packet: 160 (20 ms at 8 kHz).
pub const AUDIO_FRAME_SAMPLES: usize =
    (AUDIO_SAMPLE_RATE_HZ * AUDIO_FRAME_MS / MILLISECONDS_PER_SECOND) as usize;

/// Engine-assigned identifier for one call, unique per server run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CallId(pub u64);

/// Something a client can subscribe to: a talkgroup on a named system.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Target {
    /// Operator-assigned system name, such as `"srrcs"`.
    pub system: String,
    /// Talkgroup number (protocol-agnostic width).
    #[cfg_attr(test, ts(as = "crate::typescript::TalkgroupId"))]
    pub talkgroup: u32,
}

/// A supergroup patch (#174): talkgroups the system has patched together,
/// whose calls it grants to the supergroup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Patch {
    /// Operator-assigned system name.
    pub system: String,
    /// The talkgroup the patch's calls are granted to: their
    /// `call_start` talkgroup.
    #[cfg_attr(test, ts(as = "crate::typescript::TalkgroupId"))]
    pub supergroup: u32,
    /// The patched talkgroups, ascending. On SRRCS the supergroup is one
    /// of them. In `patch_ended`, those the patch last had.
    #[cfg_attr(test, ts(as = "Vec<crate::typescript::TalkgroupId>"))]
    pub members: Vec<u32>,
    /// Wall-clock time of the change in milliseconds since the Unix
    /// epoch. A `patch_started` replayed to a client that joins later
    /// keeps the time the patch started, with its current members.
    #[cfg_attr(test, ts(as = "crate::typescript::TimestampMs"))]
    pub timestamp_ms: u64,
}

/// A talkgroup's clear-the-air alert (#176): the dispatch console is
/// sending its periodic alert tone to hold the talkgroup clear. The beeps
/// themselves are ordinary calls on the talkgroup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ClearTheAir {
    /// Operator-assigned system name.
    pub system: String,
    /// The talkgroup held clear.
    #[cfg_attr(test, ts(as = "crate::typescript::TalkgroupId"))]
    pub talkgroup: u32,
    /// Beeps heard in the alert: 1 in `clear_the_air_started`, all of
    /// them in `clear_the_air_ended`.
    pub beeps: u32,
    /// Wall-clock time of the change in milliseconds since the Unix
    /// epoch. A `clear_the_air_started` replayed to a client that joins
    /// later keeps the time the alert started.
    #[cfg_attr(test, ts(as = "crate::typescript::TimestampMs"))]
    pub timestamp_ms: u64,
}

/// Audio encoding used by every [`AudioPacket`] on a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AudioFormat {
    /// Codec name; currently always [`AUDIO_CODEC`].
    pub codec: String,
    /// Sample rate in hertz.
    pub sample_rate: u32,
    /// Channel count; call audio is mono.
    pub channels: u8,
    /// Duration of one packet in milliseconds.
    pub frame_ms: u32,
}

impl AudioFormat {
    /// The audio format of protocol v1, the only one servers send and
    /// clients accept: 8 kHz mono Opus in 20 ms packets.
    pub fn v1() -> Self {
        Self {
            codec: AUDIO_CODEC.into(),
            sample_rate: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS,
            frame_ms: AUDIO_FRAME_MS,
        }
    }
}

/// First frame the server sends on every connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Hello {
    /// Always [`PROTOCOL_NAME`].
    pub protocol: String,
    /// The server's [`PROTOCOL_VERSION`].
    pub version: u32,
    /// Encoding of all audio packets on this connection.
    pub audio: AudioFormat,
    /// The systems the server decodes (#251). An engine decodes one; a
    /// gateway may serve several. Absent (empty) from older servers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub systems: Vec<crate::SystemInfo>,
}

/// Why a call ended.
///
/// Serialized as a snake_case string. A reason added by a later protocol
/// revision deserializes as [`CallEndReason::Unknown`], so the call still
/// ends on clients that predate it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename_all = "snake_case"))]
pub enum CallEndReason {
    /// The radio sent an end-of-transmission terminator.
    Terminator,
    /// The voice channel went idle without a terminator.
    Timeout,
    /// A new call replaced this one on the same channel.
    Displaced,
    /// A reason this version does not know. Servers never send it; a
    /// client reads a reason newer than itself as this.
    Unknown,
}

impl CallEndReason {
    /// Every reason with a wire name of its own.
    pub(crate) const KNOWN: [Self; 3] = [Self::Terminator, Self::Timeout, Self::Displaced];

    /// The reason's name on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Terminator => "terminator",
            Self::Timeout => "timeout",
            Self::Displaced => "displaced",
            Self::Unknown => "unknown",
        }
    }
}

impl Serialize for CallEndReason {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CallEndReason {
    /// Any string is accepted; names this version does not know become
    /// [`CallEndReason::Unknown`].
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Ok(Self::KNOWN
            .into_iter()
            .find(|reason| reason.as_str() == name)
            .unwrap_or(Self::Unknown))
    }
}

/// A server-to-client event. Call, patch and clear-the-air events go to
/// every client regardless of subscriptions, so user interfaces can show
/// all activity; replies (`investigate_reply`, `unsupported`, `profile`)
/// go only to the client whose command they answer. No event is ever sent
/// on a signal-only connection (`/wire/signal`, #280).
///
/// An event type added by a later protocol revision deserializes as
/// [`Event::Unknown`], which clients ignore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A call started producing audio.
    CallStart {
        /// Identifier used by this call's audio packets and end event.
        call_id: CallId,
        /// Operator-assigned system name.
        system: String,
        /// Talkgroup number.
        #[cfg_attr(test, ts(as = "crate::typescript::TalkgroupId"))]
        talkgroup: u32,
        /// Transmitting unit, when the protocol reports one.
        #[cfg_attr(test, ts(as = "Option<crate::typescript::UnitId>"))]
        source: Option<u32>,
        /// Voice channel receive frequency in hertz.
        #[cfg_attr(test, ts(as = "crate::typescript::Frequency"))]
        frequency_hz: u64,
        /// TDMA timeslot, or `None` on FDMA channels.
        slot: Option<u8>,
        /// Wall-clock start time in milliseconds since the Unix epoch.
        #[cfg_attr(test, ts(as = "crate::typescript::TimestampMs"))]
        timestamp_ms: u64,
        /// Whether the call is encrypted. Encrypted calls carry no audio;
        /// trunker never decrypts. Absent (false) from older servers.
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        encrypted: bool,
        /// Whether the call is an emergency. Absent (false) from older
        /// servers.
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        emergency: bool,
        /// Service priority, 1 (lowest) to 7 (highest), when known.
        /// Absent (unknown) from older servers.
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        priority: Option<u8>,
        /// When `talkgroup` is the supergroup of an active patch, the
        /// patched talkgroups as the call started, ascending (#174).
        /// Absent (empty) otherwise, and from older servers. A client
        /// following a member talkgroup should take the call.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(test, ts(as = "Vec<crate::typescript::TalkgroupId>"))]
        patched_talkgroups: Vec<u32>,
    },
    /// Something about a started call changed. Only the changed fields
    /// are present.
    ///
    /// Sent when voice link control names the talker, typically within
    /// half a second of [`Event::CallStart`], and when the call's
    /// encryption or emergency label changes. A call keeps one talkgroup
    /// for its whole life, so that is never updated.
    CallUpdate {
        /// The call that changed.
        call_id: CallId,
        /// New transmitting unit; never 0.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(as = "Option<crate::typescript::UnitId>", optional))]
        source: Option<u32>,
        /// New emergency label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        emergency: Option<bool>,
        /// New encryption label. A call that becomes encrypted sends no
        /// more audio.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        encrypted: Option<bool>,
    },
    /// A call ended; no more audio will arrive for it.
    CallEnd {
        /// The call that ended.
        call_id: CallId,
        /// Why it ended.
        reason: CallEndReason,
        /// Number of voice frames the call carried.
        frame_count: u32,
        /// Wall-clock end time in milliseconds since the Unix epoch.
        #[cfg_attr(test, ts(as = "crate::typescript::TimestampMs"))]
        timestamp_ms: u64,
    },
    /// The system patched talkgroups into a supergroup (#174). Sent when
    /// the patch is first heard, and replayed, with its current members,
    /// to clients that join while it is active.
    PatchStarted(Patch),
    /// An active patch gained or lost members.
    PatchUpdated(Patch),
    /// A patch ended: it was not re-announced for a while, or the server
    /// is stopping.
    PatchEnded(Patch),
    /// A talkgroup's clear-the-air alert started: its first beep was
    /// heard. Replayed to clients that join while it is active.
    ClearTheAirStarted(ClearTheAir),
    /// A clear-the-air alert ended: the talkgroup went 25 s with no beep
    /// and no call, or the server is stopping.
    ClearTheAirEnded(ClearTheAir),
    /// One part of a system's talkgroup table (#251), sent after the
    /// hello to every client when the server has a table.
    Talkgroups(crate::Talkgroups),
    /// The answer to an `investigate` command, to its sender alone.
    InvestigateReply(crate::InvestigateReply),
    /// The server does not implement a command this client sent, such as
    /// `authenticate` on an engine; to its sender alone.
    Unsupported {
        /// The command's `type`.
        command: String,
    },
    /// From a gateway that needs signing in (#204), never an engine. The token
    /// of an `authenticate` was accepted; to its sender alone, before
    /// anything else that needs signing in. Sent again for each fresh
    /// token.
    SignedIn {
        /// What the user may do.
        role: crate::Role,
    },
    /// From a gateway that needs signing in (#204), never an engine. The token
    /// of an `authenticate` was refused; the server closes the connection
    /// after it.
    AuthFailed {
        /// Why, in words for the user.
        reason: String,
    },
    /// From a gateway that needs signing in (#204), never an engine. The
    /// connection's token expired with no fresh `authenticate`; the
    /// server closes the connection after it.
    AuthExpired,
    /// The user's stored profile, from a gateway that keeps profiles
    /// (#260), to that user's connections alone: in reply to
    /// `profile_get`, to a `profile_put` whose base version is no longer
    /// the stored one, and after another connection of the user saved.
    Profile(crate::Profile),
    /// A `profile_put` was stored (#260); to its sender alone.
    ProfileSaved {
        /// The version it is stored as.
        version: u64,
    },
    /// A `profile_get` or `profile_put` could not be carried out (#260);
    /// to its sender alone. Nothing says whether a `profile_put` was
    /// stored: the client asks again with `profile_get`.
    ProfileFailed {
        /// Why, in words for the user.
        reason: String,
        /// Whether trying again later may work; false when the settings
        /// themselves cannot be stored.
        retry: bool,
    },
    /// Every user but the one asking, in answer to an admin's `users_get`
    /// or `user_name`.
    Users {
        /// The users, by name, those without one last.
        users: Vec<crate::UserInfo>,
    },
    /// Another user's stored profile, in answer to an admin's
    /// `user_profile_get`, or to a `user_profile_put` whose base version is
    /// no longer the stored one.
    UserProfile {
        /// The user it is of.
        user: String,
        /// What is stored.
        #[serde(flatten)]
        profile: crate::Profile,
    },
    /// An admin's `user_profile_put` was stored; the user's own connections
    /// get `profile`.
    UserProfileSaved {
        /// The user it is of.
        user: String,
        /// The version it is stored as.
        version: u64,
    },
    /// An admin's command about users could not be carried out, or the
    /// client is no admin. Answers come in the order of the commands. As
    /// with `profile_failed`, a save may have been stored all the same.
    UserFailed {
        /// Why, in words for the user.
        reason: String,
    },
    /// Who is connected to a gateway and what it sends, in answer to an
    /// admin's `gateway_status_get`.
    GatewayStatus(crate::GatewayStatus),
    /// How many clients a gateway had and what it sent over the last day, in
    /// answer to an admin's `gateway_history_get`.
    GatewayHistory(crate::GatewayHistory),
    /// An event type this version does not know; its fields are dropped.
    /// Servers never send it.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// A client-to-server request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// Receive audio only for these targets (replaces any prior choice).
    Subscribe {
        /// Targets to receive audio for; empty means no audio.
        targets: Vec<Target>,
    },
    /// Receive audio for every call (the default for new connections).
    SubscribeAll,
    /// Receive the signal debugger feed (#203; servers without it reply
    /// `refused`). On a connection already subscribed it changes the
    /// subscription in place: the reply is `info` alone. Clients ignore
    /// feed messages until `info`, and keep only the tables of their
    /// window and the inspect events of their frequency.
    SignalSubscribe {
        /// The span of the table and the frame counts.
        window: crate::SignalWindow,
        /// A channel to inspect, in hertz.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(as = "Option<crate::typescript::Frequency>", optional))]
        inspect_hz: Option<u64>,
    },
    /// Stop receiving the signal debugger feed.
    SignalUnsubscribe,
    /// Set a knob of the shadow receiver of the inspected channel (#203):
    /// the developer tuning of the signal debugger. The live receiver
    /// never changes. The first accepted tune opens the session, owned by
    /// this connection; the reply is `shadow`, or `refused`.
    SignalTune {
        /// The knob's registry key, from `info.knobs`.
        param: String,
        /// Its new value, within the knob's range.
        value: f64,
    },
    /// End the shadow receiver session this connection owns: every knob
    /// back to live, the shadow stopped. The reply is `shadow` with
    /// `active` false.
    SignalTuneReset,
    /// Save the conversation of a call's talkgroup for investigation
    /// (#236): every call of that talkgroup in the server's investigate
    /// buffer, and what follows until the conversation ends. The reply is
    /// `investigate_reply`, to this client alone. Ask only of a system
    /// whose hello entry offers `investigate`.
    Investigate {
        /// A call from a `call_start` on this connection.
        call_id: CallId,
    },
    /// For a gateway (#204): present an access token, first
    /// after the hello and again before it expires. An engine replies
    /// `unsupported`.
    Authenticate {
        /// The OAuth access token.
        token: String,
    },
    /// For a gateway (#260): ask for the user's profile. An
    /// engine replies `unsupported`.
    ProfileGet,
    /// For a gateway (#260): replace the user's profile. An
    /// engine replies `unsupported`.
    ProfilePut {
        /// The profile version these settings were edited from, for
        /// conflict detection.
        base_version: u64,
        /// The new settings.
        #[cfg_attr(test, ts(type = "unknown"))]
        settings: serde_json::Value,
    },
    /// For a gateway, from an admin: list the other users. This and the
    /// user commands below are answered `user_failed` for anyone else, and
    /// `unsupported` by an engine.
    UsersGet,
    /// For a gateway, from an admin: name a user. Answered `users`.
    UserName {
        /// The user, from `users`.
        user: String,
        /// The name, at most 40 characters; empty for none.
        name: String,
    },
    /// For a gateway, from an admin: ask for another user's profile.
    UserProfileGet {
        /// The user, from `users`.
        user: String,
    },
    /// For a gateway, from an admin: replace another user's profile, as
    /// that user's `profile_put` does.
    UserProfilePut {
        /// The user, from `users`.
        user: String,
        /// The profile version these settings were edited from.
        base_version: u64,
        /// The new settings.
        #[cfg_attr(test, ts(type = "unknown"))]
        settings: serde_json::Value,
    },
    /// For a gateway, from an admin: ask who is connected and what is sent.
    /// Answered `gateway_status`, and `unsupported` for anyone else and by
    /// an engine.
    GatewayStatusGet,
    /// For a gateway, from an admin: ask for the last day's counts. Answered
    /// `gateway_history`, and `unsupported` as `gateway_status_get` is.
    GatewayHistoryGet,
    /// A command this version does not know; servers ignore it. Clients
    /// never send it.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// One encoded audio packet belonging to a call.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AudioPacket {
    /// Call this packet belongs to.
    pub call_id: CallId,
    /// Packet index within the call, starting at 0. A client that joins
    /// or subscribes mid-call gets its first packet at a later index.
    pub sequence: u32,
    /// Encoded audio in the connection's [`AudioFormat`].
    #[cfg_attr(test, ts(type = "Uint8Array"))]
    pub data: Vec<u8>,
}

impl AudioPacket {
    /// Encode as an audio frame payload: call id, sequence, data.
    pub fn to_payload(&self) -> Vec<u8> {
        let mut payload = Vec::with_capacity(AUDIO_HEADER_BYTES + self.data.len());
        payload.extend_from_slice(&self.call_id.0.to_be_bytes());
        payload.extend_from_slice(&self.sequence.to_be_bytes());
        payload.extend_from_slice(&self.data);
        payload
    }

    /// Decode an audio frame payload.
    pub fn from_payload(payload: &[u8]) -> Result<Self, WireError> {
        let too_short = || WireError::AudioTooShort {
            length: payload.len(),
            minimum: AUDIO_HEADER_BYTES,
        };
        let (call_id, rest) = payload
            .split_first_chunk::<CALL_ID_BYTES>()
            .ok_or_else(too_short)?;
        let (sequence, data) = rest
            .split_first_chunk::<SEQUENCE_BYTES>()
            .ok_or_else(too_short)?;
        Ok(Self {
            call_id: CallId(u64::from_be_bytes(*call_id)),
            sequence: u32::from_be_bytes(*sequence),
            data: data.to_vec(),
        })
    }
}

impl Frame {
    /// Decode a JSON payload, checking the frame is of the `expected` kind.
    pub fn json<T: for<'de> Deserialize<'de>>(&self, expected: FrameKind) -> Result<T, WireError> {
        if self.kind != expected {
            return Err(WireError::UnexpectedKind {
                expected,
                actual: self.kind,
            });
        }
        Ok(serde_json::from_slice(&self.payload)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call_start() -> Event {
        Event::CallStart {
            call_id: CallId(7),
            system: "srrcs".into(),
            talkgroup: 1234,
            source: Some(5_001_234),
            frequency_hz: 851_062_500,
            slot: None,
            timestamp_ms: 1_700_000_000_000,
            encrypted: false,
            emergency: true,
            priority: Some(4),
            patched_talkgroups: Vec::new(),
        }
    }

    fn patch() -> Patch {
        Patch {
            system: "srrcs".into(),
            supergroup: 3571,
            members: vec![3565, 3571],
            timestamp_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn call_start_json_shape_is_stable() {
        let json = serde_json::to_value(call_start()).unwrap();
        assert_eq!(json["type"], "call_start");
        assert_eq!(json["call_id"], 7);
        assert_eq!(json["system"], "srrcs");
        assert_eq!(json["talkgroup"], 1234);
        assert_eq!(json["source"], 5_001_234);
        assert_eq!(json["frequency_hz"], 851_062_500u64);
        assert!(json["slot"].is_null());
        assert_eq!(json["encrypted"], false);
        assert_eq!(json["emergency"], true);
        assert_eq!(json["priority"], 4);
    }

    #[test]
    fn call_start_from_an_older_server_defaults_the_labels() {
        let json = r#"{"type":"call_start","call_id":7,"system":"srrcs","talkgroup":1234,
                       "source":null,"frequency_hz":851062500,"slot":null,
                       "timestamp_ms":0}"#;
        let Event::CallStart {
            encrypted,
            emergency,
            priority,
            ..
        } = serde_json::from_str(json).unwrap()
        else {
            panic!("not a call_start");
        };
        assert_eq!((encrypted, emergency, priority), (false, false, None));
    }

    #[test]
    fn call_start_lists_patched_talkgroups_only_when_patched() {
        let json = serde_json::to_value(call_start()).unwrap();
        assert!(json.get("patched_talkgroups").is_none());
        let mut patched = call_start();
        if let Event::CallStart {
            patched_talkgroups, ..
        } = &mut patched
        {
            *patched_talkgroups = vec![1234, 1240];
        }
        let json = serde_json::to_value(&patched).unwrap();
        assert_eq!(json["patched_talkgroups"], serde_json::json!([1234, 1240]));
        assert_eq!(serde_json::from_value::<Event>(json).unwrap(), patched);
    }

    #[test]
    fn call_start_from_an_older_server_is_not_patched() {
        let json = r#"{"type":"call_start","call_id":7,"system":"srrcs","talkgroup":1234,
                       "source":null,"frequency_hz":851062500,"slot":null,
                       "timestamp_ms":0}"#;
        let Event::CallStart {
            patched_talkgroups, ..
        } = serde_json::from_str(json).unwrap()
        else {
            panic!("not a call_start");
        };
        assert!(patched_talkgroups.is_empty());
    }

    #[test]
    fn patch_event_json_shape_is_stable() {
        let json = serde_json::to_value(Event::PatchStarted(patch())).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "type": "patch_started", "system": "srrcs", "supergroup": 3571,
                "members": [3565, 3571], "timestamp_ms": 1_700_000_000_000u64
            })
        );
        let updated = serde_json::to_value(Event::PatchUpdated(patch())).unwrap();
        assert_eq!(updated["type"], "patch_updated");
        let ended = serde_json::to_value(Event::PatchEnded(patch())).unwrap();
        assert_eq!(ended["type"], "patch_ended");
    }

    fn clear_the_air() -> ClearTheAir {
        ClearTheAir {
            system: "srrcs".into(),
            talkgroup: 4101,
            beeps: 1,
            timestamp_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn clear_the_air_event_json_shape_is_stable() {
        let json = serde_json::to_value(Event::ClearTheAirStarted(clear_the_air())).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "type": "clear_the_air_started", "system": "srrcs", "talkgroup": 4101,
                "beeps": 1, "timestamp_ms": 1_700_000_000_000u64
            })
        );
        let ended = serde_json::to_value(Event::ClearTheAirEnded(clear_the_air())).unwrap();
        assert_eq!(ended["type"], "clear_the_air_ended");
    }

    #[test]
    fn a_client_without_patches_ignores_patch_events() {
        // What a receiver that predates patches does with one: the type is
        // unknown to it, so it is skipped like any other.
        let json = r#"{"type":"patch_merged","system":"srrcs","supergroup":1}"#;
        assert_eq!(serde_json::from_str::<Event>(json).unwrap(), Event::Unknown);
    }

    #[test]
    fn events_round_trip() {
        let end = Event::CallEnd {
            call_id: CallId(7),
            reason: CallEndReason::Terminator,
            frame_count: 90,
            timestamp_ms: 1,
        };
        let update = Event::CallUpdate {
            call_id: CallId(7),
            source: Some(42),
            emergency: None,
            encrypted: Some(true),
        };
        for event in [
            call_start(),
            update,
            end,
            Event::PatchStarted(patch()),
            Event::PatchUpdated(patch()),
            Event::PatchEnded(patch()),
            Event::ClearTheAirStarted(clear_the_air()),
            Event::ClearTheAirEnded(clear_the_air()),
        ] {
            let json = serde_json::to_vec(&event).unwrap();
            assert_eq!(serde_json::from_slice::<Event>(&json).unwrap(), event);
        }
    }

    #[test]
    fn call_update_json_shape_is_stable() {
        let update = Event::CallUpdate {
            call_id: CallId(7),
            source: Some(5_001_234),
            emergency: None,
            encrypted: None,
        };
        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"type": "call_update", "call_id": 7, "source": 5_001_234})
        );
        let decoded: Event = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, update);
    }

    #[test]
    fn call_update_carries_only_the_changed_labels() {
        let update = Event::CallUpdate {
            call_id: CallId(7),
            source: None,
            emergency: None,
            encrypted: Some(true),
        };
        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"type": "call_update", "call_id": 7, "encrypted": true})
        );
        assert_eq!(serde_json::from_value::<Event>(json).unwrap(), update);
    }

    #[test]
    fn end_reason_is_snake_case() {
        let json = serde_json::to_string(&CallEndReason::Displaced).unwrap();
        assert_eq!(json, "\"displaced\"");
    }

    #[test]
    fn end_reasons_round_trip() {
        for reason in CallEndReason::KNOWN {
            let json = serde_json::to_string(&reason).unwrap();
            assert_eq!(
                serde_json::from_str::<CallEndReason>(&json).unwrap(),
                reason
            );
        }
    }

    #[test]
    fn unknown_end_reason_still_ends_the_call() {
        let json = r#"{"type":"call_end","call_id":1,"reason":"preempted",
                       "frame_count":3,"timestamp_ms":0}"#;
        let event: Event = serde_json::from_str(json).unwrap();
        assert_eq!(
            event,
            Event::CallEnd {
                call_id: CallId(1),
                reason: CallEndReason::Unknown,
                frame_count: 3,
                timestamp_ms: 0,
            }
        );
    }

    #[test]
    fn end_reason_must_be_a_string() {
        let json = r#"{"type":"call_end","call_id":1,"reason":7,
                       "frame_count":3,"timestamp_ms":0}"#;
        assert!(serde_json::from_str::<Event>(json).is_err());
    }

    #[test]
    fn unknown_event_type_is_tolerated() {
        let json = r#"{"type":"call_hold","call_id":1}"#;
        let event: Event = serde_json::from_str(json).unwrap();
        assert_eq!(event, Event::Unknown);
    }

    #[test]
    fn event_without_type_is_rejected() {
        assert!(serde_json::from_str::<Event>(r#"{"call_id":1}"#).is_err());
    }

    #[test]
    fn unknown_event_fields_are_ignored() {
        let json = r#"{"type":"call_end","call_id":1,"reason":"timeout",
                       "frame_count":3,"timestamp_ms":0,"added_in_v1_1":true}"#;
        let event: Event = serde_json::from_str(json).unwrap();
        assert!(matches!(event, Event::CallEnd { frame_count: 3, .. }));
    }

    #[test]
    fn subscribe_command_parses() {
        let json = r#"{"type":"subscribe","targets":[{"system":"srrcs","talkgroup":42}]}"#;
        let command: Command = serde_json::from_str(json).unwrap();
        assert_eq!(
            command,
            Command::Subscribe {
                targets: vec![Target {
                    system: "srrcs".into(),
                    talkgroup: 42
                }]
            }
        );
    }

    #[test]
    fn subscribe_all_command_parses() {
        let command: Command = serde_json::from_str(r#"{"type":"subscribe_all"}"#).unwrap();
        assert_eq!(command, Command::SubscribeAll);
    }

    #[test]
    fn audio_packet_round_trips() {
        let packet = AudioPacket {
            call_id: CallId(0x0102_0304_0506_0708),
            sequence: 42,
            data: vec![9, 8, 7],
        };
        let payload = packet.to_payload();
        assert_eq!(&payload[..8], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&payload[8..12], &[0, 0, 0, 42]);
        assert_eq!(AudioPacket::from_payload(&payload).unwrap(), packet);
    }

    #[test]
    fn audio_packet_with_empty_data_is_valid() {
        let packet = AudioPacket::from_payload(&[0; AUDIO_HEADER_BYTES]).unwrap();
        assert!(packet.data.is_empty());
    }

    #[test]
    fn short_audio_payload_is_rejected() {
        // Short in the call id, and short in the sequence after it.
        for length in [0, 7, 11] {
            let result = AudioPacket::from_payload(&vec![0; length]);
            assert!(
                matches!(
                    result,
                    Err(WireError::AudioTooShort { length: actual, minimum: 12 }) if actual == length
                ),
                "{length}: {result:?}"
            );
        }
    }

    #[test]
    fn v1_audio_format_is_8_khz_mono_opus_in_20_ms_packets() {
        let json = serde_json::to_value(AudioFormat::v1()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"codec": "opus", "sample_rate": 8000, "channels": 1, "frame_ms": 20})
        );
        assert_eq!(AUDIO_FRAME_SAMPLES, 160);
    }

    #[test]
    fn frame_json_checks_kind() {
        let frame = Frame {
            kind: FrameKind::Audio,
            payload: b"{}".to_vec(),
        };
        let result: Result<Event, _> = frame.json(FrameKind::Event);
        assert!(matches!(result, Err(WireError::UnexpectedKind { .. })));
    }

    #[test]
    fn frame_json_decodes_hello() {
        let hello = Hello {
            protocol: PROTOCOL_NAME.into(),
            version: PROTOCOL_VERSION,
            audio: AudioFormat::v1(),
            systems: Vec::new(),
        };
        let frame = Frame {
            kind: FrameKind::Hello,
            payload: serde_json::to_vec(&hello).unwrap(),
        };
        assert_eq!(frame.json::<Hello>(FrameKind::Hello).unwrap(), hello);
    }
}
