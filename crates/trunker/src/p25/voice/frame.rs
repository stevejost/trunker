//! IMBE voice frame decoder.
//!
//! Decodes a single IMBE voice frame from 72 interleaved, PN-scrambled
//! dibits into 8 data chunks (u_0..u_7) totaling 88 bits of IMBE data.
//!
//! The decoding pipeline for each frame:
//! 1. Zigzag deinterleave to extract coded chunks
//! 2. Golay(23,12) decode u_0 to recover the 12-bit PN seed
//! 3. Generate PN sequence and XOR-descramble u_1..u_6
//! 4. Golay(23,12) decode u_1..u_3 (higher-priority voice data)
//! 5. Hamming(15,11) decode u_4..u_6 (lower-priority voice data)
//! 6. u_7 passes through unprotected (7 bits)
//!
//! # Soft decisions (#167)
//!
//! The default is [`VoiceDecoding::Hard`]. With [`VoiceDecoding::Soft`]
//! (the bench's `voice.soft_decision`), steps 2, 4 and 5 use Chase-2
//! decoding: each bit's reliability comes from its symbol's soft level,
//! through the same zigzag as the bit itself. The error count of a chunk
//! is still the Hamming distance from the received hard word to the chosen
//! codeword, so the vocoder's repeat and mute rules (TIA-102.BABA Eqs
//! 96–98) read it as before. Per chunk it is never below the hard
//! decoder's count, and a chunk whose received word is a codeword decodes
//! to that codeword with no errors either way. Above the guaranteed radius
//! (3 for Golay, 1 for Hamming), where the hard decoder can only report
//! its wrong guess as 3 or 1 errors, the soft decoder reports up to 7 or 5.
//!
//! Per frame the total can fall: a different u_0 is a different PN seed,
//! so u_1..u_6 are descrambled, and counted, differently. Soft voice
//! decoding stays off by default until real-signal evidence shows the
//! frames it changes are more often right (#167).

use super::descramble::{self, VOICE_FRAME_DIBITS};
use super::pn::PseudoRandom;
use crate::p25::coding::{golay, hamming};
use crate::p25::soft::SoftDibit;
use crate::p25::types::Dibit;

/// How the voice frame FEC decides each chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VoiceDecoding {
    /// Chase-2 on the symbols' soft levels (#167). Bench only, for A/B
    /// (`voice.soft_decision`, docs/TUNING.md).
    Soft,
    /// Hard decisions only: the slicer's dibits. The default.
    #[default]
    Hard,
}

/// Decoded IMBE voice frame containing 88 bits of voice data.
#[derive(Clone, Debug)]
pub struct VoiceFrame {
    /// Data chunks u_0 through u_7.
    ///
    /// - u_0..u_3: 12 bits each (Golay-decoded)
    /// - u_4..u_6: 11 bits each (Hamming-decoded)
    /// - u_7: 7 bits (unprotected)
    pub chunks: [u32; 8],

    /// Bit errors in each chunk u_0 through u_6: the Hamming distance from
    /// the received word to the decoded codeword (at most 3 per Golay and
    /// 1 per Hamming chunk decoded hard, 7 and 5 decoded soft).
    ///
    /// u_7 has no FEC so it is not included.
    pub errors: [usize; 7],
}

impl VoiceFrame {
    /// Decode a voice frame from 72 coded, PN-scrambled, interleaved
    /// symbols, deciding each chunk as `decoding` says.
    ///
    /// Returns the decoded frame with IMBE data chunks and error counts.
    /// Decoding cannot fail: Golay (23,12) and Hamming (15,11) are perfect
    /// codes, so every received word decodes to some codeword. Frames with
    /// more errors than the codes correct carry high error counts, which
    /// the vocoder's repeat and mute rules act on (TIA-102.BABA).
    pub fn decode(symbols: &[SoftDibit; VOICE_FRAME_DIBITS], decoding: VoiceDecoding) -> Self {
        let dibits = symbols.map(SoftDibit::dibit);
        let chunk = ChunkDecoder {
            symbols,
            dibits: &dibits,
            decoding,
        };
        let mut chunks = [0u32; 8];
        let mut errors = [0usize; 7];

        // Step 1: Decode u_0 (no PN scrambling) to get the 12-bit PN seed.
        let (seed, err) = chunk.golay(0, 0);
        chunks[0] = u32::from(seed);
        errors[0] = err;

        // Step 2: Initialize PN generator from the seed.
        let mut pn = PseudoRandom::new(seed);

        // Step 3: Decode u_1..u_3 (Golay-protected, PN-scrambled).
        for index in 1..=3 {
            let (data, err) = chunk.golay(index, pn.next_23());
            chunks[index] = u32::from(data);
            errors[index] = err;
        }

        // Step 4: Decode u_4..u_6 (Hamming-protected, PN-scrambled).
        for index in 4..=6 {
            let (data, err) = chunk.hamming(index, pn.next_15());
            chunks[index] = u32::from(data);
            errors[index] = err;
        }

        // Step 5: u_7 is unprotected (7 bits, no FEC, no PN).
        chunks[7] = descramble::descramble(&dibits, 7);

        Self { chunks, errors }
    }

    /// Total number of FEC errors corrected across all protected chunks.
    pub fn total_errors(&self) -> usize {
        self.errors.iter().sum()
    }

    /// Whether the frame's 88 bits, after FEC, are one of the fixed
    /// vectors in [`TRANSMITTER_FILL_VECTORS`]. The error counts are not
    /// checked: a channel error can cancel one of the pattern's own.
    pub fn is_transmitter_fill(&self) -> bool {
        TRANSMITTER_FILL_VECTORS.contains(&self.chunks)
    }
}

/// The `D80` fill vector `D800000000000000000000` (#221), as chunks
/// u_0..u_7: b0 = 216, the TIA-102.BAAA-B §3 silence value (216 to 219),
/// every other bit 0. A clean encoding: it nearly always arrives with no
/// bit errors.
pub const D80_FILL: [u32; 8] = [0xD80, 0, 0, 0, 0, 0, 0, 0];

/// The `FC0` fill vector `FC00000000000000000000` (#221), as chunks
/// u_0..u_7: b0 = 252, reserved in TIA-102.BAAA-B §3 and invalid in
/// TIA-102.BABA-A §6.1. Its received bits are the same on every
/// recording and are no IMBE codeword: they decode to this vector with
/// every Golay and Hamming word at its correction limit (15 bits), which
/// channel noise cannot do frame after frame.
pub const FC0_FILL: [u32; 8] = [0xFC0, 0, 0, 0, 0, 0, 0, 0];

/// The fixed vectors SRRCS (Motorola ASTRO 25 simulcast) sends to fill
/// out the last LDU of a transmission (#221): [`D80_FILL`] and
/// [`FC0_FILL`].
///
/// TIA-102.BAAA-B §7.2.3: at the end of a voice message the transmitter
/// completes the LDU "by encoding silence for the voice". SRRCS mostly
/// does that with ordinary low-level voice frames, but 15 to 35% of its
/// clear transmissions in our recordings end with zero to two `D80`
/// frames, then usually `FC0` frames, up to the LDU's ninth frame. A
/// frame matches either vector wherever it is: the order is not checked.
///
/// Only these two measured vectors are listed. Other systems may fill
/// differently; this is deliberately not every b0 ≥ 208.
pub const TRANSMITTER_FILL_VECTORS: [[u32; 8]; 2] = [D80_FILL, FC0_FILL];

/// Decodes the FEC-protected chunks of one voice frame.
struct ChunkDecoder<'a> {
    /// The frame's symbols, for the bit reliabilities.
    symbols: &'a [SoftDibit; VOICE_FRAME_DIBITS],
    /// The frame's hard decisions.
    dibits: &'a [Dibit; VOICE_FRAME_DIBITS],
    /// Soft or hard decisions.
    decoding: VoiceDecoding,
}

impl ChunkDecoder<'_> {
    /// Golay (23,12) decode chunk `index` after XOR with the PN `mask`:
    /// `(data, errors)`.
    fn golay(&self, index: usize, mask: u32) -> (u16, usize) {
        let word = descramble::descramble(self.dibits, index) ^ mask;
        match self.decoding {
            VoiceDecoding::Soft => golay::standard::decode_soft(
                word,
                &descramble::reliabilities::<{ golay::standard::CODEWORD_BITS }>(
                    self.symbols,
                    index,
                ),
            ),
            VoiceDecoding::Hard => golay::standard::decode(word),
        }
    }

    /// Hamming (15,11) decode chunk `index` after XOR with the PN `mask`:
    /// `(data, errors)`.
    fn hamming(&self, index: usize, mask: u32) -> (u16, usize) {
        // A Hamming chunk and its mask are 15 bits wide, so the cast keeps
        // every bit.
        let word = (descramble::descramble(self.dibits, index) ^ mask) as u16;
        match self.decoding {
            VoiceDecoding::Soft => hamming::standard::decode_soft(
                word,
                &descramble::reliabilities::<{ hamming::standard::CODEWORD_BITS }>(
                    self.symbols,
                    index,
                ),
            ),
            VoiceDecoding::Hard => hamming::standard::decode(word),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::coding::{golay, hamming};
    use crate::p25::soft::ideal_level;
    use crate::p25::voice::pn::PseudoRandom;

    /// Both decodings, for behaviour they share.
    const DECODINGS: [VoiceDecoding; 2] = [VoiceDecoding::Soft, VoiceDecoding::Hard];

    /// Decode `dibits` with every symbol at its ideal level: all bits
    /// equally reliable.
    fn decode(dibits: &[Dibit; VOICE_FRAME_DIBITS], decoding: VoiceDecoding) -> VoiceFrame {
        VoiceFrame::decode(&dibits.map(SoftDibit::hard), decoding)
    }

    /// Build a clean (error-free) voice frame from known chunk values.
    ///
    /// This reverses the decode pipeline: encode chunks with FEC, apply PN
    /// scrambling, and interleave into 72 dibits.
    fn build_test_frame(data_chunks: &[u32; 8]) -> [Dibit; VOICE_FRAME_DIBITS] {
        scramble_into_dibits(&build_coded_chunks(data_chunks))
    }

    /// Encode chunks with FEC and PN scrambling, before interleaving.
    fn build_coded_chunks(data_chunks: &[u32; 8]) -> [u32; 8] {
        let seed = data_chunks[0] as u16;
        let mut pn = PseudoRandom::new(seed);

        // Encode each chunk with FEC and apply PN scrambling.
        let mut coded = [0u32; 8];

        // u_0: Golay encode, no PN
        coded[0] = golay::standard::encode(seed);

        // u_1..u_3: Golay encode, then XOR with PN
        for i in 1..=3 {
            let golay_coded = golay::standard::encode(data_chunks[i] as u16);
            coded[i] = golay_coded ^ pn.next_23();
        }

        // u_4..u_6: Hamming encode, then XOR with PN
        for i in 4..=6 {
            let hamming_coded = hamming::standard::encode(data_chunks[i] as u16);
            coded[i] = hamming_coded as u32 ^ pn.next_15();
        }

        // u_7: no FEC, no PN
        coded[7] = data_chunks[7];
        coded
    }

    /// Reverse the zigzag interleave: place coded bits into dibit positions.
    fn scramble_into_dibits(coded: &[u32; 8]) -> [Dibit; VOICE_FRAME_DIBITS] {
        // Track hi and lo bits separately for each dibit position.
        let mut hi_bits = [0u8; VOICE_FRAME_DIBITS];
        let mut lo_bits = [0u8; VOICE_FRAME_DIBITS];

        // Chunk bit widths
        let widths = [23, 23, 23, 23, 15, 15, 15, 7];

        // Zigzag segments matching descramble.rs CHUNKS table
        let segments: [&[(usize, bool, usize)]; 8] = [
            &[(0, true, 23)],
            &[(69, false, 1), (0, false, 22)],
            &[(66, false, 2), (1, true, 21)],
            &[(64, false, 3), (1, false, 20)],
            &[(61, false, 4), (2, true, 11)],
            &[(35, false, 13), (2, false, 2)],
            &[(8, false, 15)],
            &[(53, true, 7)],
        ];

        for (chunk_idx, chunk_segments) in segments.iter().enumerate() {
            let chunk_val = coded[chunk_idx];
            let width = widths[chunk_idx];
            let mut bit_pos = width; // count down from MSB

            for &(start, start_high, count) in *chunk_segments {
                let mut dibit_idx = start;
                let mut use_high = start_high;

                for _ in 0..count {
                    bit_pos -= 1;
                    let bit = ((chunk_val >> bit_pos) & 1) as u8;

                    if use_high {
                        hi_bits[dibit_idx] = bit;
                    } else {
                        lo_bits[dibit_idx] = bit;
                    }

                    dibit_idx += 3;
                    use_high = !use_high;
                }
            }
        }

        // Combine hi and lo bits into dibits.
        let mut dibits = [Dibit::new(0); VOICE_FRAME_DIBITS];
        for i in 0..VOICE_FRAME_DIBITS {
            dibits[i] = Dibit::new((hi_bits[i] << 1) | lo_bits[i]);
        }
        dibits
    }

    #[test]
    fn decode_clean_frame_all_zeros() {
        let data = [0u32; 8];
        let dibits = build_test_frame(&data);
        for decoding in DECODINGS {
            let frame = decode(&dibits, decoding);
            for i in 0..8 {
                assert_eq!(frame.chunks[i], 0, "chunk u_{i} should be 0");
            }
            assert_eq!(frame.total_errors(), 0);
        }
    }

    #[test]
    fn decode_clean_frame_known_data() {
        let data = [
            0x123, // u_0: 12-bit seed (also PN seed)
            0x456, // u_1: 12-bit Golay data
            0x789, // u_2: 12-bit Golay data
            0xABC, // u_3: 12-bit Golay data
            0x3FF, // u_4: 11-bit Hamming data
            0x555, // u_5: 11-bit Hamming data
            0x000, // u_6: 11-bit Hamming data
            0x7F,  // u_7: 7-bit unprotected
        ];
        let dibits = build_test_frame(&data);
        for decoding in DECODINGS {
            let frame = decode(&dibits, decoding);
            for (i, (&got, &want)) in frame.chunks.iter().zip(&data).enumerate() {
                assert_eq!(
                    got, want,
                    "chunk u_{i} mismatch: got {got:#X}, expected {want:#X}"
                );
            }
            assert_eq!(frame.total_errors(), 0);
        }
    }

    #[test]
    fn decode_frame_with_single_bit_errors() {
        let data = [0x100, 0x200, 0x300, 0x400, 0x100, 0x200, 0x300, 0x55];
        let mut dibits = build_test_frame(&data);

        // Flip one bit in some dibits (simulating channel errors).
        // Golay and Hamming can correct 1-bit errors.
        dibits[0] = Dibit::new(dibits[0].bits() ^ 1);
        dibits[10] = Dibit::new(dibits[10].bits() ^ 2);

        for decoding in DECODINGS {
            let frame = decode(&dibits, decoding);
            // Even with bit errors, the data should decode correctly.
            for (i, (&got, &want)) in frame.chunks.iter().zip(&data).enumerate() {
                assert_eq!(got, want, "chunk u_{i} mismatch after error correction");
            }
            // Should have some corrected errors
            assert!(frame.total_errors() > 0);
        }
    }

    #[test]
    fn decode_corrects_every_three_bit_error_in_golay_chunks() {
        // Every pattern of up to 3 errors in a Golay chunk must decode to
        // the sent frame (#146). A wrong u_0 would also garble u_1..u_6,
        // since u_0 seeds their PN descrambling.
        let data = [0x9C4, 0x456, 0x789, 0xABC, 0x3FF, 0x555, 0x001, 0x2A];
        let clean = build_coded_chunks(&data);
        let patterns = (0..1u32 << 23).filter(|pattern| pattern.count_ones() <= 3);
        for pattern in patterns {
            for chunk in [0, 3] {
                let mut coded = clean;
                coded[chunk] ^= pattern;
                let dibits = scramble_into_dibits(&coded);
                for decoding in DECODINGS {
                    let frame = decode(&dibits, decoding);
                    assert_eq!(frame.chunks, data);
                    assert_eq!(
                        frame.errors[chunk],
                        pattern.count_ones() as usize,
                        "u_{chunk}, error pattern {pattern:#025b}, {decoding:?}"
                    );
                    assert_eq!(frame.total_errors(), pattern.count_ones() as usize);
                }
            }
        }
    }

    #[test]
    fn decode_never_fails_on_noise() {
        // Golay (23,12) and Hamming (15,11) are perfect codes: any 72
        // dibits decode, with at most 3 errors per Golay chunk and 1 per
        // Hamming chunk.
        let mut dibits = [Dibit::new(0); VOICE_FRAME_DIBITS];
        for (index, dibit) in dibits.iter_mut().enumerate() {
            *dibit = Dibit::new((index * 7 + index / 5) as u8 & 0b11);
        }
        let frame = decode(&dibits, VoiceDecoding::Hard);
        assert!(frame.errors[..4].iter().all(|&errors| errors <= 3));
        assert!(frame.errors[4..].iter().all(|&errors| errors <= 1));
        // Chase-2 flips at most 4 more bits than the hard decoder's radius.
        let frame = decode(&dibits, VoiceDecoding::Soft);
        assert!(frame.errors[..4].iter().all(|&errors| errors <= 7));
        assert!(frame.errors[4..].iter().all(|&errors| errors <= 5));
    }

    #[test]
    fn decode_preserves_u7_unprotected() {
        // u_7 has no FEC or PN, so it should pass through directly.
        for val in [0u32, 0x55, 0x7F] {
            let mut data = [0u32; 8];
            data[7] = val;
            let dibits = build_test_frame(&data);
            for decoding in DECODINGS {
                let frame = decode(&dibits, decoding);
                assert_eq!(frame.chunks[7], val, "u_7 should be {val:#X}");
            }
        }
    }

    #[test]
    fn total_errors_sums_all_chunks() {
        let data = [0u32; 8];
        let dibits = build_test_frame(&data);
        let frame = decode(&dibits, VoiceDecoding::Soft);
        assert_eq!(frame.total_errors(), 0);
        assert_eq!(frame.total_errors(), frame.errors.iter().sum::<usize>());
    }

    #[test]
    fn seed_determines_pn_sequence() {
        // Two frames with different seeds should produce different PN masks,
        // so the same coded u_1 bits would decode to different data.
        let data_a = [0x001, 0x100, 0, 0, 0, 0, 0, 0];
        let data_b = [0x002, 0x100, 0, 0, 0, 0, 0, 0];

        let dibits_a = build_test_frame(&data_a);
        let dibits_b = build_test_frame(&data_b);

        let frame_a = decode(&dibits_a, VoiceDecoding::Soft);
        let frame_b = decode(&dibits_b, VoiceDecoding::Soft);

        assert_eq!(frame_a.chunks[0], 0x001);
        assert_eq!(frame_b.chunks[0], 0x002);
        assert_eq!(frame_a.chunks[1], 0x100);
        assert_eq!(frame_b.chunks[1], 0x100);
    }

    /// Where bit `bit` (bit 0 the least significant) of coded chunk
    /// `chunk` lands: its dibit, and whether it is that dibit's high bit.
    fn bit_location(chunk: usize, bit: u32) -> (usize, bool) {
        let clean = scramble_into_dibits(&[0; 8]);
        let mut coded = [0u32; 8];
        coded[chunk] = 1 << bit;
        let flipped = scramble_into_dibits(&coded);
        let index = (0..VOICE_FRAME_DIBITS)
            .find(|&index| flipped[index] != clean[index])
            .unwrap();
        (index, flipped[index].bits() & 0b10 != 0)
    }

    /// `symbol` moved to 0.1 level from the boundary of its high or low
    /// bit, on its own side: the slicer's decision stands, but barely.
    fn weaken(symbol: SoftDibit, high: bool) -> SoftDibit {
        let level = symbol.level();
        let magnitude: f32 = match (high, level.abs() > 2.0) {
            // The sign flips at 0 for ±1 and at ±4 for ±3.
            (true, false) => 0.1,
            (true, true) => 3.9,
            // Inner or outer flips at ±2.
            (false, false) => 1.9,
            (false, true) => 2.1,
        };
        SoftDibit::new(symbol.dibit(), magnitude.copysign(level))
    }

    /// The frame for `data` with `bits` of coded chunk `chunk` flipped,
    /// and the symbols carrying those bits weakened.
    fn frame_with_weak_errors(data: &[u32; 8], chunk: usize, bits: &[u32]) -> [SoftDibit; 72] {
        let mut coded = build_coded_chunks(data);
        for &bit in bits {
            coded[chunk] ^= 1 << bit;
        }
        let mut symbols = scramble_into_dibits(&coded).map(SoftDibit::hard);
        for &bit in bits {
            let (index, high) = bit_location(chunk, bit);
            symbols[index] = weaken(symbols[index], high);
        }
        symbols
    }

    #[test]
    fn soft_decisions_correct_four_weak_errors_in_a_golay_chunk() {
        let data = [0x9C4, 0x456, 0x789, 0xABC, 0x3FF, 0x555, 0x001, 0x2A];
        let symbols = frame_with_weak_errors(&data, 1, &[2, 9, 15, 21]);

        let soft = VoiceFrame::decode(&symbols, VoiceDecoding::Soft);
        assert_eq!(soft.chunks, data);
        // The count is the distance from the received word: all 4 flips.
        assert_eq!(soft.errors, [0, 4, 0, 0, 0, 0, 0]);

        // Beyond its radius the hard decoder picks a wrong codeword, 3
        // bits away, and reports 3 errors.
        let hard = VoiceFrame::decode(&symbols, VoiceDecoding::Hard);
        assert_ne!(hard.chunks[1], data[1]);
        assert_eq!(hard.errors, [0, 3, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn soft_decisions_correct_the_pn_seed_and_so_the_whole_frame() {
        // u_0 seeds the PN of u_1..u_6: a wrong hard u_0 garbles them all.
        let data = [0x123, 0x456, 0x789, 0xABC, 0x3FF, 0x555, 0x001, 0x2A];
        let symbols = frame_with_weak_errors(&data, 0, &[0, 7, 13, 22]);

        let soft = VoiceFrame::decode(&symbols, VoiceDecoding::Soft);
        assert_eq!(soft.chunks, data);
        assert_eq!(soft.errors, [4, 0, 0, 0, 0, 0, 0]);
        let hard = VoiceFrame::decode(&symbols, VoiceDecoding::Hard);
        assert_ne!(hard.chunks[0], data[0]);
    }

    #[test]
    fn soft_decisions_correct_two_weak_errors_in_a_hamming_chunk_against_a_sure_bit() {
        let data = [0x9C4, 0x456, 0x789, 0xABC, 0x3FF, 0x555, 0x001, 0x2A];
        let mut symbols = frame_with_weak_errors(&data, 5, &[3, 11]);

        // Beyond its radius the hard decoder flips one more bit, to a
        // wrong codeword 1 bit away.
        let hard = VoiceFrame::decode(&symbols, VoiceDecoding::Hard);
        assert_ne!(hard.chunks[5], data[5]);
        assert_eq!(hard.errors, [0, 0, 0, 0, 0, 1, 0]);

        // With every other bit as sure as that one, the override margin
        // keeps the hard decode: two bits at 0.1 against one at 1 is not
        // enough (OVERRIDE_MARGIN in coding/chase.rs).
        let soft = VoiceFrame::decode(&symbols, VoiceDecoding::Soft);
        assert_eq!(soft.chunks, hard.chunks);

        // When the bit the hard decoder flips is as sure as a bit can be,
        // Chase-2 overrules it, and counts the two real errors.
        // u_5's PN mask follows those of u_1..u_3 and u_4.
        let mut pn = PseudoRandom::new(data[0] as u16);
        for _ in 1..=3 {
            pn.next_23();
        }
        pn.next_15();
        let received = descramble::descramble(&symbols.map(SoftDibit::dibit), 5) ^ pn.next_15();
        let corrected = hamming::standard::encode(hard.chunks[5] as u16) as u32;
        let flipped_bit = (received ^ corrected).trailing_zeros();
        let (index, high) = bit_location(5, flipped_bit);
        let sign = symbols[index].level().signum();
        // ±2 is 2 levels from the sign boundaries; 0 and ±4 are 2 levels
        // from the inner/outer boundary.
        let sure = match (high, symbols[index].level().abs() > 2.0) {
            (true, _) => 2.0,
            (false, false) => 0.0,
            (false, true) => 4.0,
        };
        symbols[index] = SoftDibit::new(symbols[index].dibit(), sign * sure);

        let soft = VoiceFrame::decode(&symbols, VoiceDecoding::Soft);
        assert_eq!(soft.chunks, data);
        assert_eq!(soft.errors, [0, 0, 0, 0, 0, 2, 0]);
    }

    #[test]
    fn errors_on_confident_bits_are_left_to_the_hard_decoder() {
        // The same four errors on fully reliable symbols: nothing marks
        // them, so Chase-2 keeps the hard decode.
        let data = [0x9C4, 0x456, 0x789, 0xABC, 0x3FF, 0x555, 0x001, 0x2A];
        let mut coded = build_coded_chunks(&data);
        coded[1] ^= (1 << 2) | (1 << 9) | (1 << 15) | (1 << 21);
        let symbols = scramble_into_dibits(&coded).map(SoftDibit::hard);
        let soft = VoiceFrame::decode(&symbols, VoiceDecoding::Soft);
        let hard = VoiceFrame::decode(&symbols, VoiceDecoding::Hard);
        assert_eq!(soft.chunks, hard.chunks);
        assert_eq!(soft.errors, hard.errors);
    }

    /// Deterministic xorshift for the noisy-frame test.
    fn next_random(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn soft_error_counts_never_fall_below_hard_and_clean_frames_agree() {
        // Random levels: each symbol near a random ideal level, with the
        // slicer's decision from the nominal thresholds.
        let mut state = 0x9E37_79B9_7F4A_7C15;
        let mut overrides = 0;
        for _ in 0..2000 {
            let symbols: [SoftDibit; VOICE_FRAME_DIBITS] = std::array::from_fn(|_| {
                let random = next_random(&mut state);
                let sent = ideal_level(Dibit::new((random & 0b11) as u8));
                let noise = ((random >> 8) % 2001) as f32 / 1000.0 - 1.0;
                let level = sent + 1.6 * noise;
                let dibit = match level {
                    l if l > 2.0 => 0b01,
                    l if l > 0.0 => 0b00,
                    l if l > -2.0 => 0b10,
                    _ => 0b11,
                };
                SoftDibit::new(Dibit::new(dibit), level)
            });
            let soft = VoiceFrame::decode(&symbols, VoiceDecoding::Soft);
            let hard = VoiceFrame::decode(&symbols, VoiceDecoding::Hard);
            // Per chunk only while both read the same words: a different
            // u_0 seeds a different PN mask for u_1..u_6.
            let same_seed = soft.chunks[0] == hard.chunks[0];
            let compared = if same_seed { 7 } else { 1 };
            for chunk in 0..compared {
                assert!(soft.errors[chunk] >= hard.errors[chunk], "u_{chunk}");
            }
            assert_eq!(soft.total_errors() == 0, hard.total_errors() == 0);
            if soft.total_errors() == 0 {
                assert_eq!(soft.chunks, hard.chunks);
            }
            overrides += usize::from(soft.chunks != hard.chunks);
        }
        // The noise is heavy enough that Chase-2 overrules some frames.
        assert!(overrides > 0);
    }

    /// The 72 received dibits of an `FC0` fill frame (#221), identical on
    /// three SRRCS recordings made on different days.
    const FC0_FILL_DIBITS: &str =
        "123330322112232301110202320001030010213322111022030120002100130010010110";

    #[test]
    fn the_fc0_fill_decodes_with_every_word_at_its_limit() {
        let dibits: [Dibit; VOICE_FRAME_DIBITS] =
            std::array::from_fn(|index| Dibit::new(FC0_FILL_DIBITS.as_bytes()[index] - b'0'));
        let frame = decode(&dibits, VoiceDecoding::Hard);
        assert_eq!(frame.chunks, FC0_FILL);
        assert_eq!(frame.errors, [3, 3, 3, 3, 1, 1, 1]);
        assert!(frame.is_transmitter_fill());
    }

    #[test]
    fn only_the_two_fill_vectors_are_fill() {
        for vector in TRANSMITTER_FILL_VECTORS {
            let frame = decode(&build_test_frame(&vector), VoiceDecoding::Hard);
            assert_eq!(frame.errors, [0; 7]);
            assert!(frame.is_transmitter_fill(), "{vector:X?}");
        }
        // The BABA-A erasure (b0 = 240), the other silence values, and a
        // fill vector with one more bit set are not fill.
        for vector in [
            [0xF00, 0, 0, 0, 0, 0, 0, 0],
            [0xD80, 0, 0, 0, 0, 0, 0, 0b010],
            [0xDC0, 0, 0, 0, 0, 0, 0, 0],
            [0xFC0, 0, 0, 0, 0, 0, 0, 1],
            [0xFC0, 0, 0, 0, 1, 0, 0, 0],
        ] {
            let frame = decode(&build_test_frame(&vector), VoiceDecoding::Hard);
            assert!(!frame.is_transmitter_fill(), "{vector:X?}");
        }
    }
}
