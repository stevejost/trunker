//! Soft symbols: each received dibit with the demodulator's soft level,
//! for soft-decision decoding (#167).
//!
//! A soft level is the symbol's decision value on the 4-level scale of
//! TIA-102.BAAA-B §8.2 Table 20, where the ideal symbols sit at ±1 and ±3:
//!
//! | Dibit | Symbol | Phase change | C4FM deviation |
//! |-------|--------|--------------|----------------|
//! | 01    | +3     | +135°        | +1.80 kHz      |
//! | 00    | +1     | +45°         | +0.60 kHz      |
//! | 10    | −1     | −45°         | −0.60 kHz      |
//! | 11    | −3     | −135°        | −1.80 kHz      |
//!
//! The mapping is a Gray code: neighbouring symbols differ in one bit. The
//! most significant bit is the sign (0 for +1/+3), the least significant
//! bit says outer (1, ±3) or inner (0, ±1).
//!
//! # The levels lie on a circle
//!
//! Both modulations shift the carrier phase by ±45° or ±135° per symbol
//! (BAAA-B §8.1: C4FM's ±1800 Hz for one 4800 Bd symbol is ±135°), so a
//! level is a phase change times 4/π, and phase changes are only known
//! modulo 360°: 8 levels. +3 (+135°) and −3 (−135°) are neighbours across
//! ±π, 90° apart like any other pair, and the distance between levels is
//! measured the shorter way round.
//!
//! On CQPSK the level is the differential phase itself. On C4FM it is the
//! phase change over one symbol period too: the §8.6 integrate-and-dump
//! of the frequency, taken as the angle between samples a symbol apart
//! (`fm_demod`), so it is known modulo a turn like CQPSK's, and noise or
//! the CQPSK envelope near the origin wraps it rather than adding a
//! click. A line metric (+3 and −3 six levels apart) reads a wrap as the
//! worst possible error; through the C4FM path the circle decodes far
//! more TSBKs than the line (#167, docs/TUNING.md).
//!
//! A C4FM level beyond ±4 (an outer symbol read with a calibrated outer
//! level below 3, or a wrap) cannot tell an overshooting ±3 from a
//! wrapped ∓3, so it is clamped to ±4, halfway between them.
//!
//! # Soft level and hard decision
//!
//! The two need not agree. On C4FM the level is scaled by the slicer's
//! calibrated thresholds, so it always lies on the side of each boundary
//! the dibit says. On CQPSK the level is the raw phase change times 4/π,
//! measured from the nominal boundaries (0, ±2 and ±4), while the dibit
//! comes from the slicer calibrated on the frame sync: near a boundary
//! they can fall on opposite sides. A bit on which they disagree is
//! undecided: its reliability is 0.

use crate::p25::types::Dibit;

/// Levels per half turn: a level is a phase change times 4/π (±45° is
/// ±1, TIA-102.BAAA-B §8.2 Table 20), so ±π is ±4.
const HALF_TURN_LEVELS: f32 = 4.0;

/// Levels per full turn of phase: the circumference of the level circle.
const TURN_LEVELS: f32 = 2.0 * HALF_TURN_LEVELS;

/// The inner/outer decision boundary: halfway between the ±1 and ±3
/// symbols.
const OUTER_INNER_BOUNDARY: f32 = 2.0;

/// One received symbol: the slicer's hard decision and the demodulator's
/// soft level, in levels on the phase circle (ideal symbols at ±1 and ±3,
/// ±4 is ±π).
///
/// The hard decision is the slicer's, exactly as decoded before soft
/// decisions existed. On CQPSK the soft level is not calibrated as the
/// slicer is, and can lie across a boundary from it (see the
/// [module](self) notes); the bit reliabilities read 0 for such a bit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SoftDibit {
    /// The slicer's decision.
    dibit: Dibit,
    /// The decision value, in levels, within [−4, 4].
    level: f32,
}

impl SoftDibit {
    /// A symbol decided as `dibit` from soft `level` (in levels). A level
    /// beyond ±4 is clamped to ±4 (see the [module](self) notes).
    pub const fn new(dibit: Dibit, level: f32) -> Self {
        Self {
            dibit,
            level: level.clamp(-HALF_TURN_LEVELS, HALF_TURN_LEVELS),
        }
    }

    /// A symbol with no soft information: at the ideal level of `dibit`.
    pub const fn hard(dibit: Dibit) -> Self {
        Self::new(dibit, ideal_level(dibit))
    }

    /// The slicer's hard decision.
    pub const fn dibit(self) -> Dibit {
        self.dibit
    }

    /// The soft level, in levels within [−4, 4] (ideal symbols at ±1 and
    /// ±3).
    pub const fn level(self) -> f32 {
        self.level
    }

    /// Reliability of the most significant bit (the sign), in levels: the
    /// distance from the soft level to the nearer level where that bit
    /// flips, 0 or ±4 (where −3 and +3 meet across ±π). 0 means
    /// undecided, also when the level's sign contradicts the hard
    /// decision; 2 is the most sure.
    pub fn msb_reliability(self) -> f32 {
        // TIA-102.BAAA-B §8.2 Table 20: the most significant bit is 1 for
        // the negative symbols.
        let level_says_negative = self.level < 0.0;
        if (self.dibit.bits() >> 1 == 1) != level_says_negative {
            return 0.0;
        }
        let magnitude = self.level.abs();
        magnitude.min(HALF_TURN_LEVELS - magnitude)
    }

    /// Reliability of the least significant bit (outer or inner), in
    /// levels: the distance from the soft level to the inner/outer
    /// boundary at ±2. 0 means undecided, also when the level's side
    /// contradicts the hard decision; 2 is the most sure.
    pub fn lsb_reliability(self) -> f32 {
        // TIA-102.BAAA-B §8.2 Table 20: the least significant bit is 1 for
        // the outer symbols.
        let level_says_outer = self.level.abs() > OUTER_INNER_BOUNDARY;
        if (self.dibit.bits() & 1 == 1) != level_says_outer {
            return 0.0;
        }
        (self.level.abs() - OUTER_INNER_BOUNDARY).abs()
    }

    /// Squared distance in levels² from the soft level to the ideal level
    /// of `reference`, the shorter way round the circle: at most 16.
    pub fn squared_distance(self, reference: Dibit) -> f32 {
        let difference = (self.level - ideal_level(reference) + HALF_TURN_LEVELS)
            .rem_euclid(TURN_LEVELS)
            - HALF_TURN_LEVELS;
        difference * difference
    }
}

/// The ideal level of `dibit` (TIA-102.BAAA-B §8.2 Table 20): 01 is +3,
/// 00 is +1, 10 is −1 and 11 is −3.
pub const fn ideal_level(dibit: Dibit) -> f32 {
    match dibit.bits() {
        0b01 => 3.0,
        0b00 => 1.0,
        0b10 => -1.0,
        // 0b11: a dibit holds two bits.
        _ => -3.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A symbol at `level`, decided by the nominal boundaries (0 and ±2),
    /// so its hard decision agrees with its level.
    fn soft(level: f32) -> SoftDibit {
        let sign = if level < 0.0 { 0b10 } else { 0b00 };
        let outer = u8::from(level.abs() > OUTER_INNER_BOUNDARY);
        SoftDibit::new(Dibit::new(sign | outer), level)
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    #[test]
    fn ideal_levels_follow_table_20() {
        assert_eq!(ideal_level(Dibit::new(0b01)), 3.0);
        assert_eq!(ideal_level(Dibit::new(0b00)), 1.0);
        assert_eq!(ideal_level(Dibit::new(0b10)), -1.0);
        assert_eq!(ideal_level(Dibit::new(0b11)), -3.0);
    }

    #[test]
    fn ideal_levels_slice_back_to_their_dibits() {
        use crate::dsp::slicer::DibitSlicer;
        // Calibrated with the outer levels at ±3, the slicer's thresholds
        // are 0 and ±2: the soft scale.
        let mut slicer = DibitSlicer::new();
        slicer.calibrate(3.0, -3.0);
        for bits in 0..4 {
            let dibit = Dibit::new(bits);
            assert_eq!(slicer.slice(ideal_level(dibit)), dibit);
        }
    }

    #[test]
    fn the_mapping_is_a_gray_code_round_the_circle() {
        for bits in 0..4u8 {
            let level = ideal_level(Dibit::new(bits));
            assert_eq!(bits >> 1 == 1, level < 0.0, "MSB is the sign of {level}");
            assert_eq!(bits & 1 == 1, level.abs() > 2.0, "LSB is outer for {level}");
        }
        // Round the circle -3, -1, +1, +3 and back to -3, each step one bit.
        let round = [0b11u8, 0b10, 0b00, 0b01, 0b11];
        for step in round.windows(2) {
            assert_eq!((step[0] ^ step[1]).count_ones(), 1);
        }
    }

    #[test]
    fn levels_beyond_a_half_turn_are_clamped() {
        assert_eq!(soft(6.5).level(), 4.0);
        assert_eq!(soft(-4.2).level(), -4.0);
        assert_eq!(soft(-3.9).level(), -3.9);
    }

    #[test]
    fn msb_reliability_is_the_distance_to_zero_or_a_half_turn() {
        assert!(close(soft(1.0).msb_reliability(), 1.0));
        assert!(close(soft(-1.0).msb_reliability(), 1.0));
        assert!(close(soft(2.0).msb_reliability(), 2.0));
        assert!(close(soft(0.0).msb_reliability(), 0.0));
        // +3 and -3 are one level from the sign flip at ±π.
        assert!(close(soft(3.0).msb_reliability(), 1.0));
        assert!(close(soft(-3.0).msb_reliability(), 1.0));
        assert!(close(soft(3.9).msb_reliability(), 0.1));
        assert!(close(soft(4.0).msb_reliability(), 0.0));
        assert!(close(soft(7.0).msb_reliability(), 0.0));
    }

    #[test]
    fn lsb_reliability_is_the_distance_to_the_inner_outer_boundary() {
        assert!(close(soft(3.0).lsb_reliability(), 1.0));
        assert!(close(soft(1.0).lsb_reliability(), 1.0));
        assert!(close(soft(-2.0).lsb_reliability(), 0.0));
        assert!(close(soft(0.0).lsb_reliability(), 2.0));
        assert!(close(soft(-2.5).lsb_reliability(), 0.5));
        assert!(close(soft(4.0).lsb_reliability(), 2.0));
    }

    #[test]
    fn a_bit_whose_level_contradicts_the_hard_decision_is_undecided() {
        // The calibrated slicer says 00, the level says just below 0: the
        // sign is undecided, the inner decision is not.
        let symbol = SoftDibit::new(Dibit::new(0b00), -0.2);
        assert_eq!(symbol.msb_reliability(), 0.0);
        assert!(close(symbol.lsb_reliability(), 1.8));
        // Outer by the slicer, inner by the level.
        let symbol = SoftDibit::new(Dibit::new(0b01), 1.9);
        assert_eq!(symbol.lsb_reliability(), 0.0);
        assert!(close(symbol.msb_reliability(), 1.9));
        // Agreeing levels keep their reliability, across ±π too.
        let symbol = SoftDibit::new(Dibit::new(0b11), -3.8);
        assert!(close(symbol.msb_reliability(), 0.2));
        assert!(close(symbol.lsb_reliability(), 1.8));
    }

    #[test]
    fn squared_distance_goes_the_short_way_round_the_circle() {
        let symbol = soft(3.5);
        assert!(close(symbol.squared_distance(Dibit::new(0b01)), 0.25));
        // -3 is 1.5 levels on across +π, not 6.5 back.
        assert!(close(symbol.squared_distance(Dibit::new(0b11)), 2.25));
        assert!(close(soft(-3.8).squared_distance(Dibit::new(0b01)), 1.44));
        assert!(close(soft(0.0).squared_distance(Dibit::new(0b10)), 1.0));
        assert!(close(soft(2.5).squared_distance(Dibit::new(0b10)), 12.25));
        // At most a half turn apart anywhere on the circle.
        for tenths in -40..=40 {
            let symbol = soft(tenths as f32 / 10.0);
            for bits in 0..4 {
                assert!(symbol.squared_distance(Dibit::new(bits)) <= 16.0 + 1e-4);
            }
        }
    }

    #[test]
    fn a_hard_symbol_sits_on_its_ideal_level() {
        let symbol = SoftDibit::hard(Dibit::new(0b10));
        assert_eq!(symbol.dibit(), Dibit::new(0b10));
        assert_eq!(symbol.level(), -1.0);
        assert_eq!(symbol.squared_distance(Dibit::new(0b10)), 0.0);
    }
}
