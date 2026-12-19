//! Identifier table for resolving channel numbers to frequencies.
//!
//! P25 systems broadcast identifier updates (IDEN_UP, IDEN_UP_VU,
//! IDEN_UP_TDMA) that map 4-bit identifiers to channel parameters. A
//! channel field combines an identifier (upper 4 bits) with a 12-bit
//! channel number (TIA-102.AABC-E §2.3.9).
//!
//! Frequencies follow AABC-E §2.3.9.2:
//!
//! - slot = channel number mod slots per carrier (1 for FDMA);
//! - SU receive (the FNE transmit, the frequency we listen to) = base +
//!   ((channel number - slot) / slots per carrier) × spacing;
//! - SU transmit (the uplink) = SU receive + transmit offset. We never
//!   tune it; it only names the FNE receive side of an implicit channel.

use std::num::NonZeroU8;

use crate::p25::tsbk::{Tsbk, TsbkPayload};
use crate::p25::types::{ChannelNumber, Frequency};

/// Slots per carrier of an FDMA identifier (AABC-E §2.3.9.2).
const FDMA_SLOTS_PER_CARRIER: NonZeroU8 = NonZeroU8::MIN;

/// One row of the Channel Type table (AABC-E §2.3.40, Table 2.3.40-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChannelTypeRow {
    /// Channel bandwidth in hertz.
    bandwidth_hz: u32,
    /// Slots per carrier: 1 for FDMA, 2 or 4 for TDMA.
    slots_per_carrier: NonZeroU8,
}

/// Table 2.3.40-1, indexed by the Channel Type code. Codes %0110-%1111
/// are reserved.
const CHANNEL_TYPES: [ChannelTypeRow; 6] = [
    // %0000: FDMA, 12.5 kHz, half-rate vocoder.
    channel_type_row(12_500, 1),
    // %0001: FDMA, 12.5 kHz, full-rate vocoder.
    channel_type_row(12_500, 1),
    // %0010: FDMA, 6.25 kHz, half-rate vocoder.
    channel_type_row(6_250, 1),
    // %0011: TDMA, 12.5 kHz, 2 slots, half-rate vocoder.
    channel_type_row(12_500, 2),
    // %0100: TDMA, 25 kHz, 4 slots, half-rate vocoder.
    channel_type_row(25_000, 4),
    // %0101: TDMA, 12.5 kHz, 2 slots, half-rate vocoder (H-D8PSK simulcast).
    channel_type_row(12_500, 2),
];

/// A [`ChannelTypeRow`]. Only used in the constant table, so a zero
/// `slots` fails the build, never a decode.
const fn channel_type_row(bandwidth_hz: u32, slots: u8) -> ChannelTypeRow {
    let Some(slots_per_carrier) = NonZeroU8::new(slots) else {
        panic!("slots per carrier must not be zero");
    };
    ChannelTypeRow {
        bandwidth_hz,
        slots_per_carrier,
    }
}

/// The Channel Type of an IDEN_UP_TDMA (TIA-102.AABC-E §2.3.40): access
/// type, bandwidth and slots per carrier of the identifier's channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelType(u8);

impl ChannelType {
    /// Create from the 4-bit field (higher bits are ignored).
    pub const fn new(code: u8) -> Self {
        Self(code & 0x0F)
    }

    /// The 4-bit code as transmitted.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// The table row, or `None` for a reserved code.
    fn row(self) -> Option<ChannelTypeRow> {
        CHANNEL_TYPES.get(self.0 as usize).copied()
    }

    /// Channel bandwidth in hertz, or `None` for a reserved code.
    pub fn bandwidth_hz(self) -> Option<u32> {
        self.row().map(|row| row.bandwidth_hz)
    }

    /// Slots per carrier (1 for FDMA), or `None` for a reserved code.
    pub fn slots_per_carrier(self) -> Option<NonZeroU8> {
        self.row().map(|row| row.slots_per_carrier)
    }
}

/// Channel parameters for one 4-bit identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdentEntry {
    /// SU receive base frequency in hertz.
    pub base_frequency: u64,
    /// Channel spacing in hertz.
    pub channel_spacing: u32,
    /// SU transmit offset in hertz (uplink minus downlink), or `None` when
    /// the identifier has no transmit offset and is used only with
    /// explicit channels (AABC-E §2.3.35, §2.3.36, §2.3.41).
    pub transmit_offset: Option<i64>,
    /// Slots per carrier: 1 for FDMA, 2 or 4 for TDMA (AABC-E §2.3.40).
    pub slots_per_carrier: NonZeroU8,
}

impl IdentEntry {
    /// The SU receive frequency (the FNE transmit, the downlink) of a
    /// 12-bit channel number (AABC-E §2.3.9.2).
    pub fn receive_frequency(&self, channel_number: u16) -> Frequency {
        let carrier = u64::from(channel_number / u16::from(self.slots_per_carrier.get()));
        Frequency::from_hz(self.base_frequency + u64::from(self.channel_spacing) * carrier)
    }

    /// The TDMA slot of a 12-bit channel number, or `None` for an FDMA
    /// identifier (AABC-E §2.3.9.2).
    pub fn slot(&self, channel_number: u16) -> Option<u8> {
        let slots = self.slots_per_carrier.get();
        // The remainder is below `slots`, so it fits in a u8.
        (slots > 1).then(|| (channel_number % u16::from(slots)) as u8)
    }

    /// The SU transmit frequency (the uplink, the FNE receive) of a
    /// 12-bit channel number, or `None` when the identifier has no
    /// transmit offset.
    pub fn transmit_frequency(&self, channel_number: u16) -> Option<Frequency> {
        let receive = self.receive_frequency(channel_number).hz();
        let transmit = receive.checked_add_signed(self.transmit_offset?)?;
        Some(Frequency::from_hz(transmit))
    }
}

/// Table mapping 4-bit identifiers to channel parameters.
///
/// Populated by IDEN_UP_TDMA (0x33), IDEN_UP_VU (0x34) and IDEN_UP (0x3D)
/// messages.
#[derive(Debug, Clone, Default)]
pub struct IdentTable {
    entries: [Option<IdentEntry>; 16],
}

impl IdentTable {
    /// Create an empty identifier table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Update the table from a parsed TSBK if it is an identifier update.
    ///
    /// Returns `true` if the TSBK was an identifier update, `false`
    /// otherwise. An IDEN_UP_TDMA with a reserved Channel Type clears its
    /// identifier: its channels cannot be resolved.
    pub fn update(&mut self, tsbk: &Tsbk) -> bool {
        let TsbkPayload::IdentifierUpdate {
            identifier,
            base_frequency,
            channel_spacing,
            transmit_offset,
            channel_type,
            ..
        } = &tsbk.payload
        else {
            return false;
        };
        let slots_per_carrier = match channel_type {
            None => Some(FDMA_SLOTS_PER_CARRIER),
            Some(channel_type) => channel_type.slots_per_carrier(),
        };
        let entry = slots_per_carrier.map(|slots_per_carrier| IdentEntry {
            base_frequency: *base_frequency,
            channel_spacing: *channel_spacing,
            transmit_offset: *transmit_offset,
            slots_per_carrier,
        });
        if let Some(slot) = self.entries.get_mut(*identifier as usize) {
            *slot = entry;
        }
        true
    }

    /// Look up the entry for an identifier.
    pub fn get(&self, identifier: u8) -> Option<&IdentEntry> {
        self.entries.get(identifier as usize)?.as_ref()
    }

    /// Resolve a channel to its SU receive frequency: the FNE transmit,
    /// the frequency to listen to.
    ///
    /// Returns `None` if the identifier has not been populated yet.
    pub fn resolve_frequency(&self, channel: ChannelNumber) -> Option<Frequency> {
        let entry = self.get(channel.identifier())?;
        Some(entry.receive_frequency(channel.index()))
    }

    /// The TDMA slot of a channel, or `None` for an FDMA or unknown
    /// identifier.
    pub fn resolve_slot(&self, channel: ChannelNumber) -> Option<u8> {
        self.get(channel.identifier())?.slot(channel.index())
    }

    /// Resolve the FNE receive frequency of an explicit channel pair
    /// (AABC-E §2.3.9).
    ///
    /// Channel (R) is resolved like any channel. Channel (R) = $FFFF means
    /// implicit pairing: the FNE receive is Channel (T)'s uplink, found
    /// with its identifier's transmit offset. `None` when the identifier
    /// is unknown or, for implicit pairing, has no transmit offset.
    pub fn resolve_fne_receive(
        &self,
        transmit: ChannelNumber,
        receive: ChannelNumber,
    ) -> Option<Frequency> {
        if receive.is_implicit() {
            let entry = self.get(transmit.identifier())?;
            return entry.transmit_frequency(transmit.index());
        }
        self.resolve_frequency(receive)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::tsbk::{self, TsbkOpcode};

    /// The 800 MHz rebanded identifier SRRCS uses: -45 MHz uplink offset.
    const OFFSET_800_HZ: i64 = -45_000_000;

    fn ident_update(
        identifier: u8,
        base_frequency: u64,
        channel_spacing: u32,
        transmit_offset: Option<i64>,
        channel_type: Option<ChannelType>,
    ) -> Tsbk {
        Tsbk {
            header: tsbk::TsbkHeader {
                last_block: true,
                protected: false,
                opcode: TsbkOpcode::IdentifierUpdate,
                manufacturer_id: 0,
            },
            payload: TsbkPayload::IdentifierUpdate {
                identifier,
                bandwidth: Some(12_500),
                transmit_offset,
                channel_spacing,
                base_frequency,
                channel_type,
            },
        }
    }

    fn fdma_update(identifier: u8, base: u64, spacing: u32, offset: i64) -> Tsbk {
        ident_update(identifier, base, spacing, Some(offset), None)
    }

    fn fdma_entry(transmit_offset: Option<i64>) -> IdentEntry {
        IdentEntry {
            base_frequency: 851_006_250,
            channel_spacing: 6_250,
            transmit_offset,
            slots_per_carrier: FDMA_SLOTS_PER_CARRIER,
        }
    }

    #[test]
    fn empty_table_returns_none() {
        let table = IdentTable::new();
        let channel = ChannelNumber::new(0x6009);
        assert!(table.resolve_frequency(channel).is_none());
        assert!(table.resolve_slot(channel).is_none());
    }

    #[test]
    fn update_populates_entry() {
        let mut table = IdentTable::new();
        assert!(table.update(&fdma_update(6, 851_006_250, 6_250, OFFSET_800_HZ)));
        assert_eq!(table.get(6), Some(&fdma_entry(Some(OFFSET_800_HZ))));
    }

    #[test]
    fn resolve_frequency_after_update() {
        let mut table = IdentTable::new();
        table.update(&fdma_update(6, 851_006_250, 6_250, OFFSET_800_HZ));

        // Channel 0x6009: identifier=6, index=9
        let channel = ChannelNumber::new(0x6009);
        let freq = table.resolve_frequency(channel).unwrap();
        assert_eq!(freq.hz(), 851_062_500);
        assert_eq!(table.resolve_slot(channel), None, "FDMA has no slot");
    }

    #[test]
    fn receive_and_transmit_frequencies() {
        let entry = fdma_entry(Some(OFFSET_800_HZ));
        assert_eq!(entry.receive_frequency(9).hz(), 851_062_500);
        assert_eq!(entry.transmit_frequency(9).unwrap().hz(), 806_062_500);
    }

    #[test]
    fn zero_offset_transmits_on_the_receive_frequency() {
        // $000 / $0000: transmit and receive on the same frequency.
        let entry = fdma_entry(Some(0));
        assert_eq!(
            entry.transmit_frequency(9),
            Some(entry.receive_frequency(9))
        );
    }

    #[test]
    fn no_transmit_offset_has_no_uplink() {
        // $100 / $2000: no transmit offset (explicit channels only).
        assert_eq!(fdma_entry(None).transmit_frequency(9), None);
    }

    #[test]
    fn update_ignores_non_ident_tsbk() {
        let mut table = IdentTable::new();
        let tsbk = Tsbk {
            header: tsbk::TsbkHeader {
                last_block: true,
                protected: false,
                opcode: TsbkOpcode::NetworkStatusBroadcast,
                manufacturer_id: 0,
            },
            payload: TsbkPayload::NetworkStatusBroadcast {
                lra: crate::p25::types::LocationRegistrationArea::new(0),
                wacn: crate::p25::types::Wacn::new(0),
                system_id: crate::p25::types::SystemId::new(0),
                channel: ChannelNumber::new(0),
                service_class: crate::p25::types::SystemServiceClass::new(0),
            },
        };
        assert!(!table.update(&tsbk));
    }

    #[test]
    fn multiple_identifiers_coexist() {
        let mut table = IdentTable::new();
        table.update(&fdma_update(6, 851_006_250, 6_250, OFFSET_800_HZ));
        table.update(&fdma_update(7, 866_000_000, 12_500, 0));

        let ch6 = ChannelNumber::new(0x6009);
        let ch7 = ChannelNumber::new(0x7004);
        assert_eq!(table.resolve_frequency(ch6).unwrap().hz(), 851_062_500);
        assert_eq!(table.resolve_frequency(ch7).unwrap().hz(), 866_050_000);
    }

    #[test]
    fn update_overwrites_existing_entry() {
        let mut table = IdentTable::new();
        table.update(&fdma_update(6, 851_006_250, 6_250, OFFSET_800_HZ));
        table.update(&fdma_update(6, 852_000_000, 12_500, 0));

        let channel = ChannelNumber::new(0x6009);
        // Should use the second (newer) entry
        assert_eq!(table.resolve_frequency(channel).unwrap().hz(), 852_112_500);
    }

    #[test]
    fn channel_type_table() {
        // (code, bandwidth, slots per carrier), AABC-E Table 2.3.40-1.
        let table = [
            (0b0000, 12_500, 1),
            (0b0001, 12_500, 1),
            (0b0010, 6_250, 1),
            (0b0011, 12_500, 2),
            (0b0100, 25_000, 4),
            (0b0101, 12_500, 2),
        ];
        for (code, bandwidth, slots) in table {
            let channel_type = ChannelType::new(code);
            assert_eq!(channel_type.bandwidth_hz(), Some(bandwidth), "{code:#06b}");
            assert_eq!(
                channel_type.slots_per_carrier().map(NonZeroU8::get),
                Some(slots),
                "{code:#06b}"
            );
        }
        for code in 0b0110..=0b1111 {
            let channel_type = ChannelType::new(code);
            assert_eq!(channel_type.bandwidth_hz(), None, "{code:#06b}");
            assert_eq!(channel_type.slots_per_carrier(), None, "{code:#06b}");
            assert_eq!(channel_type.raw(), code);
        }
    }

    /// A 2-slot TDMA identifier 2 like the one SRRCS sends: base 851.0125
    /// MHz, 12.5 kHz spacing.
    fn two_slot_table() -> IdentTable {
        let mut table = IdentTable::new();
        let update = ident_update(
            2,
            851_012_500,
            12_500,
            Some(OFFSET_800_HZ),
            Some(ChannelType::new(0b0011)),
        );
        assert!(table.update(&update));
        table
    }

    #[test]
    fn two_slot_tdma_divides_the_channel_number() {
        let table = two_slot_table();
        // Channel numbers 10 and 11 are slots 0 and 1 of carrier 5:
        // 851.0125 + 5 × 0.0125 = 851.075 MHz.
        for (channel_number, slot) in [(10, 0), (11, 1)] {
            let channel = ChannelNumber::new(0x2000 | channel_number);
            assert_eq!(table.resolve_frequency(channel).unwrap().hz(), 851_075_000);
            assert_eq!(table.resolve_slot(channel), Some(slot));
        }
    }

    #[test]
    fn four_slot_tdma_divides_by_four() {
        let mut table = IdentTable::new();
        let update = ident_update(5, 935_012_500, 12_500, None, Some(ChannelType::new(0b0100)));
        table.update(&update);
        // Channel number 23: carrier 5, slot 3.
        let channel = ChannelNumber::new(0x5017);
        assert_eq!(table.resolve_frequency(channel).unwrap().hz(), 935_075_000);
        assert_eq!(table.resolve_slot(channel), Some(3));
    }

    #[test]
    fn tdma_uplink_uses_the_carrier_frequency() {
        let entry = *two_slot_table().get(2).unwrap();
        assert_eq!(entry.transmit_frequency(11).unwrap().hz(), 806_075_000);
    }

    #[test]
    fn reserved_channel_type_clears_the_identifier() {
        let mut table = two_slot_table();
        let reserved = ident_update(2, 851_012_500, 12_500, None, Some(ChannelType::new(0b0110)));
        assert!(table.update(&reserved));
        assert!(table.get(2).is_none());
        assert!(
            table
                .resolve_frequency(ChannelNumber::new(0x200A))
                .is_none()
        );
    }

    #[test]
    fn explicit_pair_resolves_channel_r_itself() {
        let mut table = IdentTable::new();
        // Identifier 1 with no transmit offset, for explicit channels.
        table.update(&ident_update(1, 806_006_250, 6_250, None, None));
        table.update(&fdma_update(0, 851_006_250, 6_250, OFFSET_800_HZ));
        let receive =
            table.resolve_fne_receive(ChannelNumber::new(0x0007), ChannelNumber::new(0x1007));
        assert_eq!(receive.unwrap().hz(), 806_050_000);
    }

    #[test]
    fn implicit_channel_r_is_channel_t_uplink() {
        let mut table = IdentTable::new();
        table.update(&fdma_update(0, 851_006_250, 6_250, OFFSET_800_HZ));
        let receive =
            table.resolve_fne_receive(ChannelNumber::new(0x0007), ChannelNumber::IMPLICIT);
        assert_eq!(receive.unwrap().hz(), 806_050_000);
    }

    #[test]
    fn implicit_channel_r_needs_a_transmit_offset() {
        let mut table = IdentTable::new();
        table.update(&ident_update(0, 851_006_250, 6_250, None, None));
        let implicit = ChannelNumber::IMPLICIT;
        assert!(
            table
                .resolve_fne_receive(ChannelNumber::new(0x0007), implicit)
                .is_none()
        );
        // Channel (T) = $FFFF too: no channel at all.
        assert!(table.resolve_fne_receive(implicit, implicit).is_none());
    }
}
