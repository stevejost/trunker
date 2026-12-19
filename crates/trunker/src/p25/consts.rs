//! P25 protocol constants from TIA-102.BAAA, TIA-102.AABC and TIA-102.AABF.

/// Symbol rate in symbols per second.
pub const SYMBOL_RATE: u32 = 4800;

/// Number of symbols in the frame sync pattern.
pub const SYNC_SYMBOLS: usize = 24;

/// Number of dibits in the Network Identifier (NID).
pub const NID_DIBITS: usize = 32;

/// Number of coded dibits in a TSBK data unit (before trellis decode).
pub const CODING_DIBITS: usize = 98;

/// Number of dibits in a decoded TSBK payload.
pub const TSBK_DIBITS: usize = 48;

/// Number of bytes in a decoded TSBK payload (96 bits).
pub const TSBK_BYTES: usize = 12;

/// Interval between status symbols in dibits.
pub const DIBITS_PER_STATUS_UPDATE: usize = 36;

/// Number of dibits in a single IMBE voice frame.
pub const VOICE_FRAME_DIBITS: usize = 72;

/// Number of dibits in each LC/CC "extra" piece.
///
/// Each LDU frame group carries 6 extra pieces (one between each of frames
/// 2-7), totaling 120 dibits.
pub const EXTRA_PIECE_DIBITS: usize = 20;

/// Number of hexbits in a complete LC/CC "extra" packet.
///
/// 6 pieces x 4 hexbits per piece = 24 hexbits (after Hamming decode of
/// each 5-dibit word within the piece).
pub const EXTRA_HEXBITS: usize = 24;

/// Number of dibits in each coded word within an extra piece.
///
/// Each 5-dibit word encodes a 6-bit hexbit via shortened Hamming(10,6,3).
pub const EXTRA_WORD_DIBITS: usize = 5;

/// Number of dibits in the low-speed data fragment.
///
/// One 8-dibit fragment appears between frames 8 and 9 in each frame group.
pub const DATA_FRAG_DIBITS: usize = 8;

/// Number of dibits in each Golay-shortened word of a voice header (HDU).
///
/// Each 9-dibit (18-bit) word is decoded via shortened Golay(18,6,8) to one hexbit.
pub const HEADER_WORD_DIBITS: usize = 9;

/// Total hexbits in a voice header (HDU) after Golay decode.
///
/// 36 words x 1 hexbit per word = 36 hexbits, then RS long(36,20,17).
pub const HEADER_HEXBITS: usize = 36;

/// Number of decoded data bytes in a voice header (HDU).
///
/// RS long yields 20 data hexbits = 120 bits = 15 bytes.
pub const HEADER_BYTES: usize = 15;

/// Number of dibits in each Golay-extended word of a TDULC.
///
/// Each 12-dibit (24-bit) word is decoded via extended Golay(24,12,8),
/// yielding 12 data bits = 2 hexbits.
pub const LC_TERM_WORD_DIBITS: usize = 12;

/// Frame sync pattern for HDU/TDU/LDU/TSDU data units (48 bits).
pub const FRAME_SYNC: u64 = 0x5575_F5FF_77FF;

/// Number of bits in the frame sync pattern.
pub const FRAME_SYNC_BITS: usize = 48;

/// P25 CRC-16 polynomial (CRC-CCITT).
pub const CRC_POLYNOMIAL: u16 = 0x1021;

/// P25 CRC-16 final XOR mask.
pub const CRC_FINAL_XOR: u16 = 0xFFFF;

/// Outer C4FM deviation in Hz, symbols ±3 (TIA-102.BAAA-B §8.2, Table 20).
pub const DEVIATION_OUTER_HZ: f32 = 1800.0;

/// Inner C4FM deviation in Hz, symbols ±1 (TIA-102.BAAA-B §8.2, Table 20).
pub const DEVIATION_INNER_HZ: f32 = 600.0;

/// P25 channel bandwidth in Hz.
pub const CHANNEL_BANDWIDTH_HZ: u32 = 12_500;

/// Standard TIA-102 manufacturer ID ($00): the message uses the standard
/// layout for its opcode (TSBK: TIA-102.AABC-E §2.1; Link Control:
/// TIA-102.AABF-D §7.2). Shared by TSBKs and Link Control.
pub const MFID_STANDARD: u8 = 0x00;

/// Alternate standard TIA-102 manufacturer ID ($01), treated like $00.
///
/// Not spec-backed: AABC-E §2.1 assumes $00 for every message it defines
/// and says a message using another standard value, such as $01, states
/// so in its definition; none of AABC-E's TSBKs does. Treating $01 like
/// $00 is kept because it is harmless (no SRRCS TSBK carries $01).
pub const MFID_STANDARD_ALT: u8 = 0x01;

/// Motorola manufacturer ID ($90). In a TSBK the opcode selects a Motorola
/// message, not the standard message with the same opcode; in Link Control
/// it marks Motorola's group regroup voice channel user.
pub const MFID_MOTOROLA: u8 = 0x90;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbol_rate_is_4800() {
        assert_eq!(SYMBOL_RATE, 4800);
    }

    #[test]
    fn tsbk_bytes_matches_dibits() {
        // 48 dibits = 96 bits = 12 bytes
        assert_eq!(TSBK_DIBITS * 2 / 8, TSBK_BYTES);
    }

    #[test]
    fn frame_sync_fits_in_48_bits() {
        const { assert!(FRAME_SYNC < (1u64 << FRAME_SYNC_BITS)) };
    }
}
