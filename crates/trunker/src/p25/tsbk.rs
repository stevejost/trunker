//! Trunking Signaling Block (TSBK) packet parser.
//!
//! Parses decoded TSBK payloads (12 bytes) into structured fields based
//! on the manufacturer ID (MFID) and opcode. Handles CRC-16 verification
//! and dispatch.
//!
//! The opcode only names a standard message when the MFID is standard
//! ($00 or $01). Under another MFID the same opcode is a vendor message:
//! the Motorola ($90) group regroup messages are parsed, and every other
//! vendor message is kept as raw bytes.

use std::fmt;
use std::time::Duration;

use crate::p25::consts::{MFID_MOTOROLA, MFID_STANDARD, MFID_STANDARD_ALT};
use crate::p25::crc;
use crate::p25::error::P25Error;
use crate::p25::ident::IdentTable;
use crate::p25::types::{
    ChannelNumber, Dibit, Frequency, RfssId, SiteId, SourceId, SystemId, SystemServiceClass,
    TalkgroupId, Wacn,
};

/// TSBK opcode identifying the message type.
///
/// Names follow TIA-102.AABC (layouts checked against OP25 `tk_p25.py`
/// and SRRCS traffic). An opcode names a standard message only under a
/// standard MFID; see [`TsbkHeader::message_name`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TsbkOpcode {
    /// Group voice channel grant, GRP_V_CH_GRANT (0x00).
    GroupVoiceChannelGrant,
    /// Group voice channel grant update, GRP_V_CH_GRANT_UPDT (0x02).
    GroupVoiceChannelGrantUpdate,
    /// Group voice channel grant update - explicit, GRP_V_CH_GRANT_UPDT_EXP (0x03).
    GroupVoiceChannelGrantUpdateExplicit,
    /// Unit-to-unit answer request, UU_ANS_REQ (0x05).
    UnitToUnitAnswerRequest,
    /// Telephone interconnect voice channel grant update,
    /// TELE_INT_CH_GRANT_UPDT (0x09).
    TelephoneInterconnectChannelGrantUpdate,
    /// SNDCP data channel grant, SN-DATA_CHN_GNT (0x14).
    SndcpDataChannelGrant,
    /// SNDCP data channel announcement - explicit, SN-DATA_CHN_ANN_EXP (0x16).
    SndcpDataChannelAnnouncementExplicit,
    /// Acknowledge response from the FNE, ACK_RSP_FNE (0x20).
    AcknowledgeResponseFne,
    /// Deny response, DENY_RSP (0x27).
    DenyResponse,
    /// Group affiliation response, GRP_AFF_RSP (0x28).
    GroupAffiliationResponse,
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
            0x05 => Self::UnitToUnitAnswerRequest,
            0x09 => Self::TelephoneInterconnectChannelGrantUpdate,
            0x14 => Self::SndcpDataChannelGrant,
            0x16 => Self::SndcpDataChannelAnnouncementExplicit,
            0x20 => Self::AcknowledgeResponseFne,
            0x27 => Self::DenyResponse,
            0x28 => Self::GroupAffiliationResponse,
            0x2C => Self::UnitRegistrationResponse,
            0x2F => Self::UnitDeregistrationAck,
            0x30 => Self::SynchronizationBroadcast,
            0x33 => Self::IdentifierUpdateTdma,
            0x34 => Self::IdentifierUpdateVu,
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
            Self::UnitToUnitAnswerRequest => "UNT_TO_UNT_ANS_REQ",
            Self::TelephoneInterconnectChannelGrantUpdate => "TELE_INT_CH_GRANT_UPDT",
            Self::SndcpDataChannelGrant => "SNDCP_DATA_CH_GRANT",
            Self::SndcpDataChannelAnnouncementExplicit => "SNDCP_DATA_CH_ANN_EXP",
            Self::AcknowledgeResponseFne => "ACK_RSP_FNE",
            Self::DenyResponse => "DENY_RSP",
            Self::GroupAffiliationResponse => "GRP_AFF_RSP",
            Self::UnitRegistrationResponse => "U_REG_RSP",
            Self::UnitDeregistrationAck => "U_DE_REG_ACK",
            Self::SynchronizationBroadcast => "SYNC_BCST",
            Self::IdentifierUpdateTdma => "IDEN_UP_TDMA",
            Self::IdentifierUpdateVu => "IDEN_UP_VU",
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
            Self::UnitToUnitAnswerRequest => 0x05,
            Self::TelephoneInterconnectChannelGrantUpdate => 0x09,
            Self::SndcpDataChannelGrant => 0x14,
            Self::SndcpDataChannelAnnouncementExplicit => 0x16,
            Self::AcknowledgeResponseFne => 0x20,
            Self::DenyResponse => 0x27,
            Self::GroupAffiliationResponse => 0x28,
            Self::UnitRegistrationResponse => 0x2C,
            Self::UnitDeregistrationAck => 0x2F,
            Self::SynchronizationBroadcast => 0x30,
            Self::IdentifierUpdateTdma => 0x33,
            Self::IdentifierUpdateVu => 0x34,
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

/// Motorola (MFID $90) group regroup messages, the only vendor messages
/// parsed into typed payloads.
///
/// Layouts follow OP25 `tk_p25.py`, checked against SRRCS traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MotorolaGroupRegroupOpcode {
    /// Group regroup add command, MOT_GRG_ADD_CMD (0x00).
    Add,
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
            0x02 => Some(Self::ChannelGrant),
            0x03 => Some(Self::ChannelGrantUpdate),
            _ => None,
        }
    }

    /// The message name for JSON output.
    fn name(self) -> &'static str {
        match self {
            Self::Add => "MOT_GRG_ADD_CMD",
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
    /// Whether the payload is encrypted.
    pub protected: bool,
    /// Opcode bits. Names a standard message only when
    /// [`manufacturer_id`](Self::manufacturer_id) is standard; see
    /// [`message_name`](Self::message_name).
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
    /// Standard MFIDs give the standard opcode name, the parsed Motorola
    /// messages give their `MOT_` name, and anything else is "UNKNOWN".
    pub fn message_name(&self) -> &'static str {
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
    /// Group voice channel grant update - explicit (transmit and receive channels).
    GroupVoiceChannelGrantUpdateExplicit {
        /// Service options.
        service_options: u8,
        /// Transmit channel.
        transmit_channel: ChannelNumber,
        /// Receive channel.
        receive_channel: ChannelNumber,
        /// Talkgroup.
        talkgroup: TalkgroupId,
    },
    /// Unit-to-unit answer request.
    UnitToUnitAnswerRequest {
        /// Service options.
        service_options: u8,
        /// Target (destination) unit.
        target: SourceId,
        /// Source unit.
        source: SourceId,
    },
    /// Telephone interconnect voice channel grant update
    /// (TELE_INT_CH_GRANT_UPDT, 0x09).
    TelephoneInterconnectChannelGrantUpdate {
        /// Service options.
        service_options: u8,
        /// Channel in use.
        channel: ChannelNumber,
        /// Call timer: the call's time limit (sent in 100 ms units).
        call_timer: Duration,
        /// Unit on the call.
        target: SourceId,
    },
    /// SNDCP data channel grant (SN-DATA_CHN_GNT, 0x14).
    SndcpDataChannelGrant {
        /// Service options.
        service_options: u8,
        /// Transmit (outbound) data channel.
        transmit_channel: ChannelNumber,
        /// Receive (inbound) data channel.
        receive_channel: ChannelNumber,
        /// Target unit.
        target: SourceId,
    },
    /// SNDCP data channel announcement - explicit (SN-DATA_CHN_ANN_EXP,
    /// 0x16): the site's packet data channel.
    SndcpDataChannelAnnouncementExplicit {
        /// Autonomous access (AA): units may send data without a grant.
        autonomous_access: bool,
        /// Requested access (RA): units may request access to the channel.
        requested_access: bool,
        /// Transmit (outbound) data channel.
        transmit_channel: ChannelNumber,
        /// Receive (inbound) data channel.
        receive_channel: ChannelNumber,
        /// Data access control value.
        data_access_control: u16,
    },
    /// Acknowledge response from the FNE (ACK_RSP_FNE, 0x20).
    AcknowledgeResponseFne {
        /// Additional information valid (AIV): `address` carries data.
        additional_info_valid: bool,
        /// Service type (inbound opcode) being acknowledged.
        service_type: u8,
        /// The unit or system the acknowledgement is from.
        address: AcknowledgedAddress,
        /// Target unit.
        target: SourceId,
    },
    /// Deny response (DENY_RSP, 0x27).
    DenyResponse {
        /// Additional information valid (AIV): `additional` carries data.
        additional_info_valid: bool,
        /// Service type (inbound opcode) being denied.
        service_type: u8,
        /// Deny reason.
        reason: u8,
        /// Additional information, such as the requested talkgroup.
        additional: SourceId,
        /// Target unit.
        target: SourceId,
    },
    /// Identifier table update.
    IdentifierUpdate {
        /// 4-bit identifier.
        identifier: u8,
        /// Channel bandwidth in hertz.
        bandwidth: u32,
        /// Transmit offset in hertz (signed).
        transmit_offset: i64,
        /// Channel spacing in hertz.
        channel_spacing: u32,
        /// Base frequency in hertz.
        base_frequency: u64,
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
    /// Unit deregistration acknowledgement.
    UnitDeregistrationAck {
        /// WACN identifier.
        wacn: Wacn,
        /// System identifier.
        system_id: SystemId,
        /// Source unit.
        source: SourceId,
    },
    /// Synchronization broadcast (SYNC_BCST, 0x30): the system time.
    SynchronizationBroadcast {
        /// The 24 flag bits (US, IST, MM, MC, VL, LTO) as transmitted.
        flags: u32,
        /// The system date and time, or `None` when a field is out of range.
        system_time: Option<SystemDateTime>,
        /// Microslot within the minute (7.5 ms units).
        microslot: u16,
    },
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
    /// Network status broadcast (NET_STS_BCST, 0x3B).
    NetworkStatusBroadcast {
        /// Wide Area Communication Network identifier.
        wacn: Wacn,
        /// System identifier.
        system_id: SystemId,
        /// Control channel.
        channel: ChannelNumber,
        /// Services the control channel offers.
        service_class: SystemServiceClass,
    },
    /// RFSS status broadcast.
    RfssStatusBroadcast {
        /// System identifier.
        system_id: SystemId,
        /// RF subsystem identifier.
        rfss_id: RfssId,
        /// Site identifier.
        site_id: SiteId,
        /// Control channel.
        channel: ChannelNumber,
    },
    /// Adjacent site status broadcast.
    AdjacentStatusBroadcast {
        /// System identifier.
        system_id: SystemId,
        /// RF subsystem identifier.
        rfss_id: RfssId,
        /// Site identifier.
        site_id: SiteId,
        /// Control channel.
        channel: ChannelNumber,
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
    /// Motorola group regroup channel grant (MOT_GRG_CN_GRANT, 0x02/$90):
    /// a supergroup call keyed up on a channel.
    MotorolaGroupRegroupChannelGrant {
        /// Service options.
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
    /// Unknown or unhandled (MFID, opcode) pair (raw payload bytes).
    Unknown {
        /// Raw payload bytes (2..10).
        data: [u8; 8],
    },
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

/// One of the two channel slots in an SCCB.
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

/// Year that the 7-bit SYNC_BCST year counts from.
const SYNC_YEAR_BASE: u16 = 2000;

/// Microslots in one minute of SYNC_BCST time: 60 s / 7.5 ms.
const MICROSLOTS_PER_MINUTE: u16 = 8_000;

/// Length of one microslot, in microseconds.
const MICROSLOT_MICROSECONDS: u32 = 7_500;

/// A UTC date and time from a SYNC_BCST, to the microslot (7.5 ms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemDateTime {
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    microslot: u16,
}

impl SystemDateTime {
    /// A date and time from its SYNC_BCST fields, or `None` when a field
    /// is out of range (month 1-12, day 1-31, hour 0-23, minute 0-59,
    /// microslot 0-7999). The day is not checked against the month.
    pub fn new(
        year: u16,
        month: u8,
        day: u8,
        hour: u8,
        minute: u8,
        microslot: u16,
    ) -> Option<Self> {
        let valid = (1..=12).contains(&month)
            && (1..=31).contains(&day)
            && hour < 24
            && minute < 60
            && microslot < MICROSLOTS_PER_MINUTE;
        valid.then_some(Self {
            year,
            month,
            day,
            hour,
            minute,
            microslot,
        })
    }

    /// Milliseconds since the start of the minute, rounded down.
    fn millisecond_of_minute(self) -> u32 {
        self.microslot as u32 * MICROSLOT_MICROSECONDS / 1_000
    }
}

impl fmt::Display for SystemDateTime {
    /// ISO 8601 in UTC, to the millisecond: "2026-02-17T04:17:53.700Z".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let millisecond = self.millisecond_of_minute();
        write!(
            f,
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            self.year,
            self.month,
            self.day,
            self.hour,
            self.minute,
            millisecond / 1_000,
            millisecond % 1_000
        )
    }
}

/// Control channel frequencies a TSBK announces for the site sending it.
///
/// RFSS_STS_BCST gives the current control channel and SCCB gives up to
/// two alternates (unused slots skipped, a repeated slot given once).
/// Channels whose identifier is not yet in `ident_table` are left out,
/// and every other message gives none.
///
/// This does not check the site: compare the SCCB's `rfss_id` and
/// `site_id` with the site being followed before using its channels.
pub fn alternate_control_channels(tsbk: &Tsbk, ident_table: &IdentTable) -> Vec<Frequency> {
    let channels = match &tsbk.payload {
        TsbkPayload::RfssStatusBroadcast { channel, .. } => vec![*channel],
        TsbkPayload::SecondaryControlChannelBroadcast { channels, .. } => channels
            .iter()
            .filter(|slot| slot.is_used())
            .map(|slot| slot.channel)
            .collect(),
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
        last_block: data[0] & 0x80 != 0,
        protected: data[0] & 0x40 != 0,
        opcode: TsbkOpcode::from_bits(data[0] & 0x3F),
        manufacturer_id: data[1],
    }
}

/// Parse payload fields for the header's (MFID, opcode) pair.
fn parse_payload(header: &TsbkHeader, data: &[u8; 12]) -> TsbkPayload {
    if header.is_standard() {
        return parse_standard_payload(header.opcode, data);
    }
    match header.motorola_opcode() {
        Some(MotorolaGroupRegroupOpcode::Add) => parse_motorola_group_regroup_add(data),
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
        TsbkOpcode::UnitToUnitAnswerRequest => parse_unit_to_unit_answer_request(data),
        TsbkOpcode::TelephoneInterconnectChannelGrantUpdate => {
            parse_telephone_interconnect_grant_update(data)
        }
        TsbkOpcode::SndcpDataChannelGrant => parse_sndcp_data_channel_grant(data),
        TsbkOpcode::SndcpDataChannelAnnouncementExplicit => {
            parse_sndcp_data_channel_announcement(data)
        }
        TsbkOpcode::AcknowledgeResponseFne => parse_acknowledge_response_fne(data),
        TsbkOpcode::DenyResponse => parse_deny_response(data),
        TsbkOpcode::GroupAffiliationResponse => parse_group_affiliation_response(data),
        TsbkOpcode::UnitRegistrationResponse => parse_unit_registration_response(data),
        TsbkOpcode::UnitDeregistrationAck => parse_unit_deregistration_ack(data),
        TsbkOpcode::SynchronizationBroadcast => parse_synchronization_broadcast(data),
        TsbkOpcode::IdentifierUpdateTdma | TsbkOpcode::IdentifierUpdateVu => {
            parse_identifier_update_vu(data)
        }
        TsbkOpcode::SecondaryControlChannelBroadcast => {
            parse_secondary_control_channel_broadcast(data)
        }
        TsbkOpcode::RfssStatusBroadcast => parse_rfss_status_broadcast(data),
        TsbkOpcode::NetworkStatusBroadcast => parse_network_status_broadcast(data),
        TsbkOpcode::AdjacentStatusBroadcast => parse_adjacent_status_broadcast(data),
        TsbkOpcode::IdentifierUpdate => parse_identifier_update(data),
        TsbkOpcode::Unknown(_) => parse_unknown(data),
    }
}

/// Parse group voice channel grant (opcode 0x00).
///
/// Layout bytes 2-9: [opts(1), ch(2), tg(2), src(3)]. The service
/// options byte is not kept.
fn parse_group_voice_grant(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::GroupVoiceChannelGrant {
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

/// Parse identifier update, IDEN_UP (opcode 0x3D).
///
/// Layout (bytes 2-9, 64 bits total):
///   Identifier: 4 bits
///   Bandwidth: 9 bits (x 125 Hz)
///   Transmit Offset: 9 bits (x 250 kHz, MSB=sign)
///   Channel Spacing: 10 bits (x 125 Hz)
///   Base Frequency: 32 bits (x 5 Hz)
fn parse_identifier_update(data: &[u8; 12]) -> TsbkPayload {
    let word = u64::from_be_bytes([
        data[2], data[3], data[4], data[5], data[6], data[7], data[8], data[9],
    ]);

    // Offset: 9 bits, MSB is sign bit, lower 8 bits are magnitude.
    // MSB=0 means negative offset, MSB=1 means positive (per p25.rs).
    let offset_raw = ((word >> 42) & 0x1FF) as u16;
    let magnitude = (offset_raw & 0xFF) as i64 * 250_000;
    let transmit_offset = if offset_raw >> 8 == 0 {
        -magnitude
    } else {
        magnitude
    };

    TsbkPayload::IdentifierUpdate {
        identifier: ((word >> 60) & 0x0F) as u8,
        bandwidth: ((word >> 51) & 0x1FF) as u32 * 125,
        transmit_offset,
        channel_spacing: ((word >> 32) & 0x3FF) as u32 * 125,
        base_frequency: (word & 0xFFFF_FFFF) * 5,
    }
}

/// Extract the WACN (20 bits) and system ID (12 bits) packed into
/// bytes 3-6, the position used by U_DE_REG_ACK, NET_STS_BCST and an
/// extended ACK_RSP_FNE.
fn parse_wacn_system_id(data: &[u8; 12]) -> (Wacn, SystemId) {
    let wacn = ((data[3] as u32) << 12) | ((data[4] as u32) << 4) | ((data[5] >> 4) as u32);
    let system_id = (((data[5] & 0x0F) as u16) << 8) | data[6] as u16;
    (Wacn::new(wacn), SystemId::new(system_id))
}

/// Parse network status broadcast, NET_STS_BCST (opcode 0x3B).
///
/// Layout bytes 2-9: [lra(1), wacn(2.5), sys(1.5), ch(2), ssc(1)]
fn parse_network_status_broadcast(data: &[u8; 12]) -> TsbkPayload {
    let (wacn, system_id) = parse_wacn_system_id(data);
    TsbkPayload::NetworkStatusBroadcast {
        wacn,
        system_id,
        channel: ChannelNumber::new(u16::from_be_bytes([data[7], data[8]])),
        service_class: SystemServiceClass::new(data[9]),
    }
}

/// Parse secondary control channel broadcast, SCCB (opcode 0x39).
///
/// Layout bytes 2-9: [rfss(1), site(1), ch_1(2), ssc_1(1), ch_2(2), ssc_2(1)]
fn parse_secondary_control_channel_broadcast(data: &[u8; 12]) -> TsbkPayload {
    let slot = |offset: usize| SecondaryControlChannel {
        channel: ChannelNumber::new(u16::from_be_bytes([data[offset], data[offset + 1]])),
        service_class: SystemServiceClass::new(data[offset + 2]),
    };
    TsbkPayload::SecondaryControlChannelBroadcast {
        rfss_id: RfssId::new(data[2]),
        site_id: SiteId::new(data[3]),
        channels: [slot(4), slot(7)],
    }
}

/// Parse RFSS status broadcast (opcode 0x3A).
///
/// Layout bytes 2-9: [area(1), sys(1.5), rfss(1), site(1), ch(2), svc(1)]
fn parse_rfss_status_broadcast(data: &[u8; 12]) -> TsbkPayload {
    // System ID = bottom 4 of byte 3 + byte 4 = 12 bits
    let system_id_raw = (((data[3] & 0x0F) as u16) << 8) | data[4] as u16;

    TsbkPayload::RfssStatusBroadcast {
        system_id: SystemId::new(system_id_raw),
        rfss_id: RfssId::new(data[5]),
        site_id: SiteId::new(data[6]),
        channel: ChannelNumber::new(u16::from_be_bytes([data[7], data[8]])),
    }
}

/// Parse adjacent site status broadcast (opcode 0x3C).
///
/// Layout bytes 2-9: [area(1), sys_hi(0.5), sys_lo(1), rfss(1), site(1), ch(2), svc(1)]
fn parse_adjacent_status_broadcast(data: &[u8; 12]) -> TsbkPayload {
    let system_id_raw = (((data[3] & 0x0F) as u16) << 8) | data[4] as u16;

    TsbkPayload::AdjacentStatusBroadcast {
        system_id: SystemId::new(system_id_raw),
        rfss_id: RfssId::new(data[5]),
        site_id: SiteId::new(data[6]),
        channel: ChannelNumber::new(u16::from_be_bytes([data[7], data[8]])),
    }
}

/// Parse group voice channel grant update - explicit (opcode 0x03).
///
/// Layout (mfrid=0x00): [opts(1), reserved(1), ch_t(2), ch_r(2), tg(2)]
fn parse_group_voice_grant_update_explicit(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::GroupVoiceChannelGrantUpdateExplicit {
        service_options: data[2],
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
        service_options: data[2],
        target: SourceId::new(u32::from_be_bytes([0, data[4], data[5], data[6]])),
        source: SourceId::new(u32::from_be_bytes([0, data[7], data[8], data[9]])),
    }
}

/// Unit of the TELE_INT_CH_GRANT_UPDT call timer, in milliseconds.
const CALL_TIMER_UNIT_MS: u64 = 100;

/// Parse telephone interconnect channel grant update,
/// TELE_INT_CH_GRANT_UPDT (opcode 0x09).
///
/// Layout: [opts(1), ch(2), call_timer(2), target(3)]
fn parse_telephone_interconnect_grant_update(data: &[u8; 12]) -> TsbkPayload {
    let call_timer_units = u16::from_be_bytes([data[5], data[6]]) as u64;
    TsbkPayload::TelephoneInterconnectChannelGrantUpdate {
        service_options: data[2],
        channel: ChannelNumber::new(u16::from_be_bytes([data[3], data[4]])),
        call_timer: Duration::from_millis(call_timer_units * CALL_TIMER_UNIT_MS),
        target: SourceId::new(u32::from_be_bytes([0, data[7], data[8], data[9]])),
    }
}

/// Parse SNDCP data channel grant, SN-DATA_CHN_GNT (opcode 0x14).
///
/// Layout: [opts(1), ch_t(2), ch_r(2), target(3)]
fn parse_sndcp_data_channel_grant(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::SndcpDataChannelGrant {
        service_options: data[2],
        transmit_channel: ChannelNumber::new(u16::from_be_bytes([data[3], data[4]])),
        receive_channel: ChannelNumber::new(u16::from_be_bytes([data[5], data[6]])),
        target: SourceId::new(u32::from_be_bytes([0, data[7], data[8], data[9]])),
    }
}

/// Autonomous access (AA) flag in byte 3 of SN-DATA_CHN_ANN_EXP.
const AUTONOMOUS_ACCESS_FLAG: u8 = 0x80;

/// Requested access (RA) flag in byte 3 of SN-DATA_CHN_ANN_EXP.
const REQUESTED_ACCESS_FLAG: u8 = 0x40;

/// Parse SNDCP data channel announcement - explicit, SN-DATA_CHN_ANN_EXP
/// (opcode 0x16).
///
/// Layout: [reserved(1), flags(1): AA bit 7 + RA bit 6, ch_t(2), ch_r(2), dac(2)]
fn parse_sndcp_data_channel_announcement(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::SndcpDataChannelAnnouncementExplicit {
        autonomous_access: data[3] & AUTONOMOUS_ACCESS_FLAG != 0,
        requested_access: data[3] & REQUESTED_ACCESS_FLAG != 0,
        transmit_channel: ChannelNumber::new(u16::from_be_bytes([data[4], data[5]])),
        receive_channel: ChannelNumber::new(u16::from_be_bytes([data[6], data[7]])),
        data_access_control: u16::from_be_bytes([data[8], data[9]]),
    }
}

/// Additional information valid (AIV) flag in byte 2 of ACK_RSP_FNE and
/// DENY_RSP.
const ADDITIONAL_INFO_VALID_FLAG: u8 = 0x80;

/// Extended address (EX) flag in byte 2 of ACK_RSP_FNE.
const EXTENDED_ADDRESS_FLAG: u8 = 0x40;

/// Service type field (the low 6 bits) of byte 2 in ACK_RSP_FNE and DENY_RSP.
const SERVICE_TYPE_MASK: u8 = 0x3F;

/// Parse acknowledge response from the FNE, ACK_RSP_FNE (opcode 0x20).
///
/// Layout: [aiv(1 bit) + ex(1 bit) + service_type(6 bits), address(4), target(3)].
/// With EX=0 the address is a reserved byte and a unit (bytes 4-6); with
/// EX=1 it is a WACN and system ID (bytes 3-6).
fn parse_acknowledge_response_fne(data: &[u8; 12]) -> TsbkPayload {
    let address = if data[2] & EXTENDED_ADDRESS_FLAG == 0 {
        AcknowledgedAddress::Unit(SourceId::new(u32::from_be_bytes([
            0, data[4], data[5], data[6],
        ])))
    } else {
        let (wacn, system_id) = parse_wacn_system_id(data);
        AcknowledgedAddress::System { wacn, system_id }
    };
    TsbkPayload::AcknowledgeResponseFne {
        additional_info_valid: data[2] & ADDITIONAL_INFO_VALID_FLAG != 0,
        service_type: data[2] & SERVICE_TYPE_MASK,
        address,
        target: SourceId::new(u32::from_be_bytes([0, data[7], data[8], data[9]])),
    }
}

/// Parse deny response, DENY_RSP (opcode 0x27).
///
/// Layout: [aiv(1 bit) + reserved(1 bit) + service_type(6 bits), reason(1),
/// additional(3), target(3)]
fn parse_deny_response(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::DenyResponse {
        additional_info_valid: data[2] & ADDITIONAL_INFO_VALID_FLAG != 0,
        service_type: data[2] & SERVICE_TYPE_MASK,
        reason: data[3],
        additional: SourceId::new(u32::from_be_bytes([0, data[4], data[5], data[6]])),
        target: SourceId::new(u32::from_be_bytes([0, data[7], data[8], data[9]])),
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

/// Parse unit registration response (opcode 0x2C).
///
/// Layout: [rv(2 bits) + syid(12 bits) + reserved(2 bits), sid(3), sa(3)]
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

/// Parse synchronization broadcast, SYNC_BCST (opcode 0x30).
///
/// Layout: TSBK bits 16-39 are flags; bits 40-79 hold year(7), month(4),
/// day(5), hour(5), minute(6) and microslot(13).
fn parse_synchronization_broadcast(data: &[u8; 12]) -> TsbkPayload {
    let flags = u32::from_be_bytes([0, data[2], data[3], data[4]]);
    let time = u64::from_be_bytes([0, 0, 0, data[5], data[6], data[7], data[8], data[9]]);
    let microslot = (time & 0x1FFF) as u16;
    let system_time = SystemDateTime::new(
        SYNC_YEAR_BASE + ((time >> 33) & 0x7F) as u16,
        ((time >> 29) & 0x0F) as u8,
        ((time >> 24) & 0x1F) as u8,
        ((time >> 19) & 0x1F) as u8,
        ((time >> 13) & 0x3F) as u8,
        microslot,
    );
    TsbkPayload::SynchronizationBroadcast {
        flags,
        system_time,
        microslot,
    }
}

/// Parse identifier update VHF/UHF (opcodes 0x33, 0x34).
///
/// Layout (bytes 2-9, 64 bits total):
///   Identifier: 4 bits
///   Channel type/BW: 4 bits
///   Transmit Offset: 14 bits (MSB=sign, lower 13 = magnitude * spacing * 125 Hz)
///   Channel Spacing: 10 bits (x 125 Hz)
///   Base Frequency: 32 bits (x 5 Hz)
fn parse_identifier_update_vu(data: &[u8; 12]) -> TsbkPayload {
    let word = u64::from_be_bytes([
        data[2], data[3], data[4], data[5], data[6], data[7], data[8], data[9],
    ]);

    let identifier = ((word >> 60) & 0x0F) as u8;
    // 4-bit channel type (0x33) or bandwidth type (0x34) -- not used in frequency calc.
    let _channel_type = ((word >> 56) & 0x0F) as u8;

    // Offset: 14 bits. MSB is sign, lower 13 are magnitude.
    // toff_sign=0 means negative offset, toff_sign=1 means positive.
    let toff_raw = ((word >> 42) & 0x3FFF) as u16;
    let toff_sign = (toff_raw >> 13) & 1;
    let toff_magnitude = (toff_raw & 0x1FFF) as i64;

    let channel_spacing_raw = ((word >> 32) & 0x3FF) as u32;
    let channel_spacing = channel_spacing_raw * 125;

    // Offset = magnitude * spacing * 125 (already incorporated in channel_spacing).
    // Per OP25: self.freq_table[iden]['offset'] = toff * spac * 125
    let transmit_offset = if toff_sign == 0 {
        -(toff_magnitude * channel_spacing as i64)
    } else {
        toff_magnitude * channel_spacing as i64
    };

    let base_frequency = (word & 0xFFFF_FFFF) * 5;

    TsbkPayload::IdentifierUpdate {
        identifier,
        bandwidth: channel_spacing, // VU format doesn't have a separate bandwidth field
        transmit_offset,
        channel_spacing,
        base_frequency,
    }
}

/// Parse Motorola group regroup add command (0x00/$90).
///
/// Layout bytes 2-9: [supergroup(2), tg_1(2), tg_2(2), tg_3(2)]
fn parse_motorola_group_regroup_add(data: &[u8; 12]) -> TsbkPayload {
    TsbkPayload::MotorolaGroupRegroupAdd {
        supergroup: TalkgroupId::new(u16::from_be_bytes([data[2], data[3]])),
        talkgroups: [
            TalkgroupId::new(u16::from_be_bytes([data[4], data[5]])),
            TalkgroupId::new(u16::from_be_bytes([data[6], data[7]])),
            TalkgroupId::new(u16::from_be_bytes([data[8], data[9]])),
        ],
    }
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

/// Parse an unknown or unhandled (MFID, opcode) pair.
fn parse_unknown(data: &[u8; 12]) -> TsbkPayload {
    let mut payload_data = [0u8; 8];
    payload_data.copy_from_slice(&data[2..10]);
    TsbkPayload::Unknown { data: payload_data }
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
                0x05,
                TsbkOpcode::UnitToUnitAnswerRequest,
                "UNT_TO_UNT_ANS_REQ",
            ),
            (
                0x09,
                TsbkOpcode::TelephoneInterconnectChannelGrantUpdate,
                "TELE_INT_CH_GRANT_UPDT",
            ),
            (
                0x14,
                TsbkOpcode::SndcpDataChannelGrant,
                "SNDCP_DATA_CH_GRANT",
            ),
            (
                0x16,
                TsbkOpcode::SndcpDataChannelAnnouncementExplicit,
                "SNDCP_DATA_CH_ANN_EXP",
            ),
            (0x20, TsbkOpcode::AcknowledgeResponseFne, "ACK_RSP_FNE"),
            (0x27, TsbkOpcode::DenyResponse, "DENY_RSP"),
            (0x28, TsbkOpcode::GroupAffiliationResponse, "GRP_AFF_RSP"),
            (0x2C, TsbkOpcode::UnitRegistrationResponse, "U_REG_RSP"),
            (0x2F, TsbkOpcode::UnitDeregistrationAck, "U_DE_REG_ACK"),
            (0x30, TsbkOpcode::SynchronizationBroadcast, "SYNC_BCST"),
            (0x33, TsbkOpcode::IdentifierUpdateTdma, "IDEN_UP_TDMA"),
            (0x34, TsbkOpcode::IdentifierUpdateVu, "IDEN_UP_VU"),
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

    /// Bytes 2-9 of a real SRRCS GRP_V_CH_GRANT: options 0x04, channel
    /// 345, talkgroup 3605, source 9090037.
    const SRRCS_GRANT_BODY: [u8; 8] = [0x04, 0x01, 0x59, 0x0E, 0x15, 0x8A, 0xB3, 0xF5];

    fn assert_srrcs_grant(payload: &TsbkPayload) {
        match payload {
            TsbkPayload::GroupVoiceChannelGrant {
                channel,
                talkgroup,
                source,
            } => {
                assert_eq!(channel.value(), 345);
                assert_eq!(talkgroup.value(), 3605);
                assert_eq!(source.value(), 9_090_037);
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
    fn grant_channel_splits_into_identifier_and_index() {
        let body = [0x00, 0x61, 0x23, 0x00, 0x42, 0x01, 0x02, 0x03];
        let parsed = parse(&make_tsbk(0x80, MFID_STANDARD, body)).unwrap();
        match parsed.payload {
            TsbkPayload::GroupVoiceChannelGrant {
                channel,
                talkgroup,
                source,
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
    fn parse_motorola_group_regroup_channel_grant() {
        let body = [0x00, 0x00, 0xCF, 0x0E, 0x79, 0x89, 0xCB, 0x7B];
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
                assert_eq!(source.value(), 9_030_523);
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
        // 0x05 and 0x09 would be UNT_TO_UNT_ANS_REQ and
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
        let body = [0x00, 0x00, 0xCF, 0x0E, 0x79, 0x89, 0xCB, 0x7B];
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
                system_id,
                rfss_id,
                site_id,
                channel,
            } => {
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
                wacn,
                system_id,
                channel,
                service_class,
            } => {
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
                system_id,
                rfss_id,
                site_id,
                channel,
            } => {
                assert_eq!(system_id.value(), 0xBCD);
                assert_eq!(rfss_id.value(), 5);
                assert_eq!(site_id.value(), 10);
                assert_eq!(channel.value(), 0x6123);
            }
            other => panic!("expected AdjacentStatusBroadcast, got {other:?}"),
        }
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
            } => {
                assert_eq!(identifier, 6);
                assert_eq!(bandwidth, 12_500);
                assert_eq!(transmit_offset, -45_000_000);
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
                assert_eq!(service_options, 0xA3);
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
                assert_eq!(service_options, 0xA3);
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

    #[test]
    fn parse_identifier_update_tdma() {
        // opcode 0x33 should use VU-style parser (4+4+14+10+32 bit fields)
        // Same freq table entry as OP25: iden=6, spacing=6250, base=851006250
        // Construct word: iden(4)=6, ch_type(4)=3, toff(14)=0x00B4 sign=0 (negative),
        // spac(10)=50 (50*125=6250), freq(32)=170201250 (170201250*5=851006250)
        //
        // Actually let's match OP25 reference more carefully.
        // toff_sign=0 means negative. toff magnitude=180 (180*6250=1125000).
        // toff raw 14 bits: sign=0, mag=180=0x0B4 -> raw = 0x00B4
        // spac raw = 50 (50*125=6250)
        // base raw = 170201250 (x5 = 851006250)
        //
        // Word (64 bits):
        // [6:4][3:4][0x00B4:14][50:10][170201250:32]
        // iden=6 -> 0110
        // ch_type=3 -> 0011
        // toff=0x00B4=180 -> 00 0000 1011 0100
        // spac=50 -> 00 0011 0010
        // freq=170201250=0x0A251082 (but let's compute: 851006250/5=170201250=0x0A251082)

        // Build from bytes:
        // bits 63-60: iden=6 = 0110
        // bits 59-56: ch_type=3 = 0011
        // bits 55-42: toff=180 = 00_0000_1011_0100
        // bits 41-32: spac=50 = 00_0011_0010
        // bits 31-0: freq=0x0A251082

        // Byte 0 (bits 63-56): 0110_0011 = 0x63
        // Byte 1 (bits 55-48): 0000_0010 = 0x02
        //   wait, toff is 14 bits starting at bit 55:
        //   bits 55..42: 00_0000_1011_01|00
        //   Byte 1 = bits[55:48] = 0000_0010 = nope, let me be more careful.
        //
        // 64-bit word:
        //   [63:60] = iden = 0110
        //   [59:56] = ch_type = 0011
        //   [55:42] = toff = 00_0000_1011_0100  (14 bits)
        //   [41:32] = spac = 00_0011_0010       (10 bits)
        //   [31:0]  = freq = 0x0A251082         (32 bits)
        //
        // Binary layout:
        //   0110 0011 | 0000 0010 | 1101 0000 | 0011 0010 | 0000 1010 | 0010 0101 | 0001 0000 | 1000 0010
        //   0x63       0x02        0xD0        0x32        0x0A        0x25        0x10        0x82
        //
        // Hmm let me recompute. Actually this is getting complex. Let me use the known
        // OP25 test vector for opcode 0x3D which we already have, but change opcode to 0x33.
        // The VU parser should produce the same frequency calculation.
        //
        // Simpler: construct a known test vector manually.
        // iden=6, ch_type=3 (TDMA 2-slot), negative offset magnitude=0, spac=50, freq=170201250
        //
        // With zero offset:
        // toff raw = 0 (14 bits) = 0b00_0000_0000_0000
        //
        // Word = 0110_0011_0000_0000_0000_0000_0011_0010_0000_1010_0010_0101_0001_0000_1000_0010
        // Hmm that's hard to verify. Let me just use a simple approach:

        // 170201250 = 0x0A2510A2
        // Word layout: iden(4)=6, ch_type(4)=3, toff(14)=0, spac(10)=50, freq(32)=0x0A2510A2
        // Byte 0 (bits 63-56): 0110_0011 = 0x63
        // Byte 1 (bits 55-48): 0000_0000 = 0x00
        // Byte 2 (bits 47-40): 0000_0000 = 0x00
        // Byte 3 (bits 39-32): 0011_0010 = 0x32
        // Bytes 4-7 (bits 31-0): 0x0A, 0x25, 0x10, 0xA2
        let data: [u8; 10] = [
            0xB3, // last_block=1, opcode=0x33
            0x00, // mfid=0
            0x63, 0x00, 0x00, 0x32, 0x0A, 0x25, 0x10, 0xA2,
        ];
        let tsbk = make_tsbk_with_crc(&data);
        let parsed = parse(&tsbk).unwrap();

        assert_eq!(parsed.header.opcode, TsbkOpcode::IdentifierUpdateTdma);
        match parsed.payload {
            TsbkPayload::IdentifierUpdate {
                identifier,
                channel_spacing,
                base_frequency,
                transmit_offset,
                ..
            } => {
                assert_eq!(identifier, 6);
                assert_eq!(channel_spacing, 6250);
                assert_eq!(base_frequency, 851_006_250);
                assert_eq!(transmit_offset, 0); // zero offset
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
        // options 0x80, channel 0x0115, call timer 600 (60 s), target 0x8A1F74
        let body = [0x80, 0x01, 0x15, 0x02, 0x58, 0x8A, 0x1F, 0x74];
        let parsed = parse(&make_tsbk(0x89, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "TELE_INT_CH_GRANT_UPDT");
        match parsed.payload {
            TsbkPayload::TelephoneInterconnectChannelGrantUpdate {
                service_options,
                channel,
                call_timer,
                target,
            } => {
                assert_eq!(service_options, 0x80);
                assert_eq!(channel.value(), 0x0115);
                assert_eq!(call_timer, Duration::from_secs(60));
                assert_eq!(target.value(), 0x8A1F74);
            }
            other => panic!("expected TelephoneInterconnectChannelGrantUpdate, got {other:?}"),
        }
    }

    #[test]
    fn parse_sndcp_data_channel_grant() {
        // SRRCS: options 0, transmit channel 7, receive channel $FFFF,
        // target 0x8A1F74.
        let body = [0x00, 0x00, 0x07, 0xFF, 0xFF, 0x8A, 0x1F, 0x74];
        let parsed = parse(&make_tsbk(0x94, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "SNDCP_DATA_CH_GRANT");
        match parsed.payload {
            TsbkPayload::SndcpDataChannelGrant {
                service_options,
                transmit_channel,
                receive_channel,
                target,
            } => {
                assert_eq!(service_options, 0);
                assert_eq!(transmit_channel.value(), 0x0007);
                assert_eq!(receive_channel.value(), 0xFFFF);
                assert_eq!(target.value(), 0x8A1F74);
                let table = srrcs_ident_table();
                let frequency = table.resolve_frequency(transmit_channel).unwrap();
                assert_eq!(frequency.hz(), 851_050_000);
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
        assert_eq!(parsed.header.message_name(), "SNDCP_DATA_CH_ANN_EXP");
        match parsed.payload {
            TsbkPayload::SndcpDataChannelAnnouncementExplicit {
                autonomous_access,
                requested_access,
                transmit_channel,
                receive_channel,
                data_access_control,
            } => {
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
        // target 0x8A1F74.
        let body = [0xA3, 0x00, 0xFF, 0xFF, 0xFD, 0x8A, 0x1F, 0x74];
        let parsed = parse(&make_tsbk(0xA0, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.message_name(), "ACK_RSP_FNE");
        match parsed.payload {
            TsbkPayload::AcknowledgeResponseFne {
                additional_info_valid,
                service_type,
                address,
                target,
            } => {
                assert!(additional_info_valid);
                assert_eq!(service_type, 0x23);
                assert_eq!(address, AcknowledgedAddress::Unit(SourceId::new(0xFFFFFD)));
                assert_eq!(target.value(), 0x8A1F74);
            }
            other => panic!("expected AcknowledgeResponseFne, got {other:?}"),
        }
    }

    #[test]
    fn parse_acknowledge_response_fne_system_address() {
        // AIV=1, EX=1, service 0x29 (GRP_AFF_Q_RSP), WACN 0xBEE00,
        // system 0x5F2, target 0x8A2951.
        let body = [0xE9, 0xBE, 0xE0, 0x05, 0xF2, 0x8A, 0x29, 0x51];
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
                    AcknowledgedAddress::System {
                        wacn: Wacn::new(0xBEE00),
                        system_id: SystemId::new(0x5F2),
                    }
                );
                assert_eq!(target.value(), 0x8A2951);
            }
            other => panic!("expected AcknowledgeResponseFne, got {other:?}"),
        }
    }

    #[test]
    fn ack_rsp_fne_does_not_update_ident_table() {
        // The old IDENT_UP reading of 0x20 produced a 21 GHz base frequency.
        let body = [0xA3, 0x00, 0xFF, 0xFF, 0xFD, 0x8A, 0x1F, 0x74];
        let parsed = parse(&make_tsbk(0xA0, MFID_STANDARD, body)).unwrap();
        let mut table = IdentTable::new();
        assert!(!table.update(&parsed));
    }

    #[test]
    fn parse_deny_response() {
        // SRRCS: AIV=1, service 0x00 (GRP_V_REQ), reason 0x77, additional
        // = talkgroup 3773, target 0x89DDD6.
        let body = [0x80, 0x77, 0x00, 0x0E, 0xBD, 0x89, 0xDD, 0xD6];
        let parsed = parse(&make_tsbk(0xA7, MFID_STANDARD, body)).unwrap();
        assert_eq!(parsed.header.opcode, TsbkOpcode::DenyResponse);
        assert_eq!(parsed.header.message_name(), "DENY_RSP");
        match parsed.payload {
            TsbkPayload::DenyResponse {
                additional_info_valid,
                service_type,
                reason,
                additional,
                target,
            } => {
                assert!(additional_info_valid);
                assert_eq!(service_type, 0x00);
                assert_eq!(reason, 0x77);
                assert_eq!(additional.value(), 3773);
                assert_eq!(target.value(), 0x89DDD6);
            }
            other => panic!("expected DenyResponse, got {other:?}"),
        }
    }

    #[test]
    fn deny_response_without_additional_info() {
        // AIV=0, service 0x04 (UU_V_REQ) in the low 6 bits.
        let body = [0x04, 0x20, 0x00, 0x00, 0x00, 0x0A, 0x0B, 0x0C];
        let parsed = parse(&make_tsbk(0xA7, MFID_STANDARD, body)).unwrap();
        match parsed.payload {
            TsbkPayload::DenyResponse {
                additional_info_valid,
                service_type,
                reason,
                ..
            } => {
                assert!(!additional_info_valid);
                assert_eq!(service_type, 0x04);
                assert_eq!(reason, 0x20);
            }
            other => panic!("expected DenyResponse, got {other:?}"),
        }
    }

    #[test]
    fn group_affiliation_value_is_the_low_two_bits() {
        // lg=0, reserved bits 4-5 set, gav=2: only bits 1-0 are the GAV.
        let body = [0x32, 0x00, 0x00, 0x0D, 0xF9, 0x8A, 0xB8, 0x87];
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
            TsbkPayload::SynchronizationBroadcast {
                flags,
                system_time,
                microslot,
            } => {
                assert_eq!(flags, 0x00042A);
                assert_eq!(microslot, 7160);
                let time = system_time.expect("valid system time");
                assert_eq!(time.to_string(), "2026-02-17T04:17:53.700Z");
            }
            other => panic!("expected SynchronizationBroadcast, got {other:?}"),
        }
    }

    #[test]
    fn synchronization_broadcast_first_wideband_time() {
        let body = [0x00, 0x04, 0x2A, 0x34, 0x51, 0x21, 0xB8, 0x24];
        let parsed = parse(&make_tsbk(0xB0, MFID_STANDARD, body)).unwrap();
        match parsed.payload {
            TsbkPayload::SynchronizationBroadcast { system_time, .. } => {
                let time = system_time.expect("valid system time");
                assert_eq!(time.to_string(), "2026-02-17T04:13:46.350Z");
            }
            other => panic!("expected SynchronizationBroadcast, got {other:?}"),
        }
    }

    #[test]
    fn synchronization_broadcast_out_of_range_time_is_none() {
        // Month 0 and day 0: an unset clock.
        let body = [0x00, 0x00, 0x00, 0x34, 0x00, 0x00, 0x00, 0x00];
        let parsed = parse(&make_tsbk(0xB0, MFID_STANDARD, body)).unwrap();
        match parsed.payload {
            TsbkPayload::SynchronizationBroadcast { system_time, .. } => {
                assert_eq!(system_time, None);
            }
            other => panic!("expected SynchronizationBroadcast, got {other:?}"),
        }
    }

    #[test]
    fn system_date_time_range_checks() {
        assert!(SystemDateTime::new(2026, 12, 31, 23, 59, 7_999).is_some());
        assert_eq!(SystemDateTime::new(2026, 13, 1, 0, 0, 0), None);
        assert_eq!(SystemDateTime::new(2026, 1, 32, 0, 0, 0), None);
        assert_eq!(SystemDateTime::new(2026, 1, 1, 24, 0, 0), None);
        assert_eq!(SystemDateTime::new(2026, 1, 1, 0, 60, 0), None);
        assert_eq!(SystemDateTime::new(2026, 1, 1, 0, 0, 8_000), None);
    }

    #[test]
    fn system_date_time_rounds_half_milliseconds_down() {
        // Microslot 1 is 7.5 ms.
        let time = SystemDateTime::new(2026, 2, 15, 10, 7, 1).unwrap();
        assert_eq!(time.to_string(), "2026-02-15T10:07:00.007Z");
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
                wacn,
                system_id,
                channel,
                service_class,
            } => {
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
        for opcode_byte in [0x89, 0x94, 0x96, 0xA0, 0xA7, 0xB0, 0xB9, 0xBB, 0xBD] {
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
}
