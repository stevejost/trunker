//! Service Options carried by grants, requests and voice link control.
//!
//! [`ServiceOptions`] is the voice and telephone form (TIA-102.AABC-E
//! §2.3.24, Figure 2.3.24-1), also used by link control (TIA-102.AABF-D).
//! [`DataServiceOptions`] is the SNDCP form (TIA-102.AABC-E §2.3.12,
//! Figure 2.3.12-1): the top four flags are the same, and the low four bits
//! name an NSAPI instead of a priority.

use std::fmt;

/// Emergency flag, bit 7 (AABC-E §2.3.24 and §2.3.12).
const EMERGENCY_FLAG: u8 = 0x80;
/// Protected flag, bit 6: the call's resources (not the control channel)
/// are presented in protected (encrypted) mode (AABC-E §2.3.24).
const PROTECTED_FLAG: u8 = 0x40;
/// Duplex flag, bit 5: 1 is full duplex, 0 half duplex (AABC-E §2.3.24).
const DUPLEX_FLAG: u8 = 0x20;
/// Mode flag, bit 4: 1 is packet mode, 0 circuit mode (AABC-E §2.3.24).
const PACKET_FLAG: u8 = 0x10;
/// Priority level, bits 2-0 (AABC-E §2.3.24, Table 2.3.24-1). Bit 3 is
/// reserved.
const PRIORITY_MASK: u8 = 0x07;
/// NSAPI, bits 3-0 of the Data Service Options (AABC-E §2.3.12).
const NSAPI_MASK: u8 = 0x0F;

/// The Service Options octet of a voice or telephone grant, request or
/// link control word (TIA-102.AABC-E §2.3.24).
///
/// Bit 7 emergency, bit 6 protected, bit 5 duplex, bit 4 packet mode,
/// bit 3 reserved, bits 2-0 priority (1 lowest, 4 default, 7 highest;
/// 0 reserved).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceOptions(u8);

impl ServiceOptions {
    /// Create from the raw octet.
    pub const fn new(byte: u8) -> Self {
        Self(byte)
    }

    /// The raw octet as transmitted.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Whether the service is an emergency.
    pub const fn emergency(self) -> bool {
        self.0 & EMERGENCY_FLAG != 0
    }

    /// Whether the call's resources are protected (encrypted).
    pub const fn protected(self) -> bool {
        self.0 & PROTECTED_FLAG != 0
    }

    /// Whether the channel is used full duplex.
    pub const fn full_duplex(self) -> bool {
        self.0 & DUPLEX_FLAG != 0
    }

    /// Whether the service runs in packet mode (circuit mode otherwise).
    pub const fn packet_switched(self) -> bool {
        self.0 & PACKET_FLAG != 0
    }

    /// Priority level, 0-7.
    pub const fn priority(self) -> u8 {
        self.0 & PRIORITY_MASK
    }
}

impl fmt::Display for ServiceOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut flags = Vec::new();
        if self.emergency() {
            flags.push("EMERG");
        }
        if self.protected() {
            flags.push("ENCR");
        }
        if self.full_duplex() {
            flags.push("DUPLEX");
        }
        if self.packet_switched() {
            flags.push("PKT");
        }
        write!(f, "{} pri={}", flags.join("+"), self.priority())
    }
}

/// The Data Service Options octet of an SNDCP grant or request
/// (TIA-102.AABC-E §2.3.12).
///
/// Bits 7-4 are the [`ServiceOptions`] flags; bits 3-0 are the NSAPI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataServiceOptions(u8);

impl DataServiceOptions {
    /// Create from the raw octet.
    pub const fn new(byte: u8) -> Self {
        Self(byte)
    }

    /// The raw octet as transmitted.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Whether the service is an emergency.
    pub const fn emergency(self) -> bool {
        self.0 & EMERGENCY_FLAG != 0
    }

    /// Whether the data channel is protected (encrypted).
    pub const fn protected(self) -> bool {
        self.0 & PROTECTED_FLAG != 0
    }

    /// Whether the channel is used full duplex.
    pub const fn full_duplex(self) -> bool {
        self.0 & DUPLEX_FLAG != 0
    }

    /// Whether the service runs in packet mode (circuit mode otherwise).
    pub const fn packet_switched(self) -> bool {
        self.0 & PACKET_FLAG != 0
    }

    /// SNDCP Network Service Access Point ID, 0-15.
    pub const fn nsapi(self) -> u8 {
        self.0 & NSAPI_MASK
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_service_option_bit_decodes_alone() {
        // (octet, emergency, protected, duplex, packet, priority)
        let table = [
            (0x80, true, false, false, false, 0),
            (0x40, false, true, false, false, 0),
            (0x20, false, false, true, false, 0),
            (0x10, false, false, false, true, 0),
            (0x08, false, false, false, false, 0),
            (0x07, false, false, false, false, 7),
            (0x04, false, false, false, false, 4),
        ];
        for (octet, emergency, protected, duplex, packet, priority) in table {
            let options = ServiceOptions::new(octet);
            let case = format!("{octet:#04X}");
            assert_eq!(options.emergency(), emergency, "{case}");
            assert_eq!(options.protected(), protected, "{case}");
            assert_eq!(options.full_duplex(), duplex, "{case}");
            assert_eq!(options.packet_switched(), packet, "{case}");
            assert_eq!(options.priority(), priority, "{case}");
            assert_eq!(options.raw(), octet, "{case}");
        }
    }

    #[test]
    fn service_options_all_set() {
        let options = ServiceOptions::new(0xFF);
        assert!(options.emergency());
        assert!(options.protected());
        assert!(options.full_duplex());
        assert!(options.packet_switched());
        assert_eq!(options.priority(), 7);
    }

    #[test]
    fn default_service_options_are_plain_priority_four() {
        // AABC-E Figure 2.3.24-2: non-emergency, clear, half duplex,
        // circuit mode, default priority. SRRCS grants send this.
        let options = ServiceOptions::new(0x04);
        assert!(!options.emergency());
        assert!(!options.protected());
        assert!(!options.full_duplex());
        assert!(!options.packet_switched());
        assert_eq!(options.priority(), 4);
    }

    #[test]
    fn service_options_display() {
        let options = ServiceOptions::new(0b1011_0101);
        assert_eq!(format!("{options}"), "EMERG+DUPLEX+PKT pri=5");
    }

    #[test]
    fn data_service_options_low_nibble_is_nsapi() {
        let options = DataServiceOptions::new(0xCB);
        assert!(options.emergency());
        assert!(options.protected());
        assert!(!options.full_duplex());
        assert!(!options.packet_switched());
        assert_eq!(options.nsapi(), 0x0B);
        assert_eq!(options.raw(), 0xCB);
    }

    #[test]
    fn data_service_options_duplex_and_packet() {
        let options = DataServiceOptions::new(0x30);
        assert!(!options.emergency());
        assert!(!options.protected());
        assert!(options.full_duplex());
        assert!(options.packet_switched());
        assert_eq!(options.nsapi(), 0);
    }
}
