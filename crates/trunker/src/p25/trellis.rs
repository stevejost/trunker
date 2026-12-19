//! Half-rate trellis (convolutional) coding for P25 TSBK payloads.
//!
//! Encoding maps each input dibit to a pair of output dibits using a 4-state
//! finite state machine (TIA-102.BAAA-B §6.1). Decoding runs the Viterbi
//! algorithm over the whole block with a pluggable branch metric: Hamming
//! distance on hard dibits, or squared distance on soft levels (#167).

use crate::p25::consts::{CODING_DIBITS, TSBK_DIBITS};
use crate::p25::soft::SoftDibit;
use crate::p25::types::Dibit;

/// Number of states in the half-rate trellis FSM.
const NUM_STATES: usize = 4;

/// Constellation pairs table (16 entries).
///
/// Each entry is `(hi_dibit, lo_dibit)` forming the output pair for a
/// state transition. Indexed by `PAIR_INDEX[current_state][next_state]`.
const CONSTELLATION_PAIRS: [(u8, u8); 16] = [
    (0b00, 0b10), // 0
    (0b10, 0b10), // 1
    (0b01, 0b11), // 2
    (0b11, 0b11), // 3
    (0b11, 0b10), // 4
    (0b01, 0b10), // 5
    (0b10, 0b11), // 6
    (0b00, 0b11), // 7
    (0b11, 0b01), // 8
    (0b01, 0b01), // 9
    (0b10, 0b00), // 10
    (0b00, 0b00), // 11
    (0b00, 0b01), // 12
    (0b10, 0b01), // 13
    (0b01, 0b00), // 14
    (0b11, 0b00), // 15
];

/// State transition to constellation pair index mapping.
///
/// `PAIR_INDEX[current_state][next_state]` gives the index into
/// `CONSTELLATION_PAIRS` for that transition.
const PAIR_INDEX: [[usize; NUM_STATES]; NUM_STATES] =
    [[0, 15, 12, 3], [4, 11, 8, 7], [13, 2, 1, 14], [9, 6, 5, 10]];

/// Half-rate trellis encoder.
///
/// Encodes a sequence of input dibits into constellation pairs using a
/// 4-state finite state machine. Used for test vectors and to re-encode
/// decoded TSBKs for the data-aided pulse tap (#164).
#[derive(Debug, Default)]
pub struct TrellisEncoder {
    /// Current FSM state.
    state: usize,
}

impl TrellisEncoder {
    /// Create a new encoder at the initial state (0).
    pub fn new() -> Self {
        Self { state: 0 }
    }

    /// Encode one input dibit, returning the output pair `(hi, lo)`.
    pub fn encode(&mut self, input: Dibit) -> (Dibit, Dibit) {
        let next = input.bits() as usize;
        let idx = PAIR_INDEX[self.state][next];
        let (hi, lo) = CONSTELLATION_PAIRS[idx];
        self.state = next;
        (Dibit::new(hi), Dibit::new(lo))
    }

    /// Flush the encoder with dibit 00, returning the final pair.
    pub fn flush(&mut self) -> (Dibit, Dibit) {
        self.encode(Dibit::new(0b00))
    }

    /// Encode a slice of input dibits, appending a flush symbol.
    ///
    /// Returns all output dibits (2 per input dibit, plus 2 for flush).
    pub fn encode_all(&mut self, input: &[Dibit]) -> Vec<Dibit> {
        let mut output = Vec::with_capacity((input.len() + 1) * 2);
        for &dibit in input {
            let (hi, lo) = self.encode(dibit);
            output.push(hi);
            output.push(lo);
        }
        let (hi, lo) = self.flush();
        output.push(hi);
        output.push(lo);
        output
    }
}

/// Encoder steps per block: the 48 data dibits and the flush dibit
/// (TIA-102.BAAA-B §6 Table 11).
const STEPS: usize = TSBK_DIBITS + 1;

/// Coded dibits per encoder step: a constellation point is a dibit pair.
const DIBITS_PER_STEP: usize = 2;

/// For each step, and each state the encoder is in after it, the state it
/// came from on the best path into that state.
type Traceback = [[u8; NUM_STATES]; STEPS];

/// The constellation point, as its dibit pair `(hi, lo)`, the encoder
/// sends when it goes from `state` to `next` (TIA-102.BAAA-B §6.1
/// Tables 12 and 13).
fn transition_pair(state: usize, next: usize) -> (Dibit, Dibit) {
    let (hi, lo) = CONSTELLATION_PAIRS[PAIR_INDEX[state][next]];
    (Dibit::new(hi), Dibit::new(lo))
}

/// Decode 98 received hard dibits (deinterleaved) into the 48 data
/// dibits, by Viterbi with the Hamming distance as branch metric.
pub fn decode(received: &[Dibit; CODING_DIBITS]) -> [Dibit; TSBK_DIBITS] {
    viterbi(|step, hi, lo| {
        let pair = &received[step * DIBITS_PER_STEP..][..DIBITS_PER_STEP];
        ((pair[0].bits() ^ hi.bits()).count_ones() + (pair[1].bits() ^ lo.bits()).count_ones())
            as f32
    })
}

/// Decode 98 received soft dibits (deinterleaved) into the 48 data
/// dibits, by Viterbi with the squared distance (in levels², round the
/// phase circle, see [`SoftDibit::squared_distance`]) between the soft
/// levels and the ideal levels of the branch's dibit pair as branch
/// metric.
pub fn decode_soft(received: &[SoftDibit; CODING_DIBITS]) -> [Dibit; TSBK_DIBITS] {
    viterbi(|step, hi, lo| {
        let pair = &received[step * DIBITS_PER_STEP..][..DIBITS_PER_STEP];
        pair[0].squared_distance(hi) + pair[1].squared_distance(lo)
    })
}

/// The data dibits on the path of least total `branch_metric(step, hi,
/// lo)`, the cost of receiving `step`'s dibit pair when `(hi, lo)` was
/// sent.
///
/// The path starts in state 0 and, since the flush dibit is 00 and the
/// next state is the input dibit, ends in state 0 (TIA-102.BAAA-B §6.1).
fn viterbi(branch_metric: impl Fn(usize, Dibit, Dibit) -> f32) -> [Dibit; TSBK_DIBITS] {
    let mut path_metrics = [f32::INFINITY; NUM_STATES];
    path_metrics[0] = 0.0;
    let mut traceback: Traceback = [[0; NUM_STATES]; STEPS];
    for (step, came_from) in traceback.iter_mut().enumerate() {
        let mut next_metrics = [f32::INFINITY; NUM_STATES];
        for (next, next_metric) in next_metrics.iter_mut().enumerate() {
            for (state, &metric) in path_metrics.iter().enumerate() {
                let (hi, lo) = transition_pair(state, next);
                let total = metric + branch_metric(step, hi, lo);
                if total < *next_metric {
                    *next_metric = total;
                    // Below NUM_STATES (4), so it fits a u8.
                    came_from[next] = state as u8;
                }
            }
        }
        path_metrics = next_metrics;
    }
    trace_back(&traceback)
}

/// Follow `traceback` back from state 0 after the flush step. The state
/// after each step is that step's input dibit.
fn trace_back(traceback: &Traceback) -> [Dibit; TSBK_DIBITS] {
    let mut decoded = [Dibit::new(0); TSBK_DIBITS];
    let mut state = 0;
    for step in (0..STEPS).rev() {
        // The flush step's input (the last) is not data.
        if step < TSBK_DIBITS {
            decoded[step] = Dibit::new(state as u8);
        }
        state = usize::from(traceback[step][state]);
    }
    decoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::slicer::DibitSlicer;
    use crate::p25::soft::ideal_level;

    #[test]
    fn constellation_pairs_table_has_16_entries() {
        assert_eq!(CONSTELLATION_PAIRS.len(), 16);
    }

    #[test]
    fn pair_index_table_has_valid_indices() {
        for row in &PAIR_INDEX {
            for &idx in row {
                assert!(idx < 16, "pair index {idx} out of range");
            }
        }
    }

    #[test]
    fn encoder_known_sequence() {
        // Test vector from p25.rs reference: encode [0,0,1,1,2,2,3,3]
        let mut encoder = TrellisEncoder::new();

        // State 0 -> 0: PAIR_INDEX[0][0]=0, pair=(00,10)
        assert_eq!(
            encoder.encode(Dibit::new(0b00)),
            (Dibit::new(0b00), Dibit::new(0b10))
        );
        // State 0 -> 0: PAIR_INDEX[0][0]=0, pair=(00,10)
        assert_eq!(
            encoder.encode(Dibit::new(0b00)),
            (Dibit::new(0b00), Dibit::new(0b10))
        );
        // State 0 -> 1: PAIR_INDEX[0][1]=15, pair=(11,00)
        assert_eq!(
            encoder.encode(Dibit::new(0b01)),
            (Dibit::new(0b11), Dibit::new(0b00))
        );
        // State 1 -> 1: PAIR_INDEX[1][1]=11, pair=(00,00)
        assert_eq!(
            encoder.encode(Dibit::new(0b01)),
            (Dibit::new(0b00), Dibit::new(0b00))
        );
        // State 1 -> 2: PAIR_INDEX[1][2]=8, pair=(11,01)
        assert_eq!(
            encoder.encode(Dibit::new(0b10)),
            (Dibit::new(0b11), Dibit::new(0b01))
        );
        // State 2 -> 2: PAIR_INDEX[2][2]=1, pair=(10,10)
        assert_eq!(
            encoder.encode(Dibit::new(0b10)),
            (Dibit::new(0b10), Dibit::new(0b10))
        );
        // State 2 -> 3: PAIR_INDEX[2][3]=14, pair=(01,00)
        assert_eq!(
            encoder.encode(Dibit::new(0b11)),
            (Dibit::new(0b01), Dibit::new(0b00))
        );
        // State 3 -> 3: PAIR_INDEX[3][3]=10, pair=(10,00)
        assert_eq!(
            encoder.encode(Dibit::new(0b11)),
            (Dibit::new(0b10), Dibit::new(0b00))
        );
    }

    /// `input` (48 dibits) trellis-encoded with its flush: 98 dibits.
    fn encode(input: &[Dibit; TSBK_DIBITS]) -> [Dibit; CODING_DIBITS] {
        let encoded = TrellisEncoder::new().encode_all(input);
        encoded.try_into().expect("48 dibits encode to 98")
    }

    /// A 48-dibit payload that steps through every state transition.
    fn payload() -> [Dibit; TSBK_DIBITS] {
        std::array::from_fn(|i| Dibit::new((i * 7 / 3 % 4) as u8))
    }

    /// `coded` received at its ideal levels plus `offsets`, wrapped round
    /// the phase circle into [-4, 4), each sliced as the demodulator's
    /// slicer does: at 0 and ±2.
    fn received(coded: &[Dibit; CODING_DIBITS], offsets: &[f32]) -> [SoftDibit; CODING_DIBITS] {
        let mut slicer = DibitSlicer::new();
        slicer.calibrate(3.0, -3.0);
        std::array::from_fn(|i| {
            let level = (ideal_level(coded[i]) + offsets[i] + 4.0).rem_euclid(8.0) - 4.0;
            SoftDibit::new(slicer.slice(level), level)
        })
    }

    /// The hard decisions of `symbols`.
    fn hard(symbols: &[SoftDibit; CODING_DIBITS]) -> [Dibit; CODING_DIBITS] {
        std::array::from_fn(|i| symbols[i].dibit())
    }

    #[test]
    fn hard_decode_of_a_clean_block_returns_its_payload() {
        let input = payload();
        assert_eq!(decode(&encode(&input)), input);
        let zeros = [Dibit::new(0); TSBK_DIBITS];
        assert_eq!(decode(&encode(&zeros)), zeros);
        let threes = [Dibit::new(3); TSBK_DIBITS];
        assert_eq!(decode(&encode(&threes)), threes);
    }

    #[test]
    fn hard_decode_corrects_scattered_bit_errors() {
        let input = payload();
        let mut coded = encode(&input);
        for (at, flip) in [(2, 0b01), (10, 0b10), (20, 0b01), (50, 0b11), (97, 0b10)] {
            coded[at] = Dibit::new(coded[at].bits() ^ flip);
        }
        assert_eq!(decode(&coded), input);
    }

    #[test]
    fn soft_decode_of_a_clean_block_returns_its_payload() {
        let input = payload();
        let coded = encode(&input);
        let symbols = received(&coded, &[0.0; CODING_DIBITS]);
        assert_eq!(decode_soft(&symbols), input);
    }

    #[test]
    fn soft_decode_corrects_a_burst_that_hard_decoding_cannot() {
        // Ten symbols in a row, each moved just past a decision boundary
        // (1.05 levels toward its inner/outer neighbour): ten hard bit
        // errors, but ten near-ties on the soft levels.
        let input = payload();
        let coded = encode(&input);
        let offsets: [f32; CODING_DIBITS] = std::array::from_fn(|at| {
            let level = ideal_level(coded[at]);
            let toward_inner = if level.abs() > 2.0 { -1.0 } else { 1.0 };
            if (40..50).contains(&at) {
                1.05 * toward_inner * level.signum()
            } else {
                0.0
            }
        });
        let symbols = received(&coded, &offsets);
        assert_ne!(decode(&hard(&symbols)), input, "hard decoding fails");
        assert_eq!(decode_soft(&symbols), input, "soft decoding succeeds");
    }

    #[test]
    fn soft_decode_takes_the_short_way_round_the_circle() {
        // Every +3 received at -3.4, a phase error of 0.6 levels across
        // ±π: near on the circle, though 6.4 levels away on a line.
        let input = payload();
        let coded = encode(&input);
        let offsets: [f32; CODING_DIBITS] = std::array::from_fn(|i| {
            if coded[i] == Dibit::new(0b01) {
                1.6
            } else {
                0.0
            }
        });
        assert!(
            offsets.iter().filter(|&&o| o > 0.0).count() >= 10,
            "+3 is sent often"
        );
        let symbols = received(&coded, &offsets);
        assert!(
            symbols.iter().any(|s| s.level() < -3.0),
            "the levels wrapped"
        );
        assert_eq!(decode_soft(&symbols), input);
    }

    #[test]
    fn soft_decoding_gains_on_gaussian_noise() {
        use rand::SeedableRng;
        use rand::rngs::SmallRng;
        use rand_distr::{Distribution, Normal};
        // Gaussian phase noise of 0.7 levels (31.5°) on every symbol: about
        // half the blocks fail hard decoding, almost none fail soft.
        const BLOCKS: usize = 200;
        let mut rng = SmallRng::seed_from_u64(167);
        let noise = Normal::new(0.0f32, 0.7).expect("a valid deviation");
        let (mut hard_ok, mut soft_ok) = (0, 0);
        for block in 0..BLOCKS {
            let input: [Dibit; TSBK_DIBITS] =
                std::array::from_fn(|i| Dibit::new(((i * 13 + block * 7) % 4) as u8));
            let coded = encode(&input);
            let offsets: [f32; CODING_DIBITS] = std::array::from_fn(|_| noise.sample(&mut rng));
            let symbols = received(&coded, &offsets);
            hard_ok += usize::from(decode(&hard(&symbols)) == input);
            soft_ok += usize::from(decode_soft(&symbols) == input);
        }
        assert!(
            hard_ok < BLOCKS * 6 / 10,
            "hard decoded {hard_ok} of {BLOCKS}"
        );
        assert!(
            soft_ok >= BLOCKS * 97 / 100,
            "soft decoded {soft_ok} of {BLOCKS}"
        );
    }

    /// Bit errors between two coded blocks.
    fn hamming_distance(a: &[Dibit; CODING_DIBITS], b: &[Dibit; CODING_DIBITS]) -> u32 {
        a.iter()
            .zip(b)
            .map(|(x, y)| (x.bits() ^ y.bits()).count_ones())
            .sum()
    }

    #[test]
    fn hard_decode_finds_a_nearest_codeword() {
        use rand::rngs::SmallRng;
        use rand::{Rng, SeedableRng};
        // A maximum-likelihood decoder's codeword (every encoded payload
        // ends in state 0) is never farther from the received block than
        // the one sent, and no other payload one dibit away is nearer.
        let mut rng = SmallRng::seed_from_u64(241);
        for bit_error_percent in [0u32, 2, 5, 10, 50] {
            for _ in 0..100 {
                let sent: [Dibit; TSBK_DIBITS] =
                    std::array::from_fn(|_| Dibit::new(rng.random_range(0..4)));
                let coded = encode(&sent);
                let received: [Dibit; CODING_DIBITS] = std::array::from_fn(|i| {
                    let flip = (0..2).fold(0, |flip, bit| {
                        let error = rng.random_range(0..100) < bit_error_percent;
                        flip | (u8::from(error) << bit)
                    });
                    Dibit::new(coded[i].bits() ^ flip)
                });
                let decoded = decode(&received);
                let distance = hamming_distance(&encode(&decoded), &received);
                assert!(distance <= hamming_distance(&coded, &received));
                for at in 0..TSBK_DIBITS {
                    for change in 1..4 {
                        let mut neighbour = decoded;
                        neighbour[at] = Dibit::new(decoded[at].bits() ^ change);
                        let other = hamming_distance(&encode(&neighbour), &received);
                        assert!(distance <= other, "{bit_error_percent}%: dibit {at}");
                    }
                }
            }
        }
    }

    #[test]
    fn traceback_starts_from_state_zero_after_the_flush() {
        // Every state came from the next one up: from state 0 after the
        // flush, the inputs read back 1, 2, 3, 0, 1, ...
        let traceback: Traceback =
            [std::array::from_fn(|state| ((state + 1) % NUM_STATES) as u8); STEPS];
        let decoded = trace_back(&traceback);
        assert_eq!(decoded[TSBK_DIBITS - 1], Dibit::new(1));
        assert_eq!(decoded[TSBK_DIBITS - 2], Dibit::new(2));
        assert_eq!(decoded[TSBK_DIBITS - 3], Dibit::new(3));
        assert_eq!(decoded[TSBK_DIBITS - 4], Dibit::new(0));
    }

    #[test]
    fn a_corrupted_flush_pair_leaves_the_payload() {
        let input = payload();
        let mut coded = encode(&input);
        coded[96] = Dibit::new(coded[96].bits() ^ 0b11);
        assert_eq!(decode(&coded), input);
    }

    #[test]
    fn transition_pairs_follow_tables_12_and_13() {
        // Table 12 rate 1/2, state 0: inputs 0..3 give points 0, 15, 12, 3;
        // Table 13: point 0 is (+1, -1), 15 is (-3, +1), 12 is (+1, +3),
        // 3 is (-3, -3).
        let levels = |state, next| {
            let (hi, lo) = transition_pair(state, next);
            (ideal_level(hi), ideal_level(lo))
        };
        assert_eq!(levels(0, 0), (1.0, -1.0));
        assert_eq!(levels(0, 1), (-3.0, 1.0));
        assert_eq!(levels(0, 2), (1.0, 3.0));
        assert_eq!(levels(0, 3), (-3.0, -3.0));
        // State 3, input 0 gives point 9: (+3, +3).
        assert_eq!(levels(3, 0), (3.0, 3.0));
    }
}
