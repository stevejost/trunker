//! JSON serialization of decoded P25 messages.
//!
//! Converts parsed TSBKs and voice events into single-line JSON for
//! stdout output. Channel numbers are resolved to frequencies when
//! an identifier table is available.

use serde::Serialize;

use crate::call_processor::ClearTheAirEvent;
use crate::call_stream::EndedCallQuality;
use crate::channel_manager::DroppedCall;
use crate::decode::cc_follow::{CcAcquired, CcLost};
use crate::decode::find::{FindReport, FoundControlChannel};
use crate::decode::mos::mos_estimate;
use crate::decode::quality::{CallQuality, ChannelQuality, PROTECTED_BITS_PER_FRAME, percent};
use crate::dsp::afc::LoError;
use crate::p25::ident::{ChannelType, IdentTable};
use crate::p25::service_options::{DataServiceOptions, ServiceOptions};
use crate::p25::system_time::{LocalTimeOffset, SyncBroadcast, TimeDateAnnouncement};
use crate::p25::tsbk::{
    AcknowledgedAddress, ResponseInfo, SERVICE_TYPE_EMERGENCY_ALARM, ServiceResponse,
    TelephoneGrant, Tsbk, TsbkPayload,
};
use crate::p25::types::{ChannelNumber, Frequency, Nac, SourceId, TalkgroupId};
use crate::p25::voice::control::LinkControlFields;
use crate::p25::voice::crypto::CryptoControlFields;
use crate::p25::voice::frame::VoiceFrame;
use crate::p25::voice::header::VoiceHeaderFields;
use crate::patch::PatchEvent;
use crate::pipeline::Modulation;

/// A TSBK serialized as a JSON object.
#[derive(Debug, Serialize)]
pub struct TsbkJson {
    /// Network access code (hex string).
    pub nac: String,
    /// Opcode as hex string.
    pub opcode: String,
    /// Human-readable message name, from the (MFID, opcode) pair.
    pub name: &'static str,
    /// Whether this is the last block in a TSDU.
    pub last_block: bool,
    /// Manufacturer ID.
    pub manufacturer_id: u8,
    /// Opcode-specific fields.
    #[serde(flatten)]
    pub fields: TsbkFields,
}

/// The raw octet and the four flags that Service Options (TIA-102.AABC-E
/// §2.3.24) and Data Service Options (§2.3.12) share.
#[derive(Debug, Serialize)]
pub struct ServiceFlagsJson {
    /// The raw octet.
    pub service_options: u8,
    /// Emergency service.
    pub emergency: bool,
    /// Protected (encrypted) call or data channel resources.
    pub encrypted: bool,
    /// Full duplex.
    pub duplex: bool,
    /// Packet mode (circuit mode when false).
    pub packet: bool,
}

impl ServiceFlagsJson {
    /// The flags of `flags`, reported with the octet `raw` they came from.
    fn new(raw: u8, flags: ServiceOptions) -> Self {
        Self {
            service_options: raw,
            emergency: flags.emergency(),
            encrypted: flags.protected(),
            duplex: flags.full_duplex(),
            packet: flags.packet_switched(),
        }
    }
}

/// The Service Options octet (TIA-102.AABC-E §2.3.24): the raw byte and
/// its named fields.
#[derive(Debug, Serialize)]
pub struct ServiceOptionsJson {
    /// The raw octet and its flags.
    #[serde(flatten)]
    pub flags: ServiceFlagsJson,
    /// Priority level, 0-7: 1 is the lowest, 4 the default and 7 the
    /// highest; 0 is reserved (Table 2.3.24-1) but is emitted as sent.
    pub priority: u8,
}

impl From<ServiceOptions> for ServiceOptionsJson {
    fn from(options: ServiceOptions) -> Self {
        Self {
            flags: ServiceFlagsJson::new(options.raw(), options),
            priority: options.priority(),
        }
    }
}

/// The Data Service Options octet of an SNDCP grant or announcement
/// (TIA-102.AABC-E §2.3.12): the raw byte and its named fields.
#[derive(Debug, Serialize)]
pub struct DataServiceOptionsJson {
    /// The raw octet and its flags.
    #[serde(flatten)]
    pub flags: ServiceFlagsJson,
    /// SNDCP Network Service Access Point ID.
    pub nsapi: u8,
}

impl From<DataServiceOptions> for DataServiceOptionsJson {
    fn from(options: DataServiceOptions) -> Self {
        Self {
            flags: ServiceFlagsJson::new(options.raw(), options.flags()),
            nsapi: options.nsapi(),
        }
    }
}

/// The Channel Type of an IDEN_UP_TDMA (TIA-102.AABC-E §2.3.40).
#[derive(Debug, Serialize)]
pub struct ChannelTypeJson {
    /// The raw 4-bit code.
    pub channel_type: u8,
    /// Slots per carrier (1 for FDMA), or null for a reserved code.
    pub slots_per_carrier: Option<u8>,
}

impl From<ChannelType> for ChannelTypeJson {
    fn from(channel_type: ChannelType) -> Self {
        Self {
            channel_type: channel_type.raw(),
            slots_per_carrier: channel_type.slots_per_carrier().map(|slots| slots.get()),
        }
    }
}

/// The fields DENY_RSP and QUE_RSP share. The Additional Information
/// fills at most one of `talkgroup` (with `call_options`), `call_target`
/// and `additional`; all are null when AIV = 0.
#[derive(Debug, Serialize)]
pub struct ServiceResponseJson {
    /// Additional information valid flag (AIV).
    pub additional_info_valid: bool,
    /// Service type: the inbound opcode of the service.
    pub service_type: u8,
    /// Reason code.
    pub reason: u8,
    /// Call options of a group service (raw octet), or null.
    pub call_options: Option<u8>,
    /// Talkgroup of a group service, or null.
    pub talkgroup: Option<u16>,
    /// The unit an individual service was calling, or null.
    pub call_target: Option<u32>,
    /// Raw Additional Information (hex string) when AIV = 1 but the
    /// service type gives it no layout, else null.
    pub additional: Option<String>,
    /// The unit that requested the service.
    pub target: u32,
}

impl ServiceResponseJson {
    /// The JSON fields of `response`.
    fn new(response: &ServiceResponse) -> Self {
        let (call_options, talkgroup, call_target, additional) = match response.additional {
            ResponseInfo::Group {
                call_options,
                talkgroup,
            } => (Some(call_options), Some(talkgroup.value()), None, None),
            ResponseInfo::Unit(unit) => (None, None, Some(unit.value()), None),
            ResponseInfo::Unknown(octets) => (None, None, None, Some(hex(&octets))),
            ResponseInfo::NotValid | ResponseInfo::QueueTime(_) => (None, None, None, None),
        };
        Self {
            additional_info_valid: response.additional.is_valid(),
            service_type: response.service_type,
            reason: response.reason,
            call_options,
            talkgroup,
            call_target,
            additional,
            target: response.target.value(),
        }
    }
}

/// Opcode-specific fields for JSON output.
///
/// Every `frequency` is the frequency to listen to: the FNE transmit (SU
/// receive) frequency. A `receive_frequency` is the FNE receive (the
/// subscriber uplink), never tuned. A `slot` appears only for a TDMA
/// channel (TIA-102.AABC-E §2.3.9.2).
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum TsbkFields {
    /// Group voice channel grant.
    GroupVoiceGrant {
        /// Service options.
        #[serde(flatten)]
        service_options: ServiceOptionsJson,
        /// Channel number (raw 16-bit value).
        channel: u16,
        /// Frequency in MHz, or null if unresolvable.
        frequency: Option<f64>,
        /// TDMA slot, absent for FDMA channels.
        #[serde(skip_serializing_if = "Option::is_none")]
        slot: Option<u8>,
        /// Talkgroup ID.
        talkgroup: u16,
        /// Source unit ID.
        source: u32,
    },
    /// Group voice channel grant update.
    GroupVoiceGrantUpdate {
        /// First channel number.
        channel_a: u16,
        /// First frequency in MHz, or null.
        frequency_a: Option<f64>,
        /// First TDMA slot, absent for FDMA channels.
        #[serde(skip_serializing_if = "Option::is_none")]
        slot_a: Option<u8>,
        /// First talkgroup.
        talkgroup_a: u16,
        /// Second channel number.
        channel_b: u16,
        /// Second frequency in MHz, or null.
        frequency_b: Option<f64>,
        /// Second TDMA slot, absent for FDMA channels.
        #[serde(skip_serializing_if = "Option::is_none")]
        slot_b: Option<u8>,
        /// Second talkgroup.
        talkgroup_b: u16,
    },
    /// Group voice channel grant update - explicit.
    GroupVoiceGrantUpdateExplicit {
        /// Service options.
        #[serde(flatten)]
        service_options: ServiceOptionsJson,
        /// Channel (T) number: the FNE transmit, the channel to listen to.
        transmit_channel: u16,
        /// Channel (T) frequency in MHz, or null.
        transmit_frequency: Option<f64>,
        /// Channel (T) TDMA slot, absent for FDMA channels.
        #[serde(skip_serializing_if = "Option::is_none")]
        slot: Option<u8>,
        /// Channel (R) number: the FNE receive; $FFFF for implicit pairing.
        receive_channel: u16,
        /// FNE receive (uplink) frequency in MHz, or null. With Channel (R)
        /// = $FFFF it is Channel (T)'s implicit uplink.
        receive_frequency: Option<f64>,
        /// Talkgroup ID.
        talkgroup: u16,
    },
    /// Unit-to-unit voice channel grant or grant update.
    UnitToUnitGrant {
        /// Channel number (raw 16-bit value).
        channel: u16,
        /// Frequency in MHz, or null if unresolvable.
        frequency: Option<f64>,
        /// TDMA slot, absent for FDMA channels.
        #[serde(skip_serializing_if = "Option::is_none")]
        slot: Option<u8>,
        /// Receiving unit ID.
        target: u32,
        /// Transmitting unit ID.
        source: u32,
    },
    /// A message naming a target and a source unit and nothing else:
    /// CALL_ALRT and GRP_AFF_Q.
    TargetAndSource {
        /// Target unit ID.
        target: u32,
        /// Source unit ID.
        source: u32,
    },
    /// SNDCP data page request.
    SndcpDataPageRequest {
        /// Data service options.
        #[serde(flatten)]
        service_options: DataServiceOptionsJson,
        /// Data access control value.
        data_access_control: u16,
        /// Paged unit ID.
        target: u32,
    },
    /// Radio unit monitor command.
    RadioUnitMonitorCommand {
        /// How long the monitored unit transmits, in seconds (0: it does
        /// not key).
        transmit_time_s: u64,
        /// Silent mode.
        silent: bool,
        /// TX Mult, 0-3 (0: it does not key).
        transmit_multiplier: u8,
        /// The monitoring unit ID.
        source: u32,
        /// The monitored unit ID.
        target: u32,
    },
    /// Queued response.
    QueuedResponse {
        /// The fields shared with DENY_RSP.
        #[serde(flatten)]
        response: ServiceResponseJson,
        /// Expected time in the queue of a telephone call, in seconds, or
        /// null.
        queue_time_s: Option<u64>,
    },
    /// Extended function command.
    ExtendedFunctionCommand {
        /// Class.
        class: u8,
        /// Operand.
        operand: u8,
        /// The function's name ("RADIO_CHECK", "RADIO_INHIBIT", ...), or
        /// null for a reserved class or operand.
        function: Option<&'static str>,
        /// Arguments as a 24-bit value: for a unit control command, the
        /// source address (the target's, for an acknowledgement).
        arguments: u32,
        /// Target unit ID.
        target: u32,
    },
    /// Secondary control channel broadcast - explicit.
    SecondaryControlChannelBroadcastExplicit {
        /// RFSS identifier.
        rfss_id: u8,
        /// Site identifier.
        site_id: u8,
        /// Channel (T) number: the alternate control channel.
        transmit_channel: u16,
        /// Channel (T) frequency in MHz, or null.
        transmit_frequency: Option<f64>,
        /// Channel (R) number: the FNE receive; $FFFF for implicit pairing.
        receive_channel: u16,
        /// FNE receive (uplink) frequency in MHz, or null.
        receive_frequency: Option<f64>,
        /// System Service Class (hex string).
        service_class: String,
    },
    /// System service broadcast.
    SystemServiceBroadcast {
        /// T(wuid_validity), the raw octet.
        wuid_validity: u8,
        /// How long a WUID stays valid, in minutes, or null when the
        /// validity timer is disabled.
        wuid_validity_minutes: Option<u64>,
        /// System services available now (hex string, 24 bits).
        services_available: String,
        /// System services the site supports (hex string, 24 bits).
        services_supported: String,
        /// The lowest service request priority processed now.
        request_priority_level: u8,
    },
    /// Unit-to-unit answer request.
    UnitToUnitAnswerRequest {
        /// Service options.
        #[serde(flatten)]
        service_options: ServiceOptionsJson,
        /// Target unit ID.
        target: u32,
        /// Source unit ID.
        source: u32,
    },
    /// Telephone interconnect channel grant or grant update.
    TelephoneGrant {
        /// Service options.
        #[serde(flatten)]
        service_options: ServiceOptionsJson,
        /// Channel number.
        channel: u16,
        /// Frequency in MHz, or null.
        frequency: Option<f64>,
        /// TDMA slot, absent for FDMA channels.
        #[serde(skip_serializing_if = "Option::is_none")]
        slot: Option<u8>,
        /// Call timer in milliseconds, or null when the system gives none.
        call_timer_ms: Option<u64>,
        /// The subscriber on the call: its source address, or its target
        /// address for a PSTN-initiated call (the TSBK does not say which).
        unit: u32,
    },
    /// SNDCP data channel grant.
    SndcpDataChannelGrant {
        /// Data service options.
        #[serde(flatten)]
        service_options: DataServiceOptionsJson,
        /// Channel (T) number: the FNE transmit (outbound) channel.
        transmit_channel: u16,
        /// Channel (T) frequency in MHz, or null.
        transmit_frequency: Option<f64>,
        /// Channel (R) number: the FNE receive; $FFFF for implicit pairing.
        receive_channel: u16,
        /// FNE receive (uplink) frequency in MHz, or null. With Channel (R)
        /// = $FFFF it is Channel (T)'s implicit uplink.
        receive_frequency: Option<f64>,
        /// Target unit ID.
        target: u32,
    },
    /// SNDCP data channel announcement - explicit.
    SndcpDataChannelAnnouncementExplicit {
        /// Data service options.
        #[serde(flatten)]
        service_options: DataServiceOptionsJson,
        /// Autonomous access flag. The channel fields are valid only when
        /// it is set (AABC-E §5.2.7), so both frequencies are null without
        /// it.
        autonomous_access: bool,
        /// Requested access flag.
        requested_access: bool,
        /// Channel (T) number: the FNE transmit (outbound) channel.
        transmit_channel: u16,
        /// Channel (T) frequency in MHz, or null.
        transmit_frequency: Option<f64>,
        /// Channel (R) number: the FNE receive; $FFFF for implicit pairing.
        receive_channel: u16,
        /// FNE receive (uplink) frequency in MHz, or null. With Channel (R)
        /// = $FFFF it is Channel (T)'s implicit uplink.
        receive_frequency: Option<f64>,
        /// Data access control value.
        data_access_control: u16,
    },
    /// Acknowledge response from the FNE.
    AcknowledgeResponseFne {
        /// Additional information valid flag.
        additional_info_valid: bool,
        /// Acknowledged service type.
        service_type: u8,
        /// Whether this acknowledges an emergency alarm (service type
        /// $27, EMRG_ALRM_REQ).
        emergency_alarm: bool,
        /// Source unit ID, or null when the address is a WACN and system ID.
        source: Option<u32>,
        /// WACN (hex string), or null when the address is a unit.
        wacn: Option<String>,
        /// System ID (hex string), or null when the address is a unit.
        system_id: Option<String>,
        /// Target unit ID.
        target: u32,
    },
    /// Deny response.
    DenyResponse(ServiceResponseJson),
    /// Identifier update.
    IdentifierUpdate {
        /// 4-bit identifier.
        identifier: u8,
        /// Channel bandwidth in hertz, or null for a reserved value.
        bandwidth: Option<u32>,
        /// Subscriber transmit (uplink) offset in hertz, or null when the
        /// identifier has none (explicit channels only).
        transmit_offset: Option<i64>,
        /// Channel spacing in hertz.
        channel_spacing: u32,
        /// Base frequency in hertz.
        base_frequency: u64,
        /// The Channel Type, on IDEN_UP_TDMA only.
        #[serde(flatten, skip_serializing_if = "Option::is_none")]
        channel_type: Option<ChannelTypeJson>,
    },
    /// Group affiliation response.
    GroupAffiliationResponse {
        /// Local/global flag.
        local_global: u8,
        /// Group affiliation value.
        group_affiliation_value: u8,
        /// Announcement group.
        announcement_group: u16,
        /// Group address (talkgroup).
        group: u16,
        /// Target unit ID.
        target: u32,
    },
    /// Unit registration response.
    UnitRegistrationResponse {
        /// Response code (0=accept, 1=fail, 2=deny, 3=refuse).
        response: u8,
        /// System ID (hex string).
        system_id: String,
        /// Source identifier.
        source_id: u32,
        /// Source address.
        source_address: u32,
    },
    /// Unit deregistration acknowledgement.
    UnitDeregistrationAck {
        /// WACN (hex string).
        wacn: String,
        /// System ID (hex string).
        system_id: String,
        /// Source unit ID.
        source: u32,
    },
    /// Synchronization broadcast (system time).
    SynchronizationBroadcast {
        /// System time with no zone ("2026-02-17T04:17:53.700"), or null
        /// when a field is out of range. The time base is the system's own
        /// and not necessarily UTC.
        system_time: Option<String>,
        /// Microslot within the minute (7.5 ms units).
        microslot: u16,
        /// The 24 flag bits (hex string).
        flags: String,
        /// IST: the system time may be unreliable.
        system_time_unreliable: bool,
        /// US: TDMA traffic channels not synchronised with the control
        /// channel.
        tdma_unsynced: bool,
        /// MMU: the microslot count is not locked to the minute.
        microslot_unlocked: bool,
        /// MC: minute correction in microseconds (multiples of 2,500).
        minute_correction_us: u32,
        /// Local time offset in minutes, or null when not valid (VL = 0).
        local_time_offset_minutes: Option<i16>,
    },
    /// Time and date announcement (UTC).
    TimeDateAnnouncement {
        /// UTC date ("2026-02-17"), or null when not valid.
        utc_date: Option<String>,
        /// UTC time of day ("04:17:53"), or null when not valid.
        utc_time: Option<String>,
        /// Local time offset from UTC in minutes, or null when not valid.
        local_time_offset_minutes: Option<i16>,
    },
    /// Secondary control channel broadcast.
    SecondaryControlChannelBroadcast {
        /// RFSS identifier.
        rfss_id: u8,
        /// Site identifier.
        site_id: u8,
        /// First alternate control channel number.
        channel_1: u16,
        /// First alternate control channel frequency in MHz, or null.
        frequency_1: Option<f64>,
        /// First channel's System Service Class (hex string).
        service_class_1: String,
        /// Second alternate control channel number.
        channel_2: u16,
        /// Second alternate control channel frequency in MHz, or null.
        frequency_2: Option<f64>,
        /// Second channel's System Service Class (hex string).
        service_class_2: String,
    },
    /// Network status broadcast.
    NetworkStatusBroadcast {
        /// Location Registration Area.
        lra: u8,
        /// WACN (hex string).
        wacn: String,
        /// System ID (hex string).
        system_id: String,
        /// Control channel number.
        channel: u16,
        /// Control channel frequency in MHz, or null.
        frequency: Option<f64>,
        /// System Service Class (hex string).
        service_class: String,
    },
    /// RFSS status broadcast.
    RfssStatusBroadcast {
        /// Location Registration Area.
        lra: u8,
        /// R: roaming units re-access voice channels through the control
        /// channel (false: through the voice channel).
        roamer_reaccess_control: bool,
        /// A: the site has an active network connection to the RFSS.
        network_active: bool,
        /// System ID (hex string).
        system_id: String,
        /// RFSS identifier.
        rfss_id: u8,
        /// Site identifier.
        site_id: u8,
        /// Control channel number.
        channel: u16,
        /// Control channel frequency in MHz, or null.
        frequency: Option<f64>,
        /// System Service Class (hex string).
        service_class: String,
    },
    /// Adjacent site status broadcast.
    AdjacentStatusBroadcast {
        /// Location Registration Area.
        lra: u8,
        /// C: the broadcast advertises a conventional channel.
        conventional: bool,
        /// F: the adjacent site is in a failure condition.
        failure: bool,
        /// V: the information is current; false means it is the last
        /// known data, as the site is not hearing from the adjacent site.
        valid: bool,
        /// A: the adjacent site has an active network connection to the
        /// RFSS.
        network_active: bool,
        /// System ID (hex string).
        system_id: String,
        /// RFSS identifier.
        rfss_id: u8,
        /// Site identifier.
        site_id: u8,
        /// Control channel number.
        channel: u16,
        /// Control channel frequency in MHz, or null.
        frequency: Option<f64>,
        /// System Service Class (hex string).
        service_class: String,
    },
    /// Motorola group regroup add command (MOT_GRG_ADD_CMD).
    MotorolaGroupRegroupAdd {
        /// Supergroup ID.
        supergroup: u16,
        /// Patched talkgroup IDs, exactly as transmitted.
        talkgroups: [u16; 3],
    },
    /// Motorola group regroup delete command (MOT_GRG_DEL_CMD).
    MotorolaGroupRegroupDelete {
        /// Supergroup ID.
        supergroup: u16,
        /// Talkgroup IDs taken out of the supergroup, exactly as transmitted.
        talkgroups: [u16; 3],
    },
    /// Motorola group regroup channel grant (MOT_GRG_CN_GRANT).
    MotorolaGroupRegroupChannelGrant {
        /// Octet 2, raw and uninterpreted: no public text defines this
        /// vendor message's layout.
        service_options: u8,
        /// Channel number (raw 16-bit value).
        channel: u16,
        /// Frequency in MHz, or null if unresolvable.
        frequency: Option<f64>,
        /// TDMA slot, absent for FDMA channels.
        #[serde(skip_serializing_if = "Option::is_none")]
        slot: Option<u8>,
        /// Supergroup ID.
        supergroup: u16,
        /// Source unit ID.
        source: u32,
    },
    /// Motorola group regroup channel grant update (MOT_GRG_CN_GRANT_UPDT).
    MotorolaGroupRegroupChannelGrantUpdate {
        /// First channel number.
        channel_a: u16,
        /// First frequency in MHz, or null.
        frequency_a: Option<f64>,
        /// First TDMA slot, absent for FDMA channels.
        #[serde(skip_serializing_if = "Option::is_none")]
        slot_a: Option<u8>,
        /// First supergroup ID.
        supergroup_a: u16,
        /// Second channel number.
        channel_b: u16,
        /// Second frequency in MHz, or null.
        frequency_b: Option<f64>,
        /// Second TDMA slot, absent for FDMA channels.
        #[serde(skip_serializing_if = "Option::is_none")]
        slot_b: Option<u8>,
        /// Second supergroup ID.
        supergroup_b: u16,
    },
    /// Protected TSBK (P = 1): the opcode and arguments are encrypted and
    /// not decoded. Its name is "PROTECTED".
    Protected {
        /// Raw argument bytes (octets 2-9) as a hex string.
        data: String,
    },
    /// Unknown (MFID, opcode) pair with raw hex payload.
    Unknown {
        /// Raw payload bytes as hex string.
        data: String,
    },
    /// An UNKNOWN line with no payload: a standard message whose
    /// arguments are withheld (`WITHHELD_STANDARD_OPCODES`).
    Withheld {},
}

/// The frequency to listen to on a channel, in MHz, or None.
fn resolve_mhz(table: &IdentTable, channel: ChannelNumber) -> Option<f64> {
    let freq = table.resolve_frequency(channel)?;
    Some(format_mhz(freq.hz()))
}

/// The FNE receive (uplink) frequency of an explicit channel pair, in MHz,
/// or None; Channel (R) = $FFFF gives Channel (T)'s implicit uplink.
fn resolve_fne_receive_mhz(
    table: &IdentTable,
    transmit: ChannelNumber,
    receive: ChannelNumber,
) -> Option<f64> {
    let freq = table.resolve_fne_receive(transmit, receive)?;
    Some(format_mhz(freq.hz()))
}

/// Hex string of raw bytes.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// Format Hz as MHz with 5 decimal places (truncated to f64 precision).
fn format_mhz(hz: u64) -> f64 {
    hz as f64 / 1_000_000.0
}

/// JSON fields of an ACK_RSP_FNE: the address is a unit (`source`) or a
/// WACN and system ID, and the other is null; both are null when AIV = 0.
fn acknowledge_response_fields(
    service_type: u8,
    address: Option<&AcknowledgedAddress>,
    target: SourceId,
) -> TsbkFields {
    let (source, wacn, system_id) = match address {
        None => (None, None, None),
        Some(AcknowledgedAddress::Unit(source)) => (Some(source.value()), None, None),
        Some(AcknowledgedAddress::System { wacn, system_id }) => {
            (None, Some(wacn.to_string()), Some(system_id.to_string()))
        }
    };
    TsbkFields::AcknowledgeResponseFne {
        additional_info_valid: address.is_some(),
        service_type,
        emergency_alarm: service_type == SERVICE_TYPE_EMERGENCY_ALARM,
        source,
        wacn,
        system_id,
        target: target.value(),
    }
}

/// JSON fields of a telephone interconnect grant or grant update.
fn telephone_grant_fields(grant: &TelephoneGrant, ident_table: &IdentTable) -> TsbkFields {
    TsbkFields::TelephoneGrant {
        service_options: grant.service_options.into(),
        channel: grant.channel.value(),
        frequency: resolve_mhz(ident_table, grant.channel),
        slot: ident_table.resolve_slot(grant.channel),
        call_timer_ms: grant.call_timer.map(|timer| timer.as_millis() as u64),
        unit: grant.unit.value(),
    }
}

/// Build a JSON-serializable representation of a decoded TSBK.
pub fn to_json_value(nac: Nac, tsbk: &Tsbk, ident_table: &IdentTable) -> TsbkJson {
    let fields = match &tsbk.payload {
        TsbkPayload::GroupVoiceChannelGrant {
            service_options,
            channel,
            talkgroup,
            source,
        } => TsbkFields::GroupVoiceGrant {
            service_options: (*service_options).into(),
            channel: channel.value(),
            frequency: resolve_mhz(ident_table, *channel),
            slot: ident_table.resolve_slot(*channel),
            talkgroup: talkgroup.value(),
            source: source.value(),
        },

        TsbkPayload::GroupVoiceChannelGrantUpdate {
            channel_a,
            talkgroup_a,
            channel_b,
            talkgroup_b,
        } => TsbkFields::GroupVoiceGrantUpdate {
            channel_a: channel_a.value(),
            frequency_a: resolve_mhz(ident_table, *channel_a),
            slot_a: ident_table.resolve_slot(*channel_a),
            talkgroup_a: talkgroup_a.value(),
            channel_b: channel_b.value(),
            frequency_b: resolve_mhz(ident_table, *channel_b),
            slot_b: ident_table.resolve_slot(*channel_b),
            talkgroup_b: talkgroup_b.value(),
        },

        TsbkPayload::GroupVoiceChannelGrantUpdateExplicit {
            service_options,
            transmit_channel,
            receive_channel,
            talkgroup,
        } => TsbkFields::GroupVoiceGrantUpdateExplicit {
            service_options: (*service_options).into(),
            transmit_channel: transmit_channel.value(),
            transmit_frequency: resolve_mhz(ident_table, *transmit_channel),
            slot: ident_table.resolve_slot(*transmit_channel),
            receive_channel: receive_channel.value(),
            receive_frequency: resolve_fne_receive_mhz(
                ident_table,
                *transmit_channel,
                *receive_channel,
            ),
            talkgroup: talkgroup.value(),
        },

        TsbkPayload::UnitToUnitVoiceChannelGrant(grant)
        | TsbkPayload::UnitToUnitVoiceChannelGrantUpdate(grant) => TsbkFields::UnitToUnitGrant {
            channel: grant.channel.value(),
            frequency: resolve_mhz(ident_table, grant.channel),
            slot: ident_table.resolve_slot(grant.channel),
            target: grant.target.value(),
            source: grant.source.value(),
        },

        TsbkPayload::TelephoneInterconnectChannelGrant(grant) => {
            telephone_grant_fields(grant, ident_table)
        }

        TsbkPayload::CallAlert { target, source }
        | TsbkPayload::GroupAffiliationQuery { target, source } => TsbkFields::TargetAndSource {
            target: target.value(),
            source: source.value(),
        },

        TsbkPayload::SndcpDataPageRequest {
            service_options,
            data_access_control,
            target,
        } => TsbkFields::SndcpDataPageRequest {
            service_options: (*service_options).into(),
            data_access_control: *data_access_control,
            target: target.value(),
        },

        TsbkPayload::RadioUnitMonitorCommand {
            transmit_time,
            silent,
            transmit_multiplier,
            source,
            target,
        } => TsbkFields::RadioUnitMonitorCommand {
            transmit_time_s: transmit_time.as_secs(),
            silent: *silent,
            transmit_multiplier: *transmit_multiplier,
            source: source.value(),
            target: target.value(),
        },

        TsbkPayload::QueuedResponse(response) => TsbkFields::QueuedResponse {
            response: ServiceResponseJson::new(response),
            queue_time_s: match response.additional {
                ResponseInfo::QueueTime(time) => Some(time.as_secs()),
                _ => None,
            },
        },

        TsbkPayload::ExtendedFunctionCommand {
            function,
            arguments,
            target,
        } => TsbkFields::ExtendedFunctionCommand {
            class: function.class,
            operand: function.operand,
            function: function.name(),
            arguments: *arguments,
            target: target.value(),
        },

        TsbkPayload::SecondaryControlChannelBroadcastExplicit {
            rfss_id,
            site_id,
            channel,
            receive_channel,
        } => TsbkFields::SecondaryControlChannelBroadcastExplicit {
            rfss_id: rfss_id.value(),
            site_id: site_id.value(),
            transmit_channel: channel.channel.value(),
            transmit_frequency: resolve_mhz(ident_table, channel.channel),
            receive_channel: receive_channel.value(),
            receive_frequency: resolve_fne_receive_mhz(
                ident_table,
                channel.channel,
                *receive_channel,
            ),
            service_class: channel.service_class.to_string(),
        },

        TsbkPayload::SystemServiceBroadcast {
            wuid_validity,
            services_available,
            services_supported,
            request_priority_level,
        } => TsbkFields::SystemServiceBroadcast {
            wuid_validity: wuid_validity.raw(),
            wuid_validity_minutes: wuid_validity.minutes(),
            services_available: format!("0x{services_available:06X}"),
            services_supported: format!("0x{services_supported:06X}"),
            request_priority_level: *request_priority_level,
        },

        TsbkPayload::UnitToUnitAnswerRequest {
            service_options,
            target,
            source,
        } => TsbkFields::UnitToUnitAnswerRequest {
            service_options: (*service_options).into(),
            target: target.value(),
            source: source.value(),
        },

        TsbkPayload::TelephoneInterconnectChannelGrantUpdate(grant) => {
            telephone_grant_fields(grant, ident_table)
        }

        TsbkPayload::SndcpDataChannelGrant {
            service_options,
            transmit_channel,
            receive_channel,
            target,
        } => TsbkFields::SndcpDataChannelGrant {
            service_options: (*service_options).into(),
            transmit_channel: transmit_channel.value(),
            transmit_frequency: resolve_mhz(ident_table, *transmit_channel),
            receive_channel: receive_channel.value(),
            receive_frequency: resolve_fne_receive_mhz(
                ident_table,
                *transmit_channel,
                *receive_channel,
            ),
            target: target.value(),
        },

        TsbkPayload::SndcpDataChannelAnnouncementExplicit {
            service_options,
            autonomous_access,
            requested_access,
            transmit_channel,
            receive_channel,
            data_access_control,
        } => {
            // The channel fields are valid only with AA = 1 (§5.2.7).
            let (transmit_frequency, receive_frequency) = if *autonomous_access {
                (
                    resolve_mhz(ident_table, *transmit_channel),
                    resolve_fne_receive_mhz(ident_table, *transmit_channel, *receive_channel),
                )
            } else {
                (None, None)
            };
            TsbkFields::SndcpDataChannelAnnouncementExplicit {
                service_options: (*service_options).into(),
                autonomous_access: *autonomous_access,
                requested_access: *requested_access,
                transmit_channel: transmit_channel.value(),
                transmit_frequency,
                receive_channel: receive_channel.value(),
                receive_frequency,
                data_access_control: *data_access_control,
            }
        }

        TsbkPayload::AcknowledgeResponseFne {
            service_type,
            address,
            target,
        } => acknowledge_response_fields(*service_type, address.as_ref(), *target),

        TsbkPayload::DenyResponse(response) => {
            TsbkFields::DenyResponse(ServiceResponseJson::new(response))
        }

        TsbkPayload::IdentifierUpdate {
            identifier,
            bandwidth,
            transmit_offset,
            channel_spacing,
            base_frequency,
            channel_type,
        } => TsbkFields::IdentifierUpdate {
            identifier: *identifier,
            bandwidth: *bandwidth,
            transmit_offset: *transmit_offset,
            channel_spacing: *channel_spacing,
            base_frequency: *base_frequency,
            channel_type: channel_type.map(ChannelTypeJson::from),
        },

        TsbkPayload::GroupAffiliationResponse {
            local_global,
            group_affiliation_value,
            announcement_group,
            group,
            target,
        } => TsbkFields::GroupAffiliationResponse {
            local_global: *local_global,
            group_affiliation_value: *group_affiliation_value,
            announcement_group: announcement_group.value(),
            group: group.value(),
            target: target.value(),
        },

        TsbkPayload::UnitRegistrationResponse {
            response,
            system_id,
            source_id,
            source_address,
        } => TsbkFields::UnitRegistrationResponse {
            response: *response,
            system_id: format!("0x{:03X}", system_id.value()),
            source_id: source_id.value(),
            source_address: source_address.value(),
        },

        TsbkPayload::UnitDeregistrationAck {
            wacn,
            system_id,
            source,
        } => TsbkFields::UnitDeregistrationAck {
            wacn: format!("0x{:05X}", wacn.value()),
            system_id: format!("0x{:03X}", system_id.value()),
            source: source.value(),
        },

        TsbkPayload::SynchronizationBroadcast(sync) => sync_broadcast_fields(sync),

        TsbkPayload::TimeDateAnnouncement(announcement) => {
            time_date_announcement_fields(announcement)
        }

        TsbkPayload::SecondaryControlChannelBroadcast {
            rfss_id,
            site_id,
            channels: [first, second],
        } => TsbkFields::SecondaryControlChannelBroadcast {
            rfss_id: rfss_id.value(),
            site_id: site_id.value(),
            channel_1: first.channel.value(),
            frequency_1: resolve_mhz(ident_table, first.channel),
            service_class_1: first.service_class.to_string(),
            channel_2: second.channel.value(),
            frequency_2: resolve_mhz(ident_table, second.channel),
            service_class_2: second.service_class.to_string(),
        },

        TsbkPayload::NetworkStatusBroadcast {
            lra,
            wacn,
            system_id,
            channel,
            service_class,
        } => TsbkFields::NetworkStatusBroadcast {
            lra: lra.value(),
            wacn: format!("0x{:05X}", wacn.value()),
            system_id: format!("0x{:03X}", system_id.value()),
            channel: channel.value(),
            frequency: resolve_mhz(ident_table, *channel),
            service_class: service_class.to_string(),
        },

        TsbkPayload::RfssStatusBroadcast {
            lra,
            flags,
            system_id,
            rfss_id,
            site_id,
            channel,
            service_class,
        } => TsbkFields::RfssStatusBroadcast {
            lra: lra.value(),
            roamer_reaccess_control: flags.roamer_reaccess_control,
            network_active: flags.network_active,
            system_id: format!("0x{:03X}", system_id.value()),
            rfss_id: rfss_id.value(),
            site_id: site_id.value(),
            channel: channel.value(),
            frequency: resolve_mhz(ident_table, *channel),
            service_class: service_class.to_string(),
        },

        TsbkPayload::AdjacentStatusBroadcast {
            lra,
            flags,
            system_id,
            rfss_id,
            site_id,
            channel,
            service_class,
        } => TsbkFields::AdjacentStatusBroadcast {
            lra: lra.value(),
            conventional: flags.conventional,
            failure: flags.failure,
            valid: flags.valid,
            network_active: flags.network_active,
            system_id: format!("0x{:03X}", system_id.value()),
            rfss_id: rfss_id.value(),
            site_id: site_id.value(),
            channel: channel.value(),
            frequency: resolve_mhz(ident_table, *channel),
            service_class: service_class.to_string(),
        },

        TsbkPayload::MotorolaGroupRegroupAdd {
            supergroup,
            talkgroups,
        } => TsbkFields::MotorolaGroupRegroupAdd {
            supergroup: supergroup.value(),
            talkgroups: talkgroups.map(TalkgroupId::value),
        },

        TsbkPayload::MotorolaGroupRegroupDelete {
            supergroup,
            talkgroups,
        } => TsbkFields::MotorolaGroupRegroupDelete {
            supergroup: supergroup.value(),
            talkgroups: talkgroups.map(TalkgroupId::value),
        },

        TsbkPayload::MotorolaGroupRegroupChannelGrant {
            service_options,
            channel,
            supergroup,
            source,
        } => TsbkFields::MotorolaGroupRegroupChannelGrant {
            service_options: *service_options,
            channel: channel.value(),
            frequency: resolve_mhz(ident_table, *channel),
            slot: ident_table.resolve_slot(*channel),
            supergroup: supergroup.value(),
            source: source.value(),
        },

        TsbkPayload::MotorolaGroupRegroupChannelGrantUpdate {
            channel_a,
            supergroup_a,
            channel_b,
            supergroup_b,
        } => TsbkFields::MotorolaGroupRegroupChannelGrantUpdate {
            channel_a: channel_a.value(),
            frequency_a: resolve_mhz(ident_table, *channel_a),
            slot_a: ident_table.resolve_slot(*channel_a),
            supergroup_a: supergroup_a.value(),
            channel_b: channel_b.value(),
            frequency_b: resolve_mhz(ident_table, *channel_b),
            slot_b: ident_table.resolve_slot(*channel_b),
            supergroup_b: supergroup_b.value(),
        },

        TsbkPayload::Protected { data } => TsbkFields::Protected { data: hex(data) },

        TsbkPayload::Unknown { data } => TsbkFields::Unknown { data: hex(data) },

        TsbkPayload::Withheld => TsbkFields::Withheld {},
    };

    TsbkJson {
        nac: format!("0x{:03X}", nac.value()),
        opcode: format!("0x{:02X}", tsbk.header.opcode.raw()),
        name: tsbk.header.message_name(),
        last_block: tsbk.header.last_block,
        manufacturer_id: tsbk.header.manufacturer_id,
        fields,
    }
}

/// JSON fields of a SYNC_BCST: the system time (never labelled UTC) and
/// its decoded flags.
fn sync_broadcast_fields(sync: &SyncBroadcast) -> TsbkFields {
    TsbkFields::SynchronizationBroadcast {
        system_time: sync.system_time.map(|time| time.to_string()),
        microslot: sync.microslot,
        flags: format!("0x{:06X}", sync.flags),
        system_time_unreliable: sync.system_time_unreliable,
        tdma_unsynced: sync.tdma_unsynced,
        microslot_unlocked: sync.microslot_unlocked,
        minute_correction_us: sync.minute_correction_microseconds(),
        local_time_offset_minutes: sync.local_time_offset.map(LocalTimeOffset::minutes),
    }
}

/// JSON fields of a TIME_DATE_ANN: UTC date and time, each null unless
/// valid.
fn time_date_announcement_fields(announcement: &TimeDateAnnouncement) -> TsbkFields {
    TsbkFields::TimeDateAnnouncement {
        utc_date: announcement.date.map(|date| date.to_string()),
        utc_time: announcement.time.map(|time| time.to_string()),
        local_time_offset_minutes: announcement.local_time_offset.map(LocalTimeOffset::minutes),
    }
}

/// Serialize a TSBK to a single JSON line.
pub fn to_json_line(nac: Nac, tsbk: &Tsbk, ident_table: &IdentTable) -> String {
    let value = to_json_value(nac, tsbk, ident_table);
    serde_json::to_string(&value).expect("TsbkJson serialization should not fail")
}

// ---------------------------------------------------------------------------
// Voice event JSON
// ---------------------------------------------------------------------------

/// Call context from the control channel grant that initiated this voice call.
///
/// Present on voice events from the wideband trunked decoder (`p25 trunk`)
/// where the channel manager tracks which talkgroup/frequency each voice
/// channel belongs to. Absent on events from `p25 cc`.
#[derive(Debug, Serialize)]
pub struct CallContext {
    /// Receive frequency of the voice channel in MHz.
    pub frequency: f64,
    /// Talkgroup ID for this call.
    pub talkgroup: u16,
    /// Source unit ID that initiated the call.
    pub source: u32,
    /// When the talkgroup is the supergroup of an active patch (#174),
    /// the patched talkgroups, ascending; absent otherwise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub patched_talkgroups: Vec<u16>,
}

impl CallContext {
    /// The context of a voice channel granted to `talkgroup` and
    /// `source`, whose patch members are `patched_talkgroups` (empty when
    /// the talkgroup is not a patched supergroup).
    pub fn new(
        frequency: Frequency,
        talkgroup: TalkgroupId,
        source: SourceId,
        patched_talkgroups: &[TalkgroupId],
    ) -> Self {
        Self {
            frequency: format_mhz(frequency.hz()),
            talkgroup: talkgroup.value(),
            source: source.value(),
            patched_talkgroups: talkgroup_values(patched_talkgroups),
        }
    }
}

/// Talkgroup IDs as their raw values, in order.
fn talkgroup_values(talkgroups: &[TalkgroupId]) -> Vec<u16> {
    talkgroups
        .iter()
        .map(|talkgroup| talkgroup.value())
        .collect()
}

/// A voice event serialized as a JSON object.
#[derive(Debug, Serialize)]
pub struct VoiceEventJson {
    /// Network access code (hex string).
    pub nac: String,
    /// Event type discriminator.
    #[serde(rename = "type")]
    pub event_type: &'static str,
    /// Call context from the control channel grant (trunk mode only).
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub call_context: Option<CallContext>,
    /// Event-specific fields.
    #[serde(flatten)]
    pub fields: VoiceEventFields,
}

/// Voice event-specific fields for JSON output.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum VoiceEventFields {
    /// IMBE voice frame.
    VoiceFrame {
        /// IMBE data as hex string (11 bytes = 88 bits).
        imbe: String,
        /// Total FEC errors corrected.
        errors: usize,
    },
    /// Link Control from LDU1.
    LinkControl {
        /// LC opcode name.
        lc_opcode: String,
        /// Talkgroup (if group voice traffic).
        #[serde(skip_serializing_if = "Option::is_none")]
        talkgroup: Option<u16>,
        /// Source unit ID (if group voice traffic).
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<u32>,
        /// Raw LC payload as hex.
        lc_data: String,
    },
    /// Crypto Control from LDU2.
    CryptoControl {
        /// Algorithm name.
        algorithm: String,
        /// Key ID.
        key_id: u16,
        /// Initialization vector as hex string.
        initialization_vector: String,
    },
    /// Voice header from HDU.
    VoiceHeader {
        /// Algorithm name.
        algorithm: String,
        /// Key ID.
        key_id: u16,
        /// Talkgroup ID.
        talkgroup: u16,
        /// Manufacturer ID.
        manufacturer_id: u8,
        /// Crypto initialization vector as hex string.
        initialization_vector: String,
    },
    /// Low-speed data fragment.
    DataFragment {
        /// The 16-bit decoded low-speed data value (two cyclic codewords).
        data: u16,
    },
}

/// Pack IMBE voice frame chunks into a hex string.
///
/// The 88 bits are packed MSB-first from the 8 chunks:
/// u_0..u_3 (12 bits each), u_4..u_6 (11 bits each), u_7 (7 bits).
pub fn imbe_to_hex(frame: &VoiceFrame) -> String {
    let mut bits: u128 = 0;
    for i in 0..=3 {
        bits = (bits << 12) | u128::from(frame.chunks[i]);
    }
    for i in 4..=6 {
        bits = (bits << 11) | u128::from(frame.chunks[i]);
    }
    bits = (bits << 7) | u128::from(frame.chunks[7]);
    // 88 bits = 11 bytes
    let bytes = bits.to_be_bytes();
    // u128 is 16 bytes; our 11 bytes start at offset 5
    bytes[5..16].iter().map(|b| format!("{b:02X}")).collect()
}

/// Build a JSON line for a voice frame event.
pub fn voice_frame_json_line(nac: Nac, frame: &VoiceFrame) -> String {
    let event = VoiceEventJson {
        nac: format!("0x{:03X}", nac.value()),
        event_type: "voice_frame",
        call_context: None,
        fields: VoiceEventFields::VoiceFrame {
            imbe: imbe_to_hex(frame),
            errors: frame.total_errors(),
        },
    };
    serde_json::to_string(&event).expect("VoiceEventJson serialization should not fail")
}

/// Build a JSON line for a Link Control event.
pub fn link_control_json_line(nac: Nac, lc: &LinkControlFields) -> String {
    use crate::p25::voice::control::{GroupVoiceTraffic, LinkControlOpcode};

    let opcode = lc.opcode();
    let (talkgroup, source) = if opcode == LinkControlOpcode::GroupVoiceTraffic {
        let gvt = GroupVoiceTraffic::new(*lc);
        (
            Some(gvt.talkgroup().value()),
            Some(gvt.source_unit().value()),
        )
    } else {
        (None, None)
    };

    let event = VoiceEventJson {
        nac: format!("0x{:03X}", nac.value()),
        event_type: "link_control",
        call_context: None,
        fields: VoiceEventFields::LinkControl {
            lc_opcode: format!("{opcode}"),
            talkgroup,
            source,
            lc_data: lc.raw().iter().map(|b| format!("{b:02X}")).collect(),
        },
    };
    serde_json::to_string(&event).expect("VoiceEventJson serialization should not fail")
}

/// Build a JSON line for a Crypto Control event.
pub fn crypto_control_json_line(nac: Nac, cc: &CryptoControlFields) -> String {
    let event = VoiceEventJson {
        nac: format!("0x{:03X}", nac.value()),
        event_type: "crypto_control",
        call_context: None,
        fields: VoiceEventFields::CryptoControl {
            algorithm: format!("{}", cc.algorithm()),
            key_id: cc.key_id(),
            initialization_vector: cc
                .initialization_vector()
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect(),
        },
    };
    serde_json::to_string(&event).expect("VoiceEventJson serialization should not fail")
}

/// Build a JSON line for a Voice Header event.
pub fn voice_header_json_line(nac: Nac, hdr: &VoiceHeaderFields) -> String {
    let event = VoiceEventJson {
        nac: format!("0x{:03X}", nac.value()),
        event_type: "voice_header",
        call_context: None,
        fields: VoiceEventFields::VoiceHeader {
            algorithm: format!("{}", hdr.algorithm()),
            key_id: hdr.key_id(),
            talkgroup: hdr.talkgroup().value(),
            manufacturer_id: hdr.manufacturer_id(),
            initialization_vector: hdr
                .crypto_init()
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect(),
        },
    };
    serde_json::to_string(&event).expect("VoiceEventJson serialization should not fail")
}

/// Build a JSON line for a data fragment event.
pub fn data_fragment_json_line(nac: Nac, data: u16) -> String {
    let event = VoiceEventJson {
        nac: format!("0x{:03X}", nac.value()),
        event_type: "data_fragment",
        call_context: None,
        fields: VoiceEventFields::DataFragment { data },
    };
    serde_json::to_string(&event).expect("VoiceEventJson serialization should not fail")
}

/// Build a JSON line for a voice frame with call context.
pub fn voice_frame_with_context(nac: Nac, frame: &VoiceFrame, context: CallContext) -> String {
    let event = VoiceEventJson {
        nac: format!("0x{:03X}", nac.value()),
        event_type: "voice_frame",
        call_context: Some(context),
        fields: VoiceEventFields::VoiceFrame {
            imbe: imbe_to_hex(frame),
            errors: frame.total_errors(),
        },
    };
    serde_json::to_string(&event).expect("VoiceEventJson serialization should not fail")
}

/// Build a JSON line for a link control event with call context.
pub fn link_control_with_context(nac: Nac, lc: &LinkControlFields, context: CallContext) -> String {
    use crate::p25::voice::control::{GroupVoiceTraffic, LinkControlOpcode};

    let opcode = lc.opcode();
    let (lc_talkgroup, lc_source) = if opcode == LinkControlOpcode::GroupVoiceTraffic {
        let gvt = GroupVoiceTraffic::new(*lc);
        (
            Some(gvt.talkgroup().value()),
            Some(gvt.source_unit().value()),
        )
    } else {
        (None, None)
    };

    let event = VoiceEventJson {
        nac: format!("0x{:03X}", nac.value()),
        event_type: "link_control",
        call_context: Some(context),
        fields: VoiceEventFields::LinkControl {
            lc_opcode: format!("{opcode}"),
            talkgroup: lc_talkgroup,
            source: lc_source,
            lc_data: lc.raw().iter().map(|b| format!("{b:02X}")).collect(),
        },
    };
    serde_json::to_string(&event).expect("VoiceEventJson serialization should not fail")
}

/// Build a JSON line for a crypto control event with call context.
pub fn crypto_control_with_context(
    nac: Nac,
    cc: &CryptoControlFields,
    context: CallContext,
) -> String {
    let event = VoiceEventJson {
        nac: format!("0x{:03X}", nac.value()),
        event_type: "crypto_control",
        call_context: Some(context),
        fields: VoiceEventFields::CryptoControl {
            algorithm: format!("{}", cc.algorithm()),
            key_id: cc.key_id(),
            initialization_vector: cc
                .initialization_vector()
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect(),
        },
    };
    serde_json::to_string(&event).expect("VoiceEventJson serialization should not fail")
}

/// Build a JSON line for a voice header event with call context.
pub fn voice_header_with_context(
    nac: Nac,
    hdr: &VoiceHeaderFields,
    context: CallContext,
) -> String {
    let event = VoiceEventJson {
        nac: format!("0x{:03X}", nac.value()),
        event_type: "voice_header",
        call_context: Some(context),
        fields: VoiceEventFields::VoiceHeader {
            algorithm: format!("{}", hdr.algorithm()),
            key_id: hdr.key_id(),
            talkgroup: hdr.talkgroup().value(),
            manufacturer_id: hdr.manufacturer_id(),
            initialization_vector: hdr
                .crypto_init()
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect(),
        },
    };
    serde_json::to_string(&event).expect("VoiceEventJson serialization should not fail")
}

/// Build a JSON line for a data fragment event with call context.
pub fn data_fragment_with_context(nac: Nac, data: u16, context: CallContext) -> String {
    let event = VoiceEventJson {
        nac: format!("0x{:03X}", nac.value()),
        event_type: "data_fragment",
        call_context: Some(context),
        fields: VoiceEventFields::DataFragment { data },
    };
    serde_json::to_string(&event).expect("VoiceEventJson serialization should not fail")
}

// ---------------------------------------------------------------------------
// Control channel following JSON
// ---------------------------------------------------------------------------

/// A `cc_acquired` line: the trunked decoder locked a control channel.
#[derive(Debug, Serialize)]
pub struct CcAcquiredJson {
    /// Event type discriminator (always "cc_acquired").
    #[serde(rename = "type")]
    pub event_type: &'static str,
    /// Control channel frequency in MHz.
    pub frequency: f64,
    /// Network access code (hex string).
    pub nac: String,
    /// System ID (hex string), or null until the first RFSS_STS_BCST.
    pub system_id: Option<String>,
    /// RFSS ID, or null until the first RFSS_STS_BCST.
    pub rfss_id: Option<u8>,
    /// Site ID, or null until the first RFSS_STS_BCST.
    pub site_id: Option<u8>,
}

impl From<&CcAcquired> for CcAcquiredJson {
    fn from(acquired: &CcAcquired) -> Self {
        let site = acquired.site;
        Self {
            event_type: "cc_acquired",
            frequency: acquired.frequency.mhz(),
            nac: acquired.nac.to_string(),
            system_id: site.map(|site| site.system_id.to_string()),
            rfss_id: site.map(|site| site.rfss_id.value()),
            site_id: site.map(|site| site.site_id.value()),
        }
    }
}

/// A `cc_lost` line: the followed control channel went quiet.
#[derive(Debug, Serialize)]
pub struct CcLostJson {
    /// Event type discriminator (always "cc_lost").
    #[serde(rename = "type")]
    pub event_type: &'static str,
    /// Frequency of the lost control channel in MHz.
    pub frequency: f64,
    /// Seconds since its last TSBK.
    pub seconds_since_tsbk: f64,
}

impl From<&CcLost> for CcLostJson {
    fn from(lost: &CcLost) -> Self {
        Self {
            event_type: "cc_lost",
            frequency: lost.frequency.mhz(),
            seconds_since_tsbk: lost.seconds_since_tsbk,
        }
    }
}

/// Serialize a control channel acquisition to a single JSON line.
pub fn cc_acquired_line(acquired: &CcAcquired) -> String {
    serde_json::to_string(&CcAcquiredJson::from(acquired))
        .expect("CcAcquiredJson serialization should not fail")
}

/// Serialize a control channel loss to a single JSON line.
pub fn cc_lost_line(lost: &CcLost) -> String {
    serde_json::to_string(&CcLostJson::from(lost))
        .expect("CcLostJson serialization should not fail")
}

// ---------------------------------------------------------------------------
// Patch JSON (#174)
// ---------------------------------------------------------------------------

/// Milliseconds in a second, for `stream_seconds`.
const MILLISECONDS_PER_SECOND: f64 = 1_000.0;

/// A `patch_started`, `patch_updated` or `patch_ended` line.
#[derive(Debug, Serialize)]
pub struct PatchJson {
    /// Event type discriminator: the [`PatchEvent`]'s name.
    #[serde(rename = "type")]
    pub event_type: &'static str,
    /// The supergroup the patch's calls are granted to.
    pub supergroup: u16,
    /// The patched talkgroups, ascending; for `patch_ended`, those the
    /// patch last had.
    pub members: Vec<u16>,
    /// Seconds of signal since the decode began, to the millisecond.
    pub stream_seconds: f64,
}

impl From<&PatchEvent> for PatchJson {
    fn from(event: &PatchEvent) -> Self {
        let change = event.change();
        Self {
            event_type: event.name(),
            supergroup: change.supergroup.value(),
            members: talkgroup_values(&change.members),
            stream_seconds: change.stream_time.as_millis() as f64 / MILLISECONDS_PER_SECOND,
        }
    }
}

/// Serialize a patch event to a single JSON line.
pub fn patch_line(event: &PatchEvent) -> String {
    // Numbers and a static string: serialization cannot fail.
    serde_json::to_string(&PatchJson::from(event)).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Clear-the-air JSON (#176)
// ---------------------------------------------------------------------------

/// A `clear_the_air_started` or `clear_the_air_ended` line.
#[derive(Debug, Serialize)]
pub struct ClearTheAirJson {
    /// Event type discriminator: the [`ClearTheAirEvent`]'s name.
    #[serde(rename = "type")]
    pub event_type: &'static str,
    /// The talkgroup held clear.
    pub talkgroup: u16,
    /// Beeps heard in the alert: 1 when it starts, all of them when it
    /// ends.
    pub beeps: u32,
    /// Seconds of signal since the decode began, to the millisecond.
    pub stream_seconds: f64,
}

impl From<&ClearTheAirEvent> for ClearTheAirJson {
    fn from(event: &ClearTheAirEvent) -> Self {
        let change = event.change();
        Self {
            event_type: event.name(),
            talkgroup: change.talkgroup.value(),
            beeps: change.beeps,
            stream_seconds: change.stream_time.as_millis() as f64 / MILLISECONDS_PER_SECOND,
        }
    }
}

/// Serialize a clear-the-air event to a single JSON line.
pub fn clear_the_air_line(event: &ClearTheAirEvent) -> String {
    // Numbers and a static string: serialization cannot fail.
    serde_json::to_string(&ClearTheAirJson::from(event)).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Voice quality JSON (#135)
// ---------------------------------------------------------------------------

/// Quality counters and figures shared by `call_quality` and
/// `channel_quality` lines.
///
/// Every `_pct` field is a percentage of `frames_expected`. Percentages
/// have 2 decimals; dB, degrees and hertz 1; means 2. A figure with
/// nothing to measure (no frames, or no symbols) is `null`.
#[derive(Debug, Serialize, PartialEq)]
pub struct QualityFiguresJson {
    /// Frames decoded plus frames lost.
    pub frames_expected: u64,
    /// Frames decoded with no bit errors.
    pub clean: u64,
    /// Frames decoded with corrected bit errors.
    pub corrected: u64,
    /// Frames the vocoder repeats (invalid b0, or too many errors).
    pub repeated: u64,
    /// Frames the vocoder mutes (error rate above 0.0875).
    pub muted: u64,
    /// Silence frames sent by the encoder.
    pub silence: u64,
    /// The transmitter's end-of-transmission fill (#221): decoded, but not
    /// speech, so in no other count or figure.
    pub fill: u64,
    /// The transmitter's `FC0` vector in place of voice, with a clean
    /// voice frame after it (#224): expected, but in no class and not
    /// impaired.
    pub source_erasure: u64,
    /// Frames expected but never decoded.
    pub lost: u64,
    /// Clean frames, percent.
    pub clean_pct: Option<f64>,
    /// Corrected frames, percent.
    pub corrected_pct: Option<f64>,
    /// Repeated frames, percent.
    pub repeated_pct: Option<f64>,
    /// Muted frames, percent.
    pub muted_pct: Option<f64>,
    /// Lost frames, percent.
    pub lost_pct: Option<f64>,
    /// Repeated, muted and lost frames: what the receive path damaged or
    /// lost, percent.
    pub impaired_pct: Option<f64>,
    /// FEC bit errors corrected per decoded frame, the fill vectors' own
    /// excluded.
    pub corrected_bits_mean: Option<f64>,
    /// Corrected bit errors per protected coded bit (137 per frame),
    /// percent. A lower bound on the channel bit error rate: the codes
    /// saturate.
    pub fec_ber_pct: Option<f64>,
    /// Symbols demodulated inside data units.
    pub symbols: u64,
    /// RMS error vector magnitude, percent (phase EVM for CQPSK).
    pub evm_pct: Option<f64>,
    /// EVM in dB.
    pub evm_db: Option<f64>,
    /// RMS phase error in degrees (CQPSK only).
    pub phase_error_rms_deg: Option<f64>,
    /// RMS deviation error in hertz (C4FM only).
    pub deviation_error_rms_hz: Option<f64>,
    /// SNR (MER) estimate in dB (CQPSK only).
    pub snr_est_db: Option<f64>,
    /// Mean channel power in dBFS.
    pub power_dbfs: Option<f64>,
    /// Transmissions that missed at least one LDU.
    pub sync_losses: u64,
    /// LDUs missed within transmissions.
    pub ldus_missed: u64,
}

/// `value` rounded to `decimals` decimal places.
fn round_to(value: f64, decimals: i32) -> f64 {
    let scale = 10f64.powi(decimals);
    (value * scale).round() / scale
}

/// An optional figure rounded to `decimals` decimal places.
pub(crate) fn rounded(value: Option<f64>, decimals: i32) -> Option<f64> {
    value.map(|value| round_to(value, decimals))
}

impl QualityFiguresJson {
    /// The figures of `quality`, with symbol figures derived for
    /// `modulation`.
    pub fn new(quality: &CallQuality, modulation: Modulation) -> Self {
        let expected = quality.expected_frames();
        let decoded = quality.decoded_frames();
        let pct = |count| rounded(percent(count, expected), 2);
        let bits = quality.corrected_bits as f64;
        let metrics = quality.symbols.metrics(modulation);
        Self {
            frames_expected: expected,
            clean: quality.clean,
            corrected: quality.corrected,
            repeated: quality.repeated,
            muted: quality.muted,
            silence: quality.silence,
            fill: quality.fill,
            source_erasure: quality.source_erasure,
            lost: quality.lost,
            clean_pct: pct(quality.clean),
            corrected_pct: pct(quality.corrected),
            repeated_pct: pct(quality.repeated),
            muted_pct: pct(quality.muted),
            lost_pct: pct(quality.lost),
            impaired_pct: pct(quality.impaired_frames()),
            corrected_bits_mean: rounded((decoded > 0).then(|| bits / decoded as f64), 2),
            fec_ber_pct: rounded(
                percent(quality.corrected_bits, decoded * PROTECTED_BITS_PER_FRAME),
                2,
            ),
            symbols: quality.symbols.symbols(),
            evm_pct: rounded(metrics.evm_pct, 2),
            evm_db: rounded(metrics.evm_db, 1),
            phase_error_rms_deg: rounded(metrics.phase_error_rms_deg, 1),
            deviation_error_rms_hz: rounded(metrics.deviation_error_rms_hz, 1),
            snr_est_db: rounded(metrics.snr_est_db, 1),
            power_dbfs: rounded(metrics.power_dbfs, 1),
            sync_losses: quality.sync_losses,
            ldus_missed: quality.ldus_missed,
        }
    }
}

/// A `call_quality` line: the quality of a call that just ended.
#[derive(Debug, Serialize)]
pub struct CallQualityJson {
    /// Event type discriminator (always "call_quality").
    #[serde(rename = "type")]
    pub event_type: &'static str,
    /// The call's identifier, as in its call events.
    pub call_id: u64,
    /// Voice channel receive frequency in MHz.
    pub frequency: f64,
    /// Talkgroup of the call.
    pub talkgroup: u16,
    /// When the talkgroup is the supergroup of a patch active as the call
    /// ended (#174), the patched talkgroups, ascending; absent otherwise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub patched_talkgroups: Vec<u16>,
    /// Transmitting unit, or null if never known.
    pub source: Option<u32>,
    /// Whether most of the call's frames were encrypted.
    pub encrypted: bool,
    /// Service options of the call's latest grant, or null when it was
    /// set up only by grant updates, which carry none.
    pub grant_options: Option<ServiceOptionsJson>,
    /// Counters and figures.
    #[serde(flatten)]
    pub figures: QualityFiguresJson,
    /// Estimated MOS from the ITU-T G.107 E-model, 1.0 to 4.5 (1
    /// decimal); null with no frames expected or for an encrypted call.
    /// An estimate from frame loss, not a listener score (#136).
    pub mos_estimate: Option<f64>,
}

/// Serialize an ended call's quality to a single JSON line.
/// `patched_talkgroups` are the members of the call's patch, empty when
/// its talkgroup is not a patched supergroup.
pub fn call_quality_line(
    ended: &EndedCallQuality,
    patched_talkgroups: &[TalkgroupId],
    modulation: Modulation,
) -> String {
    let line = CallQualityJson {
        event_type: "call_quality",
        call_id: ended.id.value(),
        frequency: ended.frequency.mhz(),
        talkgroup: ended.talkgroup.value(),
        patched_talkgroups: talkgroup_values(patched_talkgroups),
        source: ended.source.map(SourceId::value),
        encrypted: ended.quality.is_encrypted(),
        grant_options: ended.service_options.map(ServiceOptionsJson::from),
        figures: QualityFiguresJson::new(&ended.quality, modulation),
        mos_estimate: rounded(mos_estimate(&ended.quality), 1),
    };
    // Numbers, options and static strings: serialization cannot fail.
    serde_json::to_string(&line).unwrap_or_default()
}

/// A `channel_quality` line: one channel's quality over the whole run.
#[derive(Debug, Serialize)]
pub struct ChannelQualityJson {
    /// Event type discriminator (always "channel_quality").
    #[serde(rename = "type")]
    pub event_type: &'static str,
    /// Channel frequency in MHz.
    pub frequency: f64,
    /// "voice" or "control".
    pub role: &'static str,
    /// Calls that ended on the channel.
    pub calls: u64,
    /// Counters and figures over those calls (symbol figures only for a
    /// control channel).
    #[serde(flatten)]
    pub figures: QualityFiguresJson,
    /// Mean power while the voice channel was idle, from 100 ms after a
    /// terminator to the next transmission, in dBFS; null for a control
    /// channel or a channel never idle. High idle power means another
    /// carrier on the frequency.
    pub idle_power_dbfs: Option<f64>,
    /// A control channel's carrier offset from its nominal frequency, in
    /// hertz, as its AFC last measured it (#162). Absent for voice
    /// channels, C4FM, and before the AFC knew it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub carrier_offset_hz: Option<f64>,
    /// The receiver's LO error that offset implies, in parts per million.
    /// Present with `carrier_offset_hz`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lo_ppm: Option<f64>,
}

/// Serialize a channel's quality summary to a single JSON line.
pub fn channel_quality_line(channel: &ChannelQuality, modulation: Modulation) -> String {
    let line = ChannelQualityJson {
        event_type: "channel_quality",
        frequency: channel.frequency.mhz(),
        role: channel.role.name(),
        calls: channel.calls,
        figures: QualityFiguresJson::new(&channel.quality, modulation),
        idle_power_dbfs: rounded(channel.idle_power.dbfs(), 1),
        carrier_offset_hz: rounded(channel.carrier_offset_hz, 1),
        lo_ppm: rounded(
            channel
                .carrier_offset_hz
                .and_then(|offset| LoError::ppm_at(offset, channel.frequency)),
            4,
        ),
    };
    // Numbers, options and static strings: serialization cannot fail.
    serde_json::to_string(&line).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Dropped call JSON (#142)
// ---------------------------------------------------------------------------

/// Why a `voice_dropped` call was not decoded: the `--max-voices` cap.
pub const DROP_REASON_MAX_VOICES: &str = "max_voices";

/// A `voice_dropped` line: a granted call that was not decoded.
#[derive(Debug, Serialize)]
pub struct VoiceDroppedJson {
    /// Event type discriminator (always "voice_dropped").
    #[serde(rename = "type")]
    pub event_type: &'static str,
    /// Receive frequency of the refused voice channel in MHz.
    pub frequency: f64,
    /// Talkgroup of the refused grant.
    pub talkgroup: u16,
    /// Why it was refused (always [`DROP_REASON_MAX_VOICES`]).
    pub reason: &'static str,
    /// Voice channels active when it was refused.
    pub active_channels: usize,
}

/// Serialize a call dropped at the voice channel cap to a JSON line.
pub fn voice_dropped_line(dropped: &DroppedCall) -> String {
    let line = VoiceDroppedJson {
        event_type: "voice_dropped",
        frequency: dropped.frequency.mhz(),
        talkgroup: dropped.talkgroup.value(),
        reason: DROP_REASON_MAX_VOICES,
        active_channels: dropped.active_channels,
    };
    // Plain numbers and static strings: serialization cannot fail.
    serde_json::to_string(&line).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Heartbeat JSON
// ---------------------------------------------------------------------------

/// Periodic heartbeat event emitted to stdout for health monitoring.
#[derive(Debug, Serialize)]
pub struct HeartbeatJson {
    /// Event type discriminator (always "heartbeat").
    #[serde(rename = "type")]
    pub event_type: &'static str,
    /// UTC timestamp in ISO 8601 format.
    pub timestamp: String,
    /// Decoder uptime in seconds.
    pub uptime_seconds: u64,
    /// Total TSBKs decoded since startup.
    pub tsbk_count: u64,
    /// TSBK decode rate (per second) over the last heartbeat interval.
    pub tsbk_rate: f64,
    /// Number of active voice channel pipelines (trunk mode only).
    pub active_voice_channels: u32,
    /// Whether the CC pipeline currently has frame sync.
    pub cc_sync: bool,
    /// The control channel's carrier offset from its nominal frequency,
    /// in hertz (#162); null until known.
    pub cc_offset_hz: Option<f64>,
    /// The receiver's LO error in parts per million, from that offset;
    /// null until known.
    pub lo_ppm: Option<f64>,
}

/// Serialize a heartbeat event to a single JSON line.
pub fn heartbeat_line(heartbeat: &HeartbeatJson) -> String {
    serde_json::to_string(heartbeat).expect("HeartbeatJson serialization should not fail")
}

// ---------------------------------------------------------------------------
// Control channel scan (`p25 find`, #134)
// ---------------------------------------------------------------------------

/// A `control_channel` line of `p25 find`: one control channel found.
#[derive(Debug, Serialize)]
pub struct ControlChannelJson<'a> {
    /// Event type discriminator (always "control_channel").
    #[serde(rename = "type")]
    pub event_type: &'static str,
    /// Frequency in MHz.
    pub frequency: f64,
    /// Network access code (hex string).
    pub nac: String,
    /// WACN from NET_STS_BCST (hex string), or null if none was decoded.
    pub wacn: Option<String>,
    /// System ID (hex string).
    pub system_id: String,
    /// RFSS identifier.
    pub rfss_id: u8,
    /// Site identifier.
    pub site_id: u8,
    /// The receiver that decoded it best, `cqpsk` or `c4fm`: the
    /// `--modulation` to decode it with. Not the transmitter's
    /// modulation: the CQPSK receiver decodes C4FM transmitters too, and
    /// is named when both decode it equally well.
    pub receiver: Modulation,
    /// CRC-valid TSBKs that receiver decoded while listening.
    pub tsbks: u32,
    /// Other control channels the site announces, in MHz: announced, not
    /// found.
    pub announced: Vec<f64>,
    /// Suggested `p25 trunk` command line for the site.
    pub trunk_command: &'a str,
}

/// Serialize a control channel `p25 find` found to a single JSON line,
/// with the `trunk_command` suggested for its site.
pub fn control_channel_line(found: &FoundControlChannel, trunk_command: &str) -> String {
    let identity = &found.identity;
    let line = ControlChannelJson {
        event_type: "control_channel",
        frequency: found.frequency.mhz(),
        nac: identity.nac.to_string(),
        wacn: identity.wacn.map(|wacn| wacn.to_string()),
        system_id: identity.site.system_id.to_string(),
        rfss_id: identity.site.rfss_id.value(),
        site_id: identity.site.site_id.value(),
        receiver: found.receiver,
        tsbks: found.tsbks,
        announced: found
            .announced
            .iter()
            .map(|frequency| frequency.mhz())
            .collect(),
        trunk_command,
    };
    serde_json::to_string(&line).expect("ControlChannelJson serialization should not fail")
}

/// The `find_summary` line `p25 find` ends with: what the scan covered,
/// so "none found" is told apart from a scan that never ran.
#[derive(Debug, Serialize)]
pub struct FindSummaryJson {
    /// Event type discriminator (always "find_summary").
    #[serde(rename = "type")]
    pub event_type: &'static str,
    /// Seconds of signal scanned.
    pub scanned_seconds: f64,
    /// Candidates the energy screen found.
    pub candidates: usize,
    /// Candidates listened to in full and judged.
    pub checked: usize,
    /// Candidates not listened to in full before the scan ended.
    pub unchecked: usize,
    /// Control channels found.
    pub found: usize,
}

/// Serialize the summary of a `p25 find` scan to a single JSON line.
pub fn find_summary_line(report: &FindReport) -> String {
    let line = FindSummaryJson {
        event_type: "find_summary",
        scanned_seconds: round_to(report.scanned_seconds, 2),
        candidates: report.candidates,
        checked: report.checked,
        unchecked: report.unchecked,
        found: report.control_channels.len(),
    };
    serde_json::to_string(&line).expect("FindSummaryJson serialization should not fail")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::crc;
    use crate::p25::tsbk;

    fn make_tsbk_with_crc(data: &[u8; 10]) -> [u8; 12] {
        let crc = crc::crc16(data);
        let mut tsbk_bytes = [0u8; 12];
        tsbk_bytes[..10].copy_from_slice(data);
        tsbk_bytes[10] = (crc >> 8) as u8;
        tsbk_bytes[11] = crc as u8;
        tsbk_bytes
    }

    #[test]
    fn json_group_voice_grant_without_ident_table() {
        let data: [u8; 10] = [0x80, 0x00, 0x00, 0x61, 0x23, 0x00, 0x42, 0x01, 0x02, 0x03];
        let tsbk_bytes = make_tsbk_with_crc(&data);
        let parsed = tsbk::parse(&tsbk_bytes).unwrap();
        let nac = Nac::new(0x293);
        let table = IdentTable::new();

        let json = to_json_line(nac, &parsed, &table);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["nac"], "0x293");
        assert_eq!(v["opcode"], "0x00");
        assert_eq!(v["name"], "GRP_V_CH_GRANT");
        assert_eq!(v["channel"], 0x6123);
        assert!(v["frequency"].is_null());
        assert_eq!(v["talkgroup"], 66);
        assert_eq!(v["source"], 0x010203);
    }

    #[test]
    fn json_group_voice_grant_with_resolved_frequency() {
        let data: [u8; 10] = [0x80, 0x00, 0x00, 0x60, 0x09, 0x00, 0x42, 0x01, 0x02, 0x03];
        let tsbk_bytes = make_tsbk_with_crc(&data);
        let parsed = tsbk::parse(&tsbk_bytes).unwrap();
        let nac = Nac::new(0x293);

        let mut table = IdentTable::new();
        let ident_tsbk = tsbk::Tsbk {
            header: tsbk::TsbkHeader {
                last_block: true,
                protected: false,
                opcode: tsbk::TsbkOpcode::IdentifierUpdate,
                manufacturer_id: 0,
            },
            payload: TsbkPayload::IdentifierUpdate {
                identifier: 6,
                bandwidth: Some(12_500),
                transmit_offset: Some(-45_000_000),
                channel_spacing: 6_250,
                base_frequency: 851_006_250,
                channel_type: None,
            },
        };
        table.update(&ident_tsbk);

        let json = to_json_line(nac, &parsed, &table);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["channel"], 0x6009);
        let freq = v["frequency"].as_f64().unwrap();
        assert!((freq - 851.0625).abs() < 0.0001);
    }

    #[test]
    fn json_identifier_update() {
        let data: [u8; 10] = [0xBD, 0x00, 0x63, 0x22, 0xD0, 0x32, 0x0A, 0x25, 0x10, 0xA2];
        let tsbk_bytes = make_tsbk_with_crc(&data);
        let parsed = tsbk::parse(&tsbk_bytes).unwrap();
        let nac = Nac::new(0x293);
        let table = IdentTable::new();

        let json = to_json_line(nac, &parsed, &table);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["name"], "IDEN_UP");
        assert_eq!(v["identifier"], 6);
        assert_eq!(v["bandwidth"], 12_500);
        assert_eq!(v["transmit_offset"], -45_000_000);
        assert!(v.get("channel_type").is_none(), "IDEN_UP has none: {v}");
        assert_eq!(v["channel_spacing"], 6_250);
        assert_eq!(v["base_frequency"], 851_006_250u64);
    }

    #[test]
    fn json_network_status_broadcast() {
        let data: [u8; 10] = [0xBB, 0x00, 0xCA, 0xFC, 0x2B, 0xCF, 0x5B, 0xDC, 0xE7, 0x51];
        let tsbk_bytes = make_tsbk_with_crc(&data);
        let parsed = tsbk::parse(&tsbk_bytes).unwrap();
        let nac = Nac::new(0x293);
        let table = IdentTable::new();

        let json = to_json_line(nac, &parsed, &table);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["name"], "NET_STS_BCST");
        assert_eq!(v["lra"], 0xCA);
        assert_eq!(v["wacn"], "0xFC2BC");
        assert_eq!(v["system_id"], "0xF5B");
        assert_eq!(v["channel"], 0xDCE7);
        assert_eq!(v["service_class"], "0x51");
    }

    #[test]
    fn json_rfss_status_broadcast() {
        let data: [u8; 10] = [0xBA, 0x00, 0xCC, 0x10, 0xAA, 0xE7, 0x18, 0xD5, 0x73, 0x51];
        let tsbk_bytes = make_tsbk_with_crc(&data);
        let parsed = tsbk::parse(&tsbk_bytes).unwrap();
        let nac = Nac::new(0x293);
        let table = IdentTable::new();

        let json = to_json_line(nac, &parsed, &table);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["name"], "RFSS_STS_BCST");
        assert_eq!(v["lra"], 0xCC);
        assert_eq!(v["roamer_reaccess_control"], false);
        assert_eq!(v["network_active"], true);
        assert_eq!(v["system_id"], "0x0AA");
        assert_eq!(v["rfss_id"], 0xE7);
        assert_eq!(v["site_id"], 0x18);
        assert_eq!(v["service_class"], "0x51");
    }

    #[test]
    fn json_adjacent_status_broadcast_flags() {
        // SRRCS shape with C and F set and V clear: a failed conventional
        // site no longer looks healthy.
        let data = [0xBC, 0x00, 0x01, 0xC5, 0xF2, 0x01, 0x03, 0x01, 0xC3, 0x70];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "ADJ_STS_BCST");
        assert_eq!(v["lra"], 1);
        assert_eq!(v["conventional"], true);
        assert_eq!(v["failure"], true);
        assert_eq!(v["valid"], false);
        assert_eq!(v["network_active"], false);
        assert_eq!(v["system_id"], "0x5F2");
        assert_eq!(v["service_class"], "0x70");
    }

    #[test]
    fn json_unknown_opcode() {
        let data: [u8; 10] = [0x8F, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let tsbk_bytes = make_tsbk_with_crc(&data);
        let parsed = tsbk::parse(&tsbk_bytes).unwrap();
        let nac = Nac::new(0x293);
        let table = IdentTable::new();

        let json = to_json_line(nac, &parsed, &table);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["name"], "UNKNOWN");
        assert_eq!(v["opcode"], "0x0F");
        assert_eq!(v["data"], "1122334455667788");
    }

    #[test]
    fn json_withheld_opcode_has_no_payload() {
        // Standard 0x18, 0x1C and 0x2B: UNKNOWN with the header keys only.
        for opcode in [0x98, 0x9C, 0xAB] {
            let data = [opcode, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
            let v = json_value(&data, &IdentTable::new());

            assert_eq!(v["name"], "UNKNOWN", "{v}");
            assert_eq!(v["opcode"], format!("0x{:02X}", opcode & 0x3F));
            let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(
                keys,
                ["last_block", "manufacturer_id", "nac", "name", "opcode"],
                "{v}"
            );
        }
    }

    /// An identifier table with SRRCS identifier 0: base 851.00625 MHz,
    /// 6.25 kHz spacing.
    fn srrcs_ident_table() -> IdentTable {
        let mut table = IdentTable::new();
        table.update(&tsbk::Tsbk {
            header: tsbk::TsbkHeader {
                last_block: true,
                protected: false,
                opcode: tsbk::TsbkOpcode::IdentifierUpdate,
                manufacturer_id: 0,
            },
            payload: TsbkPayload::IdentifierUpdate {
                identifier: 0,
                bandwidth: Some(12_500),
                transmit_offset: Some(-45_000_000),
                channel_spacing: 6_250,
                base_frequency: 851_006_250,
                channel_type: None,
            },
        });
        table
    }

    /// JSON for a CRC-valid TSBK built from bytes 0-9.
    fn json_value(data: &[u8; 10], table: &IdentTable) -> serde_json::Value {
        let parsed = tsbk::parse(&make_tsbk_with_crc(data)).unwrap();
        let json = to_json_line(Nac::new(0x5FC), &parsed, table);
        serde_json::from_str(&json).unwrap()
    }

    #[test]
    fn json_motorola_group_regroup_add() {
        let data = [0x80, 0x90, 0x0E, 0x79, 0x0E, 0x7B, 0x0E, 0x7B, 0x0E, 0x79];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "MOT_GRG_ADD_CMD");
        assert_eq!(v["opcode"], "0x00");
        assert_eq!(v["manufacturer_id"], 0x90);
        assert_eq!(v["supergroup"], 3705);
        assert_eq!(v["talkgroups"], serde_json::json!([3707, 3707, 3705]));
        assert!(v.get("channel").is_none(), "not a grant: {v}");
    }

    #[test]
    fn json_motorola_group_regroup_channel_grant() {
        let data = [0x82, 0x90, 0x00, 0x00, 0xCF, 0x0E, 0x79, 0x23, 0x45, 0x67];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["name"], "MOT_GRG_CN_GRANT");
        assert_eq!(v["opcode"], "0x02");
        assert_eq!(v["service_options"], 0);
        for flag in ["emergency", "encrypted", "duplex", "packet", "priority"] {
            assert!(v.get(flag).is_none(), "vendor octet must stay raw: {v}");
        }
        assert_eq!(v["channel"], 207);
        assert_eq!(v["frequency"], 852.3);
        assert_eq!(v["supergroup"], 3705);
        assert_eq!(v["source"], 0x234567);
    }

    #[test]
    fn json_motorola_group_regroup_channel_grant_update() {
        let data = [0x83, 0x90, 0x01, 0xB1, 0x0E, 0x79, 0x01, 0xB1, 0x0E, 0x79];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["name"], "MOT_GRG_CN_GRANT_UPDT");
        for half in ["a", "b"] {
            assert_eq!(v[format!("channel_{half}")], 433);
            assert_eq!(v[format!("frequency_{half}")], 853.7125);
            assert_eq!(v[format!("supergroup_{half}")], 3705);
        }
    }

    #[test]
    fn json_unparsed_motorola_message_is_unknown() {
        // 0x09/$90 is not a telephone interconnect grant update.
        let data = [0x89, 0x90, 0xC0, 0x80, 0xC0, 0x00, 0x00, 0x00, 0x08, 0x00];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "UNKNOWN");
        assert_eq!(v["opcode"], "0x09");
        assert_eq!(v["data"], "C080C00000000800");
    }

    #[test]
    fn json_srrcs_network_status_broadcast() {
        let data = [0xBB, 0x00, 0x00, 0xBE, 0xE0, 0x05, 0xF2, 0x00, 0xD7, 0x70];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["name"], "NET_STS_BCST");
        assert_eq!(v["opcode"], "0x3B");
        assert_eq!(v["wacn"], "0xBEE00");
        assert_eq!(v["system_id"], "0x5F2");
        assert_eq!(v["frequency"], 852.35);
        assert_eq!(v["service_class"], "0x70");
    }

    #[test]
    fn json_secondary_control_channel_broadcast() {
        let data = [0xB9, 0x00, 0x01, 0x0C, 0x01, 0xCB, 0x04, 0x01, 0x5D, 0x04];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["name"], "SCCB");
        assert_eq!(v["opcode"], "0x39");
        assert_eq!(v["rfss_id"], 1);
        assert_eq!(v["site_id"], 12);
        assert_eq!(v["channel_1"], 0x01CB);
        assert_eq!(v["frequency_1"], 853.875);
        assert_eq!(v["service_class_1"], "0x04");
        assert_eq!(v["channel_2"], 0x015D);
        assert_eq!(v["frequency_2"], 853.1875);
        assert_eq!(v["service_class_2"], "0x04");
        assert!(v.get("wacn").is_none(), "SCCB carries no WACN: {v}");
    }

    #[test]
    fn json_secondary_control_channel_without_ident_table() {
        let data = [0xB9, 0x00, 0x01, 0x0C, 0x01, 0xCB, 0x04, 0x01, 0x5D, 0x04];
        let v = json_value(&data, &IdentTable::new());

        assert!(v["frequency_1"].is_null());
        assert!(v["frequency_2"].is_null());
    }

    #[test]
    fn json_synchronization_broadcast() {
        let data = [0xB0, 0x00, 0x00, 0x04, 0x2A, 0x34, 0x51, 0x22, 0x3B, 0xF8];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "SYNC_BCST");
        // No zone: the system time base is not necessarily UTC.
        assert_eq!(v["system_time"], "2026-02-17T04:17:53.700");
        assert_eq!(v["microslot"], 7160);
        assert_eq!(v["flags"], "0x00042A");
        assert_eq!(v["system_time_unreliable"], true, "IST is set");
        assert_eq!(v["tdma_unsynced"], false);
        assert_eq!(v["microslot_unlocked"], false);
        assert_eq!(v["minute_correction_us"], 0);
        assert!(v["local_time_offset_minutes"].is_null(), "VL is clear");
    }

    #[test]
    fn json_synchronization_broadcast_with_local_offset_and_correction() {
        // US, MMU and MC = 3 (7.5 ms); VL with LTO subtract 16 steps
        // (-8 h); IST clear.
        let data = [0xB0, 0x00, 0x00, 0x0B, 0xF0, 0x34, 0x51, 0x22, 0x3B, 0xF8];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["system_time_unreliable"], false);
        assert_eq!(v["tdma_unsynced"], true);
        assert_eq!(v["microslot_unlocked"], true);
        assert_eq!(v["minute_correction_us"], 7_500);
        assert_eq!(v["local_time_offset_minutes"], -480);
    }

    #[test]
    fn json_time_date_announcement() {
        let data = [0xB5, 0x00, 0xE9, 0xE0, 0x28, 0x80, 0x68, 0x22, 0x3A, 0x80];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "TIME_DATE_ANN");
        assert_eq!(v["opcode"], "0x35");
        assert_eq!(v["utc_date"], "2026-02-17");
        assert_eq!(v["utc_time"], "04:17:53");
        assert_eq!(v["local_time_offset_minutes"], -480);
    }

    #[test]
    fn json_time_date_announcement_without_valid_fields_is_null() {
        let data = [0xB5, 0x00, 0x09, 0xE0, 0x28, 0x80, 0x68, 0x22, 0x3A, 0x80];
        let v = json_value(&data, &IdentTable::new());

        assert!(v["utc_date"].is_null());
        assert!(v["utc_time"].is_null());
        assert!(v["local_time_offset_minutes"].is_null());
    }

    #[test]
    fn json_protected_tsbk_is_raw() {
        // P = 1 over GRP_V_CH_GRANT's opcode bits: nothing is decoded.
        let data = [0xC0, 0x00, 0x04, 0x01, 0x59, 0x0D, 0xF9, 0x12, 0x34, 0x56];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["name"], "PROTECTED");
        assert_eq!(v["opcode"], "0x00");
        assert_eq!(v["data"], "0401590DF9123456");
        for field in ["channel", "frequency", "talkgroup", "source", "emergency"] {
            assert!(v.get(field).is_none(), "{field} must not be decoded: {v}");
        }
    }

    #[test]
    fn json_clear_tsbk_is_decoded() {
        let data = [0x80, 0x00, 0x04, 0x01, 0x59, 0x0D, 0xF9, 0x12, 0x34, 0x56];
        let v = json_value(&data, &srrcs_ident_table());
        assert_eq!(v["name"], "GRP_V_CH_GRANT");
        assert!(v.get("data").is_none(), "{v}");
    }

    #[test]
    fn json_synchronization_broadcast_invalid_time_is_null() {
        let data = [0xB0, 0x00, 0x00, 0x00, 0x00, 0x34, 0x00, 0x00, 0x00, 0x00];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "SYNC_BCST");
        assert!(v["system_time"].is_null());
    }

    #[test]
    fn json_sndcp_data_channel_grant() {
        let data = [0x94, 0x00, 0x00, 0x00, 0x07, 0xFF, 0xFF, 0x34, 0x56, 0x78];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["name"], "SN-DATA_CHN_GNT");
        assert_eq!(v["transmit_channel"], 7);
        assert_eq!(v["transmit_frequency"], 851.05);
        assert_eq!(v["receive_channel"], 0xFFFF);
        // Channel (R) = $FFFF: the implicit uplink, 45 MHz below.
        assert_eq!(v["receive_frequency"], 806.05);
        assert_eq!(v["target"], 0x345678);
        assert_eq!(v["service_options"], 0);
        assert_eq!(v["encrypted"], false);
        assert_eq!(v["nsapi"], 0);
        assert!(v.get("priority").is_none(), "data options carry an NSAPI");
    }

    #[test]
    fn json_sndcp_data_channel_announcement() {
        let data = [0x96, 0x00, 0x00, 0xC0, 0x00, 0x07, 0xFF, 0xFF, 0x00, 0x01];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["name"], "SN-DATA_CHN_ANN_EXP");
        assert_eq!(v["autonomous_access"], true);
        assert_eq!(v["requested_access"], true);
        assert_eq!(v["transmit_frequency"], 851.05);
        assert_eq!(v["receive_frequency"], 806.05);
        assert_eq!(v["data_access_control"], 1);
        assert_eq!(v["service_options"], 0);
        assert_eq!(v["encrypted"], false);
        assert_eq!(v["nsapi"], 0);
        assert!(v.get("priority").is_none(), "data options carry an NSAPI");
    }

    #[test]
    fn json_sndcp_announcement_names_the_data_service_options() {
        // Octet 2 = $55: protected, packet mode, NSAPI 5 (Figure 5.2.7-1).
        let data = [0x96, 0x00, 0x55, 0xC0, 0x00, 0x07, 0xFF, 0xFF, 0x00, 0x01];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["service_options"], 0x55);
        assert_eq!(v["emergency"], false);
        assert_eq!(v["encrypted"], true);
        assert_eq!(v["duplex"], false);
        assert_eq!(v["packet"], true);
        assert_eq!(v["nsapi"], 5);
    }

    #[test]
    fn json_sndcp_announcement_without_autonomous_access_has_no_frequencies() {
        // AA = 0, RA = 1, Channel (T) 7 resolves: the channel fields are
        // not valid without AA (AABC-E §5.2.7), so no frequency is given.
        let data = [0x96, 0x00, 0x00, 0x40, 0x00, 0x07, 0xFF, 0xFF, 0x00, 0x01];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["autonomous_access"], false);
        assert_eq!(v["transmit_channel"], 7);
        assert!(v["transmit_frequency"].is_null());
        assert!(v["receive_frequency"].is_null());
    }

    #[test]
    fn json_explicit_pair_with_unresolvable_channel_t_has_no_uplink() {
        let data = [0x96, 0x00, 0x00, 0xC0, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x01];
        let v = json_value(&data, &srrcs_ident_table());

        assert!(v["transmit_frequency"].is_null());
        assert!(v["receive_frequency"].is_null());
    }

    #[test]
    fn json_grant_update_explicit_follows_channel_t() {
        // Emergency, priority 4; Channel (T) 7, Channel (R) 0x0008
        // (explicit), talkgroup 300.
        let data = [0x83, 0x00, 0x84, 0x00, 0x00, 0x07, 0x00, 0x08, 0x01, 0x2C];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["name"], "GRP_V_CH_GRANT_UPDT_EXP");
        assert_eq!(v["service_options"], 0x84);
        assert_eq!(v["emergency"], true);
        assert_eq!(v["priority"], 4);
        assert_eq!(v["transmit_channel"], 7);
        assert_eq!(v["transmit_frequency"], 851.05);
        assert_eq!(v["receive_channel"], 8);
        // Explicit Channel (R) resolves on its own identifier.
        assert_eq!(v["receive_frequency"], 851.05625);
        assert_eq!(v["talkgroup"], 300);
    }

    #[test]
    fn json_group_voice_grant_service_options() {
        // Emergency + encrypted + priority 5.
        let data = [0x80, 0x00, 0xC5, 0x00, 0x07, 0x00, 0x42, 0x01, 0x02, 0x03];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["service_options"], 0xC5);
        assert_eq!(v["emergency"], true);
        assert_eq!(v["encrypted"], true);
        assert_eq!(v["duplex"], false);
        assert_eq!(v["packet"], false);
        assert_eq!(v["priority"], 5);
        assert!(v.get("slot").is_none(), "FDMA channel: {v}");
    }

    /// The SRRCS table plus identifier 2 as 2-slot TDMA: base
    /// 851.00625 MHz, 12.5 kHz spacing.
    fn tdma_ident_table() -> IdentTable {
        let mut table = srrcs_ident_table();
        table.update(&tsbk::Tsbk {
            header: tsbk::TsbkHeader {
                last_block: true,
                protected: false,
                opcode: tsbk::TsbkOpcode::IdentifierUpdateTdma,
                manufacturer_id: 0,
            },
            payload: TsbkPayload::IdentifierUpdate {
                identifier: 2,
                bandwidth: Some(12_500),
                transmit_offset: Some(-45_000_000),
                channel_spacing: 12_500,
                base_frequency: 851_006_250,
                channel_type: Some(ChannelType::new(0b0011)),
            },
        });
        table
    }

    #[test]
    fn json_tdma_grant_has_carrier_frequency_and_slot() {
        // Channel 0x200B: carrier 5, slot 1.
        let data = [0x80, 0x00, 0x04, 0x20, 0x0B, 0x00, 0x42, 0x01, 0x02, 0x03];
        let v = json_value(&data, &tdma_ident_table());

        assert_eq!(v["frequency"], 851.06875);
        assert_eq!(v["slot"], 1);
    }

    #[test]
    fn json_identifier_update_tdma_has_channel_type() {
        // Identifier 2, Channel Type %0100 (4-slot, 25 kHz), offset
        // -45 MHz, 12.5 kHz spacing, base 851.0125 MHz.
        let word: u64 = (2 << 60) | (0b0100 << 56) | (3_600 << 42) | (100 << 32) | 170_202_500;
        let bytes = word.to_be_bytes();
        let mut data = [0xB3, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
        data[2..].copy_from_slice(&bytes);
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "IDEN_UP_TDMA");
        assert_eq!(v["bandwidth"], 25_000);
        assert_eq!(v["transmit_offset"], -45_000_000);
        assert_eq!(v["channel_type"], 4);
        assert_eq!(v["slots_per_carrier"], 4);
    }

    #[test]
    fn json_identifier_update_vu_reserved_bandwidth_is_null() {
        // BW VU %0000 is reserved; offset $2000 means none.
        let word: u64 = (1 << 60) | (0x2000 << 42) | (100 << 32) | 31_000_000;
        let bytes = word.to_be_bytes();
        let mut data = [0xB4, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
        data[2..].copy_from_slice(&bytes);
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "IDEN_UP_VU");
        assert!(v["bandwidth"].is_null());
        assert!(v["transmit_offset"].is_null());
        assert!(v.get("channel_type").is_none(), "IDEN_UP_VU has none: {v}");
    }

    #[test]
    fn json_acknowledge_response_fne_unit() {
        let data = [0xA0, 0x00, 0xA3, 0x00, 0xFF, 0xFF, 0xFD, 0x34, 0x56, 0x78];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "ACK_RSP_FNE");
        assert_eq!(v["additional_info_valid"], true);
        assert_eq!(v["service_type"], 0x23);
        assert_eq!(v["emergency_alarm"], false);
        assert_eq!(v["source"], 0xFFFFFD);
        assert!(v["wacn"].is_null());
        assert!(v["system_id"].is_null());
        assert_eq!(v["target"], 0x345678);
    }

    #[test]
    fn json_acknowledge_response_fne_emergency_alarm() {
        let data = [0xA0, 0x00, 0xA7, 0x00, 0x34, 0x56, 0x78, 0x34, 0x56, 0x78];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["service_type"], 0x27);
        assert_eq!(v["emergency_alarm"], true);
    }

    #[test]
    fn json_acknowledge_response_fne_system() {
        let data = [0xA0, 0x00, 0xE9, 0xBE, 0xE0, 0x05, 0xF2, 0x45, 0x67, 0x89];
        let v = json_value(&data, &IdentTable::new());

        assert!(v["source"].is_null());
        assert_eq!(v["wacn"], "0xBEE00");
        assert_eq!(v["system_id"], "0x5F2");
    }

    #[test]
    fn json_acknowledge_response_fne_without_additional_info() {
        let data = [0xA0, 0x00, 0x23, 0x00, 0xFF, 0xFF, 0xFD, 0x34, 0x56, 0x78];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["additional_info_valid"], false);
        assert!(v["source"].is_null());
        assert!(v["wacn"].is_null());
        assert!(v["system_id"].is_null());
        assert_eq!(v["target"], 0x345678);
    }

    /// Every DENY_RSP line has the same keys, null when unused.
    fn assert_deny_keys(v: &serde_json::Value) {
        let keys = [
            "additional_info_valid",
            "service_type",
            "reason",
            "call_options",
            "talkgroup",
            "call_target",
            "additional",
            "target",
        ];
        for key in keys {
            assert!(v.get(key).is_some(), "{key} missing: {v}");
        }
        assert_eq!(v.as_object().unwrap().len(), 5 + keys.len(), "{v}");
    }

    #[test]
    fn json_deny_response_group() {
        let data = [0xA7, 0x00, 0x80, 0x77, 0x00, 0x0E, 0xBD, 0x56, 0x78, 0x9A];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "DENY_RSP");
        assert_eq!(v["opcode"], "0x27");
        assert_deny_keys(&v);
        assert_eq!(v["additional_info_valid"], true);
        assert_eq!(v["service_type"], 0);
        assert_eq!(v["reason"], 0x77);
        assert_eq!(v["call_options"], 0);
        assert_eq!(v["talkgroup"], 3773);
        assert!(v["call_target"].is_null());
        assert!(v["additional"].is_null());
        assert_eq!(v["target"], 0x56789A);
    }

    #[test]
    fn json_deny_response_unit_invalid_and_raw() {
        let unit = json_value(
            &[0xA7, 0x00, 0x84, 0x66, 0x12, 0x34, 0x56, 0x56, 0x78, 0x9A],
            &IdentTable::new(),
        );
        assert_deny_keys(&unit);
        assert_eq!(unit["call_target"], 0x123456);
        assert!(unit["talkgroup"].is_null());

        let invalid = json_value(
            &[0xA7, 0x00, 0x04, 0x66, 0x12, 0x34, 0x56, 0x56, 0x78, 0x9A],
            &IdentTable::new(),
        );
        assert_eq!(invalid["additional_info_valid"], false);
        for key in ["call_options", "talkgroup", "call_target", "additional"] {
            assert!(invalid[key].is_null(), "{key}: {invalid}");
        }

        let raw = json_value(
            &[0xA7, 0x00, 0x88, 0x66, 0x00, 0x00, 0x0C, 0x56, 0x78, 0x9A],
            &IdentTable::new(),
        );
        assert_eq!(raw["additional"], "00000C");
        assert!(raw["call_target"].is_null());
    }

    #[test]
    fn json_telephone_interconnect_grant_update() {
        let data = [0x89, 0x00, 0x80, 0x00, 0x07, 0x02, 0x58, 0x34, 0x56, 0x78];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["name"], "TELE_INT_CH_GRANT_UPDT");
        assert_eq!(v["frequency"], 851.05);
        assert!(v.get("slot").is_none(), "an FDMA channel has no slot: {v}");
        assert_eq!(v["call_timer_ms"], 60_000);
        assert_eq!(v["unit"], 0x345678);
        assert!(v.get("target").is_none(), "{v}");
    }

    #[test]
    fn json_telephone_grant_without_call_timer_is_null() {
        let data = [0x89, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x34, 0x56, 0x78];
        let v = json_value(&data, &srrcs_ident_table());

        assert!(v["call_timer_ms"].is_null(), "{v}");
    }

    #[test]
    fn json_unit_to_unit_grants() {
        // Channel 0x01CB is 853.875 MHz on SRRCS; synthetic units.
        for opcode in [0x84, 0x86] {
            let data = [opcode, 0x00, 0x01, 0xCB, 0x00, 0x07, 0xD1, 0x00, 0x07, 0xD2];
            let v = json_value(&data, &srrcs_ident_table());

            assert_eq!(v["channel"], 0x01CB);
            assert_eq!(v["frequency"], 853.875);
            assert!(v.get("slot").is_none(), "{v}");
            assert_eq!(v["target"], 2001);
            assert_eq!(v["source"], 2002);
            assert!(v.get("talkgroup").is_none(), "{v}");
        }
        let grant = json_value(
            &[0x84, 0x00, 0x01, 0xCB, 0x00, 0x07, 0xD1, 0x00, 0x07, 0xD2],
            &IdentTable::new(),
        );
        assert_eq!(grant["name"], "UU_V_CH_GRANT");
        assert!(grant["frequency"].is_null());
    }

    #[test]
    fn json_telephone_interconnect_channel_grant() {
        let data = [0x88, 0x00, 0x04, 0x01, 0xCB, 0x02, 0x58, 0x00, 0x07, 0xD3];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["name"], "TELE_INT_CH_GRANT");
        assert_eq!(v["priority"], 4);
        assert_eq!(v["frequency"], 853.875);
        assert_eq!(v["call_timer_ms"], 60_000);
        assert_eq!(v["unit"], 2003);
    }

    #[test]
    fn json_call_alert_and_group_affiliation_query() {
        for (opcode, name) in [(0x9F, "CALL_ALRT"), (0xAA, "GRP_AFF_Q")] {
            let data = [opcode, 0x00, 0x00, 0x00, 0x00, 0x07, 0xD7, 0x00, 0x07, 0xD8];
            let v = json_value(&data, &IdentTable::new());

            assert_eq!(v["name"], name);
            assert_eq!(v["target"], 2007);
            assert_eq!(v["source"], 2008);
            assert_eq!(v.as_object().unwrap().len(), 7, "{v}");
        }
    }

    #[test]
    fn json_sndcp_data_page_request() {
        let data = [0x95, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x07, 0xD4];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "SN-DATA_PAGE_REQ");
        assert_eq!(v["nsapi"], 1);
        assert_eq!(v["service_options"], 1);
        assert_eq!(v["data_access_control"], 1);
        assert_eq!(v["target"], 2004);
    }

    #[test]
    fn json_radio_unit_monitor_command() {
        let data = [0x9D, 0x00, 0x0A, 0x83, 0x00, 0x07, 0xD5, 0x00, 0x07, 0xD6];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "RAD_MON_CMD");
        assert_eq!(v["transmit_time_s"], 10);
        assert_eq!(v["silent"], true);
        assert_eq!(v["transmit_multiplier"], 3);
        assert_eq!(v["source"], 2005);
        assert_eq!(v["target"], 2006);
    }

    #[test]
    fn json_queued_response() {
        let telephone = json_value(
            &[0xA1, 0x00, 0x88, 0x2F, 0x00, 0x00, 0x0C, 0x00, 0x07, 0xD9],
            &IdentTable::new(),
        );
        assert_eq!(telephone["name"], "QUE_RSP");
        assert_eq!(telephone["additional_info_valid"], true);
        assert_eq!(telephone["service_type"], 8);
        assert_eq!(telephone["reason"], 0x2F);
        assert_eq!(telephone["queue_time_s"], 60);
        for key in ["call_options", "talkgroup", "call_target", "additional"] {
            assert!(telephone[key].is_null(), "{key}: {telephone}");
        }

        let group = json_value(
            &[0xA1, 0x00, 0x80, 0x2F, 0x04, 0x0E, 0xBD, 0x00, 0x07, 0xD9],
            &IdentTable::new(),
        );
        assert_eq!(group["call_options"], 4);
        assert_eq!(group["talkgroup"], 3773);
        assert!(group["queue_time_s"].is_null());
        assert_eq!(group["target"], 2009);

        let raw = json_value(
            &[0xA1, 0x00, 0x92, 0x2F, 0x00, 0x00, 0x0C, 0x00, 0x07, 0xD9],
            &IdentTable::new(),
        );
        assert_eq!(raw["additional"], "00000C");
        assert!(raw["queue_time_s"].is_null());
        assert!(raw["call_target"].is_null());
    }

    #[test]
    fn json_extended_function_command() {
        let inhibit = json_value(
            &[0xA4, 0x00, 0x00, 0x7F, 0x00, 0x07, 0xDB, 0x00, 0x07, 0xDC],
            &IdentTable::new(),
        );
        assert_eq!(inhibit["name"], "EXT_FNCT_CMD");
        assert_eq!(inhibit["class"], 0);
        assert_eq!(inhibit["operand"], 0x7F);
        assert_eq!(inhibit["function"], "RADIO_INHIBIT");
        assert_eq!(inhibit["arguments"], 2011);
        assert_eq!(inhibit["target"], 2012);

        let reserved = json_value(
            &[0xA4, 0x00, 0x01, 0x00, 0x00, 0x07, 0xDB, 0x00, 0x07, 0xDC],
            &IdentTable::new(),
        );
        assert!(reserved["function"].is_null());
    }

    #[test]
    fn json_secondary_control_channel_broadcast_explicit() {
        let data = [0xA9, 0x00, 0x01, 0x0C, 0x01, 0xCB, 0x00, 0xFF, 0xFF, 0x04];
        let v = json_value(&data, &srrcs_ident_table());

        assert_eq!(v["name"], "SCCB_EXP");
        assert_eq!(v["rfss_id"], 1);
        assert_eq!(v["site_id"], 12);
        assert_eq!(v["transmit_channel"], 0x01CB);
        assert_eq!(v["transmit_frequency"], 853.875);
        assert_eq!(v["receive_channel"], 0xFFFF);
        assert_eq!(v["receive_frequency"], 808.875);
        assert_eq!(v["service_class"], "0x04");
    }

    #[test]
    fn json_system_service_broadcast() {
        let data = [0xB8, 0x00, 0x02, 0x3F, 0x05, 0x40, 0x3F, 0xFF, 0xFF, 0x03];
        let v = json_value(&data, &IdentTable::new());

        assert_eq!(v["name"], "SYS_SRV_BCST");
        assert_eq!(v["wuid_validity"], 2);
        assert_eq!(v["wuid_validity_minutes"], 300);
        assert_eq!(v["services_available"], "0x3F0540");
        assert_eq!(v["services_supported"], "0x3FFFFF");
        assert_eq!(v["request_priority_level"], 3);

        let infinite = json_value(
            &[0xB8, 0x00, 0xFF, 0x3F, 0x05, 0x40, 0x3F, 0xFF, 0xFF, 0x03],
            &IdentTable::new(),
        );
        assert!(infinite["wuid_validity_minutes"].is_null());
    }

    #[test]
    fn json_is_single_line() {
        let data: [u8; 10] = [0x80, 0x00, 0x00, 0x61, 0x23, 0x00, 0x42, 0x01, 0x02, 0x03];
        let tsbk_bytes = make_tsbk_with_crc(&data);
        let parsed = tsbk::parse(&tsbk_bytes).unwrap();
        let nac = Nac::new(0x293);
        let table = IdentTable::new();

        let json = to_json_line(nac, &parsed, &table);
        assert!(!json.contains('\n'));
    }

    #[test]
    fn json_is_valid_json() {
        let data: [u8; 10] = [0x80, 0x00, 0x00, 0x61, 0x23, 0x00, 0x42, 0x01, 0x02, 0x03];
        let tsbk_bytes = make_tsbk_with_crc(&data);
        let parsed = tsbk::parse(&tsbk_bytes).unwrap();
        let nac = Nac::new(0x293);
        let table = IdentTable::new();

        let json = to_json_line(nac, &parsed, &table);
        let result: Result<serde_json::Value, _> = serde_json::from_str(&json);
        assert!(result.is_ok());
    }

    // -----------------------------------------------------------------------
    // Voice event JSON tests
    // -----------------------------------------------------------------------

    #[test]
    fn json_voice_frame_output() {
        let frame = VoiceFrame {
            chunks: [0x123, 0x456, 0x789, 0xABC, 0x3FF, 0x555, 0x000, 0x7F],
            errors: [0, 1, 0, 0, 0, 2, 0],
        };
        let nac = Nac::new(0x5FC);
        let json = voice_frame_json_line(nac, &frame);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["nac"], "0x5FC");
        assert_eq!(v["type"], "voice_frame");
        assert_eq!(v["errors"], 3);
        // 88 bits = 11 bytes → 22 hex chars
        assert_eq!(v["imbe"].as_str().unwrap().len(), 22);
        assert!(!json.contains('\n'));
    }

    #[test]
    fn json_voice_frame_imbe_hex_all_zeros() {
        let frame = VoiceFrame {
            chunks: [0; 8],
            errors: [0; 7],
        };
        let nac = Nac::new(0x293);
        let json = voice_frame_json_line(nac, &frame);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["imbe"], "0000000000000000000000");
    }

    #[test]
    fn json_link_control_group_voice() {
        // Opcode 0x00 = GroupVoiceTraffic, talkgroup=0x0042, source=0x010203
        let lc = LinkControlFields::new([
            0x00, // opcode 0x00, not protected
            0x00, // MFID
            0x00, // service options
            0x00, // reserved
            0x00, 0x42, // talkgroup
            0x01, 0x02, 0x03, // source unit
        ]);
        let nac = Nac::new(0x5FC);
        let json = link_control_json_line(nac, &lc);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["nac"], "0x5FC");
        assert_eq!(v["type"], "link_control");
        assert_eq!(v["lc_opcode"], "GRP_V_CH_USR");
        assert_eq!(v["talkgroup"], 0x0042);
        assert_eq!(v["source"], 0x010203);
        assert!(v["lc_data"].is_string());
        assert!(!json.contains('\n'));
    }

    #[test]
    fn json_link_control_non_group_voice_omits_talkgroup() {
        // Opcode 0x0F = CallTermination — no talkgroup/source fields
        let lc = LinkControlFields::new([
            0x0F, // opcode 0x0F
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ]);
        let nac = Nac::new(0x293);
        let json = link_control_json_line(nac, &lc);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["lc_opcode"], "CALL_TERM");
        // talkgroup and source should be absent (skip_serializing_if = None)
        assert!(v.get("talkgroup").is_none() || v["talkgroup"].is_null());
        assert!(v.get("source").is_none() || v["source"].is_null());
    }

    #[test]
    fn json_crypto_control_aes() {
        let mut buf = [0u8; 12];
        buf[0] = 0xAA; // IV byte 0
        buf[8] = 0xBB; // IV byte 8
        buf[9] = 0x84; // AES-256
        buf[10] = 0xDE; // key_id high
        buf[11] = 0xAD; // key_id low
        let cc = CryptoControlFields::new(buf);
        let nac = Nac::new(0x5FC);
        let json = crypto_control_json_line(nac, &cc);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["nac"], "0x5FC");
        assert_eq!(v["type"], "crypto_control");
        assert_eq!(v["algorithm"], "AES-256");
        assert_eq!(v["key_id"], 0xDEAD);
        // IV is 9 bytes = 18 hex chars
        assert_eq!(v["initialization_vector"].as_str().unwrap().len(), 18);
        assert!(!json.contains('\n'));
    }

    #[test]
    fn json_crypto_control_unencrypted() {
        let mut buf = [0u8; 12];
        buf[9] = 0x80; // Unencrypted
        let cc = CryptoControlFields::new(buf);
        let nac = Nac::new(0x293);
        let json = crypto_control_json_line(nac, &cc);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["algorithm"], "Unencrypted");
        assert_eq!(v["key_id"], 0);
    }

    #[test]
    fn json_data_fragment() {
        let nac = Nac::new(0x5FC);
        let json = data_fragment_json_line(nac, 0xABCD);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["nac"], "0x5FC");
        assert_eq!(v["type"], "data_fragment");
        assert_eq!(v["data"], 0xABCD);
        assert!(!json.contains('\n'));
    }

    #[test]
    fn json_data_fragment_zero() {
        let nac = Nac::new(0x293);
        let json = data_fragment_json_line(nac, 0);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["data"], 0);
    }

    #[test]
    fn json_grant_update() {
        let data: [u8; 10] = [0x82, 0x00, 0x61, 0x23, 0x00, 0x42, 0x71, 0x45, 0x00, 0x99];
        let tsbk_bytes = make_tsbk_with_crc(&data);
        let parsed = tsbk::parse(&tsbk_bytes).unwrap();
        let nac = Nac::new(0x293);
        let table = IdentTable::new();

        let json = to_json_line(nac, &parsed, &table);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["name"], "GRP_V_CH_GRANT_UPDT");
        assert_eq!(v["channel_a"], 0x6123);
        assert_eq!(v["talkgroup_a"], 66);
        assert_eq!(v["channel_b"], 0x7145);
        assert_eq!(v["talkgroup_b"], 0x0099);
    }

    // -----------------------------------------------------------------------
    // Call context tests (trunk mode voice events)
    // -----------------------------------------------------------------------

    #[test]
    fn voice_frame_with_context_includes_call_fields() {
        let frame = VoiceFrame {
            chunks: [0x123, 0x456, 0x789, 0xABC, 0x3FF, 0x555, 0x000, 0x7F],
            errors: [0, 1, 0, 0, 0, 2, 0],
        };
        let nac = Nac::new(0x5FC);
        let freq = Frequency::from_hz(851_062_500);
        let tg = TalkgroupId::new(3605);
        let src = SourceId::new(12345);

        let json = voice_frame_with_context(nac, &frame, CallContext::new(freq, tg, src, &[]));
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["type"], "voice_frame");
        let freq_mhz = v["frequency"].as_f64().unwrap();
        assert!((freq_mhz - 851.0625).abs() < 0.0001);
        assert_eq!(v["talkgroup"], 3605);
        assert_eq!(v["source"], 12345);
        assert!(v["imbe"].is_string());
        assert!(
            v.get("patched_talkgroups").is_none(),
            "absent when not patched"
        );
    }

    #[test]
    fn voice_frame_on_a_patched_supergroup_lists_the_members() {
        let frame = VoiceFrame {
            chunks: [0; 8],
            errors: [0; 7],
        };
        let members = [TalkgroupId::new(3565), TalkgroupId::new(3571)];
        let context = CallContext::new(
            Frequency::from_hz(851_062_500),
            TalkgroupId::new(3571),
            SourceId::new(12345),
            &members,
        );
        let json = voice_frame_with_context(Nac::new(0x5FC), &frame, context);
        assert!(
            json.contains(
                r#""talkgroup":3571,"source":12345,"patched_talkgroups":[3565,3571],"imbe""#
            ),
            "{json}"
        );
    }

    #[test]
    fn voice_frame_without_context_omits_call_fields() {
        let frame = VoiceFrame {
            chunks: [0; 8],
            errors: [0; 7],
        };
        let nac = Nac::new(0x5FC);

        let json = voice_frame_json_line(nac, &frame);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["type"], "voice_frame");
        // No call context fields should be present.
        assert!(v.get("frequency").is_none());
        assert!(v.get("talkgroup").is_none());
        assert!(v.get("source").is_none());
    }

    #[test]
    fn data_fragment_with_context_includes_call_fields() {
        let nac = Nac::new(0x5FC);
        let freq = Frequency::from_hz(852_100_000);
        let tg = TalkgroupId::new(200);
        let src = SourceId::new(99999);

        let json = data_fragment_with_context(nac, 0x1234, CallContext::new(freq, tg, src, &[]));
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(v["type"], "data_fragment");
        assert_eq!(v["data"], 0x1234);
        let freq_mhz = v["frequency"].as_f64().unwrap();
        assert!((freq_mhz - 852.1).abs() < 0.0001);
        assert_eq!(v["talkgroup"], 200);
        assert_eq!(v["source"], 99999);
    }

    #[test]
    fn cc_acquired_line_without_site_has_null_identity() {
        use crate::decode::cc_follow::CcAcquired;
        let acquired = CcAcquired {
            frequency: Frequency::from_hz(852_350_000),
            nac: Nac::new(0x5FC),
            site: None,
        };
        assert_eq!(
            cc_acquired_line(&acquired),
            r#"{"type":"cc_acquired","frequency":852.35,"nac":"0x5FC","system_id":null,"rfss_id":null,"site_id":null}"#
        );
    }

    #[test]
    fn cc_acquired_line_with_site() {
        use crate::decode::cc_follow::{CcAcquired, SiteIdentity};
        use crate::p25::types::{RfssId, SiteId, SystemId};
        let acquired = CcAcquired {
            frequency: Frequency::from_hz(853_450_000),
            nac: Nac::new(0x5FC),
            site: Some(SiteIdentity {
                system_id: SystemId::new(0x5F2),
                rfss_id: RfssId::new(1),
                site_id: SiteId::new(12),
            }),
        };
        assert_eq!(
            cc_acquired_line(&acquired),
            r#"{"type":"cc_acquired","frequency":853.45,"nac":"0x5FC","system_id":"0x5F2","rfss_id":1,"site_id":12}"#
        );
    }

    #[test]
    fn cc_lost_line_reports_frequency_and_silence() {
        use crate::decode::cc_follow::CcLost;
        let lost = CcLost {
            frequency: Frequency::from_hz(852_350_000),
            seconds_since_tsbk: 2.0,
        };
        assert_eq!(
            cc_lost_line(&lost),
            r#"{"type":"cc_lost","frequency":852.35,"seconds_since_tsbk":2.0}"#
        );
    }

    // -- Voice quality (#135) --

    /// A call with 300 clean, 250 corrected (500 bits), 40 repeated
    /// (480 bits) and 2 silence frames, 3 fill frames, 48 lost, and 1,000
    /// symbols.
    fn sample_call_quality() -> CallQuality {
        let mut symbols = crate::dsp::quality::SymbolQuality::default();
        for _ in 0..1_000 {
            // 0.3 levels = 13.5 degrees, at -40 dBFS.
            symbols.add(0.3, 1e-4);
        }
        CallQuality {
            clean: 300,
            corrected: 250,
            repeated: 40,
            muted: 0,
            silence: 2,
            fill: 3,
            source_erasure: 0,
            lost: 48,
            corrected_bits: 980,
            encrypted_frames: 0,
            sync_losses: 4,
            ldus_missed: 5,
            symbols,
        }
    }

    #[test]
    fn call_quality_line_has_the_documented_fields_in_order() {
        let ended = EndedCallQuality {
            id: crate::call_tracker::CallId::new(12),
            frequency: Frequency::from_hz(851_625_000),
            talkgroup: TalkgroupId::new(3277),
            source: Some(SourceId::new(1001)),
            service_options: Some(ServiceOptions::new(0x04)),
            quality: sample_call_quality(),
        };
        let line = call_quality_line(&ended, &[], Modulation::Cqpsk);
        assert_eq!(
            line,
            concat!(
                r#"{"type":"call_quality","call_id":12,"frequency":851.625,"talkgroup":3277,"#,
                r#""source":1001,"encrypted":false,"#,
                r#""grant_options":{"service_options":4,"emergency":false,"encrypted":false,"#,
                r#""duplex":false,"packet":false,"priority":4},"frames_expected":640,"clean":300,"#,
                r#""corrected":250,"repeated":40,"muted":0,"silence":2,"fill":3,"#,
                r#""source_erasure":0,"lost":48,"#,
                r#""clean_pct":46.88,"corrected_pct":39.06,"repeated_pct":6.25,"muted_pct":0.0,"#,
                r#""lost_pct":7.5,"impaired_pct":13.75,"corrected_bits_mean":1.66,"#,
                r#""fec_ber_pct":1.21,"symbols":1000,"evm_pct":23.56,"evm_db":-12.6,"#,
                r#""phase_error_rms_deg":13.5,"deviation_error_rms_hz":null,"snr_est_db":13.3,"#,
                r#""power_dbfs":-40.0,"sync_losses":4,"ldus_missed":5,"mos_estimate":1.5}"#
            )
        );
    }

    #[test]
    fn call_quality_line_with_unknown_source_and_no_symbols_has_nulls() {
        let ended = EndedCallQuality {
            id: crate::call_tracker::CallId::new(1),
            frequency: Frequency::from_hz(851_625_000),
            talkgroup: TalkgroupId::new(1),
            source: None,
            service_options: None,
            quality: CallQuality::default(),
        };
        let value: serde_json::Value =
            serde_json::from_str(&call_quality_line(&ended, &[], Modulation::Cqpsk)).unwrap();
        for field in [
            "source",
            "grant_options",
            "clean_pct",
            "impaired_pct",
            "corrected_bits_mean",
            "fec_ber_pct",
            "evm_pct",
            "evm_db",
            "snr_est_db",
            "power_dbfs",
            "mos_estimate",
        ] {
            assert!(value[field].is_null(), "{field} should be null: {value}");
        }
        assert_eq!(value["frames_expected"], 0);
        assert!(
            value.get("patched_talkgroups").is_none(),
            "absent when not patched"
        );
    }

    #[test]
    fn call_quality_line_of_a_patched_call_lists_the_members_after_the_talkgroup() {
        let ended = EndedCallQuality {
            id: crate::call_tracker::CallId::new(1),
            frequency: Frequency::from_hz(851_625_000),
            talkgroup: TalkgroupId::new(3571),
            source: None,
            service_options: None,
            quality: CallQuality::default(),
        };
        let members = [TalkgroupId::new(3565), TalkgroupId::new(3571)];
        let line = call_quality_line(&ended, &members, Modulation::Cqpsk);
        assert!(
            line.contains(r#""talkgroup":3571,"patched_talkgroups":[3565,3571],"source":null"#),
            "{line}"
        );
    }

    #[test]
    fn patch_lines_have_the_documented_fields() {
        use crate::patch::{PatchChange, PatchEvent};
        use std::time::Duration;
        let change = PatchChange {
            supergroup: TalkgroupId::new(3327),
            members: vec![TalkgroupId::new(3327), TalkgroupId::new(3329)],
            stream_time: Duration::from_micros(12_345_678),
        };
        assert_eq!(
            patch_line(&PatchEvent::Started(change.clone())),
            r#"{"type":"patch_started","supergroup":3327,"members":[3327,3329],"stream_seconds":12.345}"#
        );
        let updated = patch_line(&PatchEvent::Updated(change.clone()));
        assert!(
            updated.starts_with(r#"{"type":"patch_updated","#),
            "{updated}"
        );
        let ended = patch_line(&PatchEvent::Ended(change));
        assert!(ended.starts_with(r#"{"type":"patch_ended","#), "{ended}");
    }

    #[test]
    fn clear_the_air_lines_have_the_documented_fields() {
        use crate::call_processor::{ClearTheAirChange, ClearTheAirEvent};
        use std::time::Duration;
        let change = ClearTheAirChange {
            talkgroup: TalkgroupId::new(4101),
            beeps: 1,
            stream_time: Duration::from_micros(12_345_678),
        };
        assert_eq!(
            clear_the_air_line(&ClearTheAirEvent::Started(change.clone())),
            r#"{"type":"clear_the_air_started","talkgroup":4101,"beeps":1,"stream_seconds":12.345}"#
        );
        let ended = clear_the_air_line(&ClearTheAirEvent::Ended(ClearTheAirChange {
            beeps: 7,
            ..change
        }));
        assert!(
            ended.starts_with(r#"{"type":"clear_the_air_ended","talkgroup":4101,"beeps":7,"#),
            "{ended}"
        );
    }

    #[test]
    fn c4fm_quality_reports_deviation_not_phase() {
        let value = serde_json::to_value(QualityFiguresJson::new(
            &sample_call_quality(),
            Modulation::C4fm,
        ))
        .unwrap();
        assert_eq!(value["deviation_error_rms_hz"], 180.0);
        assert!(value["phase_error_rms_deg"].is_null());
        assert!(value["snr_est_db"].is_null());
    }

    #[test]
    fn channel_quality_line_has_role_calls_and_idle_power() {
        let mut idle_power = crate::dsp::quality::PowerMeter::default();
        idle_power.add(1e-7);
        let channel = ChannelQuality {
            frequency: Frequency::from_hz(851_625_000),
            role: crate::decode::quality::ChannelRole::Voice,
            calls: 7,
            quality: sample_call_quality(),
            idle_power,
            carrier_offset_hz: None,
        };
        let line = channel_quality_line(&channel, Modulation::Cqpsk);
        assert!(
            line.starts_with(
                r#"{"type":"channel_quality","frequency":851.625,"role":"voice","calls":7,"frames_expected":640,"#
            ),
            "{line}"
        );
        assert!(
            line.ends_with(r#""ldus_missed":5,"idle_power_dbfs":-70.0}"#),
            "{line}"
        );
    }

    #[test]
    fn control_channel_quality_line_ends_with_carrier_offset_and_ppm() {
        let channel = ChannelQuality {
            frequency: Frequency::from_hz(853_450_000),
            role: crate::decode::quality::ChannelRole::Control,
            calls: 0,
            quality: CallQuality::default(),
            idle_power: crate::dsp::quality::PowerMeter::default(),
            carrier_offset_hz: Some(446.04),
        };
        let line = channel_quality_line(&channel, Modulation::Cqpsk);
        assert!(
            line.ends_with(r#""idle_power_dbfs":null,"carrier_offset_hz":446.0,"lo_ppm":0.5226}"#),
            "{line}"
        );
    }

    // -- Dropped calls (#142) --

    #[test]
    fn voice_dropped_line_names_the_call_and_the_cap() {
        let dropped = DroppedCall {
            frequency: Frequency::from_hz(851_068_750),
            talkgroup: TalkgroupId::new(200),
            active_channels: 10,
        };
        assert_eq!(
            voice_dropped_line(&dropped),
            r#"{"type":"voice_dropped","frequency":851.06875,"talkgroup":200,"reason":"max_voices","active_channels":10}"#
        );
    }

    #[test]
    fn control_channel_line_has_the_site_and_the_suggested_command() {
        use crate::decode::cc_follow::SiteIdentity;
        use crate::decode::find::SystemIdentity;
        use crate::p25::types::{RfssId, SiteId, SystemId, Wacn};
        let found = FoundControlChannel {
            frequency: Frequency::from_hz(852_350_000),
            identity: SystemIdentity {
                nac: Nac::new(0x293),
                wacn: Some(Wacn::new(0xABCDE)),
                site: SiteIdentity {
                    system_id: SystemId::new(0x123),
                    rfss_id: RfssId::new(2),
                    site_id: SiteId::new(7),
                },
            },
            receiver: Modulation::Cqpsk,
            tsbks: 157,
            announced: vec![Frequency::from_hz(853_187_500)],
        };
        let line = control_channel_line(&found, "p25 trunk -f 852350000");
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["type"], "control_channel");
        assert_eq!(value["frequency"], 852.35);
        assert_eq!(value["nac"], "0x293");
        assert_eq!(value["wacn"], "0xABCDE");
        assert_eq!(value["system_id"], "0x123");
        assert_eq!(value["rfss_id"], 2);
        assert_eq!(value["site_id"], 7);
        assert_eq!(value["receiver"], "cqpsk");
        assert_eq!(value["tsbks"], 157);
        assert!(value.get("modulation").is_none());
        assert_eq!(value["announced"], serde_json::json!([853.1875]));
        assert_eq!(value["trunk_command"], "p25 trunk -f 852350000");
        let unknown_wacn = FoundControlChannel {
            identity: SystemIdentity {
                wacn: None,
                ..found.identity
            },
            ..found
        };
        let value: serde_json::Value =
            serde_json::from_str(&control_channel_line(&unknown_wacn, "")).unwrap();
        assert!(value["wacn"].is_null());
    }

    #[test]
    fn find_summary_line_counts_the_scan() {
        let report = FindReport {
            candidates: 13,
            checked: 12,
            unchecked: 1,
            scanned_seconds: 5.123,
            ..FindReport::default()
        };
        let value: serde_json::Value = serde_json::from_str(&find_summary_line(&report)).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "type": "find_summary",
                "scanned_seconds": 5.12,
                "candidates": 13,
                "checked": 12,
                "unchecked": 1,
                "found": 0
            })
        );
    }

    #[test]
    fn round_to_rounds_half_away_from_zero() {
        assert_eq!(round_to(46.875, 2), 46.88);
        assert_eq!(round_to(-10.55, 1), -10.6);
        assert_eq!(rounded(None, 2), None);
    }
}
