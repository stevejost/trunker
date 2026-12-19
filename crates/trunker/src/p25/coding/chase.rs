//! Chase-2 soft-decision decoding around a hard-decision decoder.
//!
//! Chase's second algorithm (D. Chase, "A class of algorithms for decoding
//! block codes with channel measurement information", IEEE Trans. Inf.
//! Theory IT-18, 1972) turns a complete hard-decision decoder into a
//! near-ML soft-decision decoder:
//!
//! 1. Find the [`LEAST_RELIABLE_BITS`] positions of the received hard word
//!    with the lowest reliability.
//! 2. For each of the 2^p subsets of those positions, flip the subset and
//!    hard-decode the result. The empty subset is the plain hard decode.
//! 3. Of the candidate codewords, keep the one with the smallest
//!    correlation discrepancy: the sum of the reliabilities of the bits in
//!    which it differs from the hard word. For antipodal signalling in
//!    white Gaussian noise that is the most likely candidate.
//! 4. Guard: keep the hard decode unless that candidate's discrepancy is
//!    lower by more than [`OVERRIDE_MARGIN`] times the word's mean
//!    reliability.
//!
//! The error count returned is the Hamming distance between the received
//! hard word and the chosen codeword, which is what a hard decoder reports
//! as bits corrected. The IMBE repeat and mute rules (TIA-102.BABA Eqs
//! 96–98) use that count as a channel bit-error estimate, so it keeps its
//! meaning.
//!
//! Two properties follow from the hard decoder being complete and
//! nearest-codeword, as it is for the perfect Golay (23,12) and Hamming
//! (15,11) codes:
//!
//! - The error count is never below the hard decoder's: the hard result is
//!   the nearest codeword, so every other candidate is at least as far.
//! - Whenever Chase-2 returns a codeword other than the hard one, its error
//!   count exceeds the code's guaranteed radius t (more than 3 for Golay,
//!   more than 1 for Hamming), because any other codeword is at least
//!   d − t from the word. So a wrong answer reported with t or fewer
//!   errors is always the hard decoder's own wrong answer.

/// Number of least reliable bits whose flip patterns are tried (p).
///
/// p = 4 gives 16 hard decodes per word. Without the override margin it
/// matches soft ML decoding within about 0.1 dB for both voice codes
/// (Monte Carlo in this module's tests), so more bits would buy nothing.
pub(super) const LEAST_RELIABLE_BITS: usize = 4;

/// Number of test patterns: every subset of the least reliable bits.
const TEST_PATTERNS: u32 = 1 << LEAST_RELIABLE_BITS;

/// How much less discrepancy a candidate needs than the hard decode to
/// replace it, as a fraction of the word's mean reliability.
///
/// With exactly matched reliabilities a margin only costs gain, but real
/// soft levels are not calibrated AWGN metrics, and a wrong override turns
/// a correct word into a wrong one. In Monte Carlo with the reliabilities
/// blurred by Gaussian noise of half the signal amplitude, Chase-2 without
/// a margin is worse than hard decoding above about 3 dB for Hamming
/// (15,11) and 5 dB for Golay (23,12). A margin of 0.5 still loses on
/// Hamming at 7 and 8 dB, and 0.75 at 8 dB; 1.0 is the smallest tried that
/// keeps both codes no worse than hard decoding from 0 to 8 dB. On matched
/// reliabilities it keeps most of the Golay gain (word errors at 4 dB
/// 3.8% hard, 0.7% here, 0.37% unguarded) and about a third of the
/// Hamming gain.
const OVERRIDE_MARGIN: f32 = 1.0;

/// Chase-2 decode of an `N`-bit hard word.
///
/// `reliabilities[i]` is the reliability of bit `i` of `word` (bit 0 is the
/// least significant); larger means more reliable, on any linear scale.
/// Negative and NaN values count as 0, the least reliable. `nearest` must
/// map any `N`-bit word to its nearest codeword.
///
/// Returns `(codeword, error_count)`, where `error_count` is the Hamming
/// distance from `word` to `codeword`.
pub(super) fn decode<const N: usize>(
    word: u32,
    reliabilities: &[f32; N],
    nearest: impl Fn(u32) -> u32,
) -> (u32, usize) {
    decode_with_margin(word, reliabilities, nearest, OVERRIDE_MARGIN)
}

/// [`decode`] with an explicit override margin, for the Monte Carlo
/// comparison.
///
/// Ties keep the earlier candidate, so the hard decode wins any tie and the
/// result is deterministic.
fn decode_with_margin<const N: usize>(
    word: u32,
    reliabilities: &[f32; N],
    nearest: impl Fn(u32) -> u32,
    margin: f32,
) -> (u32, usize) {
    // f32::max returns the non-NaN operand, so NaN becomes 0.
    let reliabilities = reliabilities.map(|r| r.max(0.0));
    let positions = least_reliable_positions(&reliabilities);

    let hard = nearest(word);
    let hard_discrepancy = discrepancy(word ^ hard, &reliabilities);
    let mut best = (hard_discrepancy, hard);
    for pattern in 1..TEST_PATTERNS {
        let flips = positions
            .iter()
            .enumerate()
            .filter(|&(bit, _)| pattern & (1 << bit) != 0)
            .fold(0u32, |flips, (_, &position)| flips | (1 << position));
        let candidate = nearest(word ^ flips);
        let candidate_discrepancy = discrepancy(word ^ candidate, &reliabilities);
        if candidate_discrepancy < best.0 {
            best = (candidate_discrepancy, candidate);
        }
    }

    let mean_reliability = reliabilities.iter().sum::<f32>() / N as f32;
    let chosen = if hard_discrepancy - best.0 > margin * mean_reliability {
        best.1
    } else {
        hard
    };
    (chosen, (word ^ chosen).count_ones() as usize)
}

/// Bit positions of the [`LEAST_RELIABLE_BITS`] lowest reliabilities.
///
/// The sort is stable, so equal reliabilities pick the lower bit position.
/// `N` is checked at compile time to hold the positions and fit a `u32`.
fn least_reliable_positions<const N: usize>(
    reliabilities: &[f32; N],
) -> [usize; LEAST_RELIABLE_BITS] {
    const { assert!(N >= LEAST_RELIABLE_BITS && N <= u32::BITS as usize) };
    let mut order: [usize; N] = std::array::from_fn(|position| position);
    order.sort_by(|&a, &b| reliabilities[a].total_cmp(&reliabilities[b]));
    std::array::from_fn(|rank| order[rank])
}

/// Correlation discrepancy of an error pattern: the summed reliability of
/// the bits it flips.
fn discrepancy<const N: usize>(error: u32, reliabilities: &[f32; N]) -> f32 {
    reliabilities
        .iter()
        .enumerate()
        .filter(|&(position, _)| error & (1 << position) != 0)
        .map(|(_, &reliability)| reliability)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nearest codeword of the (3,1) repetition code, for exercising the
    /// search on its own.
    fn repetition_nearest(word: u32) -> u32 {
        if (word & 0b111).count_ones() >= 2 {
            0b111
        } else {
            0
        }
    }

    #[test]
    fn picks_the_least_reliable_positions_in_order() {
        let reliabilities = [0.9, 0.1, 0.5, 0.2, 0.0, 0.7, 0.3];
        assert_eq!(least_reliable_positions(&reliabilities), [4, 1, 3, 6]);
    }

    #[test]
    fn equal_reliabilities_pick_the_lowest_positions() {
        assert_eq!(least_reliable_positions(&[1.0f32; 8]), [0, 1, 2, 3]);
    }

    #[test]
    fn discrepancy_sums_the_flipped_reliabilities() {
        let reliabilities = [1.0, 2.0, 4.0, 8.0];
        assert_eq!(discrepancy(0b1010, &reliabilities), 10.0);
        assert_eq!(discrepancy(0, &reliabilities), 0.0);
    }

    #[test]
    fn soft_information_overrules_the_majority() {
        // Hard majority says 0, but the two zeros are barely zeros and the
        // one is confident: the soft choice is the all-ones codeword.
        let reliabilities = [0.1, 0.1, 5.0, 0.0];
        assert_eq!(
            decode(0b100, &reliabilities, repetition_nearest),
            (0b111, 2)
        );
    }

    #[test]
    fn nan_and_negative_reliabilities_count_as_least_reliable() {
        let reliabilities = [f32::NAN, -3.0, 5.0, 0.0];
        assert_eq!(
            decode(0b100, &reliabilities, repetition_nearest),
            (0b111, 2)
        );
    }

    #[test]
    fn ties_keep_the_hard_decode() {
        let reliabilities = [1.0, 1.0, 1.0, 0.0];
        assert_eq!(decode(0b001, &reliabilities, repetition_nearest), (0, 1));
    }

    #[test]
    fn a_small_soft_advantage_keeps_the_hard_decode() {
        // The hard decode 000 costs 2.0 and 111 costs 1.8. The 0.2 advantage
        // is below the margin (the mean reliability, 0.95), so the
        // hard decode stays; with no margin, 111 wins.
        let reliabilities = [0.9, 0.9, 2.0, 0.0];
        assert_eq!(decode(0b100, &reliabilities, repetition_nearest), (0, 1));
        assert_eq!(
            decode_with_margin(0b100, &reliabilities, repetition_nearest, 0.0),
            (0b111, 2)
        );
    }

    #[test]
    fn all_zero_reliabilities_keep_the_hard_decode() {
        assert_eq!(decode(0b100, &[0.0; 4], repetition_nearest), (0, 1));
    }
}

/// Monte Carlo comparison of hard and Chase-2 decoding on the voice codes.
///
/// Each word gets random data, Gray-mapped QPSK-equivalent antipodal
/// signalling (two code bits per symbol, so Es/N0 is per dibit as in #167)
/// and white Gaussian noise. The hard word is the sign of each sample.
#[cfg(test)]
mod monte_carlo {
    use super::super::{golay, hamming};
    use super::{OVERRIDE_MARGIN, decode_with_margin, discrepancy};
    use rand::rngs::SmallRng;
    use rand::{Rng, SeedableRng};
    use rand_distr::{Distribution, Normal};

    /// One of the two voice codes.
    struct Code {
        name: &'static str,
        data_bits: u32,
        /// Guaranteed correction radius t.
        radius: usize,
        encode: fn(u32) -> u32,
        nearest: fn(u32) -> u32,
    }

    const GOLAY: Code = Code {
        name: "Golay(23,12)",
        data_bits: 12,
        radius: 3,
        encode: |data| golay::standard::encode(data as u16),
        nearest: golay::standard::nearest_codeword,
    };

    const HAMMING: Code = Code {
        name: "Hamming(15,11)",
        data_bits: 11,
        radius: 1,
        encode: |data| u32::from(hamming::standard::encode(data as u16)),
        nearest: hamming::standard::nearest_codeword,
    };

    /// How the reliabilities relate to the channel.
    #[derive(Clone, Copy, Debug)]
    enum Reliability {
        /// |y| of the received sample: the matched AWGN metric.
        Matched,
        /// |y| plus Gaussian noise of half the signal amplitude: a soft
        /// level that only roughly tracks which bits are wrong.
        Blurred,
        /// |y'| of an independent noisy sample: says nothing about which
        /// bits are wrong (the worst case).
        Uninformative,
    }

    /// Standard deviation of the noise added for [`Reliability::Blurred`],
    /// relative to the signal amplitude of 1.
    const BLUR_SIGMA: f64 = 0.5;

    /// Word counts from one Monte Carlo run.
    #[derive(Debug, Default, PartialEq)]
    struct Counts {
        words: u64,
        /// Hard decode chose the wrong codeword.
        hard_wrong: u64,
        /// Chase-2 without the margin guard chose the wrong codeword.
        unguarded_wrong: u64,
        /// Unguarded Chase-2 was wrong where hard decoding was right.
        unguarded_induced: u64,
        /// Chase-2 as shipped chose the wrong codeword.
        soft_wrong: u64,
        /// Chase-2 was wrong with an error count of t or less, so the
        /// vocoder sees an ordinarily corrected word.
        soft_undetected: u64,
        /// Chase-2 was wrong where hard decoding was right.
        soft_induced: u64,
        /// Chase-2 reported t or fewer errors for a codeword other than
        /// the hard decoder's: must never happen.
        within_radius_not_hard: u64,
        /// Soft ML (every codeword) was wrong; counted only on request.
        ml_wrong: u64,
    }

    /// One received word: the hard decisions and their reliabilities.
    fn receive<const N: usize>(
        codeword: u32,
        noise: &Normal<f64>,
        reliability: Reliability,
        rng: &mut SmallRng,
    ) -> (u32, [f32; N]) {
        let blur = Normal::new(0.0, BLUR_SIGMA).expect("sigma is positive");
        let mut word = 0u32;
        let reliabilities = std::array::from_fn(|bit| {
            let sent = if codeword & (1 << bit) != 0 {
                -1.0
            } else {
                1.0
            };
            let received = sent + noise.sample(rng);
            if received < 0.0 {
                word |= 1 << bit;
            }
            let reliability = match reliability {
                Reliability::Matched => received.abs(),
                Reliability::Blurred => (received.abs() + blur.sample(rng)).abs(),
                Reliability::Uninformative => (1.0 + noise.sample(rng)).abs(),
            };
            reliability as f32
        });
        (word, reliabilities)
    }

    fn run<const N: usize>(
        code: &Code,
        es_n0_db: f64,
        reliability: Reliability,
        words: u64,
        with_ml: bool,
        seed: u64,
    ) -> Counts {
        let mut rng = SmallRng::seed_from_u64(seed);
        let noise = Normal::new(0.0, 10f64.powf(-es_n0_db / 20.0)).expect("sigma is positive");
        let codewords: Vec<u32> = if with_ml {
            (0..1u32 << code.data_bits).map(code.encode).collect()
        } else {
            Vec::new()
        };
        let mut counts = Counts {
            words,
            ..Counts::default()
        };
        for _ in 0..words {
            let sent = (code.encode)(rng.random::<u32>() & ((1 << code.data_bits) - 1));
            let (word, reliabilities) = receive::<N>(sent, &noise, reliability, &mut rng);
            let hard = (code.nearest)(word);
            let hard_wrong = hard != sent;
            let (unguarded, _) = decode_with_margin(word, &reliabilities, code.nearest, 0.0);
            let (soft, soft_errors) =
                decode_with_margin(word, &reliabilities, code.nearest, OVERRIDE_MARGIN);
            counts.hard_wrong += u64::from(hard_wrong);
            counts.unguarded_wrong += u64::from(unguarded != sent);
            counts.unguarded_induced += u64::from(!hard_wrong && unguarded != sent);
            counts.soft_wrong += u64::from(soft != sent);
            counts.soft_undetected += u64::from(soft != sent && soft_errors <= code.radius);
            counts.soft_induced += u64::from(!hard_wrong && soft != sent);
            counts.within_radius_not_hard += u64::from(soft_errors <= code.radius && soft != hard);
            if with_ml {
                let ml = maximum_likelihood(word, &reliabilities, &codewords);
                counts.ml_wrong += u64::from(ml != sent);
            }
        }
        counts
    }

    /// The codeword with the least correlation discrepancy, by exhaustion.
    fn maximum_likelihood<const N: usize>(
        word: u32,
        reliabilities: &[f32; N],
        codewords: &[u32],
    ) -> u32 {
        let mut best = (f32::INFINITY, 0);
        for &codeword in codewords {
            let discrepancy = discrepancy(word ^ codeword, reliabilities);
            if discrepancy < best.0 {
                best = (discrepancy, codeword);
            }
        }
        best.1
    }

    #[test]
    fn golay_chase_cuts_word_errors_at_4_db() {
        let counts = run::<23>(&GOLAY, 4.0, Reliability::Matched, 20_000, false, 1);
        // About 3.8% hard and 0.7% Chase-2 (the table below).
        assert!(counts.hard_wrong > 600, "{counts:?}");
        assert!(counts.soft_wrong * 4 < counts.hard_wrong, "{counts:?}");
    }

    #[test]
    fn hamming_chase_cuts_word_errors_at_4_db() {
        let counts = run::<15>(&HAMMING, 4.0, Reliability::Matched, 20_000, false, 2);
        // About 20.5% hard and 16.5% Chase-2.
        assert!(counts.hard_wrong > 3_000, "{counts:?}");
        assert!(counts.soft_wrong * 8 < counts.hard_wrong * 7, "{counts:?}");
    }

    #[test]
    fn blurred_reliabilities_are_no_worse_than_hard() {
        // The margin guard is sized so that a soft level which only roughly
        // tracks the errors still does not lose to hard decoding.
        let golay = run::<23>(&GOLAY, 4.0, Reliability::Blurred, 20_000, false, 3);
        assert!(golay.soft_wrong < golay.hard_wrong, "{golay:?}");
        let hamming = run::<15>(&HAMMING, 4.0, Reliability::Blurred, 20_000, false, 4);
        assert!(hamming.soft_wrong < hamming.hard_wrong, "{hamming:?}");
        assert!(
            hamming.soft_induced * 3 < hamming.unguarded_induced,
            "{hamming:?}"
        );
    }

    #[test]
    fn chase_adds_no_undetected_errors() {
        // Every codeword Chase-2 reports with t or fewer errors is the
        // hard decoder's own, even when the reliabilities say nothing: a
        // soft choice the hard decoder would not make is always counted
        // above t.
        for counts in [
            run::<23>(&GOLAY, 2.0, Reliability::Uninformative, 5_000, false, 5),
            run::<15>(&HAMMING, 2.0, Reliability::Uninformative, 5_000, false, 6),
            run::<23>(&GOLAY, 2.0, Reliability::Matched, 5_000, false, 7),
            run::<15>(&HAMMING, 2.0, Reliability::Matched, 5_000, false, 8),
        ] {
            assert_eq!(counts.within_radius_not_hard, 0, "{counts:?}");
            // The test sees soft choices that differ from hard ones.
            assert!(counts.soft_wrong != counts.hard_wrong, "{counts:?}");
        }
    }

    #[test]
    fn runs_are_deterministic() {
        let first = run::<23>(&GOLAY, 3.0, Reliability::Blurred, 2_000, false, 9);
        let second = run::<23>(&GOLAY, 3.0, Reliability::Blurred, 2_000, false, 9);
        assert_eq!(first, second);
    }

    /// Print word error and undetected error rates over a range of Es/N0.
    ///
    /// Run with `cargo test --release -p trunker --lib chase_table --
    /// --ignored --nocapture`.
    #[test]
    #[ignore = "Monte Carlo table, about two minutes in release"]
    fn chase_table() {
        for reliability in [
            Reliability::Matched,
            Reliability::Blurred,
            Reliability::Uninformative,
        ] {
            table::<23>(&GOLAY, reliability);
            table::<15>(&HAMMING, reliability);
        }
    }

    fn table<const N: usize>(code: &Code, reliability: Reliability) {
        const WORDS: u64 = 200_000;
        const ML_WORDS: u64 = 50_000;
        let with_ml = matches!(reliability, Reliability::Matched);
        println!(
            "\n{} {reliability:?} reliabilities, {WORDS} words per point",
            code.name
        );
        println!(
            "Es/N0 dB | hard WER | Chase WER | unguarded | ML WER   | undetected | induced | unguarded induced"
        );
        for es_n0_db in [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0] {
            let seed = (es_n0_db * 10.0) as u64;
            let counts = run::<N>(code, es_n0_db, reliability, WORDS, false, seed);
            let rate = |count: u64, words: u64| 100.0 * count as f64 / words as f64;
            let ml = if with_ml {
                let ml = run::<N>(code, es_n0_db, reliability, ML_WORDS, true, seed + 1000);
                format!("{:7.4}%", rate(ml.ml_wrong, ML_WORDS))
            } else {
                "       -".to_string()
            };
            println!(
                "{es_n0_db:8.1} | {:7.4}% | {:8.4}% | {:8.4}% | {ml} | {:9.4}% | {:6.4}% | {:6.4}%",
                rate(counts.hard_wrong, WORDS),
                rate(counts.soft_wrong, WORDS),
                rate(counts.unguarded_wrong, WORDS),
                rate(counts.soft_undetected, WORDS),
                rate(counts.soft_induced, WORDS),
                rate(counts.unguarded_induced, WORDS),
            );
        }
    }
}
