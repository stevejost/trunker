//! Errors-and-erasures decoding of the P25 Reed-Solomon codes over GF(2^6)
//! (#170): Berlekamp-Massey, Chien search and Forney.
//!
//! A received word r(x) = Σ r_i x^i of a code with 2t = n − k parity
//! symbols is a codeword when its syndromes S_j = r(α^j), j = 1..2t, are
//! all zero (the generator's roots are α^1..α^2t, TIA-102.BAAA-B §4.9;
//! each code is shortened from length 63, so positions n..62 are unused).
//! An *erasure* is a symbol whose position is known to be unreliable (its
//! inner Hamming or Golay word failed to decode); an *error* is a wrong
//! symbol at an unknown position. A word with e errors and f erasures is
//! corrected whenever 2e + f ≤ 2t:
//!
//! 1. The erasure locator Γ(x) = Π (1 + X_i x), X_i = α^i for each erased
//!    position i, seeds Berlekamp-Massey, which extends it with the error
//!    locations into the errata locator Λ(x) of degree e + f.
//! 2. A Chien search finds Λ's roots X^{-1} among the word's n positions;
//!    the word fails unless all e + f roots lie there.
//! 3. Forney's formula gives each errata value, Ω(X^{-1}) / Λ'(X^{-1}),
//!    with the evaluator Ω(x) = S(x) Λ(x) mod x^{2t}.
//! 4. The corrected word must have zero syndromes, or the word fails.

use super::galois::{Codeword, Polynomial, PolynomialCoefs};

/// Correct the errata of `word`, a received word of `length` symbols
/// (coefficients 0..length), in place.
///
/// `erasures` are the degrees of the erased symbols: distinct, each below
/// `length`. Returns the number of errors corrected outside the erasures,
/// or `None`, with `word` unchanged, if the word is not within 2e + f ≤ 2t
/// of a codeword: Berlekamp-Massey found more errors than the parity
/// left after the erasures can locate, a locator root lies outside the
/// word (a shortened code's unused positions), or the corrected word is
/// not a codeword.
pub fn correct<P: PolynomialCoefs>(
    word: &mut Polynomial<P>,
    length: usize,
    erasures: &[usize],
) -> Option<usize> {
    if erasures.len() > P::syndromes() {
        return None;
    }
    let syndromes = syndrome_polynomial(word);
    if is_zero(&syndromes) {
        return Some(0);
    }
    let locator = errata_locator(&syndromes, erasures)?;
    let degree = locator.degree()?;
    let evaluator = (syndromes * locator).truncate(P::syndromes() - 1);
    let derivative = locator.deriv();

    let mut corrected = *word;
    let mut roots = 0;
    for position in 0..length {
        let root = Codeword::for_power(position).invert();
        if !locator.eval(root).zero() {
            continue;
        }
        let slope = derivative.eval(root);
        if slope.zero() {
            // A repeated root: no valid errata locator has one.
            return None;
        }
        corrected[position] = corrected[position] + evaluator.eval(root) / slope;
        roots += 1;
    }
    if roots != degree || !is_zero(&syndrome_polynomial(&corrected)) {
        return None;
    }
    *word = corrected;
    Some(degree - erasures.len())
}

/// The syndrome polynomial s(x) = S_1 + S_2 x + ... + S_2t x^{2t−1}.
fn syndrome_polynomial<P: PolynomialCoefs>(word: &Polynomial<P>) -> Polynomial<P> {
    Polynomial::new((1..=P::syndromes()).map(|power| word.eval(Codeword::for_power(power))))
}

/// Whether every coefficient of `polynomial` is zero.
fn is_zero<P: PolynomialCoefs>(polynomial: &Polynomial<P>) -> bool {
    polynomial.degree().is_none()
}

/// The errata locator Λ(x): Berlekamp-Massey over the syndromes, seeded
/// with the erasure locator Γ(x).
///
/// With f erasures the algorithm starts at step f + 1 with Λ = B = Γ and
/// register length L = f, and lengthens the register when 2L ≤ step + f − 1
/// (Blahut's errors-and-erasures form). Returns `None` unless Λ's degree is
/// its register length L and the e = L − f errors it locates fit the
/// parity the erasures leave (2e + f ≤ 2t).
fn errata_locator<P: PolynomialCoefs>(
    syndromes: &Polynomial<P>,
    erasures: &[usize],
) -> Option<Polynomial<P>> {
    let parity = P::syndromes();
    let erased = erasures.len();
    let one = Codeword::for_power(0);
    let x = Polynomial::<P>::unit_power(1);
    let gamma = erasures
        .iter()
        .fold(Polynomial::unit_power(0), |product, &position| {
            product * Polynomial::new([one, Codeword::for_power(position)].into_iter())
        });

    let mut locator = gamma;
    let mut previous = gamma;
    let mut length = erased;
    for step in erased + 1..=parity {
        // Δ = Σ Λ_i S_{step − i}, with S_j the coefficient of x^{j−1}.
        let discrepancy = (0..step).fold(Codeword::default(), |sum, i| {
            sum + locator.coef(i) * syndromes.coef(step - 1 - i)
        });
        previous = previous * x;
        if discrepancy.zero() {
            continue;
        }
        let next = locator + previous * discrepancy;
        if 2 * length < step + erased {
            previous = locator * discrepancy.invert();
            length = step + erased - length;
        }
        locator = next;
    }

    let errors = length.checked_sub(erased)?;
    let fits = 2 * errors + erased <= parity;
    (fits && locator.degree() == Some(length)).then_some(locator)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::coding::galois::impl_polynomial_coefs;
    use rand::rngs::SmallRng;
    use rand::{Rng, SeedableRng};

    // A (24, 16, 9) code's storage: 2t = 8 syndromes, 24 symbols.
    impl_polynomial_coefs!(TestCoefs, 9, 24);
    type TestPoly = Polynomial<TestCoefs>;

    /// Word length of the test code.
    const LENGTH: usize = 24;

    /// Random words decoded in the codeword check.
    const RANDOM_WORDS: usize = 20_000;

    /// The zero codeword with `value` added at each `(position, value)`.
    fn received(errata: &[(usize, Codeword)]) -> TestPoly {
        let mut word = TestPoly::default();
        for &(position, value) in errata {
            word[position] = word[position] + value;
        }
        word
    }

    #[test]
    fn zero_syndromes_mean_no_errors() {
        let mut word = TestPoly::default();
        assert_eq!(correct(&mut word, LENGTH, &[]), Some(0));
        assert_eq!(correct(&mut word, LENGTH, &[3, 7]), Some(0));
    }

    #[test]
    fn locates_and_corrects_four_errors() {
        let errata = [
            (1, Codeword::for_power(0)),
            (9, Codeword::for_power(11)),
            (15, Codeword::for_power(33)),
            (23, Codeword::for_power(55)),
        ];
        let mut word = received(&errata);
        assert_eq!(correct(&mut word, LENGTH, &[]), Some(4));
        assert!(is_zero(&word));
    }

    #[test]
    fn corrects_eight_erasures() {
        let positions = [0, 2, 5, 8, 13, 17, 20, 23];
        let errata = positions.map(|position| (position, Codeword::for_power(position + 7)));
        let mut word = received(&errata);
        assert_eq!(correct(&mut word, LENGTH, &positions), Some(0));
        assert!(is_zero(&word));
    }

    #[test]
    fn an_erasure_may_hold_the_right_symbol() {
        let mut word = received(&[(4, Codeword::for_power(1))]);
        assert_eq!(correct(&mut word, LENGTH, &[4, 10, 11]), Some(0));
        assert!(is_zero(&word));
    }

    #[test]
    fn corrects_two_errors_with_four_erasures() {
        let errata = [
            (3, Codeword::for_power(5)),
            (6, Codeword::for_power(50)),
            (12, Codeword::for_power(17)),
            (19, Codeword::for_power(2)),
            (21, Codeword::for_power(40)),
            (22, Codeword::for_power(9)),
        ];
        let mut word = received(&errata);
        assert_eq!(correct(&mut word, LENGTH, &[3, 12, 19, 22]), Some(2));
        assert!(is_zero(&word));
    }

    #[test]
    fn beyond_the_radius_leaves_the_word_unchanged() {
        // Three errors and three erasures: 2e + f = 9 > 8. Nearest is
        // another codeword or none; either way this one is not found.
        let errata = [
            (0, Codeword::for_power(1)),
            (4, Codeword::for_power(2)),
            (8, Codeword::for_power(3)),
            (12, Codeword::for_power(4)),
            (16, Codeword::for_power(5)),
            (20, Codeword::for_power(6)),
        ];
        let original = received(&errata);
        let mut word = original;
        if correct(&mut word, LENGTH, &[0, 4, 8]).is_none() {
            assert_eq!(word[..], original[..]);
        } else {
            assert!(!is_zero(&word), "decoded to the sent codeword");
        }
    }

    #[test]
    fn every_correction_is_a_codeword() {
        // Uniformly random words with random erasures are mostly beyond
        // the radius. Whatever is accepted must have zero syndromes: the
        // decoder before #170 returned some corrections that were not
        // codewords. Without the final checks, the root count and the
        // syndromes, this fails. Either check alone suffices here: with
        // the root count kept, 3 million such words gave no non-codeword,
        // so the syndrome check guards against a locator bug, not RF.
        let mut rng = SmallRng::seed_from_u64(170);
        let mut accepted = 0;
        for _ in 0..RANDOM_WORDS {
            let symbols: [u8; LENGTH] = std::array::from_fn(|_| rng.random_range(0..64));
            let erased = rng.random_range(0..=TestCoefs::syndromes());
            let erasures = rand::seq::index::sample(&mut rng, LENGTH, erased).into_vec();
            let original = TestPoly::new(symbols.into_iter().map(Codeword::new));
            let mut word = original;
            match correct(&mut word, LENGTH, &erasures) {
                Some(_) => {
                    let syndromes = syndrome_polynomial(&word);
                    assert!(is_zero(&syndromes), "{symbols:?}, erasures {erasures:?}");
                    accepted += 1;
                }
                None => assert_eq!(word[..], original[..]),
            }
        }
        assert!(accepted > 0, "no word decoded");
    }

    #[test]
    fn more_erasures_than_parity_fail() {
        let mut word = received(&[(0, Codeword::for_power(1))]);
        let erasures: Vec<usize> = (0..9).collect();
        assert_eq!(correct(&mut word, LENGTH, &erasures), None);
    }
}
