//! Voice frame deinterleaver (zigzag descrambler).
//!
//! An IMBE voice frame consists of 72 dibits (144 bits). The bits are
//! interleaved across 8 chunks (u_0..u_7) using a zigzag pattern that
//! alternates between the high (MSB) and low (LSB) bit of each dibit,
//! stepping 3 dibits forward at each position.
//!
//! Chunk sizes: u_0=23, u_1=23, u_2=23, u_3=23, u_4=15, u_5=15, u_6=15, u_7=7.
//! Total: 144 bits = 72 dibits x 2 bits.

use crate::p25::soft::SoftDibit;
use crate::p25::types::Dibit;

/// Number of dibits in a single IMBE voice frame.
pub const VOICE_FRAME_DIBITS: usize = 72;

/// Descramble chunk `index` (0..8) from the given voice frame dibits.
///
/// Returns the chunk as a right-aligned integer: u_0..u_3 are 23 bits,
/// u_4..u_6 are 15 bits, and u_7 is 7 bits.
pub fn descramble(dibits: &[Dibit; VOICE_FRAME_DIBITS], index: usize) -> u32 {
    chunk_bits(index).fold(0u32, |word, bit| {
        (word << 1) | u32::from(bit.of(dibits[bit.dibit_index]))
    })
}

/// The reliability of every bit of chunk `index` (0..7), in levels (see
/// [`SoftDibit`]), taken through the same zigzag as [`descramble`].
///
/// `N` is the chunk's width, and `reliabilities[i]` belongs to bit `i` of
/// the descrambled word, bit 0 the least significant: the chunk is read
/// most significant bit first, so its k-th bit is bit `N − 1 − k`. PN
/// descrambling flips bits but not how sure they are, so the same
/// reliabilities hold after it.
pub fn reliabilities<const N: usize>(
    symbols: &[SoftDibit; VOICE_FRAME_DIBITS],
    index: usize,
) -> [f32; N] {
    debug_assert_eq!(
        chunk_bits(index).count(),
        N,
        "chunk u_{index} is not {N} bits wide"
    );
    let mut reliabilities = [0.0; N];
    for (position, bit) in chunk_bits(index).take(N).enumerate() {
        reliabilities[N - 1 - position] = bit_reliability(symbols[bit.dibit_index], bit.high);
    }
    reliabilities
}

/// The reliability of one bit of `symbol`: the most significant bit if
/// `high`, else the least significant.
///
/// The hard bit is the slicer's, which is calibrated from the frame sync,
/// while the soft level is measured from the nominal boundaries (0 and ±4
/// for the most significant bit, ±2 for the least). Near a boundary the
/// two can disagree; the bit is then undecided, reliability 0.
fn bit_reliability(symbol: SoftDibit, high: bool) -> f32 {
    let level = symbol.level();
    let hard = symbol.dibit().bits();
    // TIA-102.BAAA-B §8.2 Table 20: the most significant bit is 1 for the
    // negative symbols, the least significant bit is 1 for the outer ones.
    let (hard_bit, level_bit, reliability) = if high {
        (hard >> 1, level < 0.0, symbol.msb_reliability())
    } else {
        (hard & 1, level.abs() > 2.0, symbol.lsb_reliability())
    };
    if hard_bit == u8::from(level_bit) {
        reliability
    } else {
        0.0
    }
}

/// Where one chunk bit sits: a dibit and which of its two bits.
#[derive(Clone, Copy)]
struct BitPosition {
    /// The dibit's index within the frame.
    dibit_index: usize,
    /// The most significant bit if true, else the least significant.
    high: bool,
}

impl BitPosition {
    /// This bit of `dibit`.
    fn of(self, dibit: Dibit) -> u8 {
        if self.high {
            dibit.bits() >> 1
        } else {
            dibit.bits() & 1
        }
    }
}

/// The bits of chunk `index` (0..8) in the order they are read, most
/// significant first: each segment steps 3 dibits forward and alternates
/// between the high and low bit.
fn chunk_bits(index: usize) -> impl Iterator<Item = BitPosition> {
    debug_assert!(index < 8, "chunk index must be 0..8, got {index}");
    CHUNKS[index].iter().flat_map(|segment| {
        (0..segment.count).map(move |step| BitPosition {
            dibit_index: segment.start + 3 * step,
            high: segment.start_high == step.is_multiple_of(2),
        })
    })
}

/// A zigzag segment: starting dibit index, whether to start with the high
/// bit, and how many bits to extract.
#[derive(Clone, Copy)]
struct Segment {
    start: usize,
    start_high: bool,
    count: usize,
}

impl Segment {
    const fn hi(start: usize, count: usize) -> Self {
        Self {
            start,
            start_high: true,
            count,
        }
    }

    const fn lo(start: usize, count: usize) -> Self {
        Self {
            start,
            start_high: false,
            count,
        }
    }

    const fn empty() -> Self {
        Self {
            start: 0,
            start_high: false,
            count: 0,
        }
    }
}

/// Zigzag segment definitions for each chunk u_0 through u_7.
///
/// Each chunk is composed of 1 or 2 zigzag segments. The segments are
/// concatenated to form the complete chunk bits (MSB first).
const CHUNKS: [[Segment; 2]; 8] = [
    // u_0: 23 bits starting at dibit 0, high bit
    [Segment::hi(0, 23), Segment::empty()],
    // u_1: 1 bit from dibit 69 low, then 22 bits from dibit 0 low
    [Segment::lo(69, 1), Segment::lo(0, 22)],
    // u_2: 2 bits from dibit 66 low, then 21 bits from dibit 1 high
    [Segment::lo(66, 2), Segment::hi(1, 21)],
    // u_3: 3 bits from dibit 64 low, then 20 bits from dibit 1 low
    [Segment::lo(64, 3), Segment::lo(1, 20)],
    // u_4: 4 bits from dibit 61 low, then 11 bits from dibit 2 high
    [Segment::lo(61, 4), Segment::hi(2, 11)],
    // u_5: 13 bits from dibit 35 low, then 2 bits from dibit 2 low
    [Segment::lo(35, 13), Segment::lo(2, 2)],
    // u_6: 15 bits from dibit 8 low
    [Segment::lo(8, 15), Segment::empty()],
    // u_7: 7 bits from dibit 53 high
    [Segment::hi(53, 7), Segment::empty()],
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_dibit_visited_exactly_twice() {
        // Each dibit has 2 bits (hi and lo). All 144 bits across 72 dibits
        // must be extracted exactly once across all 8 chunks.
        let mut visited = [0u32; VOICE_FRAME_DIBITS];

        for chunk_segments in &CHUNKS {
            for segment in chunk_segments {
                if segment.count == 0 {
                    continue;
                }
                let mut idx = segment.start;
                for _ in 0..segment.count {
                    visited[idx] += 1;
                    idx += 3;
                }
            }
        }

        for (i, &count) in visited.iter().enumerate() {
            assert_eq!(count, 2, "dibit {i} visited {count} times, expected 2");
        }
    }

    #[test]
    fn chunk_sizes_correct() {
        let expected_sizes: [usize; 8] = [23, 23, 23, 23, 15, 15, 15, 7];

        for (i, expected) in expected_sizes.iter().enumerate() {
            let total: usize = CHUNKS[i].iter().map(|s| s.count).sum();
            assert_eq!(total, *expected, "chunk u_{i} size mismatch");
        }
    }

    #[test]
    fn total_bits_equals_144() {
        let total: usize = CHUNKS
            .iter()
            .flat_map(|segs| segs.iter())
            .map(|s| s.count)
            .sum();
        assert_eq!(total, 144);
    }

    #[test]
    fn descramble_all_zeros() {
        let dibits = [Dibit::new(0); VOICE_FRAME_DIBITS];
        for i in 0..8 {
            assert_eq!(descramble(&dibits, i), 0, "chunk u_{i} should be 0");
        }
    }

    #[test]
    fn descramble_all_ones() {
        // All dibits = 0b11, so both hi and lo bits are 1.
        let dibits = [Dibit::new(3); VOICE_FRAME_DIBITS];
        let expected: [u32; 8] = [
            (1 << 23) - 1, // u_0: 23 ones
            (1 << 23) - 1, // u_1: 23 ones
            (1 << 23) - 1, // u_2: 23 ones
            (1 << 23) - 1, // u_3: 23 ones
            (1 << 15) - 1, // u_4: 15 ones
            (1 << 15) - 1, // u_5: 15 ones
            (1 << 15) - 1, // u_6: 15 ones
            (1 << 7) - 1,  // u_7: 7 ones
        ];

        for (i, &expected_chunk) in expected.iter().enumerate() {
            assert_eq!(
                descramble(&dibits, i),
                expected_chunk,
                "chunk u_{i} all-ones mismatch"
            );
        }
    }

    #[test]
    fn no_bit_overlap_between_chunks() {
        // Set each dibit to a unique pattern and verify chunks don't share
        // the same bit extraction.
        // We verify this indirectly: if we set a single dibit to 0b11 and
        // all others to 0b00, exactly 2 chunks should have non-zero output
        // (one chunk gets the hi bit, another gets the lo bit).
        for target in 0..VOICE_FRAME_DIBITS {
            let mut dibits = [Dibit::new(0); VOICE_FRAME_DIBITS];
            dibits[target] = Dibit::new(3);

            let mut nonzero_chunks = 0;
            for i in 0..8 {
                if descramble(&dibits, i) != 0 {
                    nonzero_chunks += 1;
                }
            }
            assert_eq!(
                nonzero_chunks, 2,
                "dibit {target} should affect exactly 2 chunks"
            );
        }
    }

    #[test]
    fn u0_extracts_high_bits_from_stride_3() {
        // u_0 starts at dibit 0, high bit, stride 3, for 23 bits.
        // Set dibit 0 to 0b10 (hi=1, lo=0), all others to 0.
        let mut dibits = [Dibit::new(0); VOICE_FRAME_DIBITS];
        dibits[0] = Dibit::new(0b10); // hi=1

        let u0 = descramble(&dibits, 0);
        // u_0 MSB should be 1, all others 0.
        assert_eq!(u0, 1 << 22);
    }

    /// Reliabilities of chunk `index` as a vector, whatever its width.
    fn chunk_reliabilities(symbols: &[SoftDibit; VOICE_FRAME_DIBITS], index: usize) -> Vec<f32> {
        match index {
            0..=3 => reliabilities::<23>(symbols, index).to_vec(),
            4..=6 => reliabilities::<15>(symbols, index).to_vec(),
            _ => reliabilities::<7>(symbols, index).to_vec(),
        }
    }

    #[test]
    fn reliabilities_follow_the_bits_through_the_zigzag() {
        // One symbol at +0.5: its high bit (the sign) has reliability 0.5
        // and its low bit 1.5; every other bit sits at an ideal level,
        // reliability 1. Each must land where descramble puts that bit.
        let clean = [Dibit::new(0); VOICE_FRAME_DIBITS];
        for target in 0..VOICE_FRAME_DIBITS {
            let mut symbols = clean.map(SoftDibit::hard);
            symbols[target] = SoftDibit::new(Dibit::new(0b00), 0.5);
            for (high, expected) in [(true, 0.5), (false, 1.5)] {
                let mut flipped = clean;
                flipped[target] = Dibit::new(if high { 0b10 } else { 0b01 });
                let (index, bit) = (0..8)
                    .find_map(|index| {
                        let word = descramble(&flipped, index);
                        (word != 0).then(|| (index, word.trailing_zeros() as usize))
                    })
                    .unwrap();
                let reliabilities = chunk_reliabilities(&symbols, index);
                assert_eq!(reliabilities[bit], expected, "dibit {target}, u_{index}");
                let others = reliabilities.iter().enumerate().filter(|&(i, _)| i != bit);
                for (i, &reliability) in others {
                    let sure = reliability == 1.0 || reliability == 1.5 || reliability == 0.5;
                    assert!(sure, "dibit {target}: u_{index} bit {i} is {reliability}");
                }
            }
        }
    }

    #[test]
    fn a_bit_whose_level_contradicts_the_slicer_is_undecided() {
        // The slicer (calibrated from the sync) says 00, the level says
        // just below 0: the sign is undecided, the inner decision is not.
        let symbol = SoftDibit::new(Dibit::new(0b00), -0.2);
        assert_eq!(bit_reliability(symbol, true), 0.0);
        assert!((bit_reliability(symbol, false) - 1.8).abs() < 1e-6);
        // Outer by the slicer, inner by the level.
        let symbol = SoftDibit::new(Dibit::new(0b01), 1.9);
        assert_eq!(bit_reliability(symbol, false), 0.0);
        assert!((bit_reliability(symbol, true) - 1.9).abs() < 1e-6);
        // Agreeing levels keep their reliability, across ±π too.
        let symbol = SoftDibit::new(Dibit::new(0b11), -3.8);
        assert!((bit_reliability(symbol, true) - 0.2).abs() < 1e-6);
        assert!((bit_reliability(symbol, false) - 1.8).abs() < 1e-6);
    }
}
