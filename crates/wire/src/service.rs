//! What a server offers beyond calls and audio (#251): the systems it
//! decodes, their talkgroup tables, and saving a conversation for
//! investigation (#236). Also the messages for the gateway alone, which
//! no engine implements: authentication (#204) and profile sync (#260).
//!
//! Everything web protocol v1 carried that trunker-wire lacked is here, so
//! a client can speak trunker-wire alone:
//!
//! - [`Hello::systems`](crate::Hello) names each system and whether it
//!   can save conversations ([`SystemInfo`]);
//! - a [`Talkgroups`] event after the hello carries a system's talkgroup
//!   table, in parts that each fit in a frame;
//! - the `investigate` command asks to save a call's conversation, and
//!   the [`InvestigateReply`] event answers the client that asked.
//!
//! A server answers `authenticate` and the profile, user and status
//! commands with an `unsupported` event until it implements them.

use serde::{Deserialize, Serialize};

use crate::CallId;

/// One system a server decodes, as its hello names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SystemInfo {
    /// Operator-assigned system name, as in every event and in
    /// subscription targets.
    pub name: String,
    /// The system's investigate buffer, when it has one; absent when it
    /// cannot save conversations, so `investigate` would be refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub investigate: Option<InvestigateInfo>,
}

/// A system's investigate buffer (#236), as the hello offers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct InvestigateInfo {
    /// Seconds of signal it keeps: how far back a save reaches.
    pub window_s: u32,
}

/// One part of a system's talkgroup table (the engine's `--talkgroups`,
/// a RadioReference CSV export). A table too large for one frame comes
/// in several parts, in order, one event each.
///
/// Part 0 starts a new table for its system: a client drops the names it
/// held for that system and adds each part's talkgroups as they come. The
/// table is whole once part `parts - 1` has arrived. A server with no
/// table for a system sends none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Talkgroups {
    /// Operator-assigned system name.
    pub system: String,
    /// This part's index, from 0.
    pub part: u32,
    /// How many parts the table has; at least 1.
    pub parts: u32,
    /// The talkgroups in this part, ascending by number.
    pub talkgroups: Vec<TalkgroupInfo>,
}

/// One named talkgroup. The text fields are as the table gives them, and
/// empty when it has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TalkgroupInfo {
    /// Talkgroup number.
    #[cfg_attr(test, ts(as = "crate::typescript::TalkgroupId"))]
    pub talkgroup: u32,
    /// Short display name (RadioReference's "Alpha Tag").
    pub alpha_tag: String,
    /// Long description.
    pub description: String,
    /// Service tag, such as "Law Dispatch".
    pub tag: String,
    /// Category: the agency or group, such as "Sheriff".
    pub category: String,
    /// Mode as RadioReference writes it, such as "D" (digital) or "DE"
    /// (digital, encrypted).
    pub mode: String,
}

/// The answer to an `investigate` command, sent to the client that asked
/// alone. The JSON is web protocol v1's `investigate_reply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct InvestigateReply {
    /// The call the command named.
    pub call_id: CallId,
    /// Whether the save started. It goes on gathering until the
    /// talkgroup's conversation ends.
    pub accepted: bool,
    /// When accepted: the save's directory name in the server's
    /// investigation folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub bundle: Option<String>,
    /// When accepted: the talkgroup whose conversation is saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(as = "Option<crate::typescript::TalkgroupId>", optional))]
    pub talkgroup: Option<u32>,
    /// When refused: why, in words for the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<String>,
}

/// What a signed-in user may do, held by the gateway and never read from
/// the token (#204).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Calls and audio.
    Listener,
    /// A listener who also edits shared settings.
    Operator,
    /// Everything, the signal page and raw IQ included.
    Admin,
    /// A role this version does not know; treat it as a listener.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// A user's profile (#260): settings that follow the user across devices,
/// kept by a gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Profile {
    /// The stored version, which a `profile_put` names as its base so
    /// that edits from two devices are not silently lost.
    pub version: u64,
    /// The settings: library, scan lists, priorities and the like, as
    /// the clients define them.
    #[cfg_attr(test, ts(type = "unknown"))]
    pub settings: serde_json::Value,
}

/// A user, as an admin sees them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UserInfo {
    /// The sign-in provider's subject for the user: names them in the
    /// commands, and in the provider's own list of users.
    pub user: String,
    /// What an admin calls them; absent until one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub name: Option<String>,
}

/// Who is connected to a gateway and what it sends, for an admin. All of
/// it is since the gateway started, and kept nowhere. Users are named by
/// the sign-in provider's subject, as in [`UserInfo`]; no addresses.
///
/// Bytes are an estimate of what the network carries, with the overhead of
/// WebSocket, TLS and TCP/IP on every message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct GatewayStatus {
    /// The user asking; absent where there is no signing in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub user: Option<String>,
    /// How long the gateway has run, in milliseconds.
    pub uptime_ms: u64,
    /// Sent to clients, in bytes.
    pub sent_bytes: u64,
    /// Most clients signed in at once.
    pub most_connections: u32,
    /// Connections dropped because the client could not keep up.
    pub too_slow: u32,
    /// The receiver; absent while none is linked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub engine: Option<EngineStatus>,
    /// Every signed-in client, the one connected longest first.
    pub connections: Vec<ConnectionStatus>,
    /// What each user came to, connections still open included.
    pub usage: Vec<UsageStatus>,
}

/// How many clients a gateway had, and what it sent, over the last day or
/// since it started: a sample every `step_ms`, oldest first, in lists of
/// one length. Counts only, kept in memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct GatewayHistory {
    /// Time from one sample to the next, in milliseconds.
    pub step_ms: u64,
    /// How long ago the last one was taken, in milliseconds.
    pub age_ms: u64,
    /// Signed-in clients at each sample.
    pub connections: Vec<u32>,
    /// Of those, the ones subscribed to audio.
    pub audio: Vec<u32>,
    /// Sent in the step before each sample, in bytes as in
    /// [`GatewayStatus`].
    pub sent_bytes: Vec<u64>,
}

/// The receiver linked to a gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EngineStatus {
    /// How long it has been linked, in milliseconds.
    pub linked_ms: u64,
    /// Received from it since, in bytes.
    pub received_bytes: u64,
}

/// One client of a gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ConnectionStatus {
    /// Tells it from the others; unique per gateway run.
    pub id: u64,
    /// Whose it is; absent where there is no signing in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub user: Option<String>,
    /// How long it has been connected, in milliseconds.
    pub connected_ms: u64,
    /// Whether it is subscribed to any audio. Whether anyone hears it, the
    /// gateway cannot tell.
    pub audio: bool,
    /// Sent to it, in bytes.
    pub sent_bytes: u64,
}

/// What one user came to, over all their connections: two devices at once
/// count twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UsageStatus {
    /// The user.
    pub user: String,
    /// Time connected, in milliseconds.
    pub connected_ms: u64,
    /// Of that, time subscribed to audio, in milliseconds.
    pub audio_ms: u64,
    /// Sent to them, in bytes.
    pub sent_bytes: u64,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{AudioFormat, Command, Event, Hello, PROTOCOL_NAME, PROTOCOL_VERSION};

    fn talkgroups() -> Talkgroups {
        Talkgroups {
            system: "demo".into(),
            part: 0,
            parts: 1,
            talkgroups: vec![TalkgroupInfo {
                talkgroup: 4101,
                alpha_tag: "SO Disp".into(),
                description: "Sheriff Dispatch".into(),
                tag: "Law Dispatch".into(),
                category: "Sheriff".into(),
                mode: "D".into(),
            }],
        }
    }

    fn accepted() -> InvestigateReply {
        InvestigateReply {
            call_id: CallId(7),
            accepted: true,
            bundle: Some("2026-12-21T01-02-03Z-tg4101".into()),
            talkgroup: Some(4101),
            reason: None,
        }
    }

    fn refused() -> InvestigateReply {
        InvestigateReply {
            call_id: CallId(7),
            accepted: false,
            bundle: None,
            talkgroup: None,
            reason: Some("the investigate buffer is off".into()),
        }
    }

    fn hello(systems: Vec<SystemInfo>) -> Hello {
        Hello {
            protocol: PROTOCOL_NAME.into(),
            version: PROTOCOL_VERSION,
            audio: AudioFormat::v1(),
            systems,
        }
    }

    #[test]
    fn hello_names_its_systems_and_their_investigate_buffers() {
        let systems = vec![
            SystemInfo {
                name: "demo".into(),
                investigate: Some(InvestigateInfo { window_s: 120 }),
            },
            SystemInfo {
                name: "other".into(),
                investigate: None,
            },
        ];
        let json = serde_json::to_value(hello(systems.clone())).unwrap();
        assert_eq!(
            json["systems"],
            json!([{"name": "demo", "investigate": {"window_s": 120}}, {"name": "other"}])
        );
        assert_eq!(
            serde_json::from_value::<Hello>(json).unwrap(),
            hello(systems)
        );
    }

    #[test]
    fn a_hello_from_an_older_server_names_no_systems() {
        let json = r#"{"protocol":"trunker","version":1,
                       "audio":{"codec":"opus","sample_rate":8000,"channels":1,"frame_ms":20}}"#;
        let decoded: Hello = serde_json::from_str(json).unwrap();
        assert_eq!(decoded, hello(Vec::new()));
        let json = serde_json::to_value(&decoded).unwrap();
        assert!(json.get("systems").is_none(), "{json}");
    }

    #[test]
    fn talkgroups_event_json_shape_is_stable() {
        let event = Event::Talkgroups(talkgroups());
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(
            json,
            json!({
                "type": "talkgroups", "system": "demo", "part": 0, "parts": 1,
                "talkgroups": [{
                    "talkgroup": 4101, "alpha_tag": "SO Disp",
                    "description": "Sheriff Dispatch", "tag": "Law Dispatch",
                    "category": "Sheriff", "mode": "D"
                }]
            })
        );
        assert_eq!(serde_json::from_value::<Event>(json).unwrap(), event);
    }

    #[test]
    fn investigate_reply_is_web_protocol_v1s() {
        let json = serde_json::to_string(&Event::InvestigateReply(accepted())).unwrap();
        assert_eq!(
            json,
            r#"{"type":"investigate_reply","call_id":7,"accepted":true,"bundle":"2026-12-21T01-02-03Z-tg4101","talkgroup":4101}"#
        );
        let json = serde_json::to_string(&Event::InvestigateReply(refused())).unwrap();
        assert_eq!(
            json,
            r#"{"type":"investigate_reply","call_id":7,"accepted":false,"reason":"the investigate buffer is off"}"#
        );
    }

    #[test]
    fn new_events_round_trip() {
        for event in [
            Event::Talkgroups(talkgroups()),
            Event::InvestigateReply(accepted()),
            Event::InvestigateReply(refused()),
            Event::SignedIn { role: Role::Admin },
            Event::AuthFailed {
                reason: "token expired".into(),
            },
            Event::AuthExpired,
            Event::Profile(Profile {
                version: 3,
                settings: json!({"scan_lists": ["Sheriff"]}),
            }),
            Event::ProfileSaved { version: 4 },
            Event::Users {
                users: vec![UserInfo {
                    user: "user-1".into(),
                    name: None,
                }],
            },
            Event::UserProfile {
                user: "user-1".into(),
                profile: Profile {
                    version: 3,
                    settings: json!({"scan_lists": ["Sheriff"]}),
                },
            },
            Event::UserProfileSaved {
                user: "user-1".into(),
                version: 4,
            },
            Event::UserFailed {
                reason: "only an admin can do this".into(),
            },
            Event::GatewayHistory(GatewayHistory {
                step_ms: 60_000,
                age_ms: 0,
                connections: vec![],
                audio: vec![],
                sent_bytes: vec![],
            }),
            Event::GatewayStatus(GatewayStatus {
                user: None,
                uptime_ms: 5_000,
                sent_bytes: 0,
                most_connections: 0,
                too_slow: 0,
                engine: None,
                connections: vec![],
                usage: vec![],
            }),
            Event::ProfileFailed {
                reason: "try again later".into(),
                retry: true,
            },
            Event::Unsupported {
                command: "authenticate".into(),
            },
        ] {
            let json = serde_json::to_vec(&event).unwrap();
            assert_eq!(serde_json::from_slice::<Event>(&json).unwrap(), event);
        }
    }

    #[test]
    fn new_commands_round_trip() {
        for command in [
            Command::Investigate { call_id: CallId(7) },
            Command::Authenticate {
                token: "header.payload.signature".into(),
            },
            Command::ProfileGet,
            Command::UsersGet,
            Command::GatewayStatusGet,
            Command::GatewayHistoryGet,
            Command::UserName {
                user: "user-1".into(),
                name: "Kitchen".into(),
            },
            Command::UserProfileGet {
                user: "user-1".into(),
            },
            Command::UserProfilePut {
                user: "user-1".into(),
                base_version: 3,
                settings: json!({"volume": 0.5}),
            },
            Command::ProfilePut {
                base_version: 3,
                settings: json!({"volume": 0.5}),
            },
        ] {
            let json = serde_json::to_vec(&command).unwrap();
            assert_eq!(serde_json::from_slice::<Command>(&json).unwrap(), command);
        }
    }

    #[test]
    fn investigate_command_json_is_web_protocol_v1s() {
        let command: Command =
            serde_json::from_str(r#"{"type":"investigate","call_id":7}"#).unwrap();
        assert_eq!(command, Command::Investigate { call_id: CallId(7) });
    }

    #[test]
    fn an_investigate_command_without_a_call_is_malformed() {
        assert!(serde_json::from_str::<Command>(r#"{"type":"investigate"}"#).is_err());
    }

    #[test]
    fn reserved_messages_have_stable_names() {
        let names = [
            serde_json::to_value(Event::AuthExpired).unwrap(),
            serde_json::to_value(Event::Unsupported {
                command: "profile_get".into(),
            })
            .unwrap(),
            serde_json::to_value(Command::ProfileGet).unwrap(),
        ];
        assert_eq!(
            names,
            [
                json!({"type": "auth_expired"}),
                json!({"type": "unsupported", "command": "profile_get"}),
                json!({"type": "profile_get"}),
            ]
        );
    }
}
