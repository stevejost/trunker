//! Soft symbols: each received dibit with the demodulator's soft level,
//! for soft-decision decoding (#167).
//!
//! A soft level is the symbol's decision value on the 4-level scale of
//! TIA-102.BAAA-B §8.2 Table 20, where the ideal symbols sit at ±1 and ±3:
//!
//! | Dibit | Symbol | CQPSK phase change | C4FM deviation |
//! |-------|--------|--------------------|----------------|
//! | 01    | +3     | +135°              | +1.80 kHz      |
//! | 00    | +1     | +45°               | +0.60 kHz      |
//! | 10    | −1     | −45°               | −0.60 kHz      |
//! | 11    | −3     | −135°              | −1.80 kHz      |
//!
//! The mapping is a Gray code: neighbouring symbols differ in one bit. The
//! most significant bit is the sign (0 for +1/+3), the least significant
//! bit says outer (1, ±3) or inner (0, ±1).
//!
//! On C4FM the levels lie on a line (the discriminator output), so +3 and
//! −3 are the farthest apart. On CQPSK the level is the phase change times
//! 4/π, which lives on a circle of circumference 8: +3 (+135°) and −3
//! (−135°) are neighbours across ±π, 90° apart like any other pair.

use crate::p25::types::Dibit;

/// Soft levels per half turn of CQPSK phase: the level is the phase
/// change times 4/π (±45° is ±1, TIA-102.BAAA-B §8.2 Table 20), so ±π is
/// ±4.
const CIRCLE_HALF_LEVELS: f32 = 4.0;

/// The inner/outer decision boundary on the level scale: halfway between
/// the ±1 and ±3 symbols.
const OUTER_INNER_BOUNDARY: f32 = 2.0;

/// How the soft level scale closes: the geometry of the demodulator's
/// decision space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolGeometry {
    /// C4FM discriminator output: the levels lie on a line.
    Linear,
    /// CQPSK phase change times 4/π: the levels lie on a circle of
    /// circumference 8 levels, so +3 and −3 are neighbours across ±π.
    Circular,
}

impl SymbolGeometry {
    /// Signed distance in levels from `reference` to `level`: on a
    /// circle, the shorter way round (in [−4, 4)).
    fn difference(self, level: f32, reference: f32) -> f32 {
        let difference = level - reference;
        match self {
            Self::Linear => difference,
            Self::Circular => {
                (difference + CIRCLE_HALF_LEVELS).rem_euclid(2.0 * CIRCLE_HALF_LEVELS)
                    - CIRCLE_HALF_LEVELS
            }
        }
    }
}

/// One received symbol: the slicer's hard decision and the demodulator's
/// soft level (in levels, ideal symbols at ±1 and ±3).
///
/// The hard decision is the slicer's, exactly as decoded before soft
/// decisions existed; the soft level only adds how sure it is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SoftDibit {
    /// The slicer's decision.
    dibit: Dibit,
    /// Geometry of `level`'s scale.
    geometry: SymbolGeometry,
    /// The decision value, in levels.
    level: f32,
}

impl SoftDibit {
    /// A symbol decided as `dibit` from soft `level` (in levels) on a
    /// scale with `geometry`.
    pub const fn new(dibit: Dibit, level: f32, geometry: SymbolGeometry) -> Self {
        Self {
            dibit,
            geometry,
            level,
        }
    }

    /// A symbol with no soft information: its level is the ideal level of
    /// `dibit`, on a linear scale.
    pub const fn hard(dibit: Dibit) -> Self {
        Self::new(dibit, ideal_level(dibit), SymbolGeometry::Linear)
    }

    /// The slicer's hard decision.
    pub const fn dibit(self) -> Dibit {
        self.dibit
    }

    /// The soft level, in levels (ideal symbols at ±1 and ±3).
    pub const fn level(self) -> f32 {
        self.level
    }

    /// The geometry of the soft level's scale.
    pub const fn geometry(self) -> SymbolGeometry {
        self.geometry
    }

    /// Reliability of the most significant bit (the sign), in levels: the
    /// distance from the soft level to the nearest level where that bit
    /// flips. That is 0 on C4FM and 0 and ±4 on CQPSK, where −3 and +3
    /// meet across ±π. 0 means undecided.
    pub fn msb_reliability(self) -> f32 {
        let magnitude = self.level.abs();
        match self.geometry {
            SymbolGeometry::Linear => magnitude,
            SymbolGeometry::Circular => magnitude.min(CIRCLE_HALF_LEVELS - magnitude),
        }
    }

    /// Reliability of the least significant bit (outer or inner), in
    /// levels: the distance from the soft level to the inner/outer
    /// boundary at ±2. 0 means undecided.
    pub fn lsb_reliability(self) -> f32 {
        (self.level.abs() - OUTER_INNER_BOUNDARY).abs()
    }

    /// Squared distance in levels² from the soft level to the ideal level
    /// of `reference`; on CQPSK measured the shorter way round the circle.
    pub fn squared_distance(self, reference: Dibit) -> f32 {
        let difference = self.geometry.difference(self.level, ideal_level(reference));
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

    const LINEAR: SymbolGeometry = SymbolGeometry::Linear;
    const CIRCULAR: SymbolGeometry = SymbolGeometry::Circular;

    fn soft(level: f32, geometry: SymbolGeometry) -> SoftDibit {
        SoftDibit::new(Dibit::new(0), level, geometry)
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-6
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
    fn the_mapping_is_a_gray_code_with_msb_as_sign_and_lsb_as_outer() {
        for bits in 0..4u8 {
            let level = ideal_level(Dibit::new(bits));
            assert_eq!(bits >> 1 == 1, level < 0.0, "MSB is the sign of {level}");
            assert_eq!(bits & 1 == 1, level.abs() > 2.0, "LSB is outer for {level}");
        }
        // Neighbouring levels differ in one bit; on CQPSK, so do +3 and -3.
        let by_level = [0b11u8, 0b10, 0b00, 0b01];
        for pair in by_level.windows(2) {
            assert_eq!((pair[0] ^ pair[1]).count_ones(), 1);
        }
        assert_eq!((0b01u8 ^ 0b11).count_ones(), 1);
    }

    #[test]
    fn msb_reliability_on_c4fm_is_the_distance_to_zero() {
        assert!(close(soft(3.0, LINEAR).msb_reliability(), 3.0));
        assert!(close(soft(-1.0, LINEAR).msb_reliability(), 1.0));
        assert!(close(soft(0.0, LINEAR).msb_reliability(), 0.0));
        assert!(close(soft(-3.9, LINEAR).msb_reliability(), 3.9));
    }

    #[test]
    fn msb_reliability_on_cqpsk_closes_across_pi() {
        assert!(close(soft(1.0, CIRCULAR).msb_reliability(), 1.0));
        assert!(close(soft(-1.0, CIRCULAR).msb_reliability(), 1.0));
        assert!(close(soft(2.0, CIRCULAR).msb_reliability(), 2.0));
        // +3 and -3 are one level from the sign flip at ±π.
        assert!(close(soft(3.0, CIRCULAR).msb_reliability(), 1.0));
        assert!(close(soft(-3.0, CIRCULAR).msb_reliability(), 1.0));
        assert!(close(soft(3.9, CIRCULAR).msb_reliability(), 0.1));
        assert!(close(soft(4.0, CIRCULAR).msb_reliability(), 0.0));
    }

    #[test]
    fn lsb_reliability_is_the_distance_to_the_inner_outer_boundary() {
        for geometry in [LINEAR, CIRCULAR] {
            assert!(close(soft(3.0, geometry).lsb_reliability(), 1.0));
            assert!(close(soft(1.0, geometry).lsb_reliability(), 1.0));
            assert!(close(soft(-2.0, geometry).lsb_reliability(), 0.0));
            assert!(close(soft(0.0, geometry).lsb_reliability(), 2.0));
            assert!(close(soft(-2.5, geometry).lsb_reliability(), 0.5));
        }
    }

    #[test]
    fn squared_distance_on_c4fm_is_euclidean() {
        let symbol = soft(2.5, LINEAR);
        assert!(close(symbol.squared_distance(Dibit::new(0b01)), 0.25));
        assert!(close(symbol.squared_distance(Dibit::new(0b11)), 30.25));
    }

    #[test]
    fn squared_distance_on_cqpsk_wraps_round_the_circle() {
        let symbol = soft(3.5, CIRCULAR);
        assert!(close(symbol.squared_distance(Dibit::new(0b01)), 0.25));
        // -3 is 1.5 levels on across +π, not 6.5 back.
        assert!(close(symbol.squared_distance(Dibit::new(0b11)), 2.25));
        assert!(close(
            soft(-3.8, CIRCULAR).squared_distance(Dibit::new(0b01)),
            1.44
        ));
        assert!(close(
            soft(0.0, CIRCULAR).squared_distance(Dibit::new(0b10)),
            1.0
        ));
        // At most 4 levels apart anywhere on the circle.
        for tenths in -40..=40 {
            let symbol = soft(tenths as f32 / 10.0, CIRCULAR);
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
        assert_eq!(symbol.geometry(), LINEAR);
        assert_eq!(symbol.squared_distance(Dibit::new(0b10)), 0.0);
    }
}
