//! Trunking Signaling Block (TSBK) packet parser.
//!
//! Parses decoded TSBK payloads (12 bytes) into structured fields based
//! on the manufacturer ID (MFID) and opcode. Handles CRC-16 verification
//! and dispatch.
//!
//! The opcode only names a standard message when the MFID is standard
//! ($00, or $01, which is treated like $00 although AABC-E §2.1 does not
//! back that; see [`MFID_STANDARD_ALT`]). Under another MFID the same
//! opcode is a vendor message:
//! the Motorola ($90) group regroup messages are parsed, and every other
//! vendor message is kept as raw bytes.

use std::time::Duration;

use crate::p25::consts::{MFID_MOTOROLA, MFID_STANDARD, MFID_STANDARD_ALT};
use crate::p25::crc;
use crate::p25::error::P25Error;
use crate::p25::ident::{ChannelType, IdentTable};
use crate::p25::service_options::{DataServiceOptions, ServiceOptions};
use crate::p25::system_time::{SyncBroadcast, TimeDateAnnouncement};
use crate::p25::types::{
    ChannelNumber, Dibit, Frequency, LocationRegistrationArea, RfssId, SiteId, SourceId, SystemId,
    SystemServiceClass, TalkgroupId, Wacn,
};

/// TSBK opcode identifying the message type.
///
/// Names are the TIA-102.AABC-E aliases (Tables 4.2-1, 5.2-1 and 6.2-1),
/// and the layouts are the AABC-E figures, checked on SRRCS traffic. An
/// opcode names a standard message only under a standard MFID; see
/// [`TsbkHeader::message_name`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TsbkOpcode {
    /// Group voice channel grant, GRP_V_CH_GRANT (0x00).
    GroupVoiceChannelGrant,
    /// Group voice channel grant update, GRP_V_CH_GRANT_UPDT (0x02).
    GroupVoiceChannelGrantUpdate,
    /// Group voice channel grant update - explicit, GRP_V_CH_GRANT_UPDT_EXP (0x03).
    GroupVoiceChannelGrantUpdateExplicit,
    /// Unit-to-unit voice channel grant, UU_V_CH_GRANT (0x04).
    UnitToUnitVoiceChannelGrant,
    /// Unit-to-unit answer request, UU_ANS_REQ (0x05).
    UnitToUnitAnswerRequest,
    /// Unit-to-unit voice channel grant update, UU_V_CH_GRANT_UPDT (0x06).
    UnitToUnitVoiceChannelGrantUpdate,
    /// Telephone interconnect voice channel grant, TELE_INT_CH_GRANT
    /// (0x08).
    TelephoneInterconnectChannelGrant,
    /// Telephone interconnect voice channel grant update,
    /// TELE_INT_CH_GRANT_UPDT (0x09).
    TelephoneInterconnectChannelGrantUpdate,
    /// SNDCP data channel grant, SN-DATA_CHN_GNT (0x14).
    SndcpDataChannelGrant,
    /// SNDCP data page request, SN-DATA_PAGE_REQ (0x15).
    SndcpDataPageRequest,
    /// SNDCP data channel announcement - explicit, SN-DATA_CHN_ANN_EXP (0x16).
    SndcpDataChannelAnnouncementExplicit,
    /// Radio unit monitor command, RAD_MON_CMD (0x1D).
    RadioUnitMonitorCommand,
    /// Call alert, CALL_ALRT (0x1F).
    CallAlert,
    /// Acknowledge response from the FNE, ACK_RSP_FNE (0x20).
    AcknowledgeResponseFne,
    /// Queued response, QUE_RSP (0x21).
    QueuedResponse,
    /// Extended function command, EXT_FNCT_CMD (0x24).
    ExtendedFunctionCommand,
    /// Deny response, DENY_RSP (0x27).
    DenyResponse,
    /// Group affiliation response, GRP_AFF_RSP (0x28).
    GroupAffiliationResponse,
    /// Secondary control channel broadcast - explicit, SCCB_EXP (0x29).
    SecondaryControlChannelBroadcastExplicit,
    /// Group affiliation query, GRP_AFF_Q (0x2A).
    GroupAffiliationQuery,
    /// Unit registration response, U_REG_RSP (0x2C).
    UnitRegistrationResponse,
    /// Unit deregistration acknowledgement, U_DE_REG_ACK (0x2F).
    UnitDeregistrationAck,
    /// Synchronization broadcast (system time), SYNC_BCST (0x30).
    SynchronizationBroadcast,
    /// Identifier update for TDMA, IDEN_UP_TDMA (0x33).
    IdentifierUpdateTdma,
    /// Identifier update for VHF/UHF bands, IDEN_UP_VU (0x34).
    IdentifierUpdateVu,
    /// Time and date announcement (UTC), TIME_DATE_ANN (0x35).
    TimeDateAnnouncement,
    /// System service broadcast, SYS_SRV_BCST (0x38).
    SystemServiceBroadcast,
    /// Secondary control channel broadcast, SCCB (0x39): the site's
    /// alternate control channels.
    SecondaryControlChannelBroadcast,
    /// RFSS status broadcast, RFSS_STS_BCST (0x3A): the current control
    /// channel and site identity.
    RfssStatusBroadcast,
    /// Network status broadcast, NET_STS_BCST (0x3B): WACN and system ID.
    NetworkStatusBroadcast,
    /// Adjacent site status broadcast, ADJ_STS_BCST (0x3C).
    AdjacentStatusBroadcast,
    /// Identifier update, IDEN_UP (0x3D): maps channel identifiers to
    /// frequencies.
    IdentifierUpdate,
    /// Unknown opcode.
    Unknown(u8),
}

impl TsbkOpcode {
    /// Parse an opcode from the 6-bit value in byte 0 of a TSBK.
    pub fn from_bits(bits: u8) -> Self {
        match bits & 0x3F {
            0x00 => Self::GroupVoiceChannelGrant,
            0x02 => Self::GroupVoiceChannelGrantUpdate,
            0x03 => Self::GroupVoiceChannelGrantUpdateExplicit,
            0x04 => Self::UnitToUnitVoiceChannelGrant,
            0x05 => Self::UnitToUnitAnswerRequest,
            0x06 => Self::UnitToUnitVoiceChannelGrantUpdate,
            0x08 => Self::TelephoneInterconnectChannelGrant,
            0x09 => Self::TelephoneInterconnectChannelGrantUpdate,
            0x14 => Self::SndcpDataChannelGrant,
            0x15 => Self::SndcpDataPageRequest,
            0x16 => Self::SndcpDataChannelAnnouncementExplicit,
            0x1D => Self::RadioUnitMonitorCommand,
            0x1F => Self::CallAlert,
            0x20 => Self::AcknowledgeResponseFne,
            0x21 => Self::QueuedResponse,
            0x24 => Self::ExtendedFunctionCommand,
            0x27 => Self::DenyResponse,
            0x28 => Self::GroupAffiliationResponse,
            0x29 => Self::SecondaryControlChannelBroadcastExplicit,
            0x2A => Self::GroupAffiliationQuery,
            0x2C => Self::UnitRegistrationResponse,
            0x2F => Self::UnitDeregistrationAck,
            0x30 => Self::SynchronizationBroadcast,
            0x33 => Self::IdentifierUpdateTdma,
            0x34 => Self::IdentifierUpdateVu,
            0x35 => Self::TimeDateAnnouncement,
            0x38 => Self::SystemServiceBroadcast,
            0x39 => Self::SecondaryControlChannelBroadcast,
            0x3A => Self::RfssStatusBroadcast,
            0x3B => Self::NetworkStatusBroadcast,
            0x3C => Self::AdjacentStatusBroadcast,
            0x3D => Self::IdentifierUpdate,
            other => Self::Unknown(other),
        }
    }

    /// Return the opcode name as a string for JSON output.
    pub fn name(&self) -> &'static str {
        match self {
            Self::GroupVoiceChannelGrant => "GRP_V_CH_GRANT",
            Self::GroupVoiceChannelGrantUpdate => "GRP_V_CH_GRANT_UPDT",
            Self::GroupVoiceChannelGrantUpdateExplicit => "GRP_V_CH_GRANT_UPDT_EXP",
            Self::UnitToUnitVoiceChannelGrant => "UU_V_CH_GRANT",
            Self::UnitToUnitAnswerRequest => "UU_ANS_REQ",
            Self::UnitToUnitVoiceChannelGrantUpdate => "UU_V_CH_GRANT_UPDT",
            Self::TelephoneInterconnectChannelGrant => "TELE_INT_CH_GRANT",
            Self::TelephoneInterconnectChannelGrantUpdate => "TELE_INT_CH_GRANT_UPDT",
            Self::SndcpDataChannelGrant => "SN-DATA_CHN_GNT",
            Self::SndcpDataPageRequest => "SN-DATA_PAGE_REQ",
            Self::SndcpDataChannelAnnouncementExplicit => "SN-DATA_CHN_ANN_EXP",
            Self::RadioUnitMonitorCommand => "RAD_MON_CMD",
            Self::CallAlert => "CALL_ALRT",
            Self::AcknowledgeResponseFne => "ACK_RSP_FNE",
            Self::QueuedResponse => "QUE_RSP",
            Self::ExtendedFunctionCommand => "EXT_FNCT_CMD",
            Self::DenyResponse => "DENY_RSP",
            Self::GroupAffiliationResponse => "GRP_AFF_RSP",
            Self::SecondaryControlChannelBroadcastExplicit => "SCCB_EXP",
            Self::GroupAffiliationQuery => "GRP_AFF_Q",
            Self::UnitRegistrationResponse => "U_REG_RSP",
            Self::UnitDeregistrationAck => "U_DE_REG_ACK",
            Self::SynchronizationBroadcast => "SYNC_BCST",
            Self::IdentifierUpdateTdma => "IDEN_UP_TDMA",
            Self::IdentifierUpdateVu => "IDEN_UP_VU",
            Self::TimeDateAnnouncement => "TIME_DATE_ANN",
            Self::SystemServiceBroadcast => "SYS_SRV_BCST",
            Self::SecondaryControlChannelBroadcast => "SCCB",
            Self::RfssStatusBroadcast => "RFSS_STS_BCST",
            Self::NetworkStatusBroadcast => "NET_STS_BCST",
            Self::AdjacentStatusBroadcast => "ADJ_STS_BCST",
            Self::IdentifierUpdate => "IDEN_UP",
            Self::Unknown(_) => UNKNOWN_MESSAGE_NAME,
        }
    }

    /// Return the raw 6-bit opcode value.
    pub fn raw(&self) -> u8 {
        match self {
            Self::GroupVoiceChannelGrant => 0x00,
            Self::GroupVoiceChannelGrantUpdate => 0x02,
            Self::GroupVoiceChannelGrantUpdateExplicit => 0x03,
            Self::UnitToUnitVoiceChannelGrant => 0x04,
            Self::UnitToUnitAnswerRequest => 0x05,
            Self::UnitToUnitVoiceChannelGrantUpdate => 0x06,
            Self::TelephoneInterconnectChannelGrant => 0x08,
            Self::TelephoneInterconnectChannelGrantUpdate => 0x09,
            Self::SndcpDataChannelGrant => 0x14,
            Self::SndcpDataPageRequest => 0x15,
            Self::SndcpDataChannelAnnouncementExplicit => 0x16,
            Self::RadioUnitMonitorCommand => 0x1D,
            Self::CallAlert => 0x1F,
            Self::AcknowledgeResponseFne => 0x20,
            Self::QueuedResponse => 0x21,
            Self::ExtendedFunctionCommand => 0x24,
            Self::DenyResponse => 0x27,
            Self::GroupAffiliationResponse => 0x28,
            Self::SecondaryControlChannelBroadcastExplicit => 0x29,
            Self::GroupAffiliationQuery => 0x2A,
            Self::UnitRegistrationResponse => 0x2C,
            Self::UnitDeregistrationAck => 0x2F,
            Self::SynchronizationBroadcast => 0x30,
            Self::IdentifierUpdateTdma => 0x33,
            Self::IdentifierUpdateVu => 0x34,
            Self::TimeDateAnnouncement => 0x35,
            Self::SystemServiceBroadcast => 0x38,
            Self::SecondaryControlChannelBroadcast => 0x39,
            Self::RfssStatusBroadcast => 0x3A,
            Self::NetworkStatusBroadcast => 0x3B,
            Self::AdjacentStatusBroadcast => 0x3C,
            Self::IdentifierUpdate => 0x3D,
            Self::Unknown(v) => *v,
        }
    }
}

/// Message name for a TSBK whose (MFID, opcode) pair is not recognised.
const UNKNOWN_MESSAGE_NAME: &str = "UNKNOWN";

/// Message name for a protected TSBK, whose opcode is encrypted.
const PROTECTED_MESSAGE_NAME: &str = "PROTECTED";

/// Octet 0 bit 7: last block (LB) (TIA-102.AABC-E §2.1, Figure 2.1-1).
const LAST_BLOCK_FLAG: u8 = 0x80;
/// Octet 0 bit 6: protected (P) (TIA-102.AABC-E §2.1).
const PROTECTED_FLAG: u8 = 0x40;
/// Octet 0 bits 5-0: opcode (TIA-102.AABC-E §2.1).
const OPCODE_MASK: u8 = 0x3F;

/// The inbound opcode of EMRG_ALRM_REQ, %100111 (TIA-102.AABC-E §6.1.6):
/// an ACK_RSP_FNE with this service type acknowledges an emergency alarm.
pub const SERVICE_TYPE_EMERGENCY_ALARM: u8 = 0x27;

/// Motorola (MFID $90) group regroup messages, the only vendor messages
/// parsed into typed payloads.
///
/// No public text defines them; the layouts rest on SRRCS traffic (#173,
/// #174). Every MOT_GRG_ADD_CMD supergroup is the supergroup of later
/// MOT_GRG_CN_GRANT and _UPDT grants, whose channels carry that
/// supergroup's calls, and the ADD slots hold only its talkgroups,
/// repeating an ID to fill unused slots. MOT_GRG_DEL_CMD rests on the RUSH
/// gold recording (#174): two regroupings of one talkgroup each end with
/// three 0x01/$90 TSBKs, 0.3 to 0.5 s after the last ADD, in the ADD
/// layout and naming the same supergroup and talkgroups; the system then
/// grants that talkgroup with standard grants. Other decoders were
/// compared on behaviour only (CLAUDE.md clean room).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MotorolaGroupRegroupOpcode {
    /// Group regroup add command, MOT_GRG_ADD_CMD (0x00).
    Add,
    /// Group regroup delete command, MOT_GRG_DEL_CMD (0x01).
    Delete,
    /// Group regroup channel grant, MOT_GRG_CN_GRANT (0x02).
    ChannelGrant,
    /// Group regroup channel grant update, MOT_GRG_CN_GRANT_UPDT (0x03).
    ChannelGrantUpdate,
}

impl MotorolaGroupRegroupOpcode {
    /// The Motorola message for a 6-bit opcode, or `None` when it is not
    /// one that is parsed.
    fn from_raw(opcode: u8) -> Option<Self> {
        match opcode {
            0x00 => Some(Self::Add),
            0x01 => Some(Self::Delete),
            0x02 => Some(Self::ChannelGrant),
            0x03 => Some(Self::ChannelGrantUpdate),
            _ => None,
        }
    }

    /// The message name for JSON output.
    fn name(self) -> &'static str {
        match self {
            Self::Add => "MOT_GRG_ADD_CMD",
            Self::Delete => "MOT_GRG_DEL_CMD",
            Self::ChannelGrant => "MOT_GRG_CN_GRANT",
            Self::ChannelGrantUpdate => "MOT_GRG_CN_GRANT_UPDT",
        }
    }
}

/// Common TSBK header fields extracted from the first two bytes.
#[derive(Debug, Clone, Copy)]
pub struct TsbkHeader {
    /// Whether this is the last TSBK in the TSDU.
    pub last_block: bool,
    /// Protected (P = 1): the opcode and arguments are encrypted
    /// (TIA-102.AABB-B §5.2), so the opcode names nothing.
    pub protected: bool,
    /// Opcode bits. Names a standard message only when
    /// [`manufacturer_id`](Self::manufacturer_id) is standard and the
    /// TSBK is not protected; see [`message_name`](Self::message_name).
    pub opcode: TsbkOpcode,
    /// Manufacturer ID ($00 and $01 = standard, $90 = Motorola).
    pub manufacturer_id: u8,
}

impl TsbkHeader {
    /// Whether the MFID selects the standard TIA-102 message layouts.
    fn is_standard(&self) -> bool {
        matches!(self.manufacturer_id, MFID_STANDARD | MFID_STANDARD_ALT)
    }

    /// The parsed Motorola group regroup message this header names, if any.
    fn motorola_opcode(&self) -> Option<MotorolaGroupRegroupOpcode> {
        if self.manufacturer_id != MFID_MOTOROLA {
            return None;
        }
        MotorolaGroupRegroupOpcode::from_raw(self.opcode.raw())
    }

    /// The message name for JSON output, from the (MFID, opcode) pair.
    ///
    /// A protected TSBK is "PROTECTED" whatever its MFID. Otherwise,
    /// standard MFIDs give the standard opcode name, the parsed Motorola
    /// messages give their `MOT_` name, and anything else is "UNKNOWN".
    pub fn message_name(&self) -> &'static str {
        if self.protected {
            return PROTECTED_MESSAGE_NAME;
        }
        if self.is_standard() {
            return self.opcode.name();
        }
        self.motorola_opcode()
            .map_or(UNKNOWN_MESSAGE_NAME, MotorolaGroupRegroupOpcode::name)
    }
}

/// Parsed TSBK message with opcode-specific payload.
#[derive(Debug, Clone)]
pub struct Tsbk {
    /// Common header fields.
    pub header: TsbkHeader,
    /// Opcode-specific parsed payload.
    pub payload: TsbkPayload,
}

/// Opcode-specific TSBK payload data.
#[derive(Debug, Clone)]
pub enum TsbkPayload {
    /// Group voice channel grant (GRP_V_CH_GRANT, 0x00).
    GroupVoiceChannelGrant {
        /// Service options (AABC-E §2.3.24).
        service_options: ServiceOptions,
        /// Channel to tune to.
        channel: ChannelNumber,
        /// Talkgroup for the conversation.
        talkgroup: TalkgroupId,
        /// Unit that initiated the conversation.
        source: SourceId,
    },
    /// Group voice channel grant update (two channel/talkgroup pairs).
    GroupVoiceChannelGrantUpdate {
        /// First channel.
        channel_a: ChannelNumber,
        /// First talkgroup.
        talkgroup_a: TalkgroupId,
        /// Second channel.
        channel_b: ChannelNumber,
        /// Second talkgroup.
        talkgroup_b: TalkgroupId,
    },
    /// Group voice channel grant update - explicit (transmit and receive
    /// channels, AABC-E §4.2.3).
    GroupVoiceChannelGrantUpdateExplicit {
        /// Service options (AABC-E §2.3.24).
        service_options: ServiceOptions,
        /// Channel (T): the FNE transmit channel, the one to listen to.
        transmit_channel: ChannelNumber,
        /// Channel (R): the FNE receive channel (the subscriber uplink),
        /// or $FFFF for the implicit pair of Channel (T).
        receive_channel: ChannelNumber,
        /// Talkgroup.
        talkgroup: TalkgroupId,
    },
    /// Unit-to-unit voice channel grant (UU_V_CH_GRANT, 0x04): a private
    /// call between two units keyed up on a channel.
    UnitToUnitVoiceChannelGrant(UnitToUnitGrant),
    /// Unit-to-unit voice channel grant update (UU_V_CH_GRANT_UPDT, 0x06).
    UnitToUnitVoiceChannelGrantUpdate(UnitToUnitGrant),
    /// Telephone interconnect voice channel grant (TELE_INT_CH_GRANT, 0x08).
    TelephoneInterconnectChannelGrant(TelephoneGrant),
    /// Unit-to-unit answer request.
    UnitToUnitAnswerRequest {
        /// Service options (AABC-E §2.3.24).
        service_options: ServiceOptions,
        /// Target (destination) unit.
        target: SourceId,
        /// Source unit.
        source: SourceId,
    },
    /// Telephone interconnect voice channel grant update
    /// (TELE_INT_CH_GRANT_UPDT, 0x09).
    TelephoneInterconnectChannelGrantUpdate(TelephoneGrant),
    /// SNDCP data channel grant (SN-DATA_CHN_GNT, 0x14).
    SndcpDataChannelGrant {
        /// Data service options (AABC-E §2.3.12).
        service_options: DataServiceOptions,
        /// Channel (T): the FNE transmit (outbound) data channel.
        transmit_channel: ChannelNumber,
        /// Channel (R): the FNE receive (inbound) data channel, or $FFFF
        /// for the implicit pair of Channel (T).
        receive_channel: ChannelNumber,
        /// Target unit.
        target: SourceId,
    },
    /// SNDCP data page request (SN-DATA_PAGE_REQ, 0x15, AABC-E §5.2.6):
    /// tells a unit that data service involving the NSAPI was requested.
    SndcpDataPageRequest {
        /// Data service options (AABC-E §2.3.12), with the NSAPI.
        service_options: DataServiceOptions,
        /// Data access control value.
        data_access_control: u16,
        /// The paged unit.
        target: SourceId,
    },
    /// Radio unit monitor command (RAD_MON_CMD, 0x1D, AABC-E §6.2.24.1):
    /// a unit is told to key up so another can monitor it.
    RadioUnitMonitorCommand {
        /// How long the monitored unit transmits; zero does not key it.
        transmit_time: Duration,
        /// SM: silent mode.
        silent: bool,
        /// TX Mult (0-3): multiplies a time stored in the monitored unit;
        /// zero does not key it.
        transmit_multiplier: u8,
        /// The unit that wishes to monitor.
        source: SourceId,
        /// The unit to be monitored.
        target: SourceId,
    },
    /// Call alert (CALL_ALRT, 0x1F, AABC-E §6.2.4.1): a request for the
    /// target unit to call the source unit.
    CallAlert {
        /// The alerted unit.
        target: SourceId,
        /// The unit asking to be called.
        source: SourceId,
    },
    /// SNDCP data channel announcement - explicit (SN-DATA_CHN_ANN_EXP,
    /// 0x16): the site's packet data channel.
    SndcpDataChannelAnnouncementExplicit {
        /// Data service options (AABC-E §2.3.12).
        service_options: DataServiceOptions,
        /// Autonomous access (AA): units may send data without a grant.
        /// The channel fields are valid only when this is set (§5.2.7).
        autonomous_access: bool,
        /// Requested access (RA): units may request access to the channel.
        requested_access: bool,
        /// Channel (T): the FNE transmit (outbound) data channel.
        transmit_channel: ChannelNumber,
        /// Channel (R): the FNE receive (inbound) data channel, or $FFFF
        /// for the implicit pair of Channel (T).
        receive_channel: ChannelNumber,
        /// Data access control value.
        data_access_control: u16,
    },
    /// Acknowledge response from the FNE (ACK_RSP_FNE, 0x20).
    AcknowledgeResponseFne {
        /// Service type (inbound opcode) being acknowledged;
        /// [`SERVICE_TYPE_EMERGENCY_ALARM`] for an emergency alarm.
        service_type: u8,
        /// The source unit, or the target's WACN and system ID, from the
        /// Additional Information; `None` when AIV = 0, as the field is
        /// then to be ignored (AABC-E §2.3.2, §6.2.1).
        address: Option<AcknowledgedAddress>,
        /// Target unit (its Target ID when the address is a system).
        target: SourceId,
    },
    /// Queued response (QUE_RSP, 0x21, AABC-E §6.2.14): a service that
    /// cannot be granted yet.
    QueuedResponse(ServiceResponse),
    /// Extended function command (EXT_FNCT_CMD, 0x24, AABC-E §6.2.6.1).
    ExtendedFunctionCommand {
        /// The function: its class and operand.
        function: ExtendedFunction,
        /// The arguments (octets 4-6) as one 24-bit value: for a unit
        /// control command, the source address (or the target's, for an
        /// acknowledgement).
        arguments: u32,
        /// The unit the command is for.
        target: SourceId,
    },
    /// Deny response (DENY_RSP, 0x27, AABC-E §6.2.5).
    DenyResponse(ServiceResponse),
    /// Identifier update: IDEN_UP (0x3D), IDEN_UP_VU (0x34) or
    /// IDEN_UP_TDMA (0x33).
    IdentifierUpdate {
        /// 4-bit identifier.
        identifier: u8,
        /// Channel bandwidth in hertz, or `None` when the field holds a
        /// reserved value. From BW (IDEN_UP), BW VU (IDEN_UP_VU) or the
        /// Channel Type (IDEN_UP_TDMA).
        bandwidth: Option<u32>,
        /// SU transmit offset in hertz (uplink minus downlink), or `None`
        /// when the identifier has no transmit offset (explicit channels
        /// only).
        transmit_offset: Option<i64>,
        /// Channel spacing in hertz.
        channel_spacing: u32,
        /// SU receive base frequency in hertz.
        base_frequency: u64,
        /// The Channel Type (IDEN_UP_TDMA only).
        channel_type: Option<ChannelType>,
    },
    /// Group affiliation response.
    GroupAffiliationResponse {
        /// Local/global flag (0=local, 1=global).
        local_global: u8,
        /// Group affiliation value.
        group_affiliation_value: u8,
        /// Announcement group address.
        announcement_group: TalkgroupId,
        /// Group address.
        group: TalkgroupId,
        /// Target unit.
        target: SourceId,
    },
    /// Unit registration response.
    UnitRegistrationResponse {
        /// Response value (0=accept, 1=fail, 2=deny, 3=refuse).
        response: u8,
        /// System identifier.
        system_id: SystemId,
        /// Source identifier.
        source_id: SourceId,
        /// Source address.
        source_address: SourceId,
    },
    /// Group affiliation query (GRP_AFF_Q, 0x2A, AABC-E §6.2.7.1): asks
    /// the target unit for its group affiliation.
    GroupAffiliationQuery {
        /// The queried unit.
        target: SourceId,
        /// The unit asking.
        source: SourceId,
    },
    /// Unit deregistration acknowledgement.
    UnitDeregistrationAck {
        /// WACN identifier.
        wacn: Wacn,
        /// System identifier.
        system_id: SystemId,
        /// Source unit.
        source: SourceId,
    },
    /// Synchronization broadcast (SYNC_BCST, 0x30): the system time, in
    /// a time base the standard leaves open.
    SynchronizationBroadcast(SyncBroadcast),
    /// Time and date announcement (TIME_DATE_ANN, 0x35): UTC.
    TimeDateAnnouncement(TimeDateAnnouncement),
    /// Secondary control channel broadcast (SCCB, 0x39): two of the
    /// site's alternate control channels.
    SecondaryControlChannelBroadcast {
        /// RF subsystem identifier.
        rfss_id: RfssId,
        /// Site identifier.
        site_id: SiteId,
        /// The two announced channels. A slot whose service class is
        /// empty or whose channel is 0 is unused.
        channels: [SecondaryControlChannel; 2],
    },
    /// Secondary control channel broadcast - explicit (SCCB_EXP, 0x29,
    /// AABC-E §6.2.28): one alternate control channel as an explicit pair.
    SecondaryControlChannelBroadcastExplicit {
        /// RF subsystem identifier.
        rfss_id: RfssId,
        /// Site identifier.
        site_id: SiteId,
        /// Channel (T), the FNE transmit (the frequency to listen to), and
        /// the services it offers.
        channel: SecondaryControlChannel,
        /// Channel (R), the FNE receive (the subscriber uplink).
        receive_channel: ChannelNumber,
    },
    /// System service broadcast (SYS_SRV_BCST, 0x38, AABC-E §6.2.19).
    SystemServiceBroadcast {
        /// T(wuid_validity), raw: how long a WUID stays valid.
        wuid_validity: WuidValidity,
        /// System services available now (24-bit field, b1 = MSB; Tables
        /// 6.2.19-1 and 6.2.19-2).
        services_available: u32,
        /// System services the site is equipped for.
        services_supported: u32,
        /// The lowest service request priority processed now (1-7, as in
        /// the Service Options priority; AABC-E §2.3.24). The reserved
        /// %000 (Table 2.3.24-1) is shown as sent.
        request_priority_level: u8,
    },
    /// Network status broadcast (NET_STS_BCST, 0x3B, AABC-E §6.2.11).
    NetworkStatusBroadcast {
        /// Location Registration Area of the site.
        lra: LocationRegistrationArea,
        /// Wide Area Communication Network identifier.
        wacn: Wacn,
        /// System identifier.
        system_id: SystemId,
        /// Control channel.
        channel: ChannelNumber,
        /// Services the control channel offers.
        service_class: SystemServiceClass,
    },
    /// RFSS status broadcast (RFSS_STS_BCST, 0x3A, AABC-E §6.2.15).
    RfssStatusBroadcast {
        /// Location Registration Area of the site.
        lra: LocationRegistrationArea,
        /// The R and A flags of octet 3.
        flags: RfssStatusFlags,
        /// System identifier.
        system_id: SystemId,
        /// RF subsystem identifier.
        rfss_id: RfssId,
        /// Site identifier.
        site_id: SiteId,
        /// Control channel.
        channel: ChannelNumber,
        /// Services the control channel offers.
        service_class: SystemServiceClass,
    },
    /// Adjacent site status broadcast (ADJ_STS_BCST, 0x3C, AABC-E §6.2.2).
    AdjacentStatusBroadcast {
        /// Location Registration Area of the adjacent site.
        lra: LocationRegistrationArea,
        /// The C, F, V and A flags of octet 3.
        flags: AdjacentSiteFlags,
        /// System identifier.
        system_id: SystemId,
        /// RF subsystem identifier.
        rfss_id: RfssId,
        /// Site identifier.
        site_id: SiteId,
        /// Control channel.
        channel: ChannelNumber,
        /// Services the adjacent site's control channel offers.
        service_class: SystemServiceClass,
    },
    /// Motorola group regroup add command (MOT_GRG_ADD_CMD, 0x00/$90):
    /// patches talkgroups into a supergroup. Carries no channel.
    MotorolaGroupRegroupAdd {
        /// Supergroup the talkgroups are patched into.
        supergroup: TalkgroupId,
        /// Patched talkgroups exactly as transmitted. Slots may repeat a
        /// talkgroup or hold the supergroup itself.
        talkgroups: [TalkgroupId; 3],
    },
    /// Motorola group regroup delete command (MOT_GRG_DEL_CMD, 0x01/$90):
    /// takes talkgroups out of a supergroup. Same layout as the add
    /// command; carries no channel.
    MotorolaGroupRegroupDelete {
        /// Supergroup the talkgroups are taken out of.
        supergroup: TalkgroupId,
        /// Talkgroups taken out, exactly as transmitted. Slots may repeat
        /// a talkgroup or hold the supergroup itself.
        talkgroups: [TalkgroupId; 3],
    },
    /// Motorola group regroup channel grant (MOT_GRG_CN_GRANT, 0x02/$90):
    /// a supergroup call keyed up on a channel.
    MotorolaGroupRegroupChannelGrant {
        /// Octet 2, raw. It sits where standard grants carry service
        /// options, but no public text defines this vendor message, so
        /// it is not interpreted (on SRRCS it reads as the reserved
        /// priority 0 under the AABC-E §2.3.24 layout).
        service_options: u8,
        /// Channel to tune to.
        channel: ChannelNumber,
        /// Supergroup for the conversation, used as its talkgroup.
        supergroup: TalkgroupId,
        /// Unit that initiated the conversation.
        source: SourceId,
    },
    /// Motorola group regroup channel grant update (MOT_GRG_CN_GRANT_UPDT,
    /// 0x03/$90): two channel/supergroup pairs in use.
    MotorolaGroupRegroupChannelGrantUpdate {
        /// First channel.
        channel_a: ChannelNumber,
        /// First supergroup.
        supergroup_a: TalkgroupId,
        /// Second channel.
        channel_b: ChannelNumber,
        /// Second supergroup.
        supergroup_b: TalkgroupId,
    },
    /// A protected TSBK (P = 1): its opcode and arguments are encrypted,
    /// so they are not decoded (TIA-102.AABB-B §5.2).
    Protected {
        /// Raw argument bytes (2..10), as transmitted.
        data: [u8; 8],
    },
    /// Unknown or unhandled (MFID, opcode) pair (raw payload bytes).
    Unknown {
        /// Raw payload bytes (2..10).
        data: [u8; 8],
    },
    /// An unparsed standard message whose argument bytes are dropped, not
    /// kept: see [`WITHHELD_STANDARD_OPCODES`]. Its name is UNKNOWN.
    Withheld,
}

/// The address in an ACK_RSP_FNE, chosen by its extended address (EX) flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcknowledgedAddress {
    /// EX=0: a unit address.
    Unit(SourceId),
    /// EX=1: a WACN and system ID.
    System {
        /// Wide Area Communication Network identifier.
        wacn: Wacn,
        /// System identifier.
        system_id: SystemId,
    },
}

/// A telephone interconnect channel grant or grant update, abbreviated
/// format (TELE_INT_CH_GRANT, AABC-E §4.2.6.1; TELE_INT_CH_GRANT_UPDT,
/// §4.2.9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelephoneGrant {
    /// Service options (AABC-E §2.3.24).
    pub service_options: ServiceOptions,
    /// Channel to tune to.
    pub channel: ChannelNumber,
    /// Call timer: how long the call may hold the channel, or `None` when
    /// the system does not say ($0000, AABC-E §2.3.8).
    pub call_timer: Option<Duration>,
    /// The subscriber on the call: its source address, or its target
    /// address when the call is PSTN-initiated. The TSBK does not say
    /// which (the notes to Figures 4.2.6-1 and 4.2.9-1).
    pub unit: SourceId,
}

/// A unit-to-unit voice channel grant or grant update, abbreviated format
/// (UU_V_CH_GRANT, AABC-E §4.2.5.1; UU_V_CH_GRANT_UPDT, §4.2.8.1). It
/// carries no service options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitToUnitGrant {
    /// Channel to tune to.
    pub channel: ChannelNumber,
    /// The receiving unit.
    pub target: SourceId,
    /// The transmitting unit.
    pub source: SourceId,
}

/// An Extended Function's class and operand (TIA-102.AABC-E §2.3.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtendedFunction {
    /// Class: the kind of function ($00 unit control commands).
    pub class: u8,
    /// Operand: the function within the class.
    pub operand: u8,
}

/// Extended Function class $00: unit control commands (AABC-E Table
/// 2.3.15-1). The other classes hold only reserved operands.
const EXTENDED_FUNCTION_CLASS_UNIT_CONTROL: u8 = 0x00;

impl ExtendedFunction {
    /// The function's name, or `None` for a reserved class or operand
    /// (AABC-E Table 2.3.15-1).
    pub fn name(self) -> Option<&'static str> {
        if self.class != EXTENDED_FUNCTION_CLASS_UNIT_CONTROL {
            return None;
        }
        match self.operand {
            0x00 => Some("RADIO_CHECK"),
            0x7D => Some("RADIO_DETACH"),
            0x7E => Some("RADIO_UNINHIBIT"),
            0x7F => Some("RADIO_INHIBIT"),
            0x80 => Some("RADIO_CHECK_ACK"),
            0xFD => Some("RADIO_DETACH_ACK"),
            0xFE => Some("RADIO_UNINHIBIT_ACK"),
            0xFF => Some("RADIO_INHIBIT_ACK"),
            _ => None,
        }
    }
}

/// The T(wuid_validity) octet of a SYS_SRV_BCST: how long a working unit
/// ID assigned at registration stays valid (AABC-E §6.2.19).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WuidValidity(u8);

/// The T(wuid_validity) value meaning the WUID validity timer is off.
const WUID_VALIDITY_INFINITE: u8 = 0xFF;
/// The validity every T(wuid_validity) adds to, in minutes (4 hours).
const WUID_VALIDITY_BASE_MINUTES: u64 = 240;
/// The step of T(wuid_validity), in minutes.
const WUID_VALIDITY_STEP_MINUTES: u64 = 30;

impl WuidValidity {
    /// Create one from its octet.
    pub fn new(raw: u8) -> Self {
        Self(raw)
    }

    /// The raw octet.
    pub fn raw(self) -> u8 {
        self.0
    }

    /// The validity in minutes: 4 hours plus 30 minutes per step, or
    /// `None` when the timer is disabled ($FF, "infinity").
    pub fn minutes(self) -> Option<u64> {
        (self.0 != WUID_VALIDITY_INFINITE)
            .then(|| WUID_VALIDITY_BASE_MINUTES + u64::from(self.0) * WUID_VALIDITY_STEP_MINUTES)
    }
}

/// The fields DENY_RSP and QUE_RSP share (AABC-E §6.2.5, §6.2.14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceResponse {
    /// Service type: the inbound opcode of the service denied or queued.
    pub service_type: u8,
    /// Reason code (AABC-E Annex B for DENY_RSP, Annex C for QUE_RSP).
    pub reason: u8,
    /// The Additional Information (octets 4-6), as the service type
    /// lays it out.
    pub additional: ResponseInfo,
    /// The unit that requested the service.
    pub target: SourceId,
}

/// The Additional Information of a DENY_RSP or QUE_RSP, whose layout
/// depends on the audience of the service (AABC-E §6.2.5, §6.2.14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseInfo {
    /// AIV = 0: the field is to be ignored (AABC-E §2.3.2).
    NotValid,
    /// A group audience service: the call options and the group.
    Group {
        /// Call options applied to the service (octet 4), raw.
        call_options: u8,
        /// The group (talkgroup) the call was for.
        talkgroup: TalkgroupId,
    },
    /// An individual audience service: the unit the call was for.
    Unit(SourceId),
    /// A telephone interconnect service, in a QUE_RSP: the expected time
    /// in the queue.
    QueueTime(Duration),
    /// AIV = 1 under a service type with no layout here: the raw octets.
    Unknown([u8; 3]),
}

impl ResponseInfo {
    /// Whether the AIV flag was set.
    pub fn is_valid(&self) -> bool {
        !matches!(self, Self::NotValid)
    }
}

/// The R and A flags of an RFSS_STS_BCST (AABC-E §6.2.15.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RfssStatusFlags {
    /// R: a roaming unit re-accesses voice channels through the control
    /// channel (`false`: through the voice channel).
    pub roamer_reaccess_control: bool,
    /// A: the site has an active network connection to the RFSS
    /// controller.
    pub network_active: bool,
}

/// The C, F, V and A flags of an ADJ_STS_BCST (AABC-E §6.2.2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdjacentSiteFlags {
    /// C: the broadcast advertises a conventional channel.
    pub conventional: bool,
    /// F: the adjacent site is in a failure condition.
    pub failure: bool,
    /// V: the information is known to be current. When clear, the site is
    /// not communicating with the adjacent site, and the rest is the last
    /// known data.
    pub valid: bool,
    /// A: the adjacent site has an active network connection to the RFSS
    /// controller.
    pub network_active: bool,
}

/// An alternate control channel and its System Service Class: one of
/// SCCB's two slots, or SCCB_EXP's Channel (T).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecondaryControlChannel {
    /// The alternate control channel.
    pub channel: ChannelNumber,
    /// Services the channel offers.
    pub service_class: SystemServiceClass,
}

impl SecondaryControlChannel {
    /// Whether the slot names a channel. A slot with channel 0 or an
    /// empty service class only fills the message.
    pub fn is_used(self) -> bool {
        self.channel.value() != 0 && !self.service_class.is_empty()
    }
}

/// Control channel frequencies a TSBK announces for the site sending it.
///
/// RFSS_STS_BCST gives the current control channel, SCCB up to two
/// alternates (unused slots skipped, a repeated slot given once) and
/// SCCB_EXP one, by its Channel (T).
/// Channels whose identifier is not yet in `ident_table` are left out,
/// and every other message gives none.
///
/// This does not check the site: compare the SCCB's or SCCB_EXP's
/// `rfss_id` and `site_id` with the site being followed before using its
/// channels.
pub fn alternate_control_channels(tsbk: &Tsbk, ident_table: &IdentTable) -> Vec<Frequency> {
    let channels = match &tsbk.payload {
        TsbkPayload::RfssStatusBroadcast { channel, .. } => vec![*channel],
        TsbkPayload::SecondaryControlChannelBroadcast { channels, .. } => channels
            .iter()
            .filter(|slot| slot.is_used())
            .map(|slot| slot.channel)
            .collect(),
        TsbkPayload::SecondaryControlChannelBroadcastExplicit { channel, .. } => {
            if channel.is_used() {
                vec![channel.channel]
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    };
    let mut frequencies: Vec<Frequency> = channels
        .into_iter()
        .filter_map(|channel| ident_table.resolve_frequency(channel))
        .collect();
    frequencies.dedup();
    frequencies
}

/// Parse a 12-byte TSBK, verifying CRC and extracting fields.
pub fn parse(data: &[u8; 12]) -> Result<Tsbk, P25Error> {
    let computed_crc = crc::crc16(&data[..10]);
    let stored_crc = u16::from_be_bytes([data[10], data[11]]);

    if computed_crc != stored_crc {
        return Err(P25Error::CrcMismatch {
            expected: stored_crc,
            actual: computed_crc,
        });
    }

    let header = parse_header(data);
    let payload = parse_payload(&header, data);

    Ok(Tsbk { header, payload })
}

/// Parse a 12-byte TSBK without CRC verification.
///
/// Useful when CRC has already been checked or for testing.
pub fn parse_unchecked(data: &[u8; 12]) -> Tsbk {
    let header = parse_header(data);
    let payload = parse_payload(&header, data);
    Tsbk { header, payload }
}

/// Extract header fields from the first two bytes.
fn parse_header(data: &[u8; 12]) -> TsbkHeader {
    TsbkHeader {
        last_block: data[0] & LAST_BLOCK_FLAG != 0,
        protected: data[0] & PROTECTED_FLAG != 0,
        opcode: TsbkOpcode::from_bits(data[0] & OPCODE_MASK),
        manufacturer_id: data[1],
    }
}

/// Parse payload fields for the header's (MFID, opcode) pair.
///
/// A protected TSBK is kept raw: its opcode and arguments are encrypted.
fn parse_payload(header: &TsbkHeader, data: &[u8; 12]) -> TsbkPayload {
    if header.protected {
        return TsbkPayload::Protected {
            data: argument_bytes(data),
        };
    }
    if header.is_standard() {
        return parse_standard_payload(header.opcode, data);
    }
    match header.motorola_opcode() {
        Some(MotorolaGroupRegroupOpcode::Add) => parse_motorola_group_regroup_add(data),
        Some(MotorolaGroupRegroupOpcode::Delete) => parse_motorola_group_regroup_delete(data),
        Some(MotorolaGroupRegroupOpcode::ChannelGrant) => {
            parse_motorola_group_regroup_channel_grant(data)
        }
        Some(MotorolaGroupRegroupOpcode::ChannelGrantUpdate) => {
            parse_motorola_group_regroup_channel_grant_update(data)
        }
        None => parse_unknown(data),
    }
}

/// Parse payload fields of a standard-MFID message by opcode.
fn parse_standard_payload(opcode: TsbkOpcode, data: &[u8; 12]) -> TsbkPayload {
    match opcode {
        TsbkOpcode::GroupVoiceChannelGrant => parse_group_voice_grant(data),
        TsbkOpcode::GroupVoiceChannelGrantUpdate => parse_group_voice_grant_update(data),
        TsbkOpcode::GroupVoiceChannelGrantUpdateExplicit => {
            parse_group_voice_grant_update_explicit(data)
        }
        TsbkOpcode::UnitToUnitVoiceChannelGrant => {
            TsbkPayload::UnitToUnitVoiceChannelGrant(parse_unit_to_unit_grant(data))
        }
        TsbkOpcode::UnitToUnitAnswerRequest => parse_unit_to_unit_answer_request(data),
        TsbkOpcode::UnitToUnitVoiceChannelGrantUpdate => {
            TsbkPayload::UnitToUnitVoiceChannelGrantUpdate(parse_unit_to_unit_grant(data))
        }
        TsbkOpcode::TelephoneInterconnectChannelGrant => {
            TsbkPayload::TelephoneInterconnectChannelGrant(parse_telephone_grant(data))
        }
        TsbkOpcode::TelephoneInterconnectChannelGrantUpdate => {
            TsbkPayload::TelephoneInterconnectChannelGrantUpdate(parse_telephone_grant(data))
        }
        TsbkOpcode::SndcpDataChannelGrant => parse_sndcp_data_channel_grant(data),
        TsbkOpcode::SndcpDataPageRequest => parse_sndcp_data_page_request(data),
        TsbkOpcode::SndcpDataChannelAnnouncementExplicit => {
            parse_sndcp_data_channel_announcement(data)
        }
        TsbkOpcode::RadioUnitMonitorCommand => parse_radio_unit_monitor_command(data),
        TsbkOpcode::CallAlert => TsbkPayload::CallAlert {
            target: unit_at(data, 4),
            source: unit_at(data, 7),
        },
        TsbkOpcode::AcknowledgeResponseFne => parse_acknowledge_response_fne(data),
        TsbkOpcode::QueuedResponse => {
            TsbkPayload::QueuedResponse(parse_service_response(opcode, data))
        }
        TsbkOpcode::ExtendedFunctionCommand => parse_extended_function_command(data),
        TsbkOpcode::DenyResponse => TsbkPayload::DenyResponse(parse_service_response(opcode, data)),
        TsbkOpcode::GroupAffiliationResponse => parse_group_affiliation_response(data),
        TsbkOpcode::SecondaryControlChannelBroadcastExplicit => {
            parse_secondary_control_channel_broadcast_explicit(data)
        }
        TsbkOpcode::GroupAffiliationQuery => TsbkPayload::GroupAffiliationQuery {
            target: unit_at(data, 4),
            source: unit_at(data, 7),
        },
        TsbkOpcode::UnitRegistrationResponse => parse_unit_registration_response(data),
        TsbkOpcode::UnitDeregistrationAck => parse_unit_deregistration_ack(data),
        TsbkOpcode::SynchronizationBroadcast => {
            TsbkPayload::SynchronizationBroadcast(SyncBroadcast::parse(data))
        }
        TsbkOpcode::IdentifierUpdateTdma => parse_identifier_update_tdma(data),
        TsbkOpcode::IdentifierUpdateVu => parse_identifier_update_vu(data),
        TsbkOpcode::TimeDateAnnouncement => {
            TsbkPayload::TimeDateAnnouncement(TimeDateAnnouncement::parse(data))
        }
        TsbkOpcode::SystemServiceBroadcast => parse_system_service_broadcast(data),
        TsbkOpcode::SecondaryControlChannelBroadcast => {
            parse_secondary_control_channel_broadcast(data)
        }
        TsbkOpcode::RfssStatusBroadcast => parse_rfss_status_broadcast(data),
        TsbkOpcode::NetworkStatusBroadcast => parse_network_status_broadcast(data),
        TsbkOpcode::AdjacentStatusBroadcast => parse_adjacent_status_broadcast(data),
        TsbkOpcode::IdentifierUpdate => parse_identifier_update(data),
        TsbkOpcode::Unknown(opcode) if WITHHELD_STANDARD_OPCODES.contains(&opcode) => {
            TsbkPayload::Withheld
        }
        TsbkOpcode::Unknown(_) => parse_unknown(data),
    }
}

/// Parse group voice channel grant (opcode 0x00, AABC-E §4.2.1.1).
///
/// Layout bytes 2-9: [opts(1), ch(2), tg(2), src(3)].
fn parse_group_voice_grant(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::GroupVoiceChannelGrant {
        service_options: ServiceOptions::new(data[2]),
        channel: ChannelNumber::new(u16::from_be_bytes([data[3], data[4]])),
        talkgroup: TalkgroupId::new(u16::from_be_bytes([data[5], data[6]])),
        source: SourceId::new(u32::from_be_bytes([0, data[7], data[8], data[9]])),
    }
}

/// Parse group voice channel grant update (opcode 0x02).
///
/// Layout: [ch_a(2), tg_a(2), ch_b(2), tg_b(2)]
fn parse_group_voice_grant_update(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::GroupVoiceChannelGrantUpdate {
        channel_a: ChannelNumber::new(u16::from_be_bytes([data[2], data[3]])),
        talkgroup_a: TalkgroupId::new(u16::from_be_bytes([data[4], data[5]])),
        channel_b: ChannelNumber::new(u16::from_be_bytes([data[6], data[7]])),
        talkgroup_b: TalkgroupId::new(u16::from_be_bytes([data[8], data[9]])),
    }
}

/// Parse identifier update, IDEN_UP (opcode 0x3D, AABC-E §6.2.9).
///
/// Layout (bytes 2-9, 64 bits total):
///   Identifier: 4 bits
///   BW: 9 bits (x 125 Hz; 0 reserved, §2.3.6)
///   Transmit Offset: 9 bits (b8 sign, b7-0 x 250 kHz, §2.3.35)
///   Channel Spacing: 10 bits (x 125 Hz)
///   Base Frequency: 32 bits (x 5 Hz)
fn parse_identifier_update(data: &[u8; 12]) -> TsbkPayload {
    let word = argument_word(data);
    let bandwidth_units = ((word >> 51) & 0x1FF) as u32;
    let offset_raw = ((word >> 42) & 0x1FF) as u16;
    let offset_magnitude = i64::from(offset_raw & 0xFF) * IDEN_UP_OFFSET_UNIT_HZ;
    TsbkPayload::IdentifierUpdate {
        identifier: ((word >> 60) & 0x0F) as u8,
        bandwidth: (bandwidth_units != 0).then_some(bandwidth_units * BANDWIDTH_UNIT_HZ),
        transmit_offset: signed_transmit_offset(offset_raw >> 8 != 0, offset_magnitude),
        channel_spacing: ((word >> 32) & 0x3FF) as u32 * CHANNEL_SPACING_UNIT_HZ,
        base_frequency: (word & 0xFFFF_FFFF) * BASE_FREQUENCY_UNIT_HZ,
        channel_type: None,
    }
}

/// Unit of the IDEN_UP BW field, in hertz (AABC-E §2.3.6).
const BANDWIDTH_UNIT_HZ: u32 = 125;
/// Unit of the Channel Spacing field, in hertz (AABC-E §2.3.10).
const CHANNEL_SPACING_UNIT_HZ: u32 = 125;
/// Unit of the Base Frequency field, in hertz (AABC-E §2.3.5).
const BASE_FREQUENCY_UNIT_HZ: u64 = 5;
/// Unit of the IDEN_UP Transmit Offset, in hertz (AABC-E §2.3.35).
const IDEN_UP_OFFSET_UNIT_HZ: i64 = 250_000;

/// BW VU code for 6.25 kHz (AABC-E §2.3.7, Table 2.3.7-1).
const BW_VU_6_25_KHZ: u8 = 0b0100;
/// BW VU code for 12.5 kHz (AABC-E §2.3.7, Table 2.3.7-1).
const BW_VU_12_5_KHZ: u8 = 0b0101;

/// Receiver bandwidth in hertz for a BW VU code, or `None` when the code
/// is reserved (AABC-E §2.3.7).
fn bandwidth_vu_hz(code: u8) -> Option<u32> {
    match code {
        BW_VU_6_25_KHZ => Some(6_250),
        BW_VU_12_5_KHZ => Some(12_500),
        _ => None,
    }
}

/// A transmit offset from its High/Low flag (1 = uplink above downlink)
/// and magnitude in hertz.
///
/// A positive zero ($100 in IDEN_UP, $2000 in IDEN_UP_VU and
/// IDEN_UP_TDMA) means the identifier has no transmit offset, while a
/// negative zero ($000, $0000) means transmit and receive share a
/// frequency (AABC-E §2.3.35, §2.3.36, §2.3.41).
fn signed_transmit_offset(uplink_above: bool, magnitude_hz: i64) -> Option<i64> {
    match (uplink_above, magnitude_hz) {
        (true, 0) => None,
        (true, magnitude) => Some(magnitude),
        (false, magnitude) => Some(-magnitude),
    }
}

/// Bytes 2-9 of a TSBK as one big-endian 64-bit word.
fn argument_word(data: &[u8; 12]) -> u64 {
    u64::from_be_bytes(argument_bytes(data))
}

/// Bytes 2-9 of a TSBK: the arguments.
fn argument_bytes(data: &[u8; 12]) -> [u8; 8] {
    let mut arguments = [0u8; 8];
    arguments.copy_from_slice(&data[2..10]);
    arguments
}

/// Extract the WACN (20 bits) and system ID (12 bits) packed into
/// bytes 3-6, the position used by U_DE_REG_ACK, NET_STS_BCST and an
/// extended ACK_RSP_FNE.
fn parse_wacn_system_id(data: &[u8; 12]) -> (Wacn, SystemId) {
    let wacn = ((data[3] as u32) << 12) | ((data[4] as u32) << 4) | ((data[5] >> 4) as u32);
    let system_id = (((data[5] & 0x0F) as u16) << 8) | data[6] as u16;
    (Wacn::new(wacn), SystemId::new(system_id))
}

/// The channel number in bytes `at` and `at + 1`.
fn channel_at(data: &[u8; 12], at: usize) -> ChannelNumber {
    ChannelNumber::new(u16::from_be_bytes([data[at], data[at + 1]]))
}

/// The talkgroup (group address) in bytes `at` and `at + 1`.
fn talkgroup_at(data: &[u8; 12], at: usize) -> TalkgroupId {
    TalkgroupId::new(u16::from_be_bytes([data[at], data[at + 1]]))
}

/// The 24-bit big-endian value in bytes `at` to `at + 2`.
fn u24_at(data: &[u8; 12], at: usize) -> u32 {
    u32::from_be_bytes([0, data[at], data[at + 1], data[at + 2]])
}

/// The 24-bit unit address in bytes `at` to `at + 2`.
fn unit_at(data: &[u8; 12], at: usize) -> SourceId {
    SourceId::new(u24_at(data, at))
}

/// The 12-bit system ID in the low nibble of byte 3 and byte 4, the
/// position used by RFSS_STS_BCST and ADJ_STS_BCST.
fn system_id_at_octet_3(data: &[u8; 12]) -> SystemId {
    SystemId::new((u16::from(data[3] & 0x0F) << 8) | u16::from(data[4]))
}

/// Parse network status broadcast, NET_STS_BCST (opcode 0x3B,
/// AABC-E §6.2.11.1).
///
/// Layout bytes 2-9: [lra(1), wacn(2.5), sys(1.5), ch(2), ssc(1)]
fn parse_network_status_broadcast(data: &[u8; 12]) -> TsbkPayload {
    let (wacn, system_id) = parse_wacn_system_id(data);
    TsbkPayload::NetworkStatusBroadcast {
        lra: LocationRegistrationArea::new(data[2]),
        wacn,
        system_id,
        channel: channel_at(data, 7),
        service_class: SystemServiceClass::new(data[9]),
    }
}

/// Parse secondary control channel broadcast, SCCB (opcode 0x39).
///
/// Layout bytes 2-9: [rfss(1), site(1), ch_1(2), ssc_1(1), ch_2(2), ssc_2(1)]
fn parse_secondary_control_channel_broadcast(data: &[u8; 12]) -> TsbkPayload {
    let slot = |offset: usize| SecondaryControlChannel {
        channel: channel_at(data, offset),
        service_class: SystemServiceClass::new(data[offset + 2]),
    };
    TsbkPayload::SecondaryControlChannelBroadcast {
        rfss_id: RfssId::new(data[2]),
        site_id: SiteId::new(data[3]),
        channels: [slot(4), slot(7)],
    }
}

/// Parse secondary control channel broadcast - explicit, SCCB_EXP
/// (opcode 0x29, AABC-E §6.2.28).
///
/// Layout bytes 2-9: [rfss(1), site(1), ch_t(2), reserved(1), ch_r(2), ssc(1)]
fn parse_secondary_control_channel_broadcast_explicit(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::SecondaryControlChannelBroadcastExplicit {
        rfss_id: RfssId::new(data[2]),
        site_id: SiteId::new(data[3]),
        channel: SecondaryControlChannel {
            channel: channel_at(data, 4),
            service_class: SystemServiceClass::new(data[9]),
        },
        receive_channel: channel_at(data, 7),
    }
}

/// Request Priority Level bits of SYS_SRV_BCST octet 9: the Service
/// Options priority bits (AABC-E §6.2.19, §2.3.24).
const REQUEST_PRIORITY_LEVEL_MASK: u8 = 0x07;

/// Parse system service broadcast, SYS_SRV_BCST (opcode 0x38,
/// AABC-E §6.2.19).
///
/// Layout bytes 2-9: [t_wuid_validity(1), available(3), supported(3),
/// request_priority_level(1)]
fn parse_system_service_broadcast(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::SystemServiceBroadcast {
        wuid_validity: WuidValidity::new(data[2]),
        services_available: u24_at(data, 3),
        services_supported: u24_at(data, 6),
        request_priority_level: data[9] & REQUEST_PRIORITY_LEVEL_MASK,
    }
}

/// RFSS_STS_BCST octet 3 bit 5: R, roamer re-access through the control
/// channel (AABC-E §6.2.15.1).
const ROAMER_REACCESS_FLAG: u8 = 0x20;
/// Octet 3 bit 4 of RFSS_STS_BCST and ADJ_STS_BCST: A, network active
/// (AABC-E §6.2.15.1, §6.2.2.1).
const NETWORK_ACTIVE_FLAG: u8 = 0x10;
/// ADJ_STS_BCST octet 3 bit 7: C, conventional channel (AABC-E §6.2.2.1).
const CONVENTIONAL_FLAG: u8 = 0x80;
/// ADJ_STS_BCST octet 3 bit 6: F, site failure (AABC-E §6.2.2.1).
const FAILURE_FLAG: u8 = 0x40;
/// ADJ_STS_BCST octet 3 bit 5: V, information valid (AABC-E §6.2.2.1).
const VALID_FLAG: u8 = 0x20;

/// Parse RFSS status broadcast, RFSS_STS_BCST (opcode 0x3A,
/// AABC-E §6.2.15.1).
///
/// Layout bytes 2-9: [lra(1), reserved(2 bits) + R + A + sys(12 bits),
/// rfss(1), site(1), ch(2), ssc(1)]
fn parse_rfss_status_broadcast(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::RfssStatusBroadcast {
        lra: LocationRegistrationArea::new(data[2]),
        flags: RfssStatusFlags {
            roamer_reaccess_control: data[3] & ROAMER_REACCESS_FLAG != 0,
            network_active: data[3] & NETWORK_ACTIVE_FLAG != 0,
        },
        system_id: system_id_at_octet_3(data),
        rfss_id: RfssId::new(data[5]),
        site_id: SiteId::new(data[6]),
        channel: channel_at(data, 7),
        service_class: SystemServiceClass::new(data[9]),
    }
}

/// Parse adjacent site status broadcast, ADJ_STS_BCST (opcode 0x3C,
/// AABC-E §6.2.2.1).
///
/// Layout bytes 2-9: [lra(1), C + F + V + A + sys(12 bits), rfss(1),
/// site(1), ch(2), ssc(1)]
fn parse_adjacent_status_broadcast(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::AdjacentStatusBroadcast {
        lra: LocationRegistrationArea::new(data[2]),
        flags: AdjacentSiteFlags {
            conventional: data[3] & CONVENTIONAL_FLAG != 0,
            failure: data[3] & FAILURE_FLAG != 0,
            valid: data[3] & VALID_FLAG != 0,
            network_active: data[3] & NETWORK_ACTIVE_FLAG != 0,
        },
        system_id: system_id_at_octet_3(data),
        rfss_id: RfssId::new(data[5]),
        site_id: SiteId::new(data[6]),
        channel: channel_at(data, 7),
        service_class: SystemServiceClass::new(data[9]),
    }
}

/// Parse group voice channel grant update - explicit (opcode 0x03,
/// AABC-E §4.2.3).
///
/// Layout (mfrid=0x00): [opts(1), reserved(1), ch_t(2), ch_r(2), tg(2)]
fn parse_group_voice_grant_update_explicit(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::GroupVoiceChannelGrantUpdateExplicit {
        service_options: ServiceOptions::new(data[2]),
        transmit_channel: ChannelNumber::new(u16::from_be_bytes([data[4], data[5]])),
        receive_channel: ChannelNumber::new(u16::from_be_bytes([data[6], data[7]])),
        talkgroup: TalkgroupId::new(u16::from_be_bytes([data[8], data[9]])),
    }
}

/// Parse unit-to-unit answer request (opcode 0x05).
///
/// Layout: [opts(1), reserved(1), target(3), source(3)]
fn parse_unit_to_unit_answer_request(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::UnitToUnitAnswerRequest {
        service_options: ServiceOptions::new(data[2]),
        target: SourceId::new(u32::from_be_bytes([0, data[4], data[5], data[6]])),
        source: SourceId::new(u32::from_be_bytes([0, data[7], data[8], data[9]])),
    }
}

/// Unit of the Call Timer, in milliseconds (AABC-E §2.3.8).
const CALL_TIMER_UNIT_MS: u64 = 100;

/// Call Timer value meaning "not provided" (AABC-E §2.3.8).
const CALL_TIMER_NOT_PROVIDED: u16 = 0x0000;

/// The fields of a telephone interconnect grant or grant update
/// (AABC-E §4.2.6.1, §4.2.9.1).
///
/// Layout bytes 2-9: [opts(1), ch(2), call_timer(2), source or target(3)]
fn parse_telephone_grant(data: &[u8; 12]) -> TelephoneGrant {
    let call_timer = u16::from_be_bytes([data[5], data[6]]);
    TelephoneGrant {
        service_options: ServiceOptions::new(data[2]),
        channel: channel_at(data, 3),
        call_timer: (call_timer != CALL_TIMER_NOT_PROVIDED)
            .then(|| Duration::from_millis(u64::from(call_timer) * CALL_TIMER_UNIT_MS)),
        unit: unit_at(data, 7),
    }
}

/// Parse unit-to-unit voice channel grant or grant update (opcodes 0x04
/// and 0x06, AABC-E §4.2.5.1, §4.2.8.1).
///
/// Layout bytes 2-9: [ch(2), target(3), source(3)]
fn parse_unit_to_unit_grant(data: &[u8; 12]) -> UnitToUnitGrant {
    UnitToUnitGrant {
        channel: channel_at(data, 2),
        target: unit_at(data, 4),
        source: unit_at(data, 7),
    }
}

/// Parse SNDCP data page request, SN-DATA_PAGE_REQ (opcode 0x15,
/// AABC-E §5.2.6).
///
/// Layout bytes 2-9: [data_opts(1), reserved(2), dac(2), target(3)]
fn parse_sndcp_data_page_request(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::SndcpDataPageRequest {
        service_options: DataServiceOptions::new(data[2]),
        data_access_control: u16::from_be_bytes([data[5], data[6]]),
        target: unit_at(data, 7),
    }
}

/// RAD_MON_CMD octet 3 bit 7: SM, silent mode (AABC-E §6.2.24.1).
const SILENT_MODE_FLAG: u8 = 0x80;
/// RAD_MON_CMD octet 3 bits 1-0: TX Mult (AABC-E §6.2.24.1).
const TRANSMIT_MULTIPLIER_MASK: u8 = 0x03;

/// Parse radio unit monitor command, RAD_MON_CMD (opcode 0x1D,
/// AABC-E §6.2.24.1).
///
/// Layout bytes 2-9: [tx_time(1, seconds), sm(1 bit) + reserved(5 bits) +
/// tx_mult(2 bits), source(3), target(3)]
fn parse_radio_unit_monitor_command(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::RadioUnitMonitorCommand {
        transmit_time: Duration::from_secs(u64::from(data[2])),
        silent: data[3] & SILENT_MODE_FLAG != 0,
        transmit_multiplier: data[3] & TRANSMIT_MULTIPLIER_MASK,
        source: unit_at(data, 4),
        target: unit_at(data, 7),
    }
}

/// Parse extended function command, EXT_FNCT_CMD (opcode 0x24,
/// AABC-E §6.2.6.1).
///
/// Layout bytes 2-9: [class(1), operand(1), arguments(3), target(3)]
fn parse_extended_function_command(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::ExtendedFunctionCommand {
        function: ExtendedFunction {
            class: data[2],
            operand: data[3],
        },
        arguments: u24_at(data, 4),
        target: unit_at(data, 7),
    }
}

/// Parse SNDCP data channel grant, SN-DATA_CHN_GNT (opcode 0x14,
/// AABC-E §5.2.5).
///
/// Layout: [data_opts(1), ch_t(2), ch_r(2), target(3)]
fn parse_sndcp_data_channel_grant(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::SndcpDataChannelGrant {
        service_options: DataServiceOptions::new(data[2]),
        transmit_channel: ChannelNumber::new(u16::from_be_bytes([data[3], data[4]])),
        receive_channel: ChannelNumber::new(u16::from_be_bytes([data[5], data[6]])),
        target: SourceId::new(u32::from_be_bytes([0, data[7], data[8], data[9]])),
    }
}

/// Autonomous access (AA) flag in octet 3 of SN-DATA_CHN_ANN_EXP
/// (AABC-E Figure 5.2.7-1).
const AUTONOMOUS_ACCESS_FLAG: u8 = 0x80;

/// Requested access (RA) flag in octet 3 of SN-DATA_CHN_ANN_EXP
/// (AABC-E Figure 5.2.7-1).
const REQUESTED_ACCESS_FLAG: u8 = 0x40;

/// Parse SNDCP data channel announcement - explicit, SN-DATA_CHN_ANN_EXP
/// (opcode 0x16, AABC-E §5.2.7).
///
/// Layout: [data_opts(1), AA bit 7 + RA bit 6 + reserved(1), ch_t(2),
/// ch_r(2), dac(2)]
fn parse_sndcp_data_channel_announcement(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::SndcpDataChannelAnnouncementExplicit {
        service_options: DataServiceOptions::new(data[2]),
        autonomous_access: data[3] & AUTONOMOUS_ACCESS_FLAG != 0,
        requested_access: data[3] & REQUESTED_ACCESS_FLAG != 0,
        transmit_channel: ChannelNumber::new(u16::from_be_bytes([data[4], data[5]])),
        receive_channel: ChannelNumber::new(u16::from_be_bytes([data[6], data[7]])),
        data_access_control: u16::from_be_bytes([data[8], data[9]]),
    }
}

/// Additional information valid (AIV) flag in byte 2 of ACK_RSP_FNE,
/// DENY_RSP and QUE_RSP (AABC-E §2.3.2).
const ADDITIONAL_INFO_VALID_FLAG: u8 = 0x80;

/// Extended address (EX) flag in byte 2 of ACK_RSP_FNE (AABC-E §6.2.1.1).
const EXTENDED_ADDRESS_FLAG: u8 = 0x40;

/// Service type field (the low 6 bits) of byte 2 in ACK_RSP_FNE, DENY_RSP
/// and QUE_RSP (AABC-E §2.3.25).
const SERVICE_TYPE_MASK: u8 = 0x3F;

/// Parse acknowledge response from the FNE, ACK_RSP_FNE (opcode 0x20,
/// AABC-E §6.2.1.1).
///
/// Layout: [aiv(1 bit) + ex(1 bit) + service_type(6 bits), address(4), target(3)].
/// With AIV=0 the address is to be ignored. Otherwise, with EX=0 it is a
/// reserved byte and a unit (bytes 4-6); with EX=1 it is a WACN and
/// system ID (bytes 3-6).
fn parse_acknowledge_response_fne(data: &[u8; 12]) -> TsbkPayload {
    let address = if data[2] & ADDITIONAL_INFO_VALID_FLAG == 0 {
        None
    } else if data[2] & EXTENDED_ADDRESS_FLAG == 0 {
        Some(AcknowledgedAddress::Unit(unit_at(data, 4)))
    } else {
        let (wacn, system_id) = parse_wacn_system_id(data);
        Some(AcknowledgedAddress::System { wacn, system_id })
    };
    TsbkPayload::AcknowledgeResponseFne {
        service_type: data[2] & SERVICE_TYPE_MASK,
        address,
        target: unit_at(data, 7),
    }
}

/// Group audience services, by inbound opcode: GRP_V_REQ (AABC-E Table
/// 4.1-1) and GRP_DATA_REQ (Table 5.1-1). Their DENY_RSP and QUE_RSP
/// carry call options and a group (§6.2.5, §6.2.14).
const GROUP_AUDIENCE_SERVICES: [u8; 2] = [0x00, 0x11];

/// Individual audience services between two units, by inbound opcode:
/// UU_V_REQ, UU_ANS_RSP (AABC-E Table 4.1-1) and IND_DATA_REQ (Table
/// 5.1-1). Their DENY_RSP and QUE_RSP carry the called unit.
const UNIT_AUDIENCE_SERVICES: [u8; 3] = [0x04, 0x05, 0x10];

/// Telephone interconnect services, by inbound opcode: TELE_INT_DIAL_REQ,
/// TELE_INT_PSTN_REQ and TELE_INT_ANS_RSP (AABC-E Table 4.1-1). Their
/// QUE_RSP carries the expected queue time (§6.2.14).
const TELEPHONE_SERVICES: [u8; 3] = [0x08, 0x09, 0x0A];

/// Unit of the QUE_RSP expected queue time, in seconds (AABC-E §6.2.14).
const QUEUE_TIME_UNIT_S: u64 = 5;

/// The Additional Information (bytes 4-6) of a DENY_RSP or QUE_RSP, laid
/// out by the service type (AABC-E §6.2.5, §6.2.14). Only a QUE_RSP
/// gives a telephone call a queue time.
fn parse_response_info(opcode: TsbkOpcode, data: &[u8; 12]) -> ResponseInfo {
    let service_type = data[2] & SERVICE_TYPE_MASK;
    if data[2] & ADDITIONAL_INFO_VALID_FLAG == 0 {
        ResponseInfo::NotValid
    } else if GROUP_AUDIENCE_SERVICES.contains(&service_type) {
        ResponseInfo::Group {
            call_options: data[4],
            talkgroup: talkgroup_at(data, 5),
        }
    } else if UNIT_AUDIENCE_SERVICES.contains(&service_type) {
        ResponseInfo::Unit(unit_at(data, 4))
    } else if opcode == TsbkOpcode::QueuedResponse && TELEPHONE_SERVICES.contains(&service_type) {
        let periods = u64::from(u24_at(data, 4));
        ResponseInfo::QueueTime(Duration::from_secs(periods * QUEUE_TIME_UNIT_S))
    } else {
        ResponseInfo::Unknown([data[4], data[5], data[6]])
    }
}

/// The fields DENY_RSP and QUE_RSP share (AABC-E §6.2.5, §6.2.14).
///
/// Layout: [aiv(1 bit) + reserved(1 bit) + service_type(6 bits),
/// reason(1), additional(3), target(3)]
fn parse_service_response(opcode: TsbkOpcode, data: &[u8; 12]) -> ServiceResponse {
    ServiceResponse {
        service_type: data[2] & SERVICE_TYPE_MASK,
        reason: data[3],
        additional: parse_response_info(opcode, data),
        target: unit_at(data, 7),
    }
}

/// Parse group affiliation response (opcode 0x28).
///
/// Layout: [lg(1 bit) + reserved(5 bits) + gav(2 bits), aga(2), ga(2), ta(3)]
fn parse_group_affiliation_response(data: &[u8; 12]) -> TsbkPayload {
    let lg = (data[2] >> 7) & 0x01;
    let gav = data[2] & 0x03;

    TsbkPayload::GroupAffiliationResponse {
        local_global: lg,
        group_affiliation_value: gav,
        announcement_group: TalkgroupId::new(u16::from_be_bytes([data[3], data[4]])),
        group: TalkgroupId::new(u16::from_be_bytes([data[5], data[6]])),
        target: SourceId::new(u32::from_be_bytes([0, data[7], data[8], data[9]])),
    }
}

/// Parse unit registration response, U_REG_RSP (opcode 0x2C,
/// AABC-E §6.2.21.1).
///
/// Layout: [reserved(2 bits) + rv(2 bits) + syid(12 bits), sid(3), sa(3)]
fn parse_unit_registration_response(data: &[u8; 12]) -> TsbkPayload {
    let rv = (data[2] >> 4) & 0x03;
    let system_id_raw = (((data[2] & 0x0F) as u16) << 8) | data[3] as u16;

    TsbkPayload::UnitRegistrationResponse {
        response: rv,
        system_id: SystemId::new(system_id_raw),
        source_id: SourceId::new(u32::from_be_bytes([0, data[4], data[5], data[6]])),
        source_address: SourceId::new(u32::from_be_bytes([0, data[7], data[8], data[9]])),
    }
}

/// Parse unit deregistration acknowledgement (opcode 0x2F).
///
/// Layout: [reserved(1), wacn(2.5), syid(1.5), sid(3)]
fn parse_unit_deregistration_ack(data: &[u8; 12]) -> TsbkPayload {
    let (wacn, system_id) = parse_wacn_system_id(data);
    TsbkPayload::UnitDeregistrationAck {
        wacn,
        system_id,
        source: SourceId::new(u32::from_be_bytes([0, data[7], data[8], data[9]])),
    }
}

/// The fields IDEN_UP_VU and IDEN_UP_TDMA share (AABC-E §6.2.29,
/// §6.2.32): bytes 2-9 hold Identifier (4 bits), BW VU or Channel Type
/// (4), Transmit Offset (14: b13 sign, b12-0 x channel spacing), Channel
/// Spacing (10, x 125 Hz) and Base Frequency (32, x 5 Hz).
struct VuTdmaFields {
    identifier: u8,
    type_code: u8,
    transmit_offset: Option<i64>,
    channel_spacing: u32,
    base_frequency: u64,
}

impl VuTdmaFields {
    fn parse(data: &[u8; 12]) -> Self {
        let word = argument_word(data);
        let offset_raw = ((word >> 42) & 0x3FFF) as u16;
        let channel_spacing = ((word >> 32) & 0x3FF) as u32 * CHANNEL_SPACING_UNIT_HZ;
        let offset_magnitude = i64::from(offset_raw & 0x1FFF) * i64::from(channel_spacing);
        Self {
            identifier: ((word >> 60) & 0x0F) as u8,
            type_code: ((word >> 56) & 0x0F) as u8,
            transmit_offset: signed_transmit_offset(offset_raw >> 13 != 0, offset_magnitude),
            channel_spacing,
            base_frequency: (word & 0xFFFF_FFFF) * BASE_FREQUENCY_UNIT_HZ,
        }
    }
}

/// Parse identifier update for VHF/UHF, IDEN_UP_VU (opcode 0x34,
/// AABC-E §6.2.29). The 4-bit type field is BW VU (§2.3.7).
fn parse_identifier_update_vu(data: &[u8; 12]) -> TsbkPayload {
    let fields = VuTdmaFields::parse(data);
    TsbkPayload::IdentifierUpdate {
        identifier: fields.identifier,
        bandwidth: bandwidth_vu_hz(fields.type_code),
        transmit_offset: fields.transmit_offset,
        channel_spacing: fields.channel_spacing,
        base_frequency: fields.base_frequency,
        channel_type: None,
    }
}

/// Parse identifier update for TDMA, IDEN_UP_TDMA (opcode 0x33,
/// AABC-E §6.2.32). The 4-bit type field is the Channel Type (§2.3.40),
/// which sets the bandwidth and the slots per carrier.
fn parse_identifier_update_tdma(data: &[u8; 12]) -> TsbkPayload {
    let fields = VuTdmaFields::parse(data);
    let channel_type = ChannelType::new(fields.type_code);
    TsbkPayload::IdentifierUpdate {
        identifier: fields.identifier,
        bandwidth: channel_type.bandwidth_hz(),
        transmit_offset: fields.transmit_offset,
        channel_spacing: fields.channel_spacing,
        base_frequency: fields.base_frequency,
        channel_type: Some(channel_type),
    }
}

/// Parse Motorola group regroup add command (0x00/$90).
///
/// Layout bytes 2-9: [supergroup(2), tg_1(2), tg_2(2), tg_3(2)]
fn parse_motorola_group_regroup_add(data: &[u8; 12]) -> TsbkPayload {
    let (supergroup, talkgroups) = regroup_talkgroups(data);
    TsbkPayload::MotorolaGroupRegroupAdd {
        supergroup,
        talkgroups,
    }
}

/// Parse Motorola group regroup delete command (0x01/$90).
///
/// Layout bytes 2-9, as the add command: [supergroup(2), tg_1(2), tg_2(2),
/// tg_3(2)]
fn parse_motorola_group_regroup_delete(data: &[u8; 12]) -> TsbkPayload {
    let (supergroup, talkgroups) = regroup_talkgroups(data);
    TsbkPayload::MotorolaGroupRegroupDelete {
        supergroup,
        talkgroups,
    }
}

/// The supergroup (bytes 2-3) and three talkgroup slots (bytes 4-9) of a
/// regroup add or delete command.
fn regroup_talkgroups(data: &[u8; 12]) -> (TalkgroupId, [TalkgroupId; 3]) {
    let talkgroup_at = |i: usize| TalkgroupId::new(u16::from_be_bytes([data[i], data[i + 1]]));
    (
        talkgroup_at(2),
        [talkgroup_at(4), talkgroup_at(6), talkgroup_at(8)],
    )
}

/// Parse Motorola group regroup channel grant (0x02/$90).
///
/// Layout bytes 2-9: [opts(1), ch(2), supergroup(2), src(3)]
fn parse_motorola_group_regroup_channel_grant(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::MotorolaGroupRegroupChannelGrant {
        service_options: data[2],
        channel: ChannelNumber::new(u16::from_be_bytes([data[3], data[4]])),
        supergroup: TalkgroupId::new(u16::from_be_bytes([data[5], data[6]])),
        source: SourceId::new(u32::from_be_bytes([0, data[7], data[8], data[9]])),
    }
}

/// Parse Motorola group regroup channel grant update (0x03/$90).
///
/// Layout bytes 2-9: [ch_a(2), supergroup_a(2), ch_b(2), supergroup_b(2)]
fn parse_motorola_group_regroup_channel_grant_update(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::MotorolaGroupRegroupChannelGrantUpdate {
        channel_a: ChannelNumber::new(u16::from_be_bytes([data[2], data[3]])),
        supergroup_a: TalkgroupId::new(u16::from_be_bytes([data[4], data[5]])),
        channel_b: ChannelNumber::new(u16::from_be_bytes([data[6], data[7]])),
        supergroup_b: TalkgroupId::new(u16::from_be_bytes([data[8], data[9]])),
    }
}

/// Standard opcodes whose arguments are withheld: STS_UPDT (0x18),
/// MSG_UPDT (0x1C) and LOC_REG_RSP (0x2B) are not parsed and their
/// argument bytes are not emitted, raw or decoded, until the maintainer
/// decides on them (CLAUDE.md, sensitive data).
pub const WITHHELD_STANDARD_OPCODES: [u8; 3] = [0x18, 0x1C, 0x2B];

/// Parse an unknown or unhandled (MFID, opcode) pair.
fn parse_unknown(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::Unknown {
        data: argument_bytes(data),
    }
}

/// Convert 48 decoded dibits into 12 bytes.
pub fn dibits_to_bytes(dibits: &[Dibit]) -> Result<[u8; 12], P25Error> {
    if dibits.len() != 48 {
        return Err(P25Error::PayloadTooShort {
            expected: 48,
            actual: dibits.len(),
        });
    }

    let mut bytes = [0u8; 12];
    for (i, chunk) in dibits.chunks_exact(4).enumerate() {
        bytes[i] = (chunk[0].bits() << 6)
            | (chunk[1].bits() << 4)
            | (chunk[2].bits() << 2)
            | chunk[3].bits();
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tsbk_with_crc(data: &[u8; 10]) -> [u8; 12] {
        let crc = crc::crc16(data);
        let mut tsbk = [0u8; 12];
        tsbk[..10].copy_from_slice(data);
        tsbk[10] = (crc >> 8) as u8;
        tsbk[11] = crc as u8;
        tsbk
    }

    #[test]
    fn parse_header_fields() {
        // From p25.rs test: [0xB9, 0x01, ...]
        // 0xB9 = 0b10111001: last_block=1, protected=0, opcode=0x39
        let tsbk =
            make_tsbk_with_crc(&[0xB9, 0x01, 0xF0, 0x0F, 0xAA, 0x55, 0x00, 0xFF, 0xCC, 0x33]);
        let parsed = parse(&tsbk).unwrap();
        assert!(parsed.header.last_block);
        assert!(!parsed.header.protected);
        assert_eq!(
            parsed.header.opcode,
            TsbkOpcode::SecondaryControlChannelBroadcast
        );
        assert_eq!(parsed.header.manufacturer_id, 0x01);
    }

    #[test]
    fn parse_rejects_bad_crc() {
        let tsbk = [
            0xB9, 0x01, 0xF0, 0x0F, 0xAA, 0x55, 0x00, 0xFF, 0xCC, 0x33, 0xD7, 0xD7,
        ];
        let result = parse(&tsbk);
        assert!(result.is_err());
        match result.unwrap_err() {
            P25Error::CrcMismatch { expected, actual } => {
                assert_eq!(expected, 0xD7D7);
                assert_eq!(actual, crc::crc16(&tsbk[..10]));
            }
            other => panic!("expected CrcMismatch, got {other:?}"),
        }
    }

    #[test]
    fn parse_unchecked_skips_crc() {
        let tsbk = [
            0xB9, 0x01, 0xF0, 0x0F, 0xAA, 0x55, 0x00, 0xFF, 0xCC, 0x33, 0xD7, 0xD7,
        ];
        let parsed = parse_unchecked(&tsbk);
        assert!(parsed.header.last_block);
        assert_eq!(
            parsed.header.opcode,
            TsbkOpcode::SecondaryControlChannelBroadcast
        );
    }

    #[test]
    fn opcode_from_bits_known_values() {
        let table = [
            (0x00, TsbkOpcode::GroupVoiceChannelGrant, "GRP_V_CH_GRANT"),
            (
                0x02,
                TsbkOpcode::GroupVoiceChannelGrantUpdate,
                "GRP_V_CH_GRANT_UPDT",
            ),
            (
                0x03,
                TsbkOpcode::GroupVoiceChannelGrantUpdateExplicit,
                "GRP_V_CH_GRANT_UPDT_EXP",
            ),
            (
                0x04,
                TsbkOpcode::UnitToUnitVoiceChannelGrant,
                "UU_V_CH_GRANT",
            ),
            (0x05, TsbkOpcode::UnitToUnitAnswerRequest, "UU_ANS_REQ"),
            (
                0x06,
                TsbkOpcode::UnitToUnitVoiceChannelGrantUpdate,
                "UU_V_CH_GRANT_UPDT",
            ),
            (
                0x08,
                TsbkOpcode::TelephoneInterconnectChannelGrant,
                "TELE_INT_CH_GRANT",
            ),
            (
                0x09,
                TsbkOpcode::TelephoneInterconnectChannelGrantUpdate,
                "TELE_INT_CH_GRANT_UPDT",
            ),
            (0x14, TsbkOpcode::SndcpDataChannelGrant, "SN-DATA_CHN_GNT"),
            (0x15, TsbkOpcode::SndcpDataPageRequest, "SN-DATA_PAGE_REQ"),
            (
                0x16,
                TsbkOpcode::SndcpDataChannelAnnouncementExplicit,
                "SN-DATA_CHN_ANN_EXP",
            ),
            (0x1D, TsbkOpcode::RadioUnitMonitorCommand, "RAD_MON_CMD"),
            (0x1F, TsbkOpcode::CallAlert, "CALL_ALRT"),
            (0x20, TsbkOpcode::AcknowledgeResponseFne, "ACK_RSP_FNE"),
            (0x21, TsbkOpcode::QueuedResponse, "QUE_RSP"),
            (0x24, TsbkOpcode::ExtendedFunctionCommand, "EXT_FNCT_CMD"),
            (0x27, TsbkOpcode::DenyResponse, "DENY_RSP"),
            (0x28, TsbkOpcode::GroupAffiliationResponse, "GRP_AFF_RSP"),
            (
                0x29,
                TsbkOpcode::SecondaryControlChannelBroadcastExplicit,
                "SCCB_EXP",
            ),
            (0x2A, TsbkOpcode::GroupAffiliationQuery, "GRP_AFF_Q"),
            (0x2C, TsbkOpcode::UnitRegistrationResponse, "U_REG_RSP"),
            (0x2F, TsbkOpcode::UnitDeregistrationAck, "U_DE_REG_ACK"),
            (0x30, TsbkOpcode::SynchronizationBroadcast, "SYNC_BCST"),
            (0x33, TsbkOpcode::IdentifierUpdateTdma, "IDEN_UP_TDMA"),
            (0x34, TsbkOpcode::IdentifierUpdateVu, "IDEN_UP_VU"),
            (0x35, TsbkOpcode::TimeDateAnnouncement, "TIME_DATE_ANN"),
            (0x38, TsbkOpcode::SystemServiceBroadcast, "SYS_SRV_BCST"),
            (0x39, TsbkOpcode::SecondaryControlChannelBroadcast, "SCCB"),
            (0x3A, TsbkOpcode::RfssStatusBroadcast, "RFSS_STS_BCST"),
            (0x3B, TsbkOpcode::NetworkStatusBroadcast, "NET_STS_BCST"),
            (0x3C, TsbkOpcode::AdjacentStatusBroadcast, "ADJ_STS_BCST"),
            (0x3D, TsbkOpcode::IdentifierUpdate, "IDEN_UP"),
        ];
        for (bits, opcode, name) in table {
            assert_eq!(TsbkOpcode::from_bits(bits), opcode, "{bits:#04X}");
            assert_eq!(opcode.name(), name, "{bits:#04X}");
        }
    }

    #[test]
    fn opcode_unknown_preserved() {
        assert_eq!(TsbkOpcode::from_bits(0x0F), TsbkOpcode::Unknown(0x0F));
        assert_eq!(TsbkOpcode::from_bits(0x0F).raw(), 0x0F);
    }

    #[test]
    fn opcode_raw_roundtrip() {
        for code in 0..=0x3Fu8 {
            let opcode = TsbkOpcode::from_bits(code);
            assert_eq!(opcode.raw(), code);
        }
    }

    /// A CRC-valid TSBK with the given opcode byte, MFID and bytes 2-9.
    fn make_tsbk(opcode_byte: u8, mfid: u8, body: [u8; 8]) -> [u8; 12] {
        let mut data = [0u8; 10];
        data[0] = opcode_byte;
        data[1] = mfid;
        data[2..].copy_from_slice(&body);
        make_tsbk_with_crc(&data)
    }

    /// Bytes 2-9 of an SRRCS GRP_V_CH_GRANT: options 0x04, channel 345,
    /// talkgroup 3605, synthetic source 0x123456.
    const SRRCS_GRANT_BODY: [u8; 8] = [0x04, 0x01, 0x59, 0x0E, 0x15, 0x12, 0x34, 0x56];

    fn assert_srrcs_grant(payload: &TsbkPayload) {
        match payload {
            TsbkPayload::GroupVoiceChannelGrant {
                service_options,
                channel,
                talkgroup,
                source,
            } => {
                assert_eq!(*service_options, ServiceOptions::new(0x04));
                assert_eq!(channel.value(), 345);
                assert_eq!(talkgroup.value(), 3605);
                assert_eq!(source.value(), 0x123456);
            }
            other => panic!("expected GroupVoiceChannelGrant, got {other:?}"),
        }
    }

    #[test]
    fn parse_group_voice_channel_grant() {
        let tsbk = make_tsbk(0x80, MFID_STANDARD, SRRCS_GRANT_BODY);
        let parsed = parse(&tsbk).unwrap();

        assert_eq!(parsed.header.opcode, TsbkOpcode::GroupVoiceChannelGrant);
        assert_eq!(parsed.header.message_name(), "GRP_V_CH_GRANT");
        assert_srrcs_grant(&parsed.payload);
    }

    #[test]
    fn group_voice_grant_keeps_service_options() {
        // Emergency, protected, priority 7 (AABC-E Figure 2.3.24-1).
        let mut body = SRRCS_GRANT_BODY;
        body[0] = 0xC7;
        let parsed = parse(&make_tsbk(0x80, MFID_STANDARD, body)).unwrap();
        match parsed.payload {
            TsbkPayload::GroupVoiceChannelGrant {
                service_options, ..
            } => {
                assert!(service_options.emergency());
                assert!(service_options.protected());
                assert!(!service_options.full_duplex());
                assert!(!service_options.packet_switched());
                assert_eq!(service_options.priority(), 7);
            }
            other => panic!("expected GroupVoiceChannelGrant, got {other:?}"),
        }
    }

    #[test]
    fn grant_channel_splits_into_identifier_and_index() {
        let body = [0x00, 0x61, 0x23, 0x00, 0x42, 0x01, 0x02, 0x03];
        let parsed = parse(&make_tsbk(0x80, MFID_STANDARD, body)).unwrap();
        match parsed.payload {
            TsbkPayload::GroupVoiceChannelGrant {
                channel,
                talkgroup,
                source,
                ..
            } => {
                assert_eq!(channel.identifier(), 6);
                assert_eq!(channel.index(), 0x123);
                assert_eq!(talkgroup.value(), 66);
                assert_eq!(source.value(), 0x010203);
            }
            other => panic!("expected GroupVoiceChannelGrant, got {other:?}"),
        }
    }

    #[test]
    fn alternate_standard_mfid_parses_as_standard() {
        let parsed = parse(&make_tsbk(0x80, MFID_STANDARD_ALT, SRRCS_GRANT_BODY)).unwrap();
        assert_eq!(parsed.header.message_name(), "GRP_V_CH_GRANT");
        assert_srrcs_grant(&parsed.payload);
    }

    #[test]
    fn other_vendor_mfid_parses_as_unknown() {
        let parsed = parse(&make_tsbk(0x80, 0xA4, SRRCS_GRANT_BODY)).unwrap();
        assert_eq!(parsed.header.opcode, TsbkOpcode::GroupVoiceChannelGrant);
        assert_eq!(parsed.header.message_name(), "UNKNOWN");
        match parsed.payload {
            TsbkPayload::Unknown { data } => assert_eq!(data, SRRCS_GRANT_BODY),
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn parse_motorola_group_regroup_add() {
        let body = [0x0E, 0x79, 0x0E, 0x7B, 0x0E, 0x7B, 0x0E, 0x79];
        let parsed = parse(&make_tsbk(0x80, MFID_MOTOROLA, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "MOT_GRG_ADD_CMD");
        match parsed.payload {
            TsbkPayload::MotorolaGroupRegroupAdd {
                supergroup,
                talkgroups,
            } => {
                assert_eq!(supergroup.value(), 3705);
                assert_eq!(talkgroups.map(TalkgroupId::value), [3707, 3707, 3705]);
            }
            other => panic!("expected MotorolaGroupRegroupAdd, got {other:?}"),
        }
    }

    #[test]
    fn parse_motorola_group_regroup_delete() {
        // As on RUSH: every slot names the one-talkgroup supergroup 4013.
        let body = [0x0F, 0xAD, 0x0F, 0xAD, 0x0F, 0xAD, 0x0F, 0xAD];
        let parsed = parse(&make_tsbk(0x81, MFID_MOTOROLA, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "MOT_GRG_DEL_CMD");
        match parsed.payload {
            TsbkPayload::MotorolaGroupRegroupDelete {
                supergroup,
                talkgroups,
            } => {
                assert_eq!(supergroup.value(), 4013);
                assert_eq!(talkgroups.map(TalkgroupId::value), [4013; 3]);
            }
            other => panic!("expected MotorolaGroupRegroupDelete, got {other:?}"),
        }
    }

    #[test]
    fn parse_motorola_group_regroup_channel_grant() {
        let body = [0x00, 0x00, 0xCF, 0x0E, 0x79, 0x23, 0x45, 0x67];
        let parsed = parse(&make_tsbk(0x82, MFID_MOTOROLA, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "MOT_GRG_CN_GRANT");
        match parsed.payload {
            TsbkPayload::MotorolaGroupRegroupChannelGrant {
                service_options,
                channel,
                supergroup,
                source,
            } => {
                assert_eq!(service_options, 0);
                assert_eq!(channel.value(), 207);
                assert_eq!(supergroup.value(), 3705);
                assert_eq!(source.value(), 0x234567);
            }
            other => panic!("expected MotorolaGroupRegroupChannelGrant, got {other:?}"),
        }
    }

    #[test]
    fn parse_motorola_group_regroup_channel_grant_update() {
        let body = [0x01, 0xB1, 0x0E, 0x79, 0x01, 0xB2, 0x0E, 0x7A];
        let parsed = parse(&make_tsbk(0x83, MFID_MOTOROLA, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "MOT_GRG_CN_GRANT_UPDT");
        match parsed.payload {
            TsbkPayload::MotorolaGroupRegroupChannelGrantUpdate {
                channel_a,
                supergroup_a,
                channel_b,
                supergroup_b,
            } => {
                assert_eq!(channel_a.value(), 433);
                assert_eq!(supergroup_a.value(), 3705);
                assert_eq!(channel_b.value(), 434);
                assert_eq!(supergroup_b.value(), 3706);
            }
            other => panic!("expected MotorolaGroupRegroupChannelGrantUpdate, got {other:?}"),
        }
    }

    #[test]
    fn srrcs_motorola_grant_update_vector() {
        let body = [0x01, 0xB1, 0x0E, 0x79, 0x01, 0xB1, 0x0E, 0x79];
        let parsed = parse(&make_tsbk(0x83, MFID_MOTOROLA, body)).unwrap();
        match parsed.payload {
            TsbkPayload::MotorolaGroupRegroupChannelGrantUpdate {
                channel_a,
                supergroup_a,
                channel_b,
                supergroup_b,
            } => {
                assert_eq!((channel_a.value(), supergroup_a.value()), (433, 3705));
                assert_eq!((channel_b.value(), supergroup_b.value()), (433, 3705));
            }
            other => panic!("expected MotorolaGroupRegroupChannelGrantUpdate, got {other:?}"),
        }
    }

    #[test]
    fn unparsed_motorola_opcodes_are_unknown() {
        let body = [0xC0, 0x80, 0xC0, 0x00, 0x00, 0x00, 0x08, 0x00];
        // 0x05 and 0x09 would be UU_ANS_REQ and
        // TELE_INT_CH_GRANT_UPDT under a standard MFID; 0x0B (MOT_BSI) is
        // not parsed either.
        for opcode_byte in [0x85, 0x89, 0x8B] {
            let parsed = parse(&make_tsbk(opcode_byte, MFID_MOTOROLA, body)).unwrap();
            assert_eq!(parsed.header.message_name(), "UNKNOWN");
            match parsed.payload {
                TsbkPayload::Unknown { data } => assert_eq!(data, body),
                other => panic!("expected Unknown for {opcode_byte:#04X}, got {other:?}"),
            }
        }
    }

    #[test]
    fn standard_mfid_keeps_standard_message_names() {
        let body = [0; 8];
        let parsed = parse(&make_tsbk(0x89, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "TELE_INT_CH_GRANT_UPDT");
        assert!(matches!(
            parsed.payload,
            TsbkPayload::TelephoneInterconnectChannelGrantUpdate { .. }
        ));
    }

    /// A vendor MFID that is neither standard nor Motorola.
    const MFID_OTHER_VENDOR: u8 = 0xA4;

    /// Payload variant name, for the grant-family dispatch table below.
    fn payload_variant(payload: &TsbkPayload) -> &'static str {
        match payload {
            TsbkPayload::GroupVoiceChannelGrant { .. } => "GroupVoiceChannelGrant",
            TsbkPayload::GroupVoiceChannelGrantUpdate { .. } => "GroupVoiceChannelGrantUpdate",
            TsbkPayload::GroupVoiceChannelGrantUpdateExplicit { .. } => {
                "GroupVoiceChannelGrantUpdateExplicit"
            }
            TsbkPayload::MotorolaGroupRegroupAdd { .. } => "MotorolaGroupRegroupAdd",
            TsbkPayload::MotorolaGroupRegroupDelete { .. } => "MotorolaGroupRegroupDelete",
            TsbkPayload::MotorolaGroupRegroupChannelGrant { .. } => {
                "MotorolaGroupRegroupChannelGrant"
            }
            TsbkPayload::MotorolaGroupRegroupChannelGrantUpdate { .. } => {
                "MotorolaGroupRegroupChannelGrantUpdate"
            }
            TsbkPayload::Unknown { .. } => "Unknown",
            _ => "other",
        }
    }

    #[test]
    fn grant_opcodes_dispatch_on_mfid() {
        // (opcode, MFID, message name, payload variant)
        let table = [
            (
                0x00,
                MFID_STANDARD,
                "GRP_V_CH_GRANT",
                "GroupVoiceChannelGrant",
            ),
            (
                0x00,
                MFID_STANDARD_ALT,
                "GRP_V_CH_GRANT",
                "GroupVoiceChannelGrant",
            ),
            (
                0x00,
                MFID_MOTOROLA,
                "MOT_GRG_ADD_CMD",
                "MotorolaGroupRegroupAdd",
            ),
            (
                0x01,
                MFID_MOTOROLA,
                "MOT_GRG_DEL_CMD",
                "MotorolaGroupRegroupDelete",
            ),
            (0x00, MFID_OTHER_VENDOR, "UNKNOWN", "Unknown"),
            (
                0x02,
                MFID_STANDARD,
                "GRP_V_CH_GRANT_UPDT",
                "GroupVoiceChannelGrantUpdate",
            ),
            (
                0x02,
                MFID_STANDARD_ALT,
                "GRP_V_CH_GRANT_UPDT",
                "GroupVoiceChannelGrantUpdate",
            ),
            (
                0x02,
                MFID_MOTOROLA,
                "MOT_GRG_CN_GRANT",
                "MotorolaGroupRegroupChannelGrant",
            ),
            (0x02, MFID_OTHER_VENDOR, "UNKNOWN", "Unknown"),
            (
                0x03,
                MFID_STANDARD,
                "GRP_V_CH_GRANT_UPDT_EXP",
                "GroupVoiceChannelGrantUpdateExplicit",
            ),
            (
                0x03,
                MFID_STANDARD_ALT,
                "GRP_V_CH_GRANT_UPDT_EXP",
                "GroupVoiceChannelGrantUpdateExplicit",
            ),
            (
                0x03,
                MFID_MOTOROLA,
                "MOT_GRG_CN_GRANT_UPDT",
                "MotorolaGroupRegroupChannelGrantUpdate",
            ),
            (0x03, MFID_OTHER_VENDOR, "UNKNOWN", "Unknown"),
        ];
        for (opcode, mfid, name, variant) in table {
            let parsed = parse(&make_tsbk(0x80 | opcode, mfid, SRRCS_GRANT_BODY)).unwrap();
            let case = format!("opcode {opcode:#04X}, MFID {mfid:#04X}");
            assert_eq!(parsed.header.message_name(), name, "{case}");
            assert_eq!(payload_variant(&parsed.payload), variant, "{case}");
        }
    }

    #[test]
    fn parse_rejects_bad_crc_for_motorola_grants() {
        for opcode_byte in [0x82, 0x83] {
            let mut tsbk = make_tsbk(opcode_byte, MFID_MOTOROLA, SRRCS_GRANT_BODY);
            let stored_crc = u16::from_be_bytes([tsbk[10], tsbk[11]]) ^ 0x0001;
            tsbk[10..].copy_from_slice(&stored_crc.to_be_bytes());
            match parse(&tsbk) {
                Err(P25Error::CrcMismatch { expected, actual }) => {
                    assert_eq!(expected, stored_crc);
                    assert_eq!(actual, crc::crc16(&tsbk[..10]));
                }
                other => panic!("expected CrcMismatch for {opcode_byte:#04X}, got {other:?}"),
            }
        }
    }

    #[test]
    fn parse_unchecked_dispatches_on_motorola_mfid() {
        let body = [0x00, 0x00, 0xCF, 0x0E, 0x79, 0x23, 0x45, 0x67];
        let mut tsbk = make_tsbk(0x82, MFID_MOTOROLA, body);
        tsbk[10..].copy_from_slice(&[0xD7, 0xD7]);
        assert!(parse(&tsbk).is_err(), "the CRC must be bad for this test");
        let parsed = parse_unchecked(&tsbk);
        assert_eq!(parsed.header.message_name(), "MOT_GRG_CN_GRANT");
        match parsed.payload {
            TsbkPayload::MotorolaGroupRegroupChannelGrant {
                channel,
                supergroup,
                ..
            } => {
                assert_eq!(channel.value(), 207);
                assert_eq!(supergroup.value(), 3705);
            }
            other => panic!("expected MotorolaGroupRegroupChannelGrant, got {other:?}"),
        }
    }

    #[test]
    fn parse_group_voice_grant_update() {
        let data: [u8; 10] = [
            0x82, // last_block=1, protected=0, opcode=0x02
            0x00, 0x61, 0x23, // channel_a
            0x00, 0x42, // talkgroup_a
            0x71, 0x45, // channel_b
            0x00, 0x99, // talkgroup_b
        ];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();

        match parsed.payload {
            TsbkPayload::GroupVoiceChannelGrantUpdate {
                channel_a,
                talkgroup_a,
                channel_b,
                talkgroup_b,
            } => {
                assert_eq!(channel_a.value(), 0x6123);
                assert_eq!(talkgroup_a.value(), 66);
                assert_eq!(channel_b.value(), 0x7145);
                assert_eq!(talkgroup_b.value(), 0x0099);
            }
            other => panic!("expected GroupVoiceChannelGrantUpdate, got {other:?}"),
        }
    }

    #[test]
    fn parse_rfss_status_broadcast() {
        // From p25.rs test adjusted for our format
        let data: [u8; 10] = [
            0xBA, // last_block=1, protected=0, opcode=0x3A
            0x00, 0xCC, // area
            0x10, 0xAA, // system: 0x0AA
            0xE7, // rfss
            0x18, // site
            0xD5, 0x73, // channel
            0x51, // services
        ];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();

        match parsed.payload {
            TsbkPayload::RfssStatusBroadcast {
                lra,
                flags,
                system_id,
                rfss_id,
                site_id,
                channel,
                service_class,
            } => {
                assert_eq!(lra.value(), 0xCC);
                // Octet 3 = 0x10: A set, R clear.
                assert!(flags.network_active);
                assert!(!flags.roamer_reaccess_control);
                assert_eq!(service_class.value(), 0x51);
                assert_eq!(system_id.value(), 0x0AA);
                assert_eq!(rfss_id.value(), 0xE7);
                assert_eq!(site_id.value(), 0x18);
                assert_eq!(channel.value(), 0xD573);
                assert_eq!(channel.identifier(), 0xD);
                assert_eq!(channel.index(), 0x573);
            }
            other => panic!("expected RfssStatusBroadcast, got {other:?}"),
        }
    }

    #[test]
    fn parse_network_status_broadcast() {
        let data: [u8; 10] = [
            0xBB, // last_block=1, protected=0, opcode=0x3B
            0x00, 0xCA, // area
            0xFC, 0x2B, // wacn hi
            0xCF, // wacn lo | sys hi
            0x5B, // sys lo
            0xDC, 0xE7, // channel
            0x51, // services
        ];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();

        assert_eq!(parsed.header.message_name(), "NET_STS_BCST");
        match parsed.payload {
            TsbkPayload::NetworkStatusBroadcast {
                lra,
                wacn,
                system_id,
                channel,
                service_class,
            } => {
                assert_eq!(lra.value(), 0xCA);
                assert_eq!(wacn.value(), 0xFC2BC);
                assert_eq!(system_id.value(), 0xF5B);
                assert_eq!(channel.value(), 0xDCE7);
                assert_eq!(service_class.value(), 0x51);
            }
            other => panic!("expected NetworkStatusBroadcast, got {other:?}"),
        }
    }

    #[test]
    fn parse_adjacent_status_broadcast() {
        let data: [u8; 10] = [
            0xBC, // last_block=1, protected=0, opcode=0x3C
            0x00, 0xAA, // area
            0x1B, 0xCD, // system
            0x05, // rfss
            0x0A, // site
            0x61, 0x23, // channel
            0xFF, // services
        ];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();

        match parsed.payload {
            TsbkPayload::AdjacentStatusBroadcast {
                lra,
                flags,
                system_id,
                rfss_id,
                site_id,
                channel,
                service_class,
            } => {
                assert_eq!(lra.value(), 0xAA);
                // Octet 3 = 0x1B: only A set.
                assert_eq!(
                    flags,
                    AdjacentSiteFlags {
                        conventional: false,
                        failure: false,
                        valid: false,
                        network_active: true,
                    }
                );
                assert_eq!(system_id.value(), 0xBCD);
                assert_eq!(rfss_id.value(), 5);
                assert_eq!(site_id.value(), 10);
                assert_eq!(channel.value(), 0x6123);
                assert_eq!(service_class.value(), 0xFF);
            }
            other => panic!("expected AdjacentStatusBroadcast, got {other:?}"),
        }
    }

    /// The ADJ_STS_BCST flags of octet 3 (AABC-E Figure 6.2.2-1), one at
    /// a time; the system ID's nibble is not a flag.
    #[test]
    fn adjacent_status_flags_are_octet_3_bits_7_to_4() {
        let flags_of = |octet_3: u8| {
            let body = [0x01, octet_3, 0x23, 0x01, 0x02, 0x00, 0x10, 0x70];
            match parse(&make_tsbk(0xBC, MFID_STANDARD, body))
                .unwrap()
                .payload
            {
                TsbkPayload::AdjacentStatusBroadcast {
                    flags, system_id, ..
                } => (flags, system_id.value() & 0xF00),
                other => panic!("expected AdjacentStatusBroadcast, got {other:?}"),
            }
        };
        let none = AdjacentSiteFlags {
            conventional: false,
            failure: false,
            valid: false,
            network_active: false,
        };
        assert_eq!(flags_of(0x0F), (none, 0xF00));
        let conventional = AdjacentSiteFlags {
            conventional: true,
            ..none
        };
        assert_eq!(flags_of(0x80), (conventional, 0));
        assert_eq!(
            flags_of(0x40),
            (
                AdjacentSiteFlags {
                    failure: true,
                    ..none
                },
                0
            )
        );
        assert_eq!(
            flags_of(0x20),
            (
                AdjacentSiteFlags {
                    valid: true,
                    ..none
                },
                0
            )
        );
        let active = AdjacentSiteFlags {
            network_active: true,
            ..none
        };
        assert_eq!(flags_of(0x10), (active, 0));
    }

    /// RFSS_STS_BCST octet 3 (AABC-E Figure 6.2.15-1): bits 7-6 are
    /// reserved, bit 5 is R and bit 4 is A.
    #[test]
    fn rfss_status_flags_skip_the_reserved_bits() {
        let flags_of = |octet_3: u8| {
            let body = [0x01, octet_3, 0xF2, 0x01, 0x0C, 0x00, 0xD7, 0x70];
            match parse(&make_tsbk(0xBA, MFID_STANDARD, body))
                .unwrap()
                .payload
            {
                TsbkPayload::RfssStatusBroadcast {
                    flags, system_id, ..
                } => (
                    flags.roamer_reaccess_control,
                    flags.network_active,
                    system_id.value(),
                ),
                other => panic!("expected RfssStatusBroadcast, got {other:?}"),
            }
        };
        assert_eq!(flags_of(0xC5), (false, false, 0x5F2));
        assert_eq!(flags_of(0x25), (true, false, 0x5F2));
        assert_eq!(flags_of(0x15), (false, true, 0x5F2));
    }

    #[test]
    fn parse_unknown_opcode_captures_payload() {
        let data: [u8; 10] = [
            0x8F, // last_block=1, protected=0, opcode=0x0F (unknown)
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
        ];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();

        assert_eq!(parsed.header.opcode, TsbkOpcode::Unknown(0x0F));
        match parsed.payload {
            TsbkPayload::Unknown { data } => {
                assert_eq!(data, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn parse_protected_flag() {
        // opcode 0x00 with protected=1: byte 0 = 0b11000000 = 0xC0
        let data: [u8; 10] = [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();
        assert!(parsed.header.protected);
        assert!(parsed.header.last_block);
    }

    #[test]
    fn protected_tsbk_is_not_field_decoded() {
        // P = 1: the opcode bits and arguments are ciphertext
        // (AABB-B §5.2). Opcode bits 0x00 and 0x3D would otherwise read as
        // a grant and an identifier update.
        for opcode_byte in [0xC0, 0xFD, 0x40] {
            let tsbk = make_tsbk(opcode_byte, MFID_STANDARD, SRRCS_GRANT_BODY);
            let parsed = parse(&tsbk).unwrap();
            assert!(parsed.header.protected);
            assert_eq!(parsed.header.message_name(), "PROTECTED");
            match parsed.payload {
                TsbkPayload::Protected { data } => assert_eq!(data, SRRCS_GRANT_BODY),
                other => panic!("expected Protected for {opcode_byte:#04X}, got {other:?}"),
            }
            let mut table = IdentTable::new();
            assert!(!table.update(&parsed), "never an identifier update");
        }
    }

    #[test]
    fn protected_vendor_tsbk_is_protected() {
        let parsed = parse(&make_tsbk(0xC2, MFID_MOTOROLA, SRRCS_GRANT_BODY)).unwrap();
        assert_eq!(parsed.header.message_name(), "PROTECTED");
        assert!(matches!(parsed.payload, TsbkPayload::Protected { .. }));
    }

    #[test]
    fn protected_tsbk_still_checks_the_crc() {
        let mut tsbk = make_tsbk(0xC0, MFID_STANDARD, SRRCS_GRANT_BODY);
        tsbk[11] ^= 0x01;
        assert!(matches!(parse(&tsbk), Err(P25Error::CrcMismatch { .. })));
    }

    #[test]
    fn dibits_to_bytes_correct() {
        let dibits: Vec<Dibit> = [
            0b00, 0b11, 0b00, 0b11, // 0x33
            0b10, 0b01, 0b10, 0b01, // 0x99
            0b11, 0b11, 0b11, 0b11, // 0xFF
        ]
        .iter()
        .flat_map(|&b| std::iter::once(Dibit::new(b)))
        .collect();

        // Need 48 dibits, pad with zeros
        let mut full = dibits;
        while full.len() < 48 {
            full.push(Dibit::new(0));
        }

        let bytes = dibits_to_bytes(&full).unwrap();
        assert_eq!(bytes[0], 0b00110011);
        assert_eq!(bytes[1], 0b10011001);
        assert_eq!(bytes[2], 0b11111111);
    }

    #[test]
    fn dibits_to_bytes_wrong_length() {
        let short: Vec<Dibit> = vec![Dibit::new(0); 40];
        assert!(dibits_to_bytes(&short).is_err());
    }

    #[test]
    fn identifier_update_parsing() {
        // From p25.rs test vector for ChannelParamsUpdate (opcode 0x3D):
        // id=6, bw=12500 Hz, offset=-45 MHz, spacing=6250 Hz, base=851006250 Hz
        // rx_freq(9) = 851006250 + 6250*9 = 851062500
        let data: [u8; 10] = [
            0xBD, // last_block=1, opcode=0x3D
            0x00, 0x63, 0x22, 0xD0, 0x32, 0x0A, 0x25, 0x10, 0xA2,
        ];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();

        match parsed.payload {
            TsbkPayload::IdentifierUpdate {
                identifier,
                bandwidth,
                transmit_offset,
                channel_spacing,
                base_frequency,
                channel_type,
            } => {
                assert_eq!(identifier, 6);
                assert_eq!(bandwidth, Some(12_500));
                assert_eq!(transmit_offset, Some(-45_000_000));
                assert_eq!(channel_type, None);
                assert_eq!(channel_spacing, 6_250);
                assert_eq!(base_frequency, 851_006_250);
                // Verify frequency calculation:
                // freq(9) = base_frequency + channel_spacing * 9
                let freq = base_frequency + (channel_spacing as u64) * 9;
                assert_eq!(freq, 851_062_500);
            }
            other => panic!("expected IdentifierUpdate, got {other:?}"),
        }
    }

    #[test]
    fn parse_unit_to_unit_answer_request() {
        let data: [u8; 10] = [
            0x85, // last_block=1, opcode=0x05
            0x00, // mfid
            0xA3, // service options
            0x00, // reserved
            0x11, 0x22, 0x33, // target
            0x44, 0x55, 0x66, // source
        ];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();

        assert_eq!(parsed.header.opcode, TsbkOpcode::UnitToUnitAnswerRequest);
        match parsed.payload {
            TsbkPayload::UnitToUnitAnswerRequest {
                service_options,
                target,
                source,
            } => {
                assert_eq!(service_options.raw(), 0xA3);
                assert!(service_options.emergency());
                assert!(!service_options.protected());
                assert!(service_options.full_duplex());
                assert_eq!(service_options.priority(), 3);
                assert_eq!(target.value(), 0x112233);
                assert_eq!(source.value(), 0x445566);
            }
            other => panic!("expected UnitToUnitAnswerRequest, got {other:?}"),
        }
    }

    #[test]
    fn parse_group_voice_grant_update_explicit() {
        let data: [u8; 10] = [
            0x83, // last_block=1, opcode=0x03
            0x00, // mfid=0 (standard)
            0xA3, // service options
            0x00, // reserved
            0x61, 0x23, // transmit channel
            0x71, 0x45, // receive channel
            0x00, 0x42, // talkgroup 66
        ];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();

        assert_eq!(
            parsed.header.opcode,
            TsbkOpcode::GroupVoiceChannelGrantUpdateExplicit
        );
        match parsed.payload {
            TsbkPayload::GroupVoiceChannelGrantUpdateExplicit {
                service_options,
                transmit_channel,
                receive_channel,
                talkgroup,
            } => {
                assert_eq!(service_options.raw(), 0xA3);
                assert_eq!(transmit_channel.value(), 0x6123);
                assert_eq!(receive_channel.value(), 0x7145);
                assert_eq!(talkgroup.value(), 66);
            }
            other => panic!("expected GroupVoiceChannelGrantUpdateExplicit, got {other:?}"),
        }
    }

    #[test]
    fn parse_group_affiliation_response() {
        let data: [u8; 10] = [
            0xA8, // last_block=1, opcode=0x28
            0x00, // mfid
            0x81, // lg=1, reserved, gav=1
            0x01, 0x00, // announcement group 0x0100
            0x02, 0x00, // group 0x0200
            0xAA, 0xBB, 0xCC, // target
        ];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();

        assert_eq!(parsed.header.opcode, TsbkOpcode::GroupAffiliationResponse);
        match parsed.payload {
            TsbkPayload::GroupAffiliationResponse {
                local_global,
                group_affiliation_value,
                announcement_group,
                group,
                target,
            } => {
                assert_eq!(local_global, 1);
                assert_eq!(group_affiliation_value, 1);
                assert_eq!(announcement_group.value(), 0x0100);
                assert_eq!(group.value(), 0x0200);
                assert_eq!(target.value(), 0xAABBCC);
            }
            other => panic!("expected GroupAffiliationResponse, got {other:?}"),
        }
    }

    #[test]
    fn parse_unit_registration_response() {
        // rv=2 (deny), syid=0xABC
        // Byte 2: rv(2 bits)=10, syid_hi(4 bits)=1010 -> 0b10_0000_1010 but:
        // rv goes into bits 5:4, syid is lower 12 bits across bytes 2-3
        // rv = (data[2] >> 4) & 0x03, syid = (data[2] & 0x0F)<<8 | data[3]
        // For rv=2, syid=0xABC: data[2] = (2<<4) | 0x0A = 0x2A, data[3] = 0xBC
        let data: [u8; 10] = [
            0xAC, // last_block=1, opcode=0x2C
            0x00, // mfid
            0x2A, 0xBC, // rv=2, syid=0xABC
            0x11, 0x22, 0x33, // source_id
            0x44, 0x55, 0x66, // source_address
        ];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();

        assert_eq!(parsed.header.opcode, TsbkOpcode::UnitRegistrationResponse);
        match parsed.payload {
            TsbkPayload::UnitRegistrationResponse {
                response,
                system_id,
                source_id,
                source_address,
            } => {
                assert_eq!(response, 2);
                assert_eq!(system_id.value(), 0xABC);
                assert_eq!(source_id.value(), 0x112233);
                assert_eq!(source_address.value(), 0x445566);
            }
            other => panic!("expected UnitRegistrationResponse, got {other:?}"),
        }
    }

    #[test]
    fn parse_unit_deregistration_ack() {
        // wacn=0xFC2BC, syid=0xF5B (same as network status test)
        let data: [u8; 10] = [
            0xAF, // last_block=1, opcode=0x2F
            0x00, // mfid
            0xFF, // reserved
            0xFC, 0x2B, // wacn hi
            0xCF, // wacn lo | sys hi
            0x5B, // sys lo
            0xAA, 0xBB, 0xCC, // source
        ];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();

        assert_eq!(parsed.header.opcode, TsbkOpcode::UnitDeregistrationAck);
        match parsed.payload {
            TsbkPayload::UnitDeregistrationAck {
                wacn,
                system_id,
                source,
            } => {
                assert_eq!(wacn.value(), 0xFC2BC);
                assert_eq!(system_id.value(), 0xF5B);
                assert_eq!(source.value(), 0xAABBCC);
            }
            other => panic!("expected UnitDeregistrationAck, got {other:?}"),
        }
    }

    /// Bytes 2-9 of an IDEN_UP_VU or IDEN_UP_TDMA from its fields: the
    /// 4-bit type (BW VU or Channel Type), the 14-bit raw transmit offset,
    /// the 10-bit spacing (x 125 Hz) and the 32-bit base (x 5 Hz).
    fn vu_tdma_body(
        identifier: u8,
        type_code: u8,
        offset_raw: u16,
        spacing: u16,
        base: u32,
    ) -> [u8; 8] {
        let word = (u64::from(identifier) << 60)
            | (u64::from(type_code) << 56)
            | (u64::from(offset_raw) << 42)
            | (u64::from(spacing) << 32)
            | u64::from(base);
        word.to_be_bytes()
    }

    /// 851.0125 MHz in 5 Hz units.
    const BASE_851_0125: u32 = 170_202_500;

    #[test]
    fn parse_identifier_update_tdma() {
        // Identifier 2, Channel Type %0011 (2-slot TDMA, 12.5 kHz),
        // offset -45 MHz (sign 0, 3600 x 12.5 kHz), spacing 12.5 kHz.
        let body = vu_tdma_body(2, 0b0011, 3_600, 100, BASE_851_0125);
        let parsed = parse(&make_tsbk(0xB3, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.opcode, TsbkOpcode::IdentifierUpdateTdma);
        match parsed.payload {
            TsbkPayload::IdentifierUpdate {
                identifier,
                bandwidth,
                transmit_offset,
                channel_spacing,
                base_frequency,
                channel_type,
            } => {
                assert_eq!(identifier, 2);
                assert_eq!(bandwidth, Some(12_500), "from the Channel Type");
                assert_eq!(transmit_offset, Some(-45_000_000));
                assert_eq!(channel_spacing, 12_500);
                assert_eq!(base_frequency, 851_012_500);
                assert_eq!(channel_type, Some(ChannelType::new(0b0011)));
            }
            other => panic!("expected IdentifierUpdate, got {other:?}"),
        }
    }

    #[test]
    fn iden_up_tdma_slot_math_in_the_table() {
        let body = vu_tdma_body(2, 0b0011, 3_600, 100, BASE_851_0125);
        let mut table = IdentTable::new();
        assert!(table.update(&parse(&make_tsbk(0xB3, MFID_STANDARD, body)).unwrap()));
        // Channel number 11 = carrier 5, slot 1: 851.075 MHz, not the
        // 851.15 MHz of base + 11 x spacing.
        let channel = ChannelNumber::new(0x200B);
        assert_eq!(table.resolve_frequency(channel).unwrap().hz(), 851_075_000);
        assert_eq!(table.resolve_slot(channel), Some(1));
    }

    #[test]
    fn iden_up_tdma_annex_f_worked_example() {
        // AABC-E Annex F.2: identifier 1, Channel Type %0011, Transmit
        // Offset TDMA %00111000010000 (sign 0: 45 MHz below), spacing $64,
        // base $0A251584 (851.0125 MHz).
        let body = vu_tdma_body(1, 0b0011, 0b00_1110_0001_0000, 0x64, 0x0A25_1584);
        let mut table = IdentTable::new();
        assert!(table.update(&parse(&make_tsbk(0xB3, MFID_STANDARD, body)).unwrap()));
        // F.3: channel numbers 52 and 53 are 851.3375 MHz, LCH 0 and 1.
        for (number, slot) in [(52, 0), (53, 1)] {
            let channel = ChannelNumber::new(0x1000 | number);
            let receive = table.resolve_frequency(channel).unwrap();
            assert_eq!(receive.hz(), 851_337_500, "channel {number}");
            assert_eq!(table.resolve_slot(channel), Some(slot), "channel {number}");
            // F.4: the implicit SU transmit is 45 MHz below.
            let entry = table.get(1).unwrap();
            let transmit = entry.transmit_frequency(number).unwrap();
            assert_eq!(transmit.hz(), 806_337_500, "channel {number}");
        }
    }

    #[test]
    fn iden_up_tdma_bandwidth_follows_the_channel_type() {
        // (Channel Type, bandwidth)
        let table = [
            (0b0010, Some(6_250)),
            (0b0100, Some(25_000)),
            (0b0101, Some(12_500)),
            (0b0110, None),
            (0b1111, None),
        ];
        for (code, expected) in table {
            let body = vu_tdma_body(3, code, 0, 100, BASE_851_0125);
            let parsed = parse(&make_tsbk(0xB3, MFID_STANDARD, body)).unwrap();
            match parsed.payload {
                TsbkPayload::IdentifierUpdate { bandwidth, .. } => {
                    assert_eq!(bandwidth, expected, "{code:#06b}");
                }
                other => panic!("expected IdentifierUpdate, got {other:?}"),
            }
        }
    }

    #[test]
    fn iden_up_vu_bandwidth_codes() {
        // (BW VU, bandwidth), AABC-E Table 2.3.7-1.
        let table = [
            (0b0100, Some(6_250)),
            (0b0101, Some(12_500)),
            (0b0000, None),
            (0b0011, None),
            (0b0110, None),
            (0b1111, None),
        ];
        for (code, expected) in table {
            // 155.0 MHz VHF base, 12.5 kHz spacing, no offset.
            let body = vu_tdma_body(1, code, 0, 100, 31_000_000);
            let parsed = parse(&make_tsbk(0xB4, MFID_STANDARD, body)).unwrap();
            assert_eq!(parsed.header.message_name(), "IDEN_UP_VU");
            match parsed.payload {
                TsbkPayload::IdentifierUpdate {
                    bandwidth,
                    base_frequency,
                    channel_type,
                    ..
                } => {
                    assert_eq!(bandwidth, expected, "{code:#06b}");
                    assert_eq!(base_frequency, 155_000_000);
                    assert_eq!(channel_type, None);
                }
                other => panic!("expected IdentifierUpdate, got {other:?}"),
            }
        }
    }

    #[test]
    fn vu_transmit_offset_sign_and_markers() {
        // (raw 14-bit offset, transmit offset): +600 kHz is 48 x 12.5 kHz.
        let table = [
            (0x2000 | 48, Some(600_000)),
            (48, Some(-600_000)),
            (0x0000, Some(0)),
            (0x2000, None),
        ];
        for (offset_raw, expected) in table {
            let body = vu_tdma_body(1, 0b0101, offset_raw, 100, 31_000_000);
            let parsed = parse(&make_tsbk(0xB4, MFID_STANDARD, body)).unwrap();
            match parsed.payload {
                TsbkPayload::IdentifierUpdate {
                    transmit_offset, ..
                } => assert_eq!(transmit_offset, expected, "{offset_raw:#06X}"),
                other => panic!("expected IdentifierUpdate, got {other:?}"),
            }
        }
    }

    #[test]
    fn iden_up_offset_markers_and_reserved_bandwidth() {
        // IDEN_UP word: identifier 0, BW 0 (reserved), offset $100 (no
        // transmit offset), spacing 50, base 851.00625 MHz.
        let word: u64 = (0x100 << 42) | (50 << 32) | 170_201_250;
        let parsed = parse(&make_tsbk(0xBD, MFID_STANDARD, word.to_be_bytes())).unwrap();
        match parsed.payload {
            TsbkPayload::IdentifierUpdate {
                bandwidth,
                transmit_offset,
                channel_spacing,
                ..
            } => {
                assert_eq!(bandwidth, None);
                assert_eq!(transmit_offset, None);
                assert_eq!(channel_spacing, 6_250);
            }
            other => panic!("expected IdentifierUpdate, got {other:?}"),
        }
        // Offset $000: transmit and receive on the same frequency.
        let word: u64 = (100 << 51) | (50 << 32) | 170_201_250;
        let parsed = parse(&make_tsbk(0xBD, MFID_STANDARD, word.to_be_bytes())).unwrap();
        match parsed.payload {
            TsbkPayload::IdentifierUpdate {
                bandwidth,
                transmit_offset,
                ..
            } => {
                assert_eq!(bandwidth, Some(12_500));
                assert_eq!(transmit_offset, Some(0));
            }
            other => panic!("expected IdentifierUpdate, got {other:?}"),
        }
    }

    /// An identifier table with SRRCS identifier 0: base 851.00625 MHz,
    /// 6.25 kHz spacing (from a real IDEN_UP).
    fn srrcs_ident_table() -> IdentTable {
        let iden_up = make_tsbk(
            0xBD,
            MFID_STANDARD,
            [0x03, 0x22, 0xD0, 0x32, 0x0A, 0x25, 0x10, 0xA2],
        );
        let mut table = IdentTable::new();
        assert!(table.update(&parse(&iden_up).unwrap()));
        table
    }

    #[test]
    fn iden_up_is_opcode_0x3d() {
        let parsed = parse(&make_tsbk(
            0xBD,
            MFID_STANDARD,
            [0x03, 0x22, 0xD0, 0x32, 0x0A, 0x25, 0x10, 0xA2],
        ))
        .unwrap();
        assert_eq!(parsed.header.opcode, TsbkOpcode::IdentifierUpdate);
        assert_eq!(parsed.header.message_name(), "IDEN_UP");
        let table = srrcs_ident_table();
        let channel_7 = ChannelNumber::new(0x0007);
        assert_eq!(
            table.resolve_frequency(channel_7).unwrap().hz(),
            851_050_000
        );
    }

    #[test]
    fn parse_telephone_interconnect_grant_update() {
        // AABC-E Figure 4.2.9-1: options 0x80, channel 0x0115, call timer
        // 600 (60 s), unit 0x345678.
        let body = [0x80, 0x01, 0x15, 0x02, 0x58, 0x34, 0x56, 0x78];
        let parsed = parse(&make_tsbk(0x89, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "TELE_INT_CH_GRANT_UPDT");
        match parsed.payload {
            TsbkPayload::TelephoneInterconnectChannelGrantUpdate(grant) => {
                assert_eq!(grant.service_options.raw(), 0x80);
                assert!(grant.service_options.emergency());
                assert_eq!(grant.channel.value(), 0x0115);
                assert_eq!(grant.call_timer, Some(Duration::from_secs(60)));
                assert_eq!(grant.unit.value(), 0x345678);
            }
            other => panic!("expected TelephoneInterconnectChannelGrantUpdate, got {other:?}"),
        }
    }

    #[test]
    fn telephone_call_timer_zero_is_not_provided() {
        // AABC-E §2.3.8: $0000 means the system gives no call timer, and
        // $0001 is the shortest, 100 ms.
        let timer_of = |high: u8, low: u8| {
            let body = [0x04, 0x01, 0x15, high, low, 0x34, 0x56, 0x78];
            match parse(&make_tsbk(0x89, MFID_STANDARD, body))
                .unwrap()
                .payload
            {
                TsbkPayload::TelephoneInterconnectChannelGrantUpdate(grant) => grant.call_timer,
                other => panic!("expected TelephoneInterconnectChannelGrantUpdate, got {other:?}"),
            }
        };
        assert_eq!(timer_of(0x00, 0x00), None);
        assert_eq!(timer_of(0x00, 0x01), Some(Duration::from_millis(100)));
        assert_eq!(timer_of(0xFF, 0xFF), Some(Duration::from_millis(6_553_500)));
    }

    #[test]
    fn parse_sndcp_data_channel_grant() {
        // SRRCS: options 0, transmit channel 7, receive channel $FFFF,
        // target 0x345678.
        let body = [0x00, 0x00, 0x07, 0xFF, 0xFF, 0x34, 0x56, 0x78];
        let parsed = parse(&make_tsbk(0x94, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "SN-DATA_CHN_GNT");
        match parsed.payload {
            TsbkPayload::SndcpDataChannelGrant {
                service_options,
                transmit_channel,
                receive_channel,
                target,
            } => {
                assert_eq!(service_options.raw(), 0);
                assert_eq!(transmit_channel.value(), 0x0007);
                assert!(receive_channel.is_implicit());
                assert_eq!(target.value(), 0x345678);
                let table = srrcs_ident_table();
                let frequency = table.resolve_frequency(transmit_channel).unwrap();
                assert_eq!(frequency.hz(), 851_050_000);
                // Channel (R) = $FFFF: the implicit uplink, 45 MHz below.
                let uplink = table.resolve_fne_receive(transmit_channel, receive_channel);
                assert_eq!(uplink.unwrap().hz(), 806_050_000);
            }
            other => panic!("expected SndcpDataChannelGrant, got {other:?}"),
        }
    }

    #[test]
    fn parse_sndcp_data_channel_announcement() {
        // SRRCS: AA and RA set, transmit channel 7 (851.05 MHz), receive
        // channel $FFFF, data access control 1.
        let body = [0x00, 0xC0, 0x00, 0x07, 0xFF, 0xFF, 0x00, 0x01];
        let parsed = parse(&make_tsbk(0x96, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "SN-DATA_CHN_ANN_EXP");
        match parsed.payload {
            TsbkPayload::SndcpDataChannelAnnouncementExplicit {
                service_options,
                autonomous_access,
                requested_access,
                transmit_channel,
                receive_channel,
                data_access_control,
            } => {
                assert_eq!(service_options.raw(), 0);
                assert!(autonomous_access);
                assert!(requested_access);
                assert_eq!(transmit_channel.value(), 0x0007);
                assert_eq!(receive_channel.value(), 0xFFFF);
                assert_eq!(data_access_control, 1);
            }
            other => panic!("expected SndcpDataChannelAnnouncementExplicit, got {other:?}"),
        }
    }

    #[test]
    fn sndcp_announcement_octet_2_is_data_service_options() {
        // AABC-E Figure 5.2.7-1: octet 2 is the Data Service Options
        // (protected, packet mode, NSAPI 5); AA and RA are the top bits of
        // octet 3, whose low six bits are reserved.
        let body = [0x55, 0x80, 0x00, 0x07, 0xFF, 0xFF, 0x00, 0x01];
        let parsed = parse(&make_tsbk(0x96, MFID_STANDARD, body)).unwrap();
        match parsed.payload {
            TsbkPayload::SndcpDataChannelAnnouncementExplicit {
                service_options,
                autonomous_access,
                requested_access,
                ..
            } => {
                assert_eq!(service_options.raw(), 0x55);
                let flags = service_options.flags();
                assert!(!flags.emergency());
                assert!(flags.protected());
                assert!(!flags.full_duplex());
                assert!(flags.packet_switched());
                assert_eq!(service_options.nsapi(), 5);
                assert!(autonomous_access);
                assert!(!requested_access);
            }
            other => panic!("expected SndcpDataChannelAnnouncementExplicit, got {other:?}"),
        }
    }

    #[test]
    fn sndcp_announcement_requested_access_only() {
        let body = [0x00, 0x40, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x01];
        let parsed = parse(&make_tsbk(0x96, MFID_STANDARD, body)).unwrap();
        match parsed.payload {
            TsbkPayload::SndcpDataChannelAnnouncementExplicit {
                autonomous_access,
                requested_access,
                ..
            } => {
                assert!(!autonomous_access);
                assert!(requested_access);
            }
            other => panic!("expected SndcpDataChannelAnnouncementExplicit, got {other:?}"),
        }
    }

    #[test]
    fn parse_acknowledge_response_fne_unit_address() {
        // SRRCS: AIV=1, EX=0, service 0x23 (CAN_SRV_REQ), source $FFFFFD,
        // target 0x345678.
        let body = [0xA3, 0x00, 0xFF, 0xFF, 0xFD, 0x34, 0x56, 0x78];
        let parsed = parse(&make_tsbk(0xA0, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "ACK_RSP_FNE");
        match parsed.payload {
            TsbkPayload::AcknowledgeResponseFne {
                service_type,
                address,
                target,
            } => {
                assert_eq!(service_type, 0x23);
                assert_eq!(
                    address,
                    Some(AcknowledgedAddress::Unit(SourceId::new(0xFFFFFD)))
                );
                assert_eq!(target.value(), 0x345678);
            }
            other => panic!("expected AcknowledgeResponseFne, got {other:?}"),
        }
    }

    #[test]
    fn parse_acknowledge_response_fne_system_address() {
        // AIV=1, EX=1, service 0x29 (GRP_AFF_Q_RSP), WACN 0xBEE00,
        // system 0x5F2, target 0x456789.
        let body = [0xE9, 0xBE, 0xE0, 0x05, 0xF2, 0x45, 0x67, 0x89];
        let parsed = parse(&make_tsbk(0xA0, MFID_STANDARD, body)).unwrap();
        match parsed.payload {
            TsbkPayload::AcknowledgeResponseFne {
                service_type,
                address,
                target,
                ..
            } => {
                assert_eq!(service_type, 0x29);
                assert_eq!(
                    address,
                    Some(AcknowledgedAddress::System {
                        wacn: Wacn::new(0xBEE00),
                        system_id: SystemId::new(0x5F2),
                    })
                );
                assert_eq!(target.value(), 0x456789);
            }
            other => panic!("expected AcknowledgeResponseFne, got {other:?}"),
        }
    }

    #[test]
    fn acknowledge_response_without_additional_info_has_no_address() {
        // AIV=0 (AABC-E §2.3.2, §6.2.1): octets 3-6 are to be ignored,
        // whatever EX and the octets say.
        for octet_2 in [0x23, 0x63] {
            let body = [octet_2, 0x00, 0x12, 0x34, 0x56, 0x34, 0x56, 0x78];
            let parsed = parse(&make_tsbk(0xA0, MFID_STANDARD, body)).unwrap();
            match parsed.payload {
                TsbkPayload::AcknowledgeResponseFne {
                    service_type,
                    address,
                    target,
                } => {
                    assert_eq!(service_type, 0x23);
                    assert_eq!(address, None, "octet 2 {octet_2:#04X}");
                    assert_eq!(target.value(), 0x345678);
                }
                other => panic!("expected AcknowledgeResponseFne, got {other:?}"),
            }
        }
    }

    #[test]
    fn acknowledged_emergency_alarm_has_service_type_0x27() {
        // AIV=1, EX=0, service $27 (EMRG_ALRM_REQ), source 0x345678,
        // target 0x345678.
        let body = [0xA7, 0x00, 0x34, 0x56, 0x78, 0x34, 0x56, 0x78];
        let parsed = parse(&make_tsbk(0xA0, MFID_STANDARD, body)).unwrap();
        match parsed.payload {
            TsbkPayload::AcknowledgeResponseFne { service_type, .. } => {
                assert_eq!(service_type, SERVICE_TYPE_EMERGENCY_ALARM);
            }
            other => panic!("expected AcknowledgeResponseFne, got {other:?}"),
        }
    }

    #[test]
    fn ack_rsp_fne_does_not_update_ident_table() {
        // The old IDENT_UP reading of 0x20 produced a 21 GHz base frequency.
        let body = [0xA3, 0x00, 0xFF, 0xFF, 0xFD, 0x34, 0x56, 0x78];
        let parsed = parse(&make_tsbk(0xA0, MFID_STANDARD, body)).unwrap();
        let mut table = IdentTable::new();
        assert!(!table.update(&parsed));
    }

    /// The DENY_RSP fields of bytes 2-9.
    fn deny_response(body: [u8; 8]) -> ServiceResponse {
        let parsed = parse(&make_tsbk(0xA7, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.opcode, TsbkOpcode::DenyResponse);
        assert_eq!(parsed.header.message_name(), "DENY_RSP");
        match parsed.payload {
            TsbkPayload::DenyResponse(response) => response,
            other => panic!("expected DenyResponse, got {other:?}"),
        }
    }

    #[test]
    fn parse_deny_response() {
        // SRRCS shape (AABC-E §6.2.5): AIV=1, service 0x00 (GRP_V_REQ),
        // reason 0x77, octet 4 call options 0x00, octets 5-6 talkgroup
        // 3773, target 0x56789A.
        let response = deny_response([0x80, 0x77, 0x00, 0x0E, 0xBD, 0x56, 0x78, 0x9A]);
        assert_eq!(response.service_type, 0x00);
        assert_eq!(response.reason, 0x77);
        assert_eq!(
            response.additional,
            ResponseInfo::Group {
                call_options: 0x00,
                talkgroup: TalkgroupId::new(3773),
            }
        );
        assert!(response.additional.is_valid());
        assert_eq!(response.target.value(), 0x56789A);
    }

    #[test]
    fn deny_response_group_call_options_are_octet_4() {
        // A GRP_DATA_REQ (0x11) denial with call options 0x44: the options
        // are not part of the group address.
        let response = deny_response([0x91, 0x10, 0x44, 0x0E, 0xBD, 0x56, 0x78, 0x9A]);
        assert_eq!(
            response.additional,
            ResponseInfo::Group {
                call_options: 0x44,
                talkgroup: TalkgroupId::new(3773),
            }
        );
    }

    #[test]
    fn deny_response_individual_service_names_the_called_unit() {
        // UU_V_REQ (0x04), UU_ANS_RSP (0x05) and IND_DATA_REQ (0x10):
        // octets 4-6 are the target unit of the call.
        for service_type in [0x04, 0x05, 0x10] {
            let body = [
                0x80 | service_type,
                0x67,
                0x12,
                0x34,
                0x56,
                0x56,
                0x78,
                0x9A,
            ];
            let response = deny_response(body);
            assert_eq!(response.service_type, service_type);
            assert_eq!(
                response.additional,
                ResponseInfo::Unit(SourceId::new(0x123456)),
                "service {service_type:#04X}"
            );
        }
    }

    #[test]
    fn deny_response_without_additional_info() {
        // AIV=0, service 0x04 (UU_V_REQ) in the low 6 bits: the octets are
        // ignored.
        let response = deny_response([0x04, 0x20, 0x12, 0x34, 0x56, 0x0A, 0x0B, 0x0C]);
        assert_eq!(response.additional, ResponseInfo::NotValid);
        assert!(!response.additional.is_valid());
        assert_eq!(response.service_type, 0x04);
        assert_eq!(response.reason, 0x20);
        assert_eq!(response.target.value(), 0x0A0B0C);
    }

    #[test]
    fn deny_response_of_another_service_keeps_the_raw_octets() {
        // A telephone request (TELE_INT_DIAL_REQ, 0x08) has no DENY_RSP
        // layout, and nor does a queue time: the octets stay raw.
        let response = deny_response([0x88, 0x30, 0x00, 0x00, 0x0C, 0x0A, 0x0B, 0x0C]);
        assert_eq!(
            response.additional,
            ResponseInfo::Unknown([0x00, 0x00, 0x0C])
        );
    }

    #[test]
    fn group_affiliation_value_is_the_low_two_bits() {
        // lg=0, reserved bits 4-5 set, gav=2: only bits 1-0 are the GAV.
        let body = [0x32, 0x00, 0x00, 0x0D, 0xF9, 0x67, 0x89, 0xAB];
        let parsed = parse(&make_tsbk(0xA8, MFID_STANDARD, body)).unwrap();
        match parsed.payload {
            TsbkPayload::GroupAffiliationResponse {
                local_global,
                group_affiliation_value,
                group,
                ..
            } => {
                assert_eq!(local_global, 0);
                assert_eq!(group_affiliation_value, 2);
                assert_eq!(group.value(), 0x0DF9);
            }
            other => panic!("expected GroupAffiliationResponse, got {other:?}"),
        }
    }

    /// The SYNC_BCST payload of the last one on the SRRCS wideband recording.
    const SRRCS_SYNC_BODY: [u8; 8] = [0x00, 0x04, 0x2A, 0x34, 0x51, 0x22, 0x3B, 0xF8];

    #[test]
    fn parse_synchronization_broadcast() {
        let parsed = parse(&make_tsbk(0xB0, MFID_STANDARD, SRRCS_SYNC_BODY)).unwrap();
        assert_eq!(parsed.header.message_name(), "SYNC_BCST");
        match parsed.payload {
            TsbkPayload::SynchronizationBroadcast(sync) => {
                assert_eq!(sync.flags, 0x00042A);
                assert!(sync.system_time_unreliable);
                assert_eq!(sync.microslot, 7160);
                let time = sync.system_time.expect("valid system time");
                assert_eq!(time.to_string(), "2026-02-17T04:17:53.700");
            }
            other => panic!("expected SynchronizationBroadcast, got {other:?}"),
        }
    }

    #[test]
    fn parse_time_date_announcement() {
        // VD, VT and VL set; 2026-02-17 04:17:53 UTC; local offset -480.
        let body = [0xE9, 0xE0, 0x28, 0x80, 0x68, 0x22, 0x3A, 0x80];
        let parsed = parse(&make_tsbk(0xB5, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.opcode, TsbkOpcode::TimeDateAnnouncement);
        assert_eq!(parsed.header.message_name(), "TIME_DATE_ANN");
        match parsed.payload {
            TsbkPayload::TimeDateAnnouncement(announcement) => {
                assert_eq!(announcement.date.unwrap().to_string(), "2026-02-17");
                assert_eq!(announcement.time.unwrap().to_string(), "04:17:53");
                assert_eq!(
                    announcement
                        .local_time_offset
                        .map(|offset| offset.minutes()),
                    Some(-480)
                );
            }
            other => panic!("expected TimeDateAnnouncement, got {other:?}"),
        }
    }

    #[test]
    fn time_date_announcement_under_a_vendor_mfid_is_unknown() {
        let body = [0xE9, 0xE0, 0x28, 0x80, 0x68, 0x22, 0x3A, 0x80];
        let parsed = parse(&make_tsbk(0xB5, MFID_MOTOROLA, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "UNKNOWN");
        assert!(matches!(parsed.payload, TsbkPayload::Unknown { .. }));
    }

    /// SCCB bodies from the SRRCS wideband recording: RFSS 1, site 12,
    /// two channels with service class 0x04 (backup control channel).
    const SRRCS_SCCB_BODY: [u8; 8] = [0x01, 0x0C, 0x01, 0xCB, 0x04, 0x01, 0x5D, 0x04];

    #[test]
    fn parse_secondary_control_channel_broadcast() {
        let parsed = parse(&make_tsbk(0xB9, MFID_STANDARD, SRRCS_SCCB_BODY)).unwrap();
        assert_eq!(parsed.header.message_name(), "SCCB");
        match parsed.payload {
            TsbkPayload::SecondaryControlChannelBroadcast {
                rfss_id,
                site_id,
                channels,
            } => {
                assert_eq!(rfss_id.value(), 1);
                assert_eq!(site_id.value(), 12);
                assert_eq!(channels[0].channel.value(), 0x01CB);
                assert_eq!(channels[0].service_class.value(), 0x04);
                assert_eq!(channels[1].channel.value(), 0x015D);
                assert_eq!(channels[1].service_class.value(), 0x04);
                assert!(channels.iter().all(|slot| slot.is_used()));
            }
            other => panic!("expected SecondaryControlChannelBroadcast, got {other:?}"),
        }
    }

    #[test]
    fn sccb_resolves_to_the_alternate_control_channels() {
        let table = srrcs_ident_table();
        let rotations = [
            (SRRCS_SCCB_BODY, [853_875_000, 853_187_500]),
            (
                [0x01, 0x0C, 0x01, 0x87, 0x04, 0x01, 0xCB, 0x04],
                [853_450_000, 853_875_000],
            ),
            (
                [0x01, 0x0C, 0x01, 0x5D, 0x04, 0x01, 0x87, 0x04],
                [853_187_500, 853_450_000],
            ),
        ];
        for (body, expected) in rotations {
            let parsed = parse(&make_tsbk(0xB9, MFID_STANDARD, body)).unwrap();
            let frequencies: Vec<u64> = alternate_control_channels(&parsed, &table)
                .into_iter()
                .map(Frequency::hz)
                .collect();
            assert_eq!(frequencies, expected, "{body:02X?}");
        }
    }

    #[test]
    fn alternate_control_channels_skips_unused_and_repeated_slots() {
        let table = srrcs_ident_table();
        // Slot 2 has service class 0: unused.
        let empty_class = [0x01, 0x0C, 0x01, 0xCB, 0x04, 0x01, 0x5D, 0x00];
        // Slot 2 has channel 0: unused.
        let empty_channel = [0x01, 0x0C, 0x01, 0xCB, 0x04, 0x00, 0x00, 0x04];
        // Slot 2 repeats slot 1 to fill the message.
        let repeated = [0x01, 0x0C, 0x01, 0xCB, 0x04, 0x01, 0xCB, 0x04];
        for body in [empty_class, empty_channel, repeated] {
            let parsed = parse(&make_tsbk(0xB9, MFID_STANDARD, body)).unwrap();
            assert_eq!(
                alternate_control_channels(&parsed, &table),
                vec![Frequency::from_hz(853_875_000)],
                "{body:02X?}"
            );
        }
    }

    #[test]
    fn alternate_control_channels_needs_the_identifier() {
        let parsed = parse(&make_tsbk(0xB9, MFID_STANDARD, SRRCS_SCCB_BODY)).unwrap();
        assert!(alternate_control_channels(&parsed, &IdentTable::new()).is_empty());
    }

    #[test]
    fn alternate_control_channels_includes_the_current_control_channel() {
        // SRRCS RFSS_STS_BCST: system 0x5F2, RFSS 1, site 12, channel 215
        // (852.35 MHz).
        let body = [0x00, 0x35, 0xF2, 0x01, 0x0C, 0x00, 0xD7, 0x70];
        let parsed = parse(&make_tsbk(0xBA, MFID_STANDARD, body)).unwrap();
        assert_eq!(
            alternate_control_channels(&parsed, &srrcs_ident_table()),
            vec![Frequency::from_hz(852_350_000)]
        );
    }

    #[test]
    fn alternate_control_channels_ignores_other_messages() {
        let table = srrcs_ident_table();
        let grant = parse(&make_tsbk(0x80, MFID_STANDARD, SRRCS_GRANT_BODY)).unwrap();
        assert!(alternate_control_channels(&grant, &table).is_empty());
        // An adjacent site's control channel is not one of this site's.
        let adjacent = [0x00, 0x35, 0xF2, 0x01, 0x03, 0x01, 0xC3, 0x70];
        let parsed = parse(&make_tsbk(0xBC, MFID_STANDARD, adjacent)).unwrap();
        assert!(alternate_control_channels(&parsed, &table).is_empty());
    }

    #[test]
    fn srrcs_network_status_broadcast() {
        let body = [0x00, 0xBE, 0xE0, 0x05, 0xF2, 0x00, 0xD7, 0x70];
        let parsed = parse(&make_tsbk(0xBB, MFID_STANDARD, body)).unwrap();
        match parsed.payload {
            TsbkPayload::NetworkStatusBroadcast {
                lra,
                wacn,
                system_id,
                channel,
                service_class,
            } => {
                assert_eq!(lra.value(), 0x00);
                assert_eq!(wacn.value(), 0xBEE00);
                assert_eq!(system_id.value(), 0x5F2);
                let frequency = srrcs_ident_table().resolve_frequency(channel).unwrap();
                assert_eq!(frequency.hz(), 852_350_000);
                assert_eq!(service_class.value(), 0x70);
            }
            other => panic!("expected NetworkStatusBroadcast, got {other:?}"),
        }
    }

    #[test]
    fn renamed_standard_opcodes_reject_bad_crc() {
        let renamed = [0x89, 0x94, 0x96, 0xA0, 0xA7, 0xB0, 0xB5, 0xB9, 0xBB, 0xBD];
        let new = [
            0x84, 0x86, 0x88, 0x95, 0x9D, 0x9F, 0xA1, 0xA4, 0xA9, 0xAA, 0xB8,
        ];
        for opcode_byte in renamed.into_iter().chain(new) {
            let mut tsbk = make_tsbk(opcode_byte, MFID_STANDARD, SRRCS_SCCB_BODY);
            tsbk[11] ^= 0x01;
            assert!(
                matches!(parse(&tsbk), Err(P25Error::CrcMismatch { .. })),
                "{opcode_byte:#04X}"
            );
        }
    }

    #[test]
    fn vendor_mfid_keeps_audited_opcodes_unknown() {
        // SRRCS sends 0x09 only under MFID $90; it must not parse as
        // TELE_INT_CH_GRANT_UPDT.
        let body = [0x12, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let parsed = parse(&make_tsbk(0x89, MFID_MOTOROLA, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "UNKNOWN");
        assert!(matches!(parsed.payload, TsbkPayload::Unknown { .. }));
    }

    /// The payload of a standard TSBK with `opcode` and bytes 2-9,
    /// checking its message name.
    fn standard_payload(opcode: u8, name: &str, body: [u8; 8]) -> TsbkPayload {
        let parsed = parse(&make_tsbk(0x80 | opcode, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.opcode.raw(), opcode);
        assert_eq!(parsed.header.message_name(), name);
        parsed.payload
    }

    #[test]
    fn parse_unit_to_unit_voice_channel_grant_and_update() {
        // AABC-E Figures 4.2.5-1 and 4.2.8-1: channel (octets 2-3), target
        // (4-6), source (7-9), no service options. Synthetic units.
        let body = [0x01, 0xCB, 0x00, 0x07, 0xD1, 0x00, 0x07, 0xD2];
        let expected = UnitToUnitGrant {
            channel: ChannelNumber::new(0x01CB),
            target: SourceId::new(2001),
            source: SourceId::new(2002),
        };
        match standard_payload(0x04, "UU_V_CH_GRANT", body) {
            TsbkPayload::UnitToUnitVoiceChannelGrant(grant) => assert_eq!(grant, expected),
            other => panic!("expected UnitToUnitVoiceChannelGrant, got {other:?}"),
        }
        match standard_payload(0x06, "UU_V_CH_GRANT_UPDT", body) {
            TsbkPayload::UnitToUnitVoiceChannelGrantUpdate(grant) => assert_eq!(grant, expected),
            other => panic!("expected UnitToUnitVoiceChannelGrantUpdate, got {other:?}"),
        }
    }

    #[test]
    fn parse_telephone_interconnect_channel_grant() {
        // AABC-E Figure 4.2.6-1, the layout of the update: options 0x04,
        // channel 0x01CB, no call timer, unit 2003.
        let body = [0x04, 0x01, 0xCB, 0x00, 0x00, 0x00, 0x07, 0xD3];
        match standard_payload(0x08, "TELE_INT_CH_GRANT", body) {
            TsbkPayload::TelephoneInterconnectChannelGrant(grant) => {
                assert_eq!(
                    grant,
                    TelephoneGrant {
                        service_options: ServiceOptions::new(0x04),
                        channel: ChannelNumber::new(0x01CB),
                        call_timer: None,
                        unit: SourceId::new(2003),
                    }
                );
            }
            other => panic!("expected TelephoneInterconnectChannelGrant, got {other:?}"),
        }
    }

    #[test]
    fn parse_sndcp_data_page_request() {
        // AABC-E Figure 5.2.6-1: data service options (NSAPI 1), reserved
        // octets 3-4 (set here, and ignored), DAC 0x0001, target 2004.
        let body = [0x01, 0xAA, 0xBB, 0x00, 0x01, 0x00, 0x07, 0xD4];
        match standard_payload(0x15, "SN-DATA_PAGE_REQ", body) {
            TsbkPayload::SndcpDataPageRequest {
                service_options,
                data_access_control,
                target,
            } => {
                assert_eq!(service_options.nsapi(), 1);
                assert_eq!(data_access_control, 1);
                assert_eq!(target.value(), 2004);
            }
            other => panic!("expected SndcpDataPageRequest, got {other:?}"),
        }
    }

    #[test]
    fn parse_radio_unit_monitor_command() {
        // AABC-E Figure 6.2.24-1: TX Time 10 s, SM set with the reserved
        // bits set too, TX Mult 3, source 2005, target 2006.
        let body = [0x0A, 0xFF, 0x00, 0x07, 0xD5, 0x00, 0x07, 0xD6];
        match standard_payload(0x1D, "RAD_MON_CMD", body) {
            TsbkPayload::RadioUnitMonitorCommand {
                transmit_time,
                silent,
                transmit_multiplier,
                source,
                target,
            } => {
                assert_eq!(transmit_time, Duration::from_secs(10));
                assert!(silent);
                assert_eq!(transmit_multiplier, 3);
                assert_eq!(source.value(), 2005);
                assert_eq!(target.value(), 2006);
            }
            other => panic!("expected RadioUnitMonitorCommand, got {other:?}"),
        }
        let body = [0x00, 0x01, 0x00, 0x07, 0xD5, 0x00, 0x07, 0xD6];
        match standard_payload(0x1D, "RAD_MON_CMD", body) {
            TsbkPayload::RadioUnitMonitorCommand {
                transmit_time,
                silent,
                transmit_multiplier,
                ..
            } => {
                assert_eq!(transmit_time, Duration::ZERO);
                assert!(!silent);
                assert_eq!(transmit_multiplier, 1);
            }
            other => panic!("expected RadioUnitMonitorCommand, got {other:?}"),
        }
    }

    #[test]
    fn parse_call_alert_and_group_affiliation_query() {
        // AABC-E Figures 6.2.4-1 and 6.2.7-1: reserved octets 2-3 (set
        // here, and ignored), target 2007 (4-6), source 2008 (7-9).
        let body = [0xFF, 0xFF, 0x00, 0x07, 0xD7, 0x00, 0x07, 0xD8];
        match standard_payload(0x1F, "CALL_ALRT", body) {
            TsbkPayload::CallAlert { target, source } => {
                assert_eq!((target.value(), source.value()), (2007, 2008));
            }
            other => panic!("expected CallAlert, got {other:?}"),
        }
        match standard_payload(0x2A, "GRP_AFF_Q", body) {
            TsbkPayload::GroupAffiliationQuery { target, source } => {
                assert_eq!((target.value(), source.value()), (2007, 2008));
            }
            other => panic!("expected GroupAffiliationQuery, got {other:?}"),
        }
    }

    /// The QUE_RSP fields of bytes 2-9.
    fn queued_response(body: [u8; 8]) -> ServiceResponse {
        match standard_payload(0x21, "QUE_RSP", body) {
            TsbkPayload::QueuedResponse(response) => response,
            other => panic!("expected QueuedResponse, got {other:?}"),
        }
    }

    #[test]
    fn parse_queued_response() {
        // AABC-E Figure 6.2.14-1, a GRP_V_REQ queued: reason 0x2F, call
        // options 0x04, talkgroup 3773, target 2009.
        let response = queued_response([0x80, 0x2F, 0x04, 0x0E, 0xBD, 0x00, 0x07, 0xD9]);
        assert_eq!(response.service_type, 0x00);
        assert_eq!(response.reason, 0x2F);
        assert_eq!(
            response.additional,
            ResponseInfo::Group {
                call_options: 0x04,
                talkgroup: TalkgroupId::new(3773),
            }
        );
        assert_eq!(response.target.value(), 2009);
        // A UU_V_REQ queued names the called unit.
        let response = queued_response([0x84, 0x2F, 0x00, 0x07, 0xDA, 0x00, 0x07, 0xD9]);
        assert_eq!(response.additional, ResponseInfo::Unit(SourceId::new(2010)));
        // AIV = 0: ignored.
        let response = queued_response([0x04, 0x2F, 0x00, 0x07, 0xDA, 0x00, 0x07, 0xD9]);
        assert_eq!(response.additional, ResponseInfo::NotValid);
    }

    #[test]
    fn queued_telephone_call_gives_the_queue_time() {
        // AABC-E §6.2.14: a telephone service's octets 4-6 are the expected
        // queue time in 5 s periods; 12 periods is 60 s.
        for service_type in [0x08, 0x09, 0x0A] {
            let body = [
                0x80 | service_type,
                0x2F,
                0x00,
                0x00,
                0x0C,
                0x00,
                0x07,
                0xD9,
            ];
            assert_eq!(
                queued_response(body).additional,
                ResponseInfo::QueueTime(Duration::from_secs(60)),
                "service {service_type:#04X}"
            );
        }
    }

    #[test]
    fn parse_extended_function_command() {
        // AABC-E Figure 6.2.6-1 and Table 2.3.15-1: class $00, operand $7F
        // (radio inhibit), argument source 2011, target 2012.
        let body = [0x00, 0x7F, 0x00, 0x07, 0xDB, 0x00, 0x07, 0xDC];
        match standard_payload(0x24, "EXT_FNCT_CMD", body) {
            TsbkPayload::ExtendedFunctionCommand {
                function,
                arguments,
                target,
            } => {
                assert_eq!(
                    function,
                    ExtendedFunction {
                        class: 0x00,
                        operand: 0x7F
                    }
                );
                assert_eq!(function.name(), Some("RADIO_INHIBIT"));
                assert_eq!(arguments, 2011);
                assert_eq!(target.value(), 2012);
            }
            other => panic!("expected ExtendedFunctionCommand, got {other:?}"),
        }
    }

    #[test]
    fn extended_function_names_follow_table_2_3_15_1() {
        let name = |class, operand| ExtendedFunction { class, operand }.name();
        let named = [
            (0x00, "RADIO_CHECK"),
            (0x7D, "RADIO_DETACH"),
            (0x7E, "RADIO_UNINHIBIT"),
            (0x7F, "RADIO_INHIBIT"),
            (0x80, "RADIO_CHECK_ACK"),
            (0xFD, "RADIO_DETACH_ACK"),
            (0xFE, "RADIO_UNINHIBIT_ACK"),
            (0xFF, "RADIO_INHIBIT_ACK"),
        ];
        for (operand, expected) in named {
            assert_eq!(name(0x00, operand), Some(expected));
        }
        // Reserved operands and classes.
        for (class, operand) in [(0x00, 0x01), (0x00, 0x7C), (0x00, 0x81), (0x00, 0xFC)] {
            assert_eq!(name(class, operand), None, "{class:#04X}/{operand:#04X}");
        }
        for class in [0x01, 0x02, 0x05, 0x06, 0xFF] {
            assert_eq!(name(class, 0x7F), None, "class {class:#04X}");
        }
    }

    /// Bytes 2-9 of an SCCB_EXP (AABC-E Figure 6.2.28-1): RFSS 1, site 12,
    /// Channel (T) 0x01CB (853.875 MHz on SRRCS), reserved octet 6 set,
    /// Channel (R) $FFFF (implicit), class $04 (backup control channel).
    const SCCB_EXP_BODY: [u8; 8] = [0x01, 0x0C, 0x01, 0xCB, 0xFF, 0xFF, 0xFF, 0x04];

    #[test]
    fn parse_secondary_control_channel_broadcast_explicit() {
        match standard_payload(0x29, "SCCB_EXP", SCCB_EXP_BODY) {
            TsbkPayload::SecondaryControlChannelBroadcastExplicit {
                rfss_id,
                site_id,
                channel,
                receive_channel,
            } => {
                assert_eq!((rfss_id.value(), site_id.value()), (1, 12));
                assert_eq!(channel.channel.value(), 0x01CB);
                assert_eq!(channel.service_class.value(), 0x04);
                assert!(receive_channel.is_implicit());
            }
            other => panic!("expected SecondaryControlChannelBroadcastExplicit, got {other:?}"),
        }
    }

    #[test]
    fn sccb_explicit_announces_its_transmit_channel() {
        let table = srrcs_ident_table();
        let parsed = parse(&make_tsbk(0xA9, MFID_STANDARD, SCCB_EXP_BODY)).unwrap();
        let frequencies: Vec<u64> = alternate_control_channels(&parsed, &table)
            .into_iter()
            .map(Frequency::hz)
            .collect();
        assert_eq!(frequencies, [853_875_000]);
        // An empty service class marks the channel unused.
        let mut unused = SCCB_EXP_BODY;
        unused[7] = 0x00;
        let parsed = parse(&make_tsbk(0xA9, MFID_STANDARD, unused)).unwrap();
        assert!(alternate_control_channels(&parsed, &table).is_empty());
    }

    #[test]
    fn parse_system_service_broadcast() {
        // AABC-E Figure 6.2.19-1: T(wuid_validity) 2 (4 h + 2 x 30 min),
        // available and supported services, request priority level 3 with
        // the bits above it set (they are not the level).
        let body = [0x02, 0x3F, 0x05, 0x40, 0x3F, 0xFF, 0xFF, 0xFB];
        match standard_payload(0x38, "SYS_SRV_BCST", body) {
            TsbkPayload::SystemServiceBroadcast {
                wuid_validity,
                services_available,
                services_supported,
                request_priority_level,
            } => {
                assert_eq!(wuid_validity.raw(), 2);
                assert_eq!(wuid_validity.minutes(), Some(300));
                assert_eq!(services_available, 0x3F0540);
                assert_eq!(services_supported, 0x3FFFFF);
                assert_eq!(request_priority_level, 3);
            }
            other => panic!("expected SystemServiceBroadcast, got {other:?}"),
        }
    }

    #[test]
    fn wuid_validity_ff_is_infinite() {
        assert_eq!(WuidValidity::new(0x00).minutes(), Some(240));
        assert_eq!(WuidValidity::new(0xFE).minutes(), Some(240 + 254 * 30));
        assert_eq!(WuidValidity::new(0xFF).minutes(), None);
    }

    #[test]
    fn new_opcodes_under_a_vendor_mfid_stay_unknown() {
        let opcodes = [
            0x04, 0x06, 0x08, 0x15, 0x1D, 0x1F, 0x21, 0x24, 0x29, 0x2A, 0x38,
        ];
        for mfid in [MFID_MOTOROLA, 0xA4] {
            for opcode in opcodes {
                let parsed = parse(&make_tsbk(0x80 | opcode, mfid, SCCB_EXP_BODY)).unwrap();
                assert_eq!(
                    parsed.header.message_name(),
                    "UNKNOWN",
                    "{mfid:#04X} {opcode:#04X}"
                );
                assert!(matches!(parsed.payload, TsbkPayload::Unknown { .. }));
            }
        }
    }

    #[test]
    fn queued_response_of_another_service_keeps_the_raw_octets() {
        // AIV = 1 under service 0x12, which has no QUE_RSP layout here:
        // the octets stay raw.
        let response = queued_response([0x92, 0x2F, 0x00, 0x00, 0x0C, 0x00, 0x07, 0xD9]);
        assert_eq!(response.service_type, 0x12);
        assert_eq!(
            response.additional,
            ResponseInfo::Unknown([0x00, 0x00, 0x0C])
        );
    }

    #[test]
    fn withheld_standard_opcodes_keep_no_arguments() {
        // Standard MFID: no argument byte survives the parse.
        for opcode in WITHHELD_STANDARD_OPCODES {
            let parsed = parse(&make_tsbk(0x80 | opcode, MFID_STANDARD, SCCB_EXP_BODY)).unwrap();
            assert_eq!(parsed.header.opcode, TsbkOpcode::Unknown(opcode));
            assert_eq!(parsed.header.message_name(), "UNKNOWN", "{opcode:#04X}");
            assert!(
                matches!(parsed.payload, TsbkPayload::Withheld),
                "{opcode:#04X}"
            );
        }
        // A vendor MFID gives the opcodes other meanings: raw as before.
        for opcode in WITHHELD_STANDARD_OPCODES {
            let parsed = parse(&make_tsbk(0x80 | opcode, MFID_MOTOROLA, SCCB_EXP_BODY)).unwrap();
            match parsed.payload {
                TsbkPayload::Unknown { data } => assert_eq!(data, SCCB_EXP_BODY),
                other => panic!("expected Unknown for {opcode:#04X}, got {other:?}"),
            }
        }
    }
}
