//! Golay error-correcting codes for P25 voice and header decoding.
//!
//! Implements three variants:
//! - **Standard (23,12,7)**: Corrects every pattern of up to 3 bit errors
//!   with a complete 2048-entry syndrome table. Used for IMBE voice frame
//!   chunks u_0 through u_3.
//! - **Extended (24,12,8)**: Corrects up to 3 bit errors. Used for TDULC
//!   header words.
//! - **Shortened (18,6,8)**: Corrects up to 3 bit errors. Used for HDU header
//!   words and voice extra (LC/CC) hexbit words.
//!
//! The generator polynomial for these codes is:
//! g(x) = x^11 + x^10 + x^6 + x^5 + x^4 + x^2 + 1
//!
//! Decoding algorithms are derived from Hankerson et al (2000), Roman (1992),
//! and Lee et al (2013).

/// Compute the GF(2) dot product of a binary vector with each row of a
/// matrix, shifting each resulting bit into the LSB of an accumulator.
///
/// This performs the vector-matrix multiplication **v** * **M**^T over GF(2),
/// where `word` is the input vector and `matrix` contains the rows of **M**.
/// It is a `const fn` so the syndrome table can be built at compile time.
const fn gf2_matrix_multiply(word: u32, matrix: &[u32]) -> u16 {
    let mut accumulator = 0u16;
    let mut row = 0;
    while row < matrix.len() {
        let bit = ((word & matrix[row]).count_ones() & 1) as u16;
        accumulator = (accumulator << 1) | bit;
        row += 1;
    }
    accumulator
}

/// Encoding and decoding of the (23, 12, 7) standard Golay code.
///
/// Corrects every pattern of up to 3 bit errors. The code is *perfect*:
/// every 23-bit word lies within distance 3 of exactly one codeword, so
/// decoding never fails. Four or more errors decode to the wrong codeword
/// with an error count of 3 or less; the IMBE repeat and mute rules
/// (TIA-102.BABA) are what catch those frames.
/// Used for IMBE voice frame chunks u_0 through u_3.
pub mod standard {
    use super::*;

    /// Number of bits in a codeword.
    const CODEWORD_BITS: u32 = 23;

    /// Number of parity bits, which is also the syndrome width.
    const PARITY_BITS: u32 = 11;

    /// Number of distinct syndromes: 2^11 = 2048.
    ///
    /// Equal to the number of error patterns of weight 0 to 3
    /// (1 + 23 + 253 + 1771), which is what makes the code perfect.
    const SYNDROME_COUNT: usize = 1 << PARITY_BITS;

    /// Encode the given 12 data bits into a 23-bit codeword.
    ///
    /// The input must have only the 12 least significant bits set.
    /// Returns the systematic codeword: `[data (12 bits) | parity (11 bits)]`.
    pub fn encode(data: u16) -> u32 {
        debug_assert!(data >> 12 == 0, "data must be 12 bits, got {data:#X}");
        let parity = gf2_matrix_multiply(data as u32, &PARITY_GENERATOR_32);
        ((data as u32) << PARITY_BITS) | parity as u32
    }

    /// Decode the given 23-bit word to the nearest codeword.
    ///
    /// Returns `(data, error_count)`, where `data` is the 12 recovered data
    /// bits and `error_count` (0 to 3) is the number of bits corrected.
    /// Every pattern of 3 or fewer errors is corrected exactly; 4 or more
    /// errors give a wrong codeword (see the module notes).
    pub fn decode(word: u32) -> (u16, usize) {
        debug_assert!(
            word >> CODEWORD_BITS == 0,
            "word must be 23 bits, got {word:#X}"
        );
        // The syndrome has 11 bits, so the index is always in bounds.
        let error = COSET_LEADERS[syndrome(word) as usize];
        let corrected = word ^ error;
        (
            (corrected >> PARITY_BITS) as u16,
            error.count_ones() as usize,
        )
    }

    /// Soft-decision (Chase-2) decode of a 23-bit word.
    ///
    /// `reliabilities[i]` is the reliability of bit `i` of `word` (bit 0 is
    /// the least significant, the last parity bit); larger is more
    /// reliable, on any linear scale such as |soft level|. Negative and
    /// NaN values count as 0. The search is in the `chase` module.
    ///
    /// Returns `(data, error_count)` like [`decode`]. `error_count` is the
    /// Hamming distance from `word` to the chosen codeword, 0 to 7. It is
    /// never below the hard decoder's count, and it exceeds 3 exactly when
    /// the result differs from [`decode`]'s, so the IMBE repeat and mute
    /// rules (TIA-102.BABA) still see every bit that was changed.
    pub fn decode_soft(word: u32, reliabilities: &[f32; CODEWORD_BITS as usize]) -> (u16, usize) {
        debug_assert!(
            word >> CODEWORD_BITS == 0,
            "word must be 23 bits, got {word:#X}"
        );
        let (codeword, error_count) =
            super::super::chase::decode(word, reliabilities, nearest_codeword);
        ((codeword >> PARITY_BITS) as u16, error_count)
    }

    /// The codeword nearest to a 23-bit word (at most 3 bits away).
    pub(in crate::p25::coding) fn nearest_codeword(word: u32) -> u32 {
        word ^ COSET_LEADERS[syndrome(word) as usize]
    }

    /// Compute the 11-bit syndrome s = word * **H**^T.
    const fn syndrome(word: u32) -> u16 {
        gf2_matrix_multiply(word, &PARITY_CHECK)
    }

    /// The error pattern of weight 0 to 3 for each syndrome.
    ///
    /// Indexed by syndrome. Since the code is perfect, every one of the
    /// 2048 syndromes has exactly one such pattern (its coset leader).
    static COSET_LEADERS: [u32; SYNDROME_COUNT] = build_coset_leaders();

    /// Build the coset leader table by visiting every error pattern of
    /// weight 1 to 3. The weight-0 pattern is the table's zero default.
    ///
    /// The loops run `first <= second <= third`, so equal indices give the
    /// weight-1 and weight-2 patterns; repeats store the same entry again.
    const fn build_coset_leaders() -> [u32; SYNDROME_COUNT] {
        let mut table = [0u32; SYNDROME_COUNT];
        let mut first = 0;
        while first < CODEWORD_BITS {
            let mut second = first;
            while second < CODEWORD_BITS {
                let mut third = second;
                while third < CODEWORD_BITS {
                    let pattern = (1 << first) | (1 << second) | (1 << third);
                    table[syndrome(pattern) as usize] = pattern;
                    third += 1;
                }
                second += 1;
            }
            first += 1;
        }
        table
    }

    /// Transpose of the generator parity submatrix **A**^T (as u32).
    const PARITY_GENERATOR_32: [u32; 11] = [
        0b101001001111,
        0b111101101000,
        0b011110110100,
        0b001111011010,
        0b000111101101,
        0b101010111001,
        0b111100010011,
        0b110111000110,
        0b011011100011,
        0b100100111110,
        0b010010011111,
    ];

    /// Parity-check matrix **H** = [**A**^T | **I**].
    ///
    /// Used to compute syndromes: s = word * **H**^T.
    const PARITY_CHECK: [u32; 11] = [
        0b10100100111110000000000,
        0b11110110100001000000000,
        0b01111011010000100000000,
        0b00111101101000010000000,
        0b00011110110100001000000,
        0b10101011100100000100000,
        0b11110001001100000010000,
        0b11011100011000000001000,
        0b01101110001100000000100,
        0b10010011111000000000010,
        0b01001001111100000000001,
    ];
}

/// Encoding and decoding of the (24, 12, 8) extended Golay code.
///
/// Corrects up to 3 bit errors and detects 4 bit errors.
/// This is the standard (23,12) code with an additional overall parity bit.
/// Used for TDULC header words.
pub mod extended {
    use super::*;

    /// Encode the given 12 data bits into a 24-bit codeword.
    ///
    /// The input must have only the 12 least significant bits set.
    /// Returns `[data (12 bits) | parity (12 bits)]`.
    pub fn encode(data: u16) -> u32 {
        debug_assert!(data >> 12 == 0, "data must be 12 bits, got {data:#X}");
        let parity = gf2_matrix_multiply(data as u32, &PARITY_GENERATOR);
        let codeword = ((data as u32) << 12) | parity as u32;
        debug_assert!(codeword >> 24 == 0);
        codeword
    }

    /// Try to decode the given 24-bit word to the nearest codeword,
    /// correcting up to 3 bit errors.
    ///
    /// Returns `Some((data, error_count))` on success, `None` for
    /// unrecoverable errors (4+ bits).
    pub fn decode(word: u32) -> Option<(u16, usize)> {
        debug_assert!(word >> 24 == 0, "word must be 24 bits, got {word:#X}");

        let data = (word >> 12) as u16;

        // Compute syndrome using alternative parity-check (self-dual property):
        // s = word * G^T, checking errors in upper 12 bits
        let syndrome = gf2_matrix_multiply(word, &PARITY_CHECK_ALT);
        let weight = syndrome.count_ones() as usize;

        if weight <= 3 {
            return Some((data ^ syndrome, weight));
        }

        // Check single error in lower 12 bits + 0-2 errors in upper 12 bits
        for &row in &PARITY_GENERATOR {
            let residual = syndrome ^ row as u16;
            let weight = residual.count_ones() as usize;
            if weight <= 2 {
                return Some((data ^ residual, weight + 1));
            }
        }

        // Compute syndrome using standard parity-check: s = word * H^T
        // This checks errors in lower 12 bits
        let syndrome = gf2_matrix_multiply(word, &PARITY_CHECK);
        let weight = syndrome.count_ones() as usize;

        if weight <= 3 {
            return Some((data, weight));
        }

        // Check single error in upper 12 bits + 0-2 errors in lower 12 bits
        for (i, &row) in GENERATOR_CORE.iter().enumerate() {
            let residual = syndrome ^ row;
            if residual.count_ones() <= 2 {
                let error = 1u16 << (11 - i);
                return Some((data ^ error, 3));
            }
        }

        None
    }

    /// Generator parity submatrix **A**.
    const GENERATOR_CORE: [u16; 12] = [
        0b110001110101,
        0b011000111011,
        0b111101101000,
        0b011110110100,
        0b001111011010,
        0b110110011001,
        0b011011001101,
        0b001101100111,
        0b110111000110,
        0b101010010111,
        0b100100111110,
        0b100011101011,
    ];

    /// Transpose of generator parity submatrix **A**^T.
    const PARITY_GENERATOR: [u32; 12] = [
        0b101001001111,
        0b111101101000,
        0b011110110100,
        0b001111011010,
        0b000111101101,
        0b101010111001,
        0b111100010011,
        0b110111000110,
        0b011011100011,
        0b100100111110,
        0b010010011111,
        0b110001110101,
    ];

    /// Standard parity-check matrix **H** = [**A**^T | **I**].
    const PARITY_CHECK: [u32; 12] = [
        0b101001001111_100000000000,
        0b111101101000_010000000000,
        0b011110110100_001000000000,
        0b001111011010_000100000000,
        0b000111101101_000010000000,
        0b101010111001_000001000000,
        0b111100010011_000000100000,
        0b110111000110_000000010000,
        0b011011100011_000000001000,
        0b100100111110_000000000100,
        0b010010011111_000000000010,
        0b110001110101_000000000001,
    ];

    /// Alternative parity-check matrix **G** = [**I** | **A**].
    ///
    /// Since the extended Golay code is self-dual, this can also serve as
    /// a parity-check matrix.
    const PARITY_CHECK_ALT: [u32; 12] = [
        0b100000000000_110001110101,
        0b010000000000_011000111011,
        0b001000000000_111101101000,
        0b000100000000_011110110100,
        0b000010000000_001111011010,
        0b000001000000_110110011001,
        0b000000100000_011011001101,
        0b000000010000_001101100111,
        0b000000001000_110111000110,
        0b000000000100_101010010111,
        0b000000000010_100100111110,
        0b000000000001_100011101011,
    ];
}

/// Encoding and decoding of the (18, 6, 8) shortened Golay code.
///
/// Corrects up to 3 bit errors. This is the extended (24,12) code
/// shortened by fixing the upper 6 data bits to zero.
/// Used for HDU header words and voice extra (LC/CC) hexbit words.
pub mod shortened {
    /// Encode the given 6 data bits into an 18-bit codeword.
    ///
    /// The input must have only the 6 least significant bits set.
    pub fn encode(data: u8) -> u32 {
        debug_assert!(data >> 6 == 0, "data must be 6 bits, got {data:#X}");
        super::extended::encode(data as u16)
    }

    /// Try to decode the given 18-bit word to the nearest codeword,
    /// correcting up to 3 bit errors.
    ///
    /// Returns `Some((data, error_count))` on success, where `data` is
    /// the 6 recovered data bits. Returns `None` if the upper 6 data bits
    /// are nonzero after correction (indicating an unrecoverable error).
    pub fn decode(word: u32) -> Option<(u8, usize)> {
        debug_assert!(word >> 18 == 0, "word must be 18 bits, got {word:#X}");
        super::extended::decode(word).and_then(|(data, errors)| {
            if data >> 6 == 0 {
                Some((data as u8, errors))
            } else {
                None
            }
        })
    }
}

// Codeword literals are written `data_parity`, so the underscore marks the
// boundary between data and parity bits rather than equal-size groups.
#[cfg(test)]
#[allow(clippy::unusual_byte_groupings)]
mod tests {
    use super::super::chase;
    use super::*;
    use rand::rngs::SmallRng;
    use rand::{Rng, SeedableRng};

    /// Data words used to check correction on several codewords.
    ///
    /// The decoders depend only on the syndrome, so one codeword would do;
    /// eight guard against any data-dependent shortcut.
    const TEST_DATA_12: [u16; 8] = [0x000, 0xFFF, 0xAAA, 0x555, 0x123, 0x9C4, 0x7E1, 0x800];

    /// Every error pattern on `bits` positions with weight from
    /// `min_weight` to `max_weight`, inclusive.
    fn error_patterns(bits: u32, min_weight: u32, max_weight: u32) -> Vec<u32> {
        (0..1u32 << bits)
            .filter(|pattern| (min_weight..=max_weight).contains(&pattern.count_ones()))
            .collect()
    }

    // ---- Standard (23,12,7) tests ----

    #[test]
    fn standard_encode_known_vectors() {
        assert_eq!(standard::encode(0), 0);
        assert_eq!(standard::encode(0b111111111111), 0b111111111111_11111111111);
        assert_eq!(standard::encode(0b111111000000), 0b111111000000_11001101000);
        assert_eq!(standard::encode(0b000000111111), 0b000000111111_00110010111);
        assert_eq!(standard::encode(0b100000000001), 0b100000000001_01001001111);
    }

    #[test]
    fn standard_encode_specific_qa_vector() {
        assert_eq!(standard::encode(0b101010101010), 0b1010101010_1000101111001);
    }

    #[test]
    fn standard_decode_error_free() {
        let data = 0b101010101010u16;
        let encoded = standard::encode(data);
        assert_eq!(standard::decode(encoded), (data, 0));
    }

    #[test]
    fn standard_exhaustive_round_trip() {
        for data in 0..1u32 << 12 {
            let data = data as u16;
            assert_eq!(
                standard::decode(standard::encode(data)),
                (data, 0),
                "round-trip failed for data {data:#06b}"
            );
        }
    }

    #[test]
    fn standard_pattern_count_equals_syndrome_count() {
        // 1 + 23 + 253 + 1771 = 2048 = 2^11: the code is perfect, so the
        // correctable patterns fill the syndrome table exactly.
        assert_eq!(error_patterns(23, 0, 3).len(), 1 << 11);
    }

    #[test]
    fn standard_corrects_every_pattern_up_to_three_errors() {
        // All 2048 patterns of weight 0-3, i.e. every syndrome, on eight
        // codewords. The old decoder failed 121 of the 1771 weight-3
        // patterns (#146).
        let patterns = error_patterns(23, 0, 3);
        for data in TEST_DATA_12 {
            let encoded = standard::encode(data);
            for &pattern in &patterns {
                assert_eq!(
                    standard::decode(encoded ^ pattern),
                    (data, pattern.count_ones() as usize),
                    "data {data:#05X}, error pattern {pattern:#025b}"
                );
            }
        }
    }

    #[test]
    fn standard_four_errors_decode_to_another_codeword() {
        // A weight-4 error is exactly distance 3 from some other codeword
        // (the minimum distance is 7), so a complete decoder must return
        // different data with an error count of 3, and never panic.
        let data = 0x5A3u16;
        let encoded = standard::encode(data);
        for pattern in error_patterns(23, 4, 4) {
            let (decoded, errors) = standard::decode(encoded ^ pattern);
            assert_ne!(decoded, data, "error pattern {pattern:#025b}");
            assert_eq!(errors, 3, "error pattern {pattern:#025b}");
        }
    }

    // ---- Standard (23,12,7) soft-decision tests ----

    #[test]
    fn standard_soft_with_equal_reliabilities_matches_hard() {
        // Equal reliabilities make the soft metric the Hamming distance, so
        // the nearest (hard) codeword wins or ties, and ties keep it.
        let encoded = standard::encode(0x9C4);
        for pattern in error_patterns(23, 0, 4) {
            let word = encoded ^ pattern;
            assert_eq!(
                standard::decode_soft(word, &[1.0; 23]),
                standard::decode(word),
                "error pattern {pattern:#025b}"
            );
        }
    }

    #[test]
    fn standard_soft_corrects_seven_errors_in_unreliable_bits() {
        // Seven errors, all in bits marked unreliable: flipping the four
        // least reliable leaves three, which the hard decoder corrects.
        let data = 0x5A3u16;
        let errors = [0, 2, 5, 9, 13, 17, 22];
        let mut reliabilities = [1.0f32; 23];
        let mut word = standard::encode(data);
        for bit in errors {
            word ^= 1 << bit;
            reliabilities[bit] = 0.01;
        }
        assert_ne!(standard::decode(word).0, data);
        assert_eq!(standard::decode_soft(word, &reliabilities), (data, 7));
    }

    #[test]
    fn standard_soft_with_nan_reliabilities_matches_hard() {
        let word = standard::encode(0x123) ^ 0b101_1000_0000_0000_0000_0001;
        assert_eq!(
            standard::decode_soft(word, &[f32::NAN; 23]),
            standard::decode(word)
        );
    }

    #[test]
    fn standard_soft_error_count_keeps_its_meaning() {
        // On arbitrary words: the count is the distance to the chosen
        // codeword, never below the hard count, and above 3 exactly when
        // the soft decoder overrules the hard one.
        let mut rng = SmallRng::seed_from_u64(23);
        for _ in 0..20_000 {
            let word = rng.random::<u32>() >> 9;
            let reliabilities: [f32; 23] = std::array::from_fn(|_| rng.random::<f32>());
            let (hard_data, hard_errors) = standard::decode(word);
            let (data, errors) = standard::decode_soft(word, &reliabilities);
            let distance = (word ^ standard::encode(data)).count_ones() as usize;
            assert_eq!(errors, distance, "word {word:#08X}");
            assert!(errors >= hard_errors, "word {word:#08X}");
            assert!(errors <= 3 + chase::LEAST_RELIABLE_BITS, "word {word:#08X}");
            assert_eq!(data == hard_data, errors <= 3, "word {word:#08X}");
        }
    }

    // ---- Extended (24,12,8) tests ----

    #[test]
    fn extended_encode_known_vectors() {
        assert_eq!(extended::encode(0), 0);
        assert_eq!(
            extended::encode(0b111111111111),
            0b111111111111_111111111111
        );
        assert_eq!(
            extended::encode(0b111111000000),
            0b111111000000_110011010001
        );
        assert_eq!(
            extended::encode(0b000000111111),
            0b000000111111_001100101110
        );
        assert_eq!(
            extended::encode(0b100000000001),
            0b100000000001_010010011110
        );
    }

    #[test]
    fn extended_exhaustive_round_trip() {
        for data in 0..1u32 << 12 {
            let data = data as u16;
            assert_eq!(
                extended::decode(extended::encode(data)),
                Some((data, 0)),
                "round-trip failed for data {data:#06b}"
            );
        }
    }

    #[test]
    fn extended_single_bit_correction() {
        let data = 0b111111101010u16;
        let encoded = extended::encode(data);
        for bit in 0..24 {
            let corrupted = encoded ^ (1 << bit);
            assert_eq!(
                extended::decode(corrupted),
                Some((data, 1)),
                "single-bit correction failed at position {bit}"
            );
        }
    }

    #[test]
    fn extended_two_bit_correction() {
        let data = 0b111111101010u16;
        let encoded = extended::encode(data);
        let patterns: &[u32] = &[
            0b100000000000000000000010,
            0b010000000000000000000001,
            0b001000000000000000000010,
            0b000100000000000000000100,
            0b000010000000000000001000,
            0b000001000000000000010000,
            0b000000100000000000100000,
            0b000000010000000001000000,
            0b000000001000000010000000,
            0b000000000100000100000000,
            0b000000000010001000000000,
            0b000000000001010000000000,
        ];
        for &pattern in patterns {
            let corrupted = encoded ^ pattern;
            let result = extended::decode(corrupted);
            assert_eq!(
                result,
                Some((data, 2)),
                "two-bit correction failed for pattern {pattern:#026b}"
            );
        }
    }

    #[test]
    fn extended_three_bit_contiguous_correction() {
        let data = 0b111111101010u16;
        let encoded = extended::encode(data);
        for start in 0..22 {
            let pattern = 0b111u32 << start;
            let corrupted = encoded ^ pattern;
            assert_eq!(
                extended::decode(corrupted),
                Some((data, 3)),
                "3-bit contiguous correction failed at start position {start}"
            );
        }
    }

    #[test]
    fn extended_corrects_every_pattern_up_to_three_errors() {
        let patterns = error_patterns(24, 0, 3);
        for data in TEST_DATA_12 {
            let encoded = extended::encode(data);
            for &pattern in &patterns {
                assert_eq!(
                    extended::decode(encoded ^ pattern),
                    Some((data, pattern.count_ones() as usize)),
                    "data {data:#05X}, error pattern {pattern:#026b}"
                );
            }
        }
    }

    #[test]
    fn extended_four_bit_errors_detected() {
        let data = 0b110110100110u16;
        let encoded = extended::encode(data);
        for h in 0..24u32 {
            for i in (h + 1)..24 {
                for j in (i + 1)..24 {
                    for k in (j + 1)..24 {
                        let error = (1 << h) | (1 << i) | (1 << j) | (1 << k);
                        assert_eq!(
                            extended::decode(encoded ^ error),
                            None,
                            "4-bit error not detected: bits {h},{i},{j},{k}"
                        );
                    }
                }
            }
        }
    }

    // ---- Shortened (18,6,8) tests ----

    #[test]
    fn shortened_encode_known_vectors() {
        assert_eq!(shortened::encode(0), 0);
        assert_eq!(shortened::encode(0b111111), 0b111111_001100101110);
        assert_eq!(shortened::encode(0b000111), 0b000111_101101000010);
        assert_eq!(shortened::encode(0b111000), 0b111000_100001101100);
        assert_eq!(shortened::encode(0b100001), 0b100001_111000100110);
    }

    #[test]
    fn shortened_exhaustive_round_trip() {
        for data in 0..1u32 << 6 {
            let data = data as u8;
            assert_eq!(
                shortened::decode(shortened::encode(data)),
                Some((data, 0)),
                "round-trip failed for data {data:#04b}"
            );
        }
    }

    #[test]
    fn shortened_corrects_every_pattern_up_to_three_errors() {
        let patterns = error_patterns(18, 0, 3);
        for data in [
            0u8, 0b111111, 0b101010, 0b010101, 0b000001, 0b100000, 0b110011, 0b001110,
        ] {
            let encoded = shortened::encode(data);
            for &pattern in &patterns {
                assert_eq!(
                    shortened::decode(encoded ^ pattern),
                    Some((data, pattern.count_ones() as usize)),
                    "data {data:#04X}, error pattern {pattern:#020b}"
                );
            }
        }
    }

    #[test]
    fn shortened_four_bit_errors_detected() {
        let data = 0b011010u8;
        let encoded = shortened::encode(data);
        for pattern in error_patterns(18, 4, 4) {
            assert_eq!(
                shortened::decode(encoded ^ pattern),
                None,
                "error pattern {pattern:#020b}"
            );
        }
    }

    #[test]
    fn shortened_two_bit_correction() {
        let data = 0b101010u8;
        let encoded = shortened::encode(data);
        assert_eq!(encoded, 0b101010_001000110101);

        let patterns: &[u32] = &[
            0b100000000000000001,
            0b010000000000000010,
            0b001000000000000100,
            0b000100000000001000,
            0b000010000000010000,
            0b000001000000100000,
            0b000000100001000000,
            0b000000010010000000,
            0b000000001100000000,
        ];
        for &pattern in patterns {
            let corrupted = encoded ^ pattern;
            assert_eq!(
                shortened::decode(corrupted),
                Some((data, 2)),
                "two-bit correction failed for pattern {pattern:#020b}"
            );
        }
    }

    #[test]
    fn shortened_three_bit_contiguous_correction() {
        let data = 0b101010u8;
        let encoded = shortened::encode(data);
        for start in 0..16 {
            let pattern = 0b111u32 << start;
            let corrupted = encoded ^ pattern;
            assert_eq!(
                shortened::decode(corrupted),
                Some((data, 3)),
                "3-bit contiguous correction failed at start {start}"
            );
        }
    }

    #[test]
    fn shortened_error_count_progression() {
        let data = 0b101010u8;
        let encoded = shortened::encode(data);
        assert_eq!(shortened::decode(encoded), Some((data, 0)));
        assert_eq!(
            shortened::decode(encoded ^ 0b000000000000000001),
            Some((data, 1))
        );
        assert_eq!(
            shortened::decode(encoded ^ 0b000000000000000011),
            Some((data, 2))
        );
        assert_eq!(
            shortened::decode(encoded ^ 0b000000000000000111),
            Some((data, 3))
        );
    }

    #[test]
    fn shortened_high_bit_error_count() {
        let data = 0b101010u8;
        let encoded = shortened::encode(data);
        assert_eq!(
            shortened::decode(encoded ^ 0b000100000000000000),
            Some((data, 1))
        );
        assert_eq!(
            shortened::decode(encoded ^ 0b001100000000000000),
            Some((data, 2))
        );
        assert_eq!(
            shortened::decode(encoded ^ 0b011100000000000000),
            Some((data, 3))
        );
    }

    #[test]
    fn shortened_mixed_error_patterns() {
        let data = 0b101010u8;
        let encoded = shortened::encode(data);
        assert_eq!(
            shortened::decode(encoded ^ 0b001100000000000010),
            Some((data, 3))
        );
        assert_eq!(
            shortened::decode(encoded ^ 0b001000000000000110),
            Some((data, 3))
        );
    }
}
