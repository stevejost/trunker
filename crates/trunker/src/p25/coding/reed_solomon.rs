//! Reed-Solomon decoders for P25 voice data units.
//!
//! P25 uses three Reed-Solomon codes over GF(2^6):
//! - **Short (24, 12, 13)**: protects LDU1 Link Control and TDULC (corrects up to 6 hexbit errors)
//! - **Medium (24, 16, 9)**: protects LDU2 Crypto Control (corrects up to 4 hexbit errors)
//! - **Long (36, 20, 17)**: protects HDU voice header (corrects up to 8 hexbit errors)
//!
//! Each operates on 6-bit symbols (hexbits) using the GF(2^6) Galois field.
//!
//! # Erasures (#170)
//!
//! Each hexbit arrives in an inner Hamming or Golay word. A word the inner
//! decoder cannot decode marks its hexbits as erasures: unreliable, at a
//! known position, and received as 0. With f erasures and e errors
//! elsewhere, the decoder ([`bmcf`]) can correct any word with
//! 2e + f ≤ n − k. But each erasure spends a parity symbol that also
//! served to detect a wrong decode: with all n − k parity symbols spent on
//! erasures, every received word "decodes". So a correction is accepted in
//! two ways:
//!
//! 1. Within an [erasure budget](within_budget) that charges an erasure
//!    [3/2](ERASURE_COST_HALVES) of a parity symbol: 2e + ⌈3f/2⌉ ≤ n − k.
//!    For every f, the chance that a uniformly random word decodes by this
//!    rule alone is at or below the errors-only decoder's (f = 0,
//!    e ≤ (n − k)/2); `erasure_budget_accepts_random_words_no_more_often`
//!    checks it for each code.
//! 2. Failing that, with [few erasures](errors_only_fallback)
//!    (f ≤ (n − k)/2), by the errors-only decoder on the word as received,
//!    erased hexbits read as 0, which is how every word was decoded before
//!    #170. P25 words hold many zero hexbits (a clear call's ESS data is
//!    all zero but the algorithm ID), so the 0 is often right, and a word
//!    with a right 0 at an erasure and t errors elsewhere is beyond the
//!    budget but within this rule.
//!
//! For 1 ≤ f ≤ (n − k)/2 the decoder accepts what either rule accepts, so
//! a random word with f erasures can decode more often than errors-only,
//! by at most rule 1's share: up to about 1.57 times for LC and TDULC (at
//! f = 4), 1.45 for HDU (f = 4) and 1.17 for ESS (f = 1). With more
//! erasures only rule 1 applies, at or below errors-only. The errors-only
//! rule is not used there because the zeros read in for the erasures pull
//! the word to the all-zero codeword. On the rush-hour capture it decoded
//! 27 LDU2s whose parity, or nearly all of whose hexbits, were erased as
//! an all-zero ESS (algorithm ID 0x00, an encrypted vote), and 13 LDU1s as
//! an all-zero link control.
//!
//! Over all received words, the many-erasure words dominate: through the
//! inner codes, uniformly random words decode far less often than by the
//! errors-only decoder (this decoder with no erasures): in 5 million each,
//! LC 2 against 119, ESS 277 against 3,005, HDU none against 2.5 million,
//! TDULC 1 against 136,878 (the `erasure_rates` measurement in the tests).
//! That baseline is not the decoder before #170, which also returned some
//! corrections that were not codewords (16 of 200,000 random (24, 16)
//! words) and so decoded random words a little more often still; this
//! one checks that every correction is a codeword ([`bmcf`]).

use super::bmcf;
use super::galois::{Codeword, Polynomial, PolynomialCoefs, impl_polynomial_coefs};
use crate::p25::types::Hexbit;

// ---------------------------------------------------------------------------
// Coefficient storage types for each RS code variant
// ---------------------------------------------------------------------------

impl_polynomial_coefs!(ShortCoefs, 13, 24);
impl_polynomial_coefs!(MediumCoefs, 9, 24);
impl_polynomial_coefs!(LongCoefs, 17, 36);

// ---------------------------------------------------------------------------
// Short (24, 12, 13) code
// ---------------------------------------------------------------------------

/// Encoding and decoding of the (24, 12, 13) short Reed-Solomon code.
///
/// Corrects up to 6 hexbit symbol errors. Used for LDU1 Link Control.
pub mod short {
    use super::*;

    /// Transpose of the generator matrix G_LC (12 parity rows x 12 data columns).
    const GENERATOR: [[u8; 12]; 12] = [
        [
            0o62, 0o11, 0o03, 0o21, 0o30, 0o01, 0o61, 0o24, 0o72, 0o72, 0o73, 0o71,
        ],
        [
            0o44, 0o12, 0o01, 0o70, 0o22, 0o41, 0o76, 0o22, 0o42, 0o14, 0o65, 0o05,
        ],
        [
            0o03, 0o11, 0o05, 0o27, 0o03, 0o27, 0o21, 0o71, 0o05, 0o65, 0o36, 0o55,
        ],
        [
            0o25, 0o11, 0o75, 0o45, 0o75, 0o56, 0o55, 0o56, 0o20, 0o54, 0o61, 0o03,
        ],
        [
            0o14, 0o16, 0o14, 0o16, 0o15, 0o76, 0o76, 0o21, 0o43, 0o35, 0o42, 0o71,
        ],
        [
            0o16, 0o64, 0o06, 0o67, 0o15, 0o64, 0o01, 0o35, 0o47, 0o25, 0o22, 0o34,
        ],
        [
            0o27, 0o67, 0o20, 0o23, 0o33, 0o21, 0o63, 0o73, 0o33, 0o41, 0o17, 0o60,
        ],
        [
            0o03, 0o55, 0o44, 0o64, 0o15, 0o53, 0o35, 0o42, 0o56, 0o16, 0o04, 0o11,
        ],
        [
            0o53, 0o01, 0o66, 0o73, 0o51, 0o04, 0o30, 0o57, 0o01, 0o15, 0o44, 0o74,
        ],
        [
            0o04, 0o76, 0o06, 0o33, 0o03, 0o25, 0o13, 0o74, 0o16, 0o40, 0o20, 0o02,
        ],
        [
            0o36, 0o26, 0o70, 0o44, 0o53, 0o01, 0o64, 0o43, 0o13, 0o71, 0o25, 0o41,
        ],
        [
            0o47, 0o73, 0o66, 0o21, 0o50, 0o12, 0o70, 0o76, 0o76, 0o26, 0o05, 0o50,
        ],
    ];

    /// Compute 12 parity hexbits from the first 12 data hexbits.
    pub fn encode(buf: &mut [Hexbit; 24]) {
        let (data, parity) = buf.split_at_mut(12);
        super::encode(data, parity, &GENERATOR);
    }

    /// Decode a 24-hexbit word with the given erasures, correcting up to
    /// 6 symbol errors, or fewer errors and some erasures (see the module
    /// documentation).
    ///
    /// Returns `Some((data_slice, error_count))` on success, where
    /// `error_count` counts the errors corrected outside the erasures, or
    /// `None` if the word is not decodable.
    pub fn decode(buf: &mut [Hexbit; 24], erasures: Erasures) -> Option<(&[Hexbit], usize)> {
        super::decode::<ShortCoefs>(buf, erasures)
            .map(move |(poly, err)| (super::extract_data(poly, &mut buf[..12]), err))
    }
}

// ---------------------------------------------------------------------------
// Medium (24, 16, 9) code
// ---------------------------------------------------------------------------

/// Encoding and decoding of the (24, 16, 9) medium Reed-Solomon code.
///
/// Corrects up to 4 hexbit symbol errors. Used for LDU2 Crypto Control.
pub mod medium {
    use super::*;

    /// Transpose of the generator matrix G_ES (8 parity rows x 16 data columns).
    const GENERATOR: [[u8; 16]; 8] = [
        [
            0o51, 0o57, 0o05, 0o73, 0o75, 0o20, 0o02, 0o24, 0o42, 0o32, 0o65, 0o64, 0o62, 0o55,
            0o24, 0o67,
        ],
        [
            0o45, 0o25, 0o01, 0o07, 0o15, 0o32, 0o75, 0o74, 0o64, 0o32, 0o36, 0o06, 0o63, 0o43,
            0o23, 0o75,
        ],
        [
            0o67, 0o63, 0o31, 0o47, 0o51, 0o14, 0o43, 0o15, 0o07, 0o55, 0o25, 0o54, 0o74, 0o34,
            0o23, 0o45,
        ],
        [
            0o15, 0o73, 0o04, 0o14, 0o51, 0o42, 0o05, 0o72, 0o22, 0o41, 0o07, 0o32, 0o70, 0o71,
            0o05, 0o60,
        ],
        [
            0o64, 0o71, 0o16, 0o41, 0o17, 0o75, 0o01, 0o24, 0o61, 0o57, 0o50, 0o76, 0o05, 0o57,
            0o50, 0o57,
        ],
        [
            0o67, 0o22, 0o54, 0o77, 0o67, 0o42, 0o40, 0o26, 0o20, 0o66, 0o16, 0o46, 0o27, 0o76,
            0o70, 0o24,
        ],
        [
            0o52, 0o40, 0o25, 0o47, 0o17, 0o70, 0o12, 0o74, 0o40, 0o21, 0o40, 0o14, 0o37, 0o50,
            0o42, 0o06,
        ],
        [
            0o12, 0o15, 0o76, 0o11, 0o57, 0o54, 0o64, 0o61, 0o65, 0o77, 0o51, 0o36, 0o46, 0o64,
            0o23, 0o26,
        ],
    ];

    /// Compute 8 parity hexbits from the first 16 data hexbits.
    pub fn encode(buf: &mut [Hexbit; 24]) {
        let (data, parity) = buf.split_at_mut(16);
        super::encode(data, parity, &GENERATOR);
    }

    /// Decode a 24-hexbit word with the given erasures, correcting up to
    /// 4 symbol errors, or fewer errors and some erasures (see the module
    /// documentation).
    ///
    /// Returns `Some((data_slice, error_count))` on success, where
    /// `error_count` counts the errors corrected outside the erasures, or
    /// `None` if the word is not decodable.
    pub fn decode(buf: &mut [Hexbit; 24], erasures: Erasures) -> Option<(&[Hexbit], usize)> {
        super::decode::<MediumCoefs>(buf, erasures)
            .map(move |(poly, err)| (super::extract_data(poly, &mut buf[..16]), err))
    }
}

// ---------------------------------------------------------------------------
// Long (36, 20, 17) code
// ---------------------------------------------------------------------------

/// Encoding and decoding of the (36, 20, 17) long Reed-Solomon code.
///
/// Corrects up to 8 hexbit symbol errors. Used for voice header (HDU).
pub mod long {
    use super::*;

    /// Transpose of the generator matrix P_HDR (16 parity rows x 20 data columns).
    const GENERATOR: [[u8; 20]; 16] = [
        [
            0o74, 0o04, 0o07, 0o26, 0o23, 0o24, 0o52, 0o55, 0o54, 0o74, 0o54, 0o51, 0o01, 0o11,
            0o06, 0o34, 0o63, 0o71, 0o02, 0o34,
        ],
        [
            0o37, 0o17, 0o23, 0o05, 0o73, 0o51, 0o33, 0o62, 0o51, 0o41, 0o70, 0o07, 0o65, 0o70,
            0o02, 0o31, 0o43, 0o21, 0o01, 0o35,
        ],
        [
            0o34, 0o50, 0o37, 0o07, 0o73, 0o25, 0o14, 0o56, 0o32, 0o30, 0o11, 0o72, 0o32, 0o05,
            0o65, 0o01, 0o25, 0o70, 0o53, 0o02,
        ],
        [
            0o06, 0o24, 0o46, 0o63, 0o41, 0o23, 0o02, 0o25, 0o65, 0o41, 0o03, 0o30, 0o70, 0o10,
            0o11, 0o15, 0o44, 0o44, 0o74, 0o23,
        ],
        [
            0o02, 0o11, 0o56, 0o63, 0o72, 0o22, 0o20, 0o73, 0o77, 0o43, 0o13, 0o65, 0o13, 0o65,
            0o41, 0o44, 0o77, 0o56, 0o02, 0o21,
        ],
        [
            0o07, 0o05, 0o75, 0o27, 0o34, 0o41, 0o06, 0o60, 0o12, 0o22, 0o22, 0o54, 0o44, 0o24,
            0o20, 0o64, 0o63, 0o04, 0o14, 0o27,
        ],
        [
            0o44, 0o30, 0o43, 0o63, 0o21, 0o74, 0o14, 0o15, 0o54, 0o51, 0o16, 0o06, 0o73, 0o15,
            0o45, 0o16, 0o17, 0o30, 0o52, 0o22,
        ],
        [
            0o64, 0o57, 0o45, 0o40, 0o51, 0o66, 0o25, 0o30, 0o13, 0o06, 0o57, 0o21, 0o24, 0o77,
            0o42, 0o24, 0o17, 0o74, 0o74, 0o33,
        ],
        [
            0o26, 0o33, 0o55, 0o06, 0o67, 0o74, 0o52, 0o13, 0o35, 0o64, 0o03, 0o36, 0o12, 0o22,
            0o46, 0o52, 0o64, 0o04, 0o12, 0o64,
        ],
        [
            0o14, 0o03, 0o21, 0o04, 0o16, 0o65, 0o23, 0o17, 0o32, 0o33, 0o45, 0o63, 0o52, 0o24,
            0o54, 0o16, 0o14, 0o23, 0o57, 0o42,
        ],
        [
            0o26, 0o02, 0o50, 0o40, 0o31, 0o70, 0o35, 0o20, 0o56, 0o03, 0o72, 0o50, 0o21, 0o24,
            0o35, 0o06, 0o40, 0o71, 0o24, 0o05,
        ],
        [
            0o44, 0o02, 0o31, 0o45, 0o74, 0o36, 0o74, 0o02, 0o12, 0o47, 0o31, 0o61, 0o55, 0o74,
            0o12, 0o62, 0o74, 0o70, 0o63, 0o73,
        ],
        [
            0o54, 0o15, 0o45, 0o47, 0o11, 0o67, 0o75, 0o70, 0o75, 0o27, 0o30, 0o64, 0o12, 0o07,
            0o40, 0o20, 0o31, 0o63, 0o15, 0o51,
        ],
        [
            0o13, 0o16, 0o27, 0o30, 0o21, 0o45, 0o75, 0o55, 0o01, 0o12, 0o56, 0o52, 0o35, 0o44,
            0o64, 0o13, 0o72, 0o45, 0o42, 0o46,
        ],
        [
            0o77, 0o25, 0o71, 0o75, 0o12, 0o64, 0o43, 0o14, 0o72, 0o55, 0o35, 0o01, 0o14, 0o07,
            0o65, 0o55, 0o54, 0o56, 0o52, 0o73,
        ],
        [
            0o05, 0o26, 0o62, 0o07, 0o21, 0o01, 0o27, 0o47, 0o63, 0o47, 0o22, 0o60, 0o72, 0o46,
            0o33, 0o57, 0o06, 0o43, 0o33, 0o60,
        ],
    ];

    /// Compute 16 parity hexbits from the first 20 data hexbits.
    pub fn encode(buf: &mut [Hexbit; 36]) {
        let (data, parity) = buf.split_at_mut(20);
        super::encode(data, parity, &GENERATOR);
    }

    /// Decode a 36-hexbit word with the given erasures, correcting up to
    /// 8 symbol errors, or fewer errors and some erasures (see the module
    /// documentation).
    ///
    /// Returns `Some((data_slice, error_count))` on success, where
    /// `error_count` counts the errors corrected outside the erasures, or
    /// `None` if the word is not decodable.
    pub fn decode(buf: &mut [Hexbit; 36], erasures: Erasures) -> Option<(&[Hexbit], usize)> {
        super::decode::<LongCoefs>(buf, erasures)
            .map(move |(poly, err)| (super::extract_data(poly, &mut buf[..20]), err))
    }
}

// ---------------------------------------------------------------------------
// Shared encode/decode implementation
// ---------------------------------------------------------------------------

/// Encode data using the given generator matrix rows.
fn encode<const PARITY: usize, const DATA: usize>(
    data: &[Hexbit],
    parity: &mut [Hexbit],
    generator: &[[u8; DATA]; PARITY],
) {
    for (i, row) in generator.iter().enumerate() {
        let val = row
            .iter()
            .zip(data.iter())
            .fold(Codeword::default(), |sum, (&col, &d)| {
                sum + Codeword::new(d.bits()) * Codeword::new(col)
            });
        parity[i] = Hexbit::new(val.bits());
    }
}

/// Positions of the hexbits in a received word that are erasures: their
/// inner Hamming or Golay word failed to decode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Erasures(u64);

impl Erasures {
    /// The longest word whose positions fit: 64 hexbits.
    const CAPACITY: usize = u64::BITS as usize;

    /// No erasures.
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark the hexbit at `position` (0 = first received) as erased.
    /// A position beyond 63 cannot occur in a P25 code and is ignored.
    pub fn insert(&mut self, position: usize) {
        if position < Self::CAPACITY {
            self.0 |= 1 << position;
        }
    }

    /// Number of erased hexbits.
    pub fn count(self) -> usize {
        self.0.count_ones() as usize
    }

    /// Whether the hexbit at `position` is erased.
    pub fn contains(self, position: usize) -> bool {
        position < Self::CAPACITY && self.0 & (1 << position) != 0
    }
}

/// What the erasure budget charges an erasure, in halves of a parity
/// symbol: 3, so an erasure costs 3/2 where the decoder needs 1. The
/// extra half keeps a random word's chance of decoding within the budget
/// at or below the errors-only decoder's for every erasure count (module
/// docs, #170).
const ERASURE_COST_HALVES: usize = 3;

/// Whether a correction of `errors` errors and `erasures` erasures is
/// accepted by a code with `parity` (n − k) parity symbols:
/// 2e + ⌈3f/2⌉ ≤ n − k (see the module documentation).
pub fn within_budget(parity: usize, errors: usize, erasures: usize) -> bool {
    2 * errors + (ERASURE_COST_HALVES * erasures).div_ceil(2) <= parity
}

/// Whether a word with `erasures` erasures may fall back to the
/// errors-only decode of the word as received: f ≤ (n − k)/2, where the
/// zeros read in for the erasures do not yet pull it to the all-zero
/// codeword (module docs, #170).
fn errors_only_fallback(parity: usize, erasures: usize) -> bool {
    erasures <= parity / 2
}

/// Decode a hexbit word with Reed-Solomon errors-and-erasures correction,
/// within the erasure budget or, with few erasures, errors-only (module
/// docs).
///
/// Returns the corrected polynomial and the number of errors corrected
/// outside the erasures (by the errors-only decode, every symbol it
/// changed), or `None` if neither accepts the word.
fn decode<P: PolynomialCoefs>(
    word: &[Hexbit],
    erasures: Erasures,
) -> Option<(Polynomial<P>, usize)> {
    let parity = P::syndromes();
    let erased = erasures.count();
    // The budget check before decoding only saves a Berlekamp-Massey run
    // when the erasures alone exceed it.
    if within_budget(parity, 0, erased)
        && let Some((poly, errors)) = correct::<P>(word, erasures)
        && within_budget(parity, errors, erased)
    {
        return Some((poly, errors));
    }
    if errors_only_fallback(parity, erased) {
        return correct::<P>(word, Erasures::new());
    }
    None
}

/// Correct any word within 2e + f ≤ n − k of a codeword, without the
/// erasure budget. Returns the corrected polynomial and the number of
/// errors corrected outside the erasures.
fn correct<P: PolynomialCoefs>(
    word: &[Hexbit],
    erasures: Erasures,
) -> Option<(Polynomial<P>, usize)> {
    // Build polynomial: first received symbol = highest degree coefficient.
    let mut poly = Polynomial::new(word.iter().rev().map(|h| Codeword::new(h.bits())));
    // Erased position i (0 = first received) is the x^(n−1−i) coefficient.
    let mut degrees = [0; Erasures::CAPACITY];
    let mut count = 0;
    for position in (0..word.len()).filter(|&position| erasures.contains(position)) {
        degrees[count] = word.len() - 1 - position;
        count += 1;
    }
    let errors = bmcf::correct(&mut poly, word.len(), &degrees[..count])?;
    Some((poly, errors))
}

/// Extract data hexbits from the corrected polynomial back into a buffer.
///
/// The polynomial stores coefficients in ascending degree order, but the
/// first received symbol corresponds to the highest degree. So we reverse.
fn extract_data<P: PolynomialCoefs>(poly: Polynomial<P>, data: &mut [Hexbit]) -> &[Hexbit] {
    for (dst, coef) in data.iter_mut().zip(poly.iter().rev()) {
        *dst = Hexbit::new(coef.bits());
    }
    data
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::coding::{golay, hamming};
    use rand::rngs::SmallRng;
    use rand::{Rng, SeedableRng};

    /// Random codewords tried per error count in the radius tests.
    const RANDOM_TRIALS_PER_COUNT: usize = 300;

    /// Number of distinct hexbit values (2^6).
    const HEXBIT_VALUES: u8 = 64;

    /// A random word with `data_len` random data hexbits and zero parity.
    fn random_data<const N: usize>(rng: &mut SmallRng, data_len: usize) -> [Hexbit; N] {
        let mut word = [Hexbit::default(); N];
        for hexbit in &mut word[..data_len] {
            *hexbit = Hexbit::new(rng.random_range(0..HEXBIT_VALUES));
        }
        word
    }

    /// Corrupt `count` distinct symbols of `word` with random nonzero errors.
    fn corrupt<const N: usize>(rng: &mut SmallRng, word: &mut [Hexbit; N], count: usize) {
        for position in rand::seq::index::sample(rng, N, count) {
            let error = rng.random_range(1..HEXBIT_VALUES);
            word[position] = Hexbit::new(word[position].bits() ^ error);
        }
    }

    /// A code's encoder: fills the parity hexbits of an N-hexbit word.
    type Encoder<const N: usize> = fn(&mut [Hexbit; N]);

    /// A code's decoder: returns the data hexbits and the error count.
    type Decoder<const N: usize> = fn(&mut [Hexbit; N], Erasures) -> Option<(&[Hexbit], usize)>;

    /// Check that `decode` corrects every sampled pattern of up to
    /// `max_errors` symbol errors on random codewords.
    fn check_radius<const N: usize>(
        data_len: usize,
        max_errors: usize,
        encode: Encoder<N>,
        decode: Decoder<N>,
    ) {
        let mut rng = SmallRng::seed_from_u64(146);
        for count in 0..=max_errors {
            for _ in 0..RANDOM_TRIALS_PER_COUNT {
                let mut sent = random_data::<N>(&mut rng, data_len);
                encode(&mut sent);
                let mut received = sent;
                corrupt(&mut rng, &mut received, count);
                assert_eq!(
                    decode(&mut received, Erasures::new()),
                    Some((&sent[..data_len], count)),
                    "sent {sent:?}"
                );
            }
        }
    }

    #[test]
    fn short_corrects_random_patterns_up_to_6_errors() {
        check_radius::<24>(12, 6, short::encode, short::decode);
    }

    #[test]
    fn medium_corrects_random_patterns_up_to_4_errors() {
        check_radius::<24>(16, 4, medium::encode, medium::decode);
    }

    #[test]
    fn long_corrects_random_patterns_up_to_8_errors() {
        check_radius::<36>(20, 8, long::encode, long::decode);
    }

    /// `sent` with `errors` random nonzero errors and `erased` erasures
    /// (each given a random wrong value), at distinct random positions.
    fn errata<const N: usize>(
        rng: &mut SmallRng,
        sent: &[Hexbit; N],
        errors: usize,
        erased: usize,
    ) -> ([Hexbit; N], Erasures) {
        let mut received = *sent;
        let mut erasures = Erasures::new();
        let positions = rand::seq::index::sample(rng, N, errors + erased).into_vec();
        let (error_positions, erasure_positions) = positions.split_at(errors);
        for &position in error_positions {
            let error = rng.random_range(1..HEXBIT_VALUES);
            received[position] = Hexbit::new(received[position].bits() ^ error);
        }
        for &position in erasure_positions {
            let error = rng.random_range(1..HEXBIT_VALUES);
            received[position] = Hexbit::new(received[position].bits() ^ error);
            erasures.insert(position);
        }
        (received, erasures)
    }

    /// The most errors the erasure budget accepts with `erased` erasures,
    /// or `None` if it accepts none.
    fn budget_errors(parity: usize, erased: usize) -> Option<usize> {
        (0..=parity / 2)
            .rev()
            .find(|&errors| within_budget(parity, errors, erased))
    }

    /// Check, for every erasure count, that `correct` (no budget) fixes
    /// random words at the code's full capacity 2e + f = n − k.
    fn check_capacity<const N: usize, P: PolynomialCoefs>(data_len: usize, encode: Encoder<N>) {
        let parity = N - data_len;
        let mut rng = SmallRng::seed_from_u64(170);
        for erased in 0..=parity {
            let errors = (parity - erased) / 2;
            for _ in 0..RANDOM_TRIALS_PER_COUNT / 10 {
                let mut sent = random_data::<N>(&mut rng, data_len);
                encode(&mut sent);
                let (received, erasures) = errata(&mut rng, &sent, errors, erased);
                let (poly, found) = correct::<P>(&received, erasures).expect("within capacity");
                let mut data = [Hexbit::default(); N];
                extract_data(poly, &mut data);
                assert_eq!((data, found), (sent, errors), "f = {erased}");
            }
        }
    }

    /// Check that `decode` corrects random words at the erasure budget's
    /// limit for every erasure count, and rejects words with one more
    /// error or erasure than the budget allows.
    fn check_budget<const N: usize>(data_len: usize, encode: Encoder<N>, decode: Decoder<N>) {
        let parity = N - data_len;
        let mut rng = SmallRng::seed_from_u64(171);
        for erased in 0..=parity {
            let accepted = budget_errors(parity, erased);
            for _ in 0..RANDOM_TRIALS_PER_COUNT / 10 {
                let mut sent = random_data::<N>(&mut rng, data_len);
                encode(&mut sent);
                if let Some(errors) = accepted {
                    let (mut received, erasures) = errata(&mut rng, &sent, errors, erased);
                    let expected = Some((&sent[..data_len], errors));
                    assert_eq!(decode(&mut received, erasures), expected, "f = {erased}");
                }
                // One error more (if the code could still correct it) is
                // beyond the budget, and with the erasures' wrong values
                // beyond the errors-only decode too.
                let errors = accepted.map_or(0, |errors| errors + 1);
                if 2 * errors + erased <= parity && errors + erased > parity / 2 {
                    let (mut received, erasures) = errata(&mut rng, &sent, errors, erased);
                    assert_eq!(decode(&mut received, erasures), None, "f = {erased}");
                }
            }
        }
    }

    #[test]
    fn erasure_budget_charges_an_erasure_three_halves() {
        // LC (n − k = 12): 6 errors, or 5 with 1 erasure, ..., 8 erasures.
        let lc: Vec<_> = (0..=12).map(|f| budget_errors(12, f)).collect();
        let expected = [6, 5, 4, 3, 3, 2, 1, 0, 0].map(Some);
        assert_eq!(lc[..9], expected);
        assert!(lc[9..].iter().all(Option::is_none));
        // HDU (16): up to 10 erasures; ESS (8): up to 5.
        assert_eq!(budget_errors(16, 10), Some(0));
        assert_eq!(budget_errors(16, 11), None);
        assert_eq!(budget_errors(8, 5), Some(0));
        assert_eq!(budget_errors(8, 6), None);
        // Every word the errors-only decoder corrected, with its erased
        // symbols read as errors (e + f ≤ t), is still accepted.
        for parity in [8, 12, 16] {
            for erased in 0..=parity / 2 {
                for errors in 0..=parity / 2 - erased {
                    assert!(within_budget(parity, errors, erased));
                }
            }
        }
    }

    /// Number of words of length `n` within `radius` symbols of a given
    /// word, over GF(2^6).
    fn ball_volume(n: usize, radius: usize) -> f64 {
        let binomial =
            |n: usize, k: usize| (0..k).fold(1.0, |c, i| c * (n - i) as f64 / (i + 1) as f64);
        let nonzero = f64::from(HEXBIT_VALUES - 1);
        (0..=radius)
            .map(|i| binomial(n, i) * nonzero.powi(i as i32))
            .sum()
    }

    #[test]
    fn erasure_budget_accepts_random_words_no_more_often() {
        // A uniformly random word decodes with f erasures and up to e
        // errors when its n − f other symbols lie within e of a codeword's:
        // a chance of 64^k·V(n − f, e) / 64^(n − f), against
        // 64^k·V(n, t) / 64^n errors-only. Rule 1 alone must not exceed
        // errors-only at any f (module docs); an erasure costing 1 instead
        // of 3/2 would, from f = 2.
        for (n, k) in [(24, 12), (24, 16), (36, 20)] {
            let parity = n - k;
            let errors_only = ball_volume(n, parity / 2);
            for erased in 1..=parity {
                let Some(errors) = budget_errors(parity, erased) else {
                    continue;
                };
                let erasures_cover = f64::from(HEXBIT_VALUES).powi(erased as i32);
                let ratio = erasures_cover * ball_volume(n - erased, errors) / errors_only;
                assert!(ratio <= 1.0, "({n}, {k}) f = {erased}: {ratio}");
            }
        }
    }

    #[test]
    fn short_corrects_errata_at_capacity() {
        check_capacity::<24, ShortCoefs>(12, short::encode);
    }

    #[test]
    fn medium_corrects_errata_at_capacity() {
        check_capacity::<24, MediumCoefs>(16, medium::encode);
    }

    #[test]
    fn long_corrects_errata_at_capacity() {
        check_capacity::<36, LongCoefs>(20, long::encode);
    }

    #[test]
    fn short_decodes_to_the_erasure_budget() {
        check_budget::<24>(12, short::encode, short::decode);
    }

    #[test]
    fn medium_decodes_to_the_erasure_budget() {
        check_budget::<24>(16, medium::encode, medium::decode);
    }

    #[test]
    fn long_decodes_to_the_erasure_budget() {
        check_budget::<36>(20, long::encode, long::decode);
    }

    #[test]
    fn few_erasures_that_hold_zero_fall_back_to_errors_only() {
        // Link control with zeros at four erased positions and four errors
        // elsewhere: 2e + ⌈3f/2⌉ = 14 is beyond the budget of 12, but the
        // zeros read in are right, so the errors-only decode has 4 ≤ 6.
        let mut sent = [Hexbit::default(); 24];
        for (position, value) in [(0, 0o12), (2, 0o34), (5, 0o56), (8, 0o70), (11, 0o01)] {
            sent[position] = Hexbit::new(value);
        }
        short::encode(&mut sent);
        let mut received = sent;
        let mut erasures = Erasures::new();
        for position in [1, 3, 4, 6] {
            assert_eq!(sent[position].bits(), 0);
            erasures.insert(position);
        }
        for position in [9, 14, 18, 22] {
            received[position] = Hexbit::new(received[position].bits() ^ 0o25);
        }
        assert_eq!(
            short::decode(&mut received, erasures),
            Some((&sent[..12], 4))
        );
    }

    /// A clear call's encryption sync: algorithm ID 0x80 (hexbit 12 is
    /// 0o40), key ID and message indicator zero.
    fn clear_ess() -> [Hexbit; 24] {
        let mut sent = [Hexbit::default(); 24];
        sent[12] = Hexbit::new(0o40);
        medium::encode(&mut sent);
        sent
    }

    #[test]
    fn clear_ess_with_four_erased_parity_hexbits_and_an_error_decodes() {
        // ESS at f = 4: the budget allows one error (2 + 6 ≤ 8). For every
        // 4 of the 8 parity hexbits erased and read as 0, and one error at
        // each other position (zeroing the algorithm ID among them, which
        // leaves the word 4 from the all-zero codeword), the clear ESS
        // decodes as sent, never as the all-zero ESS (an encrypted vote).
        let sent = clear_ess();
        for erased in (0u32..1 << 8).filter(|mask| mask.count_ones() == 4) {
            let mut base = sent;
            let mut erasures = Erasures::new();
            for position in (16..24).filter(|position| erased & 1 << (position - 16) != 0) {
                base[position] = Hexbit::default();
                erasures.insert(position);
            }
            for position in (0..24).filter(|&position| !erasures.contains(position)) {
                for error in [0o01, 0o40, 0o77] {
                    let mut received = base;
                    received[position] = Hexbit::new(received[position].bits() ^ error);
                    assert_eq!(
                        medium::decode(&mut received, erasures),
                        Some((&sent[..16], 1)),
                        "erased {erased:08b}, error {error:o} at {position}"
                    );
                }
            }
        }
    }

    #[test]
    fn link_control_with_most_hexbits_erased_does_not_decode() {
        // As on the rush-hour capture: an LDU1 with 20 of its 24 hexbits
        // in failed Hamming words, read as 0, is at most 4 hexbits from
        // the all-zero codeword, which the errors-only decoder took for a
        // link control with talkgroup 0. Twenty erasures are beyond both
        // rules.
        let mut sent = [Hexbit::default(); 24];
        for (position, value) in [(5, 0o01), (9, 0o12), (10, 0o34), (11, 0o56)] {
            sent[position] = Hexbit::new(value);
        }
        short::encode(&mut sent);
        let mut received = [Hexbit::default(); 24];
        let mut erasures = Erasures::new();
        for position in 0..24 {
            if position % 6 == 0 {
                received[position] = sent[position];
            } else {
                erasures.insert(position);
            }
        }
        let mut errors_only = received;
        assert!(
            short::decode(&mut errors_only, Erasures::new())
                .is_some_and(|(data, _)| data.iter().all(|h| h.bits() == 0))
        );
        assert_eq!(short::decode(&mut received, erasures), None);
    }

    #[test]
    fn many_erasures_read_as_zero_do_not_decode() {
        // A clear call's ESS (algorithm ID 0x80, all else zero) with its 8
        // parity hexbits erased and read as 0 is one hexbit from the
        // all-zero codeword: the errors-only decoder took it for an
        // all-zero ESS, algorithm ID 0x00. With f = 8 > 4 it is not used,
        // and 8 erasures are beyond the budget.
        let sent = clear_ess();
        let mut received = sent;
        let mut erasures = Erasures::new();
        for (position, hexbit) in received.iter_mut().enumerate().skip(16) {
            *hexbit = Hexbit::default();
            erasures.insert(position);
        }
        let mut errors_only = received;
        assert!(
            medium::decode(&mut errors_only, Erasures::new())
                .is_some_and(|(data, _)| data.iter().all(|h| h.bits() == 0))
        );
        assert_eq!(medium::decode(&mut received, erasures), None);
    }

    #[test]
    fn erasures_track_positions() {
        let mut erasures = Erasures::new();
        erasures.insert(0);
        erasures.insert(35);
        erasures.insert(35);
        erasures.insert(64);
        assert_eq!(erasures.count(), 2);
        assert!(erasures.contains(0) && erasures.contains(35));
        assert!(!erasures.contains(1) && !erasures.contains(64));
    }

    // ---- Erasures against the errors-only decoder, through the inner codes ----

    /// An inner code carrying an RS word's hexbits (TIA-102.BAAA-B).
    struct Inner {
        /// Bits per inner codeword.
        bits: u32,
        /// Hexbits per inner codeword: 1, or 2 for the TDULC's Golay (24,12).
        hexbits: usize,
        encode: fn(u16) -> u32,
        decode: fn(u32) -> Option<u16>,
    }

    fn hamming_encode(data: u16) -> u32 {
        u32::from(hamming::shortened::encode(data as u8))
    }

    fn hamming_decode(word: u32) -> Option<u16> {
        hamming::shortened::decode(word as u16).map(|(data, _)| u16::from(data))
    }

    fn golay_18_encode(data: u16) -> u32 {
        golay::shortened::encode(data as u8)
    }

    fn golay_18_decode(word: u32) -> Option<u16> {
        golay::shortened::decode(word).map(|(data, _)| u16::from(data))
    }

    fn golay_24_decode(word: u32) -> Option<u16> {
        golay::extended::decode(word).map(|(data, _)| data)
    }

    /// LDU1 link control and LDU2 ESS: Hamming (10,6,3).
    const HAMMING_10: Inner = Inner {
        bits: 10,
        hexbits: 1,
        encode: hamming_encode,
        decode: hamming_decode,
    };

    /// HDU: Golay (18,6,8).
    const GOLAY_18: Inner = Inner {
        bits: 18,
        hexbits: 1,
        encode: golay_18_encode,
        decode: golay_18_decode,
    };

    /// TDULC: Golay (24,12,8), two hexbits per word.
    const GOLAY_24: Inner = Inner {
        bits: 24,
        hexbits: 2,
        encode: golay::extended::encode,
        decode: golay_24_decode,
    };

    /// `sent` through `inner` with each coded bit flipped with probability
    /// `flip` (1/2 makes a uniformly random received word). Hexbits of a
    /// word the inner code cannot decode are erasures, received as 0.
    fn receive<const N: usize>(
        rng: &mut SmallRng,
        inner: &Inner,
        sent: &[Hexbit; N],
        flip: f64,
    ) -> ([Hexbit; N], Erasures) {
        let mut received = [Hexbit::default(); N];
        let mut erasures = Erasures::new();
        for (word_index, group) in sent.chunks(inner.hexbits).enumerate() {
            let data = group
                .iter()
                .fold(0, |data, h| (data << 6) | u16::from(h.bits()));
            let mut word = (inner.encode)(data);
            for bit in 0..inner.bits {
                if rng.random_bool(flip) {
                    word ^= 1 << bit;
                }
            }
            let decoded = (inner.decode)(word);
            for offset in 0..inner.hexbits {
                let position = word_index * inner.hexbits + offset;
                let shift = 6 * (inner.hexbits - 1 - offset);
                match decoded {
                    Some(data) => received[position] = Hexbit::new(((data >> shift) & 0x3F) as u8),
                    None => erasures.insert(position),
                }
            }
        }
        (received, erasures)
    }

    /// Outcomes of decoding received words.
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    struct Outcomes {
        /// Decoded to the sent data.
        right: u32,
        /// Decoded to other data: a miscorrection.
        wrong: u32,
        /// Not decoded.
        failed: u32,
    }

    impl Outcomes {
        fn count(&mut self, decoded: Option<&[Hexbit]>, sent: &[Hexbit]) {
            match decoded {
                Some(data) if data == sent => self.right += 1,
                Some(_) => self.wrong += 1,
                None => self.failed += 1,
            }
        }
    }

    /// Decode `trials` random codewords sent through `inner` at bit flip
    /// probability `flip`, errors-only (this decoder with no erasures, the
    /// erased hexbits read as 0) and with erasures. Returns both outcomes.
    fn compare<const N: usize>(
        data_len: usize,
        (encode, decode): (Encoder<N>, Decoder<N>),
        inner: &Inner,
        flip: f64,
        trials: u32,
    ) -> (Outcomes, Outcomes) {
        let mut rng = SmallRng::seed_from_u64(1700);
        let (mut errors_only, mut with_erasures) = (Outcomes::default(), Outcomes::default());
        for _ in 0..trials {
            let mut sent = random_data::<N>(&mut rng, data_len);
            encode(&mut sent);
            let (received, erasures) = receive(&mut rng, inner, &sent, flip);
            let mut word = received;
            errors_only.count(
                decode(&mut word, Erasures::new()).map(|(d, _)| d),
                &sent[..data_len],
            );
            let mut word = received;
            with_erasures.count(
                decode(&mut word, erasures).map(|(d, _)| d),
                &sent[..data_len],
            );
        }
        (errors_only, with_erasures)
    }

    /// One RS word's comparison: bit flip probability and trials in,
    /// errors-only and erasure outcomes out.
    type Chain = fn(f64, u32) -> (Outcomes, Outcomes);

    fn link_control(flip: f64, trials: u32) -> (Outcomes, Outcomes) {
        compare::<24>(
            12,
            (short::encode, short::decode),
            &HAMMING_10,
            flip,
            trials,
        )
    }

    fn encryption_sync(flip: f64, trials: u32) -> (Outcomes, Outcomes) {
        compare::<24>(
            16,
            (medium::encode, medium::decode),
            &HAMMING_10,
            flip,
            trials,
        )
    }

    fn header(flip: f64, trials: u32) -> (Outcomes, Outcomes) {
        compare::<36>(20, (long::encode, long::decode), &GOLAY_18, flip, trials)
    }

    fn terminator(flip: f64, trials: u32) -> (Outcomes, Outcomes) {
        compare::<24>(12, (short::encode, short::decode), &GOLAY_24, flip, trials)
    }

    /// The four RS words of a voice channel with their inner codes.
    const CHAINS: [(&str, Chain); 4] = [
        ("LC", link_control),
        ("ESS", encryption_sync),
        ("HDU", header),
        ("TDULC", terminator),
    ];

    #[test]
    fn random_words_miscorrect_no_more_often_with_erasures() {
        for (name, chain) in CHAINS {
            let (errors_only, with_erasures) = chain(0.5, 2_000);
            assert!(
                with_erasures.wrong <= errors_only.wrong,
                "{name}: {with_erasures:?} vs errors-only {errors_only:?}"
            );
        }
    }

    #[test]
    fn erasures_decode_more_noisy_words_without_more_miscorrections() {
        // Bit flip rates where the errors-only decoder fails often.
        for ((name, chain), flip) in CHAINS.into_iter().zip([0.07, 0.07, 0.11, 0.10]) {
            let (errors_only, with_erasures) = chain(flip, 2_000);
            assert!(
                with_erasures.right > errors_only.right && with_erasures.wrong <= errors_only.wrong,
                "{name}: {with_erasures:?} vs errors-only {errors_only:?}"
            );
        }
    }

    /// Miscorrection and success rates for the report (#170):
    /// `cargo test --release -p trunker --lib erasure_rates -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement: millions of decodes"]
    fn erasure_rates() {
        for (name, chain) in CHAINS {
            for flip in [0.03, 0.05, 0.07, 0.09, 0.11, 0.13, 0.5] {
                let trials = if flip == 0.5 { 5_000_000 } else { 200_000 };
                let (errors_only, with_erasures) = chain(flip, trials);
                println!(
                    "{name} flip {flip}: errors-only {errors_only:?}, erasures {with_erasures:?} of {trials}"
                );
            }
        }
    }

    #[test]
    fn validate_coefs() {
        ShortCoefs::default().validate();
        MediumCoefs::default().validate();
        LongCoefs::default().validate();
    }

    #[test]
    fn verify_short_generator_polynomial() {
        // g(x) = (x + alpha^1)(x + alpha^2)...(x + alpha^8) for minimum distance 13
        // but the first 8 roots (d-1=12 roots, but polynomial is degree 8 for the parity)
        // Actually for short (24,12,13), d=13, so g(x) has roots alpha^1..alpha^12
        // but the polynomial coefficients match the reference.
        let p = Polynomial::<ShortCoefs>::new(
            [Codeword::for_power(1), Codeword::for_power(0)].into_iter(),
        ) * Polynomial::new([Codeword::for_power(2), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(3), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(4), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(5), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(6), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(7), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(8), Codeword::for_power(0)].into_iter());

        assert_eq!(p.degree().unwrap(), 8);
        assert_eq!(p.coef(0).bits(), 0o26);
        assert_eq!(p.coef(1).bits(), 0o06);
        assert_eq!(p.coef(2).bits(), 0o24);
        assert_eq!(p.coef(3).bits(), 0o57);
        assert_eq!(p.coef(4).bits(), 0o60);
        assert_eq!(p.coef(5).bits(), 0o45);
        assert_eq!(p.coef(6).bits(), 0o75);
        assert_eq!(p.coef(7).bits(), 0o67);
        assert_eq!(p.coef(8).bits(), 0o01);
    }

    #[test]
    fn verify_medium_generator_polynomial() {
        let p = Polynomial::<MediumCoefs>::new(
            [Codeword::for_power(1), Codeword::for_power(0)].into_iter(),
        ) * Polynomial::new([Codeword::for_power(2), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(3), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(4), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(5), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(6), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(7), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(8), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(9), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(10), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(11), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(12), Codeword::for_power(0)].into_iter());

        assert_eq!(p.degree().unwrap(), 12);
        assert_eq!(p.coef(0).bits(), 0o50);
        assert_eq!(p.coef(1).bits(), 0o41);
        assert_eq!(p.coef(2).bits(), 0o02);
        assert_eq!(p.coef(3).bits(), 0o74);
        assert_eq!(p.coef(4).bits(), 0o11);
        assert_eq!(p.coef(5).bits(), 0o60);
        assert_eq!(p.coef(6).bits(), 0o34);
        assert_eq!(p.coef(7).bits(), 0o71);
        assert_eq!(p.coef(8).bits(), 0o03);
        assert_eq!(p.coef(9).bits(), 0o55);
        assert_eq!(p.coef(10).bits(), 0o05);
        assert_eq!(p.coef(11).bits(), 0o71);
        assert_eq!(p.coef(12).bits(), 0o01);
    }

    #[test]
    fn short_encode_decode_clean() {
        let mut buf = [Hexbit::default(); 24];
        buf[0] = Hexbit::new(1);

        short::encode(&mut buf);
        let (data, err) = short::decode(&mut buf, Erasures::new()).unwrap();
        assert_eq!(err, 0);
        assert_eq!(data[0].bits(), 1);
        for h in &data[1..] {
            assert_eq!(h.bits(), 0);
        }
    }

    #[test]
    fn short_decode_corrects_6_errors() {
        let mut buf = [Hexbit::default(); 24];
        buf[0] = Hexbit::new(1);
        short::encode(&mut buf);

        // Introduce 6 errors at various positions.
        buf[0] = Hexbit::new(0o00);
        buf[2] = Hexbit::new(0o60);
        buf[7] = Hexbit::new(0o42);
        buf[13] = Hexbit::new(0o14);
        buf[18] = Hexbit::new(0o56);
        buf[23] = Hexbit::new(0o72);

        let (data, err) = short::decode(&mut buf, Erasures::new()).unwrap();
        assert_eq!(err, 6);
        assert_eq!(data.len(), 12);
        assert_eq!(data[0].bits(), 1);
        for h in &data[1..] {
            assert_eq!(h.bits(), 0);
        }
    }

    #[test]
    fn medium_encode_decode_clean() {
        let mut buf = [Hexbit::default(); 24];
        buf[0] = Hexbit::new(1);

        medium::encode(&mut buf);
        let (data, err) = medium::decode(&mut buf, Erasures::new()).unwrap();
        assert_eq!(err, 0);
        assert_eq!(data[0].bits(), 1);
        for h in &data[1..] {
            assert_eq!(h.bits(), 0);
        }
    }

    #[test]
    fn medium_decode_corrects_4_errors() {
        let mut buf = [Hexbit::default(); 24];
        buf[0] = Hexbit::new(1);
        medium::encode(&mut buf);

        // Introduce 4 errors.
        buf[0] = Hexbit::new(0o00);
        buf[10] = Hexbit::new(0o60);
        buf[16] = Hexbit::new(0o42);
        buf[23] = Hexbit::new(0o14);

        let (data, err) = medium::decode(&mut buf, Erasures::new()).unwrap();
        assert_eq!(err, 4);
        assert_eq!(data.len(), 16);
        assert_eq!(data[0].bits(), 1);
        for h in &data[1..] {
            assert_eq!(h.bits(), 0);
        }
    }

    #[test]
    fn short_single_error_at_each_position() {
        let data_vals: [u8; 12] = [0o77; 12];
        let expected: Vec<Hexbit> = data_vals.iter().map(|&v| Hexbit::new(v)).collect();

        for i in 0..24 {
            let mut buf = [Hexbit::default(); 24];
            for (j, &v) in data_vals.iter().enumerate() {
                buf[j] = Hexbit::new(v);
            }
            short::encode(&mut buf);
            buf[i] = Hexbit::new(0);

            let (data, err) = short::decode(&mut buf, Erasures::new()).unwrap();
            assert_eq!(err, 1, "position {i}");
            assert_eq!(data, &expected[..], "data mismatch at position {i}");
        }
    }

    #[test]
    fn medium_single_error_at_each_position() {
        let data_vals: [u8; 16] = [0o77; 16];
        let expected: Vec<Hexbit> = data_vals.iter().map(|&v| Hexbit::new(v)).collect();

        for i in 0..24 {
            let mut buf = [Hexbit::default(); 24];
            for (j, &v) in data_vals.iter().enumerate() {
                buf[j] = Hexbit::new(v);
            }
            medium::encode(&mut buf);
            buf[i] = Hexbit::new(0);

            let (data, err) = medium::decode(&mut buf, Erasures::new()).unwrap();
            assert_eq!(err, 1, "position {i}");
            assert_eq!(data, &expected[..], "data mismatch at position {i}");
        }
    }

    #[test]
    fn short_out_of_bounds_correction_returns_none() {
        // This word caused attempted access at location 61 in p25.rs.
        let mut w = [
            Hexbit::new(0),
            Hexbit::new(0),
            Hexbit::new(0),
            Hexbit::new(4),
            Hexbit::new(0),
            Hexbit::new(3),
            Hexbit::new(34),
            Hexbit::new(28),
            Hexbit::new(7),
            Hexbit::new(13),
            Hexbit::new(61),
            Hexbit::new(32),
            Hexbit::new(27),
            Hexbit::new(55),
            Hexbit::new(49),
            Hexbit::new(7),
            Hexbit::new(0),
            Hexbit::new(0),
            Hexbit::new(0),
            Hexbit::new(0),
            Hexbit::new(0),
            Hexbit::new(0),
            Hexbit::new(0),
            Hexbit::new(0),
        ];
        assert_eq!(short::decode(&mut w, Erasures::new()), None);
    }

    #[test]
    fn medium_out_of_bounds_correction_returns_none() {
        // This word caused attempted access at location 34 in p25.rs.
        let mut w = [
            Hexbit::new(0),
            Hexbit::new(0),
            Hexbit::new(0),
            Hexbit::new(0),
            Hexbit::new(51),
            Hexbit::new(19),
            Hexbit::new(8),
            Hexbit::new(35),
            Hexbit::new(48),
            Hexbit::new(61),
            Hexbit::new(0),
            Hexbit::new(1),
            Hexbit::new(11),
            Hexbit::new(44),
            Hexbit::new(10),
            Hexbit::new(0),
            Hexbit::new(11),
            Hexbit::new(0),
            Hexbit::new(15),
            Hexbit::new(56),
            Hexbit::new(50),
            Hexbit::new(0),
            Hexbit::new(0),
            Hexbit::new(0),
        ];
        assert_eq!(medium::decode(&mut w, Erasures::new()), None);
    }

    #[test]
    fn long_encode_decode_clean() {
        let mut buf = [Hexbit::default(); 36];
        buf[0] = Hexbit::new(1);

        long::encode(&mut buf);
        let (data, err) = long::decode(&mut buf, Erasures::new()).unwrap();
        assert_eq!(err, 0);
        assert_eq!(data[0].bits(), 1);
        for h in &data[1..] {
            assert_eq!(h.bits(), 0);
        }
    }

    #[test]
    fn long_encode_decode_all_ones() {
        let mut buf = [Hexbit::default(); 36];
        for h in &mut buf[..20] {
            *h = Hexbit::new(0o77);
        }
        long::encode(&mut buf);

        let (data, err) = long::decode(&mut buf, Erasures::new()).unwrap();
        assert_eq!(err, 0);
        for h in data {
            assert_eq!(h.bits(), 0o77);
        }
    }

    #[test]
    fn long_decode_corrects_8_errors() {
        let mut buf = [Hexbit::default(); 36];
        buf[0] = Hexbit::new(1);
        long::encode(&mut buf);

        // Introduce 8 errors at various positions.
        buf[0] = Hexbit::new(0o00);
        buf[2] = Hexbit::new(0o43);
        buf[5] = Hexbit::new(0o21);
        buf[10] = Hexbit::new(0o11);
        buf[18] = Hexbit::new(0o67);
        buf[22] = Hexbit::new(0o04);
        buf[27] = Hexbit::new(0o12);
        buf[30] = Hexbit::new(0o32);

        let (data, err) = long::decode(&mut buf, Erasures::new()).unwrap();
        assert_eq!(err, 8);
        assert_eq!(data.len(), 20);
        assert_eq!(data[0].bits(), 1);
        for h in &data[1..] {
            assert_eq!(h.bits(), 0);
        }
    }

    #[test]
    fn long_single_error_at_each_position() {
        let data_vals: [u8; 20] = [0o77; 20];
        let expected: Vec<Hexbit> = data_vals.iter().map(|&v| Hexbit::new(v)).collect();

        for i in 0..36 {
            let mut buf = [Hexbit::default(); 36];
            for (j, &v) in data_vals.iter().enumerate() {
                buf[j] = Hexbit::new(v);
            }
            long::encode(&mut buf);
            buf[i] = Hexbit::new(0);

            let (data, err) = long::decode(&mut buf, Erasures::new()).unwrap();
            assert_eq!(err, 1, "position {i}");
            assert_eq!(data, &expected[..], "data mismatch at position {i}");
        }
    }

    #[test]
    fn verify_long_generator_polynomial() {
        let p = Polynomial::<LongCoefs>::new(
            [Codeword::for_power(1), Codeword::for_power(0)].into_iter(),
        ) * Polynomial::new([Codeword::for_power(2), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(3), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(4), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(5), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(6), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(7), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(8), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(9), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(10), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(11), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(12), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(13), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(14), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(15), Codeword::for_power(0)].into_iter())
            * Polynomial::new([Codeword::for_power(16), Codeword::for_power(0)].into_iter());

        assert_eq!(p.degree().unwrap(), 16);
        assert_eq!(p.coef(0).bits(), 0o60);
        assert_eq!(p.coef(1).bits(), 0o73);
        assert_eq!(p.coef(2).bits(), 0o46);
        assert_eq!(p.coef(3).bits(), 0o51);
        assert_eq!(p.coef(4).bits(), 0o73);
        assert_eq!(p.coef(5).bits(), 0o05);
        assert_eq!(p.coef(6).bits(), 0o42);
        assert_eq!(p.coef(7).bits(), 0o64);
        assert_eq!(p.coef(8).bits(), 0o33);
        assert_eq!(p.coef(9).bits(), 0o22);
        assert_eq!(p.coef(10).bits(), 0o27);
        assert_eq!(p.coef(11).bits(), 0o21);
        assert_eq!(p.coef(12).bits(), 0o23);
        assert_eq!(p.coef(13).bits(), 0o02);
        assert_eq!(p.coef(14).bits(), 0o35);
        assert_eq!(p.coef(15).bits(), 0o34);
        assert_eq!(p.coef(16).bits(), 0o01);
    }
}
