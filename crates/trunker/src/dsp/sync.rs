//! Frame sync detection for P25 data unit boundaries.
//!
//! [`SyncDetector`] finds the 48-bit frame sync (TIA-102.BAAA-B §7.3) in a
//! stream of dibits by counting the bits that differ from it.
//! [`SyncFlywheel`] knows where the next frame sync of a voice
//! transmission is due, and says when to coast through a missed one.

use crate::p25::consts::{FRAME_SYNC, FRAME_SYNC_BITS};
use crate::p25::types::Dibit;

/// Number of dibits in the frame sync pattern.
pub const SYNC_DIBITS: usize = FRAME_SYNC_BITS / 2;

/// Positions of the +3 symbols (dibit 01) in the frame sync, first sent
/// first (TIA-102.BAAA-B §7.3).
const SYNC_POSITIVE_INDICES: [usize; 11] = [0, 1, 2, 3, 4, 6, 7, 10, 11, 16, 18];

/// Positions of the -3 symbols (dibit 11) in the frame sync, first sent
/// first.
const SYNC_NEGATIVE_INDICES: [usize; 13] = [5, 8, 9, 12, 13, 14, 15, 17, 19, 20, 21, 22, 23];

/// Mask of the 48 bits the detector's shift register holds.
const SYNC_MASK: u64 = (1 << FRAME_SYNC_BITS) - 1;

/// Most bit errors, of the 48 frame sync bits, for a CQPSK frame sync to
/// be detected: 6 (#156).
///
/// The sync symbols are all ±135°, and the usual symbol error moves one
/// to an adjacent point, one bit away (the dibits are Gray coded). So 6
/// bits is about 6 symbol errors; fading brings them in bursts.
///
/// False alarms:
/// - **Random data:** P(≤ 6 of 48 bits differ) = Σₖ₌₀⁶ C(48, k) / 2⁴⁸
///   = 5.0e-8 per symbol, one false sync per 70 minutes of random data
///   at 4800 symbols/s. A false sync starts a data unit only if its NID
///   then decodes (BCH, about 0.5% of random words), so about one false
///   data unit per 9 days per channel. The old rule, ≤ 3 of 24 dibits,
///   was 2.0e-10. Once a data unit's NID is accepted, the pipeline
///   ignores syncs until the unit ends, so a false one cannot cut it
///   short.
/// - **The sync itself, one or two dibits early or late:** at least 9
///   bit errors, whatever the dibits next to it, so an error-free sync
///   cannot be found at the wrong position. Shifts up to 13 dibits need
///   at least 7.
/// - **Miss rate:** at a 10% symbol error rate the old rule missed 21% of
///   syncs; this one misses 0.75%.
///
/// The CQPSK demodulator recalibrates its slicer only from syncs with at
/// most 3 bit errors; see `CALIBRATION_MAX_SYNC_BIT_ERRORS` there.
pub const CQPSK_MAX_SYNC_BIT_ERRORS: u32 = 6;

/// Most bit errors, of the 48 frame sync bits, for a C4FM frame sync to
/// be detected: 3.
///
/// C4FM symbol timing (`SymbolTiming`) locks the first of its five
/// sampling phases whose frame sync is detected, so a loose rule lets a
/// neighbouring phase win. With 6, the CC sample (CQPSK, read as C4FM)
/// locked one sample early for 9 s and lost 29 of its 741 TSBK lines,
/// though it gained 80; with 3 its output is unchanged (#156). That was
/// measured on the old receiver (RRC filter, one sampling phase searched
/// at a time); the timing now also moves to the eye's optimum at every
/// frame sync (#158), and the limit has not been measured again.
pub const C4FM_MAX_SYNC_BIT_ERRORS: u32 = 3;

/// Frame sync detector: a 48-bit shift register compared bit by bit with
/// [`FRAME_SYNC`].
///
/// Feeds dibits one at a time and reports when the last 24 match the
/// frame sync within the detector's bit error limit.
#[derive(Debug)]
pub struct SyncDetector {
    /// The last 24 dibits received, the newest in the low bits.
    register: u64,
    /// Dibits received since the last reset, counted up to 24.
    received: usize,
    /// Most bit errors for a detection.
    max_bit_errors: u32,
}

impl SyncDetector {
    /// Create a detector that accepts at most `max_bit_errors` of the 48
    /// frame sync bits in error.
    pub fn new(max_bit_errors: u32) -> Self {
        Self {
            register: 0,
            received: 0,
            max_bit_errors,
        }
    }

    /// Feed one dibit into the detector.
    ///
    /// Returns `true` if the last 24 dibits match the frame sync within
    /// the bit error limit.
    pub fn feed(&mut self, dibit: Dibit) -> bool {
        self.register = ((self.register << 2) | u64::from(dibit.bits())) & SYNC_MASK;
        self.received = (self.received + 1).min(SYNC_DIBITS);
        self.received == SYNC_DIBITS && self.error_count() <= self.max_bit_errors
    }

    /// Number of bits of the last 24 dibits that differ from the frame
    /// sync.
    pub fn error_count(&self) -> u32 {
        (self.register ^ FRAME_SYNC).count_ones()
    }

    /// Reset the detector state, keeping its bit error limit.
    pub fn reset(&mut self) {
        *self = Self::new(self.max_bit_errors);
    }

    /// The quadrant rotation of the frame sync that the last 24 dibits
    /// match within the bit error limit, if any (see
    /// [`rotated_frame_sync`]). A CQPSK receiver whose carrier loop locked
    /// a quadrant off sees the sync this way (#108).
    pub fn rotated_match(&self) -> Option<QuadrantRotation> {
        if self.received < SYNC_DIBITS {
            return None;
        }
        ROTATED_FRAME_SYNCS
            .iter()
            .find(|(_, sync)| (self.register ^ sync).count_ones() <= self.max_bit_errors)
            .map(|&(rotation, _)| rotation)
    }
}

/// Each quadrant rotation with the frame sync as it is received under it
/// ([`rotated_frame_sync`]), computed once at compile time.
const ROTATED_FRAME_SYNCS: [(QuadrantRotation, u64); 3] = [
    (
        QuadrantRotation::Plus90,
        rotated_frame_sync(QuadrantRotation::Plus90),
    ),
    (
        QuadrantRotation::Half,
        rotated_frame_sync(QuadrantRotation::Half),
    ),
    (
        QuadrantRotation::Minus90,
        rotated_frame_sync(QuadrantRotation::Minus90),
    ),
];

/// A rotation of every received CQPSK symbol by whole quadrants: what a
/// Costas loop locked one of its other stable points produces (#108).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuadrantRotation {
    /// Every symbol 90° counter-clockwise of its sent phase.
    Plus90,
    /// Every symbol 180° from its sent phase.
    Half,
    /// Every symbol 90° clockwise of its sent phase.
    Minus90,
}

impl QuadrantRotation {
    /// The three rotations, by quarter turns counter-clockwise.
    pub const ALL: [Self; 3] = [Self::Plus90, Self::Half, Self::Minus90];

    /// Quarter turns counter-clockwise: 1, 2 or 3.
    const fn quarter_turns(self) -> u8 {
        match self {
            Self::Plus90 => 1,
            Self::Half => 2,
            Self::Minus90 => 3,
        }
    }

    /// The rotation in radians, counter-clockwise positive: π/2, π or
    /// -π/2. A Costas phase this much larger undoes it.
    pub fn radians(self) -> f32 {
        use std::f32::consts::{FRAC_PI_2, PI};
        match self {
            Self::Plus90 => FRAC_PI_2,
            Self::Half => PI,
            Self::Minus90 => -FRAC_PI_2,
        }
    }
}

/// The dibits in counter-clockwise order of their CQPSK phase change,
/// starting at +45°: +45° is 00, +135° is 01, -135° is 11 and -45° is 10
/// (TIA-102.BAAA-B §8.2, Table 20). A quarter turn moves a dibit one
/// place along.
const DIBITS_BY_PHASE: [u8; 4] = [0b00, 0b01, 0b11, 0b10];

/// `bits` (one dibit) after its phase change is turned `quarter_turns`
/// counter-clockwise.
const fn rotate_dibit(bits: u8, quarter_turns: u8) -> u8 {
    let mut index = 0;
    while DIBITS_BY_PHASE[index] != bits {
        index += 1;
    }
    DIBITS_BY_PHASE[(index + quarter_turns as usize) % 4]
}

/// The frame sync as a CQPSK receiver slices it when every symbol is
/// rotated by `rotation`: each sync dibit (all are ±135°) moved along
/// [`DIBITS_BY_PHASE`].
pub const fn rotated_frame_sync(rotation: QuadrantRotation) -> u64 {
    let mut word = 0;
    let mut i = 0;
    while i < SYNC_DIBITS {
        let shift = 2 * i;
        let bits = ((FRAME_SYNC >> shift) & 0x03) as u8;
        word |= (rotate_dibit(bits, rotation.quarter_turns()) as u64) << shift;
        i += 1;
    }
    word
}

/// Convert the FRAME_SYNC constant to a dibit array, first sent first.
pub fn sync_pattern_to_dibits() -> [Dibit; SYNC_DIBITS] {
    let mut dibits = [Dibit::new(0); SYNC_DIBITS];
    for (i, dibit) in dibits.iter_mut().enumerate() {
        let shift = (SYNC_DIBITS - 1 - i) * 2;
        let bits = ((FRAME_SYNC >> shift) & 0x03) as u8;
        *dibit = Dibit::new(bits);
    }
    dibits
}

/// The mean received level of the frame sync's +3 symbols and of its -3
/// symbols, as `(positive, negative)`, from `levels`, whose last
/// [`SYNC_DIBITS`] entries are the sync's symbols in the order received.
/// A slicer calibrates its thresholds from them.
///
/// Returns `None` when `levels` holds fewer than [`SYNC_DIBITS`] symbols.
pub fn outer_levels_from_sync(levels: &[f32]) -> Option<(f32, f32)> {
    let start = levels.len().checked_sub(SYNC_DIBITS)?;
    let sync = &levels[start..];
    let positive_sum: f32 = SYNC_POSITIVE_INDICES.iter().map(|&i| sync[i]).sum();
    let negative_sum: f32 = SYNC_NEGATIVE_INDICES.iter().map(|&i| sync[i]).sum();
    Some((
        positive_sum / SYNC_POSITIVE_INDICES.len() as f32,
        negative_sum / SYNC_NEGATIVE_INDICES.len() as f32,
    ))
}

/// Symbols in a logical link data unit (LDU1 or LDU2), from the start of
/// its frame sync to the start of the next: 1728 bits, 180 ms
/// (TIA-102.BAAA-B §7.2.2).
pub const LDU_SYMBOLS: u32 = 864;

/// Symbols in a header data unit (HDU), from the start of its frame sync
/// to the start of the next: 792 bits, 82.5 ms (TIA-102.BAAA-B §7.2.1).
pub const HDU_SYMBOLS: u32 = 396;

/// How late a frame sync may be detected, in symbols, before the
/// flywheel coasts through it: 1.
pub const SYNC_TOLERANCE_SYMBOLS: u32 = 1;

/// Most consecutive frame syncs the flywheel coasts through: 2 (360 ms
/// of LDUs).
pub const MAX_COASTED_SYNCS: u32 = 2;

/// Keeps count of where the next frame sync of a voice transmission is
/// due, and says when it was missed (#156).
///
/// The data units of a voice transmission follow each other with no gap,
/// so once one starts, the next frame sync is due exactly its length
/// later. If no sync is detected there (within
/// [`SYNC_TOLERANCE_SYMBOLS`]), the caller can coast: take that position
/// as the sync and let the NID decide whether a data unit is there.
#[derive(Debug)]
pub struct SyncFlywheel {
    /// Symbols since the last frame sync's final symbol, detected or
    /// coasted.
    symbols_since_sync: u32,
    /// Symbols from that sync to the next one, if one is due.
    expected_length: Option<u32>,
    /// Frame syncs coasted through since the last detected one.
    coasted_syncs: u32,
    /// How late a sync may be, in symbols, before the flywheel coasts.
    tolerance_symbols: u32,
    /// Most consecutive syncs coasted through.
    max_coasted_syncs: u32,
}

impl Default for SyncFlywheel {
    fn default() -> Self {
        Self::new(SYNC_TOLERANCE_SYMBOLS, MAX_COASTED_SYNCS)
    }
}

impl SyncFlywheel {
    /// A flywheel that coasts when a sync is `tolerance_symbols` late,
    /// at most `max_coasted_syncs` times in a row.
    pub fn new(tolerance_symbols: u32, max_coasted_syncs: u32) -> Self {
        Self {
            symbols_since_sync: 0,
            expected_length: None,
            coasted_syncs: 0,
            tolerance_symbols,
            max_coasted_syncs,
        }
    }

    /// A frame sync was detected: count from here, with no sync due yet.
    pub fn on_sync(&mut self) {
        *self = Self::new(self.tolerance_symbols, self.max_coasted_syncs);
    }

    /// The data unit begun at the last sync is `length` symbols long and
    /// another follows it: expect the next frame sync `length` symbols
    /// after the last.
    pub fn expect_next_after(&mut self, length: u32) {
        self.expected_length = Some(length);
    }

    /// Symbols since the last frame sync's final symbol, detected or
    /// coasted.
    pub fn symbols_since_sync(&self) -> u32 {
        self.symbols_since_sync
    }

    /// No frame sync is due: stop coasting until the next
    /// [`expect_next_after`](Self::expect_next_after).
    pub fn disarm(&mut self) {
        self.expected_length = None;
    }

    /// A symbol other than a frame sync's last arrived.
    ///
    /// Returns `true` if the expected frame sync was missed and the caller
    /// should coast: take the sync as ending the tolerance (by default
    /// [`SYNC_TOLERANCE_SYMBOLS`]) before this symbol, so this symbol is
    /// the first after it. Never more than the coasting limit (by default
    /// [`MAX_COASTED_SYNCS`]) times in a row.
    pub fn on_symbol(&mut self) -> bool {
        self.symbols_since_sync = self.symbols_since_sync.saturating_add(1);
        let Some(length) = self.expected_length else {
            return false;
        };
        if self.symbols_since_sync < length + self.tolerance_symbols {
            return false;
        }
        self.expected_length = None;
        if self.coasted_syncs >= self.max_coasted_syncs {
            return false;
        }
        self.coasted_syncs += 1;
        self.symbols_since_sync = self.tolerance_symbols;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::SmallRng;
    use rand::{Rng, SeedableRng};

    fn sync_dibits() -> Vec<Dibit> {
        sync_pattern_to_dibits().to_vec()
    }

    /// The sync pattern with bit `bit` (0 = the first sent) of each of
    /// `bits` flipped.
    fn sync_with_bit_errors(bits: &[usize]) -> Vec<Dibit> {
        let mut word = FRAME_SYNC;
        for &bit in bits {
            word ^= 1 << (FRAME_SYNC_BITS - 1 - bit);
        }
        (0..SYNC_DIBITS)
            .map(|i| Dibit::new(((word >> (2 * (SYNC_DIBITS - 1 - i))) & 0x03) as u8))
            .collect()
    }

    #[test]
    fn sync_level_indices_are_the_patterns_outer_symbols() {
        let pattern = sync_pattern_to_dibits();
        let with_bits = |bits: u8| -> Vec<usize> {
            (0..SYNC_DIBITS)
                .filter(|&i| pattern[i].bits() == bits)
                .collect()
        };
        assert_eq!(with_bits(0b01), SYNC_POSITIVE_INDICES);
        assert_eq!(with_bits(0b11), SYNC_NEGATIVE_INDICES);
    }

    #[test]
    fn outer_levels_are_the_means_of_the_last_sync() {
        let level = |dibit: &Dibit| if dibit.bits() == 0b01 { 2.0 } else { -1.0 };
        // A leading junk symbol, then the sync at +2 / -1.
        let levels: Vec<f32> = std::iter::once(9.0)
            .chain(sync_dibits().iter().map(level))
            .collect();
        assert_eq!(outer_levels_from_sync(&levels), Some((2.0, -1.0)));
    }

    #[test]
    fn outer_levels_need_a_whole_sync() {
        assert_eq!(outer_levels_from_sync(&[1.0; SYNC_DIBITS - 1]), None);
        assert_eq!(outer_levels_from_sync(&[]), None);
    }

    /// Whether a detector with limit `max_bit_errors` reports a sync on
    /// the last of `dibits`.
    fn detects_on_last_with(max_bit_errors: u32, dibits: &[Dibit]) -> bool {
        let mut detector = SyncDetector::new(max_bit_errors);
        dibits.iter().map(|&d| detector.feed(d)).last() == Some(true)
    }

    /// Whether the CQPSK detector reports a sync on the last of `dibits`.
    fn detects_on_last(dibits: &[Dibit]) -> bool {
        detects_on_last_with(CQPSK_MAX_SYNC_BIT_ERRORS, dibits)
    }

    #[test]
    fn sync_pattern_matches_hex_constant() {
        let expected = [
            1, 1, 1, 1, 1, 3, 1, 1, 3, 3, 1, 1, 3, 3, 3, 3, 1, 3, 1, 3, 3, 3, 3, 3,
        ];
        let bits: Vec<u8> = sync_dibits().iter().map(|d| d.bits()).collect();
        assert_eq!(bits, expected);
    }

    #[test]
    fn sync_pattern_contains_only_outer_dibits() {
        let dibits = sync_dibits();
        let count_01 = dibits.iter().filter(|d| d.bits() == 0b01).count();
        let count_11 = dibits.iter().filter(|d| d.bits() == 0b11).count();
        assert_eq!(count_01, 11, "expected 11 dibit-01 (+3 dev)");
        assert_eq!(count_11, 13, "expected 13 dibit-11 (-3 dev)");
    }

    #[test]
    fn exact_match_detects_sync_on_the_last_dibit_only() {
        let mut detector = SyncDetector::new(CQPSK_MAX_SYNC_BIT_ERRORS);
        for (i, dibit) in sync_dibits().into_iter().enumerate() {
            let found = detector.feed(dibit);
            assert_eq!(found, i == SYNC_DIBITS - 1, "dibit {i}");
        }
        assert_eq!(detector.error_count(), 0);
    }

    #[test]
    fn accepts_6_bit_errors() {
        let dibits = sync_with_bit_errors(&[0, 9, 17, 25, 33, 47]);
        assert!(detects_on_last(&dibits));
    }

    #[test]
    fn rejects_7_bit_errors() {
        let dibits = sync_with_bit_errors(&[0, 9, 17, 25, 33, 40, 47]);
        let mut detector = SyncDetector::new(CQPSK_MAX_SYNC_BIT_ERRORS);
        dibits.iter().for_each(|&d| {
            detector.feed(d);
        });
        assert_eq!(detector.error_count(), 7);
        assert!(!detects_on_last(&dibits));
    }

    #[test]
    fn c4fm_limit_accepts_3_and_rejects_4_bit_errors() {
        let detects = |bits: &[usize]| {
            detects_on_last_with(C4FM_MAX_SYNC_BIT_ERRORS, &sync_with_bit_errors(bits))
        };
        assert!(detects(&[2, 20, 40]));
        assert!(!detects(&[2, 20, 30, 40]));
    }

    #[test]
    fn reset_keeps_the_bit_error_limit() {
        let mut detector = SyncDetector::new(C4FM_MAX_SYNC_BIT_ERRORS);
        detector.reset();
        let found = sync_with_bit_errors(&[2, 20, 30, 40])
            .into_iter()
            .map(|d| detector.feed(d))
            .last();
        assert_eq!(found, Some(false));
    }

    #[test]
    fn a_dibit_error_on_both_bits_counts_two() {
        // An outer point read as the opposite outer point (01 <-> 11 is
        // one bit; 01 <-> 10 is two).
        let mut dibits = sync_dibits();
        dibits[3] = Dibit::new(0b10);
        let mut detector = SyncDetector::new(CQPSK_MAX_SYNC_BIT_ERRORS);
        dibits.iter().for_each(|&d| {
            detector.feed(d);
        });
        assert_eq!(detector.error_count(), 2);
    }

    #[test]
    fn does_not_match_a_partly_filled_register() {
        // The last 21 sync dibits alone: the empty register's zeros differ
        // from the first three sync dibits (010101) in only 3 bits.
        let tail = &sync_dibits()[3..];
        assert!(!detects_on_last(tail));
    }

    #[test]
    fn detect_after_garbage_prefix() {
        let mut dibits: Vec<Dibit> = (0..50).map(|i| Dibit::new((i % 4) as u8)).collect();
        dibits.extend(sync_dibits());
        assert!(detects_on_last(&dibits));
    }

    /// The sync dibits sent as CQPSK phase changes, rotated by
    /// `radians`, and sliced back by the Table 20 decision regions.
    fn sync_received_rotated(radians: f32) -> Vec<Dibit> {
        use crate::dsp::diff_decoder::phase_to_dibit;
        use std::f32::consts::FRAC_PI_4;
        sync_dibits()
            .into_iter()
            .map(|dibit| {
                let sent = if dibit.bits() == 0b01 {
                    3.0 * FRAC_PI_4
                } else {
                    -3.0 * FRAC_PI_4
                };
                let received = num_complex::Complex::from_polar(1.0, sent + radians);
                phase_to_dibit(received.arg())
            })
            .collect()
    }

    #[test]
    fn rotated_syncs_match_the_table_20_slicing_of_a_rotated_sync() {
        for rotation in QuadrantRotation::ALL {
            let mut detector = SyncDetector::new(0);
            for dibit in sync_received_rotated(rotation.radians()) {
                assert!(!detector.feed(dibit), "a rotated sync is not the sync");
            }
            assert_eq!(detector.error_count(), 24 * rotation_bit_distance(rotation));
            assert_eq!(detector.rotated_match(), Some(rotation), "{rotation:?}");
        }
    }

    /// Bits by which each sync dibit differs from itself rotated.
    fn rotation_bit_distance(rotation: QuadrantRotation) -> u32 {
        match rotation {
            QuadrantRotation::Half => 2,
            QuadrantRotation::Plus90 | QuadrantRotation::Minus90 => 1,
        }
    }

    #[test]
    fn plus_90_sync_maps_each_dibit_one_quadrant_on() {
        // +135° (01) turns to -135° (11), -135° (11) to -45° (10).
        let expected = sync_dibits().iter().fold(0u64, |word, dibit| {
            let rotated = if dibit.bits() == 0b01 { 0b11 } else { 0b10 };
            (word << 2) | rotated
        });
        assert_eq!(rotated_frame_sync(QuadrantRotation::Plus90), expected);
    }

    #[test]
    fn rotated_match_accepts_bit_errors_up_to_the_limit() {
        let mut dibits = sync_received_rotated(QuadrantRotation::Minus90.radians());
        for i in [0, 4, 9, 13, 17, 22] {
            dibits[i] = Dibit::new(dibits[i].bits() ^ 0b01);
        }
        let mut detector = SyncDetector::new(CQPSK_MAX_SYNC_BIT_ERRORS);
        dibits.iter().for_each(|&dibit| {
            detector.feed(dibit);
        });
        assert_eq!(detector.rotated_match(), Some(QuadrantRotation::Minus90));
        detector.feed(Dibit::new(0));
        assert_eq!(detector.rotated_match(), None, "shifted by one dibit");
    }

    #[test]
    fn the_true_sync_and_partial_registers_are_not_rotated_matches() {
        let mut detector = SyncDetector::new(CQPSK_MAX_SYNC_BIT_ERRORS);
        let sync = sync_dibits();
        for &dibit in &sync[..23] {
            detector.feed(dibit);
            assert_eq!(detector.rotated_match(), None);
        }
        assert!(detector.feed(sync[23]));
        assert_eq!(detector.rotated_match(), None);
    }

    #[test]
    fn rotations_in_radians() {
        use std::f32::consts::{FRAC_PI_2, PI};
        let radians: Vec<f32> = QuadrantRotation::ALL.iter().map(|r| r.radians()).collect();
        assert_eq!(radians, [FRAC_PI_2, PI, -FRAC_PI_2]);
    }

    #[test]
    fn reset_clears_state() {
        let mut detector = SyncDetector::new(CQPSK_MAX_SYNC_BIT_ERRORS);
        for dibit in &sync_dibits()[..12] {
            detector.feed(*dibit);
        }
        detector.reset();
        let found: Vec<bool> = sync_dibits()
            .into_iter()
            .map(|d| detector.feed(d))
            .collect();
        assert_eq!(found.iter().filter(|&&f| f).count(), 1);
        assert!(found[SYNC_DIBITS - 1]);
    }

    /// Fewest bit errors the sync scores when the register holds it
    /// shifted by `shift` dibits (positive: late), whatever the other
    /// dibits are.
    fn shifted_sync_min_errors(shift: i32) -> u32 {
        let bits = 2 * shift.unsigned_abs();
        let fill = (1 << bits) - 1;
        let (shifted, compared) = if shift > 0 {
            ((FRAME_SYNC << bits) & SYNC_MASK, SYNC_MASK & !fill)
        } else {
            (FRAME_SYNC >> bits, SYNC_MASK >> bits)
        };
        ((shifted ^ FRAME_SYNC) & compared).count_ones()
    }

    #[test]
    fn sync_shifted_by_one_or_two_dibits_scores_at_least_9_bit_errors() {
        for shift in [-2, -1, 1, 2] {
            let errors = shifted_sync_min_errors(shift);
            assert!(errors >= 9, "shift {shift}: {errors} bit errors");
        }
        for shift in (-13..=13).filter(|&s| s != 0) {
            let errors = shifted_sync_min_errors(shift);
            assert!(
                errors > CQPSK_MAX_SYNC_BIT_ERRORS,
                "shift {shift}: {errors}"
            );
        }
    }

    /// P(at most `errors` of 48 random bits differ from the sync).
    fn false_alarm_probability(errors: u32) -> f64 {
        let binomial = |k: u32| (0..k).fold(1.0, |c, i| c * f64::from(48 - i) / f64::from(i + 1));
        (0..=errors).map(binomial).sum::<f64>() / 2f64.powi(48)
    }

    #[test]
    fn false_alarm_probability_is_as_documented() {
        let p = false_alarm_probability(CQPSK_MAX_SYNC_BIT_ERRORS);
        assert!((p - 5.04e-8).abs() < 0.01e-8, "{p:e}");
    }

    #[test]
    fn random_data_gives_no_false_syncs() {
        // 4 M random dibits: 0.2 false syncs expected at 5.0e-8.
        const DIBITS: usize = 4_000_000;
        let mut rng = SmallRng::seed_from_u64(156);
        let mut detector = SyncDetector::new(CQPSK_MAX_SYNC_BIT_ERRORS);
        let syncs = (0..DIBITS)
            .filter(|_| detector.feed(Dibit::new(rng.random_range(0..4))))
            .count();
        assert_eq!(syncs, 0);
    }

    #[test]
    fn random_data_error_counts_follow_the_binomial() {
        // At a looser threshold the rate is measurable: P(<= 14) = 1.6e-3.
        const DIBITS: usize = 1_000_000;
        const LOOSE_ERRORS: u32 = 14;
        let mut rng = SmallRng::seed_from_u64(48);
        let mut detector = SyncDetector::new(CQPSK_MAX_SYNC_BIT_ERRORS);
        let matches = (0..DIBITS)
            .filter(|_| {
                detector.feed(Dibit::new(rng.random_range(0..4)));
                detector.error_count() <= LOOSE_ERRORS
            })
            .count();
        let expected = false_alarm_probability(LOOSE_ERRORS) * DIBITS as f64;
        let ratio = matches as f64 / expected;
        assert!((0.9..1.1).contains(&ratio), "{matches} vs {expected:.0}");
    }

    // -- Flywheel --

    /// Feed `count` symbols; return the 1-based indices at which the
    /// flywheel says to coast.
    fn coasts_within(flywheel: &mut SyncFlywheel, count: u32) -> Vec<u32> {
        (1..=count).filter(|_| flywheel.on_symbol()).collect()
    }

    #[test]
    fn unarmed_flywheel_never_coasts() {
        let mut flywheel = SyncFlywheel::default();
        flywheel.on_sync();
        assert!(coasts_within(&mut flywheel, 10 * LDU_SYMBOLS).is_empty());
    }

    #[test]
    fn missed_sync_is_coasted_one_symbol_after_it_was_due() {
        let mut flywheel = SyncFlywheel::default();
        flywheel.on_sync();
        flywheel.expect_next_after(LDU_SYMBOLS);
        assert_eq!(
            coasts_within(&mut flywheel, 2 * LDU_SYMBOLS),
            vec![LDU_SYMBOLS + SYNC_TOLERANCE_SYMBOLS]
        );
    }

    #[test]
    fn detected_sync_cancels_the_coast() {
        let mut flywheel = SyncFlywheel::default();
        flywheel.on_sync();
        flywheel.expect_next_after(LDU_SYMBOLS);
        // The sync arrives late by the tolerance, in place of a symbol.
        assert!(coasts_within(&mut flywheel, LDU_SYMBOLS).is_empty());
        flywheel.on_sync();
        assert!(coasts_within(&mut flywheel, 2 * LDU_SYMBOLS).is_empty());
    }

    #[test]
    fn next_sync_after_a_coast_is_due_from_the_coasted_position() {
        let mut flywheel = SyncFlywheel::default();
        flywheel.on_sync();
        flywheel.expect_next_after(HDU_SYMBOLS);
        assert_eq!(
            coasts_within(&mut flywheel, HDU_SYMBOLS + 1),
            vec![HDU_SYMBOLS + 1]
        );
        // The coasted LDU1's NID decodes: the next sync is due an LDU
        // after the coasted one, which this symbol follows by one.
        flywheel.expect_next_after(LDU_SYMBOLS);
        assert_eq!(coasts_within(&mut flywheel, LDU_SYMBOLS), vec![LDU_SYMBOLS]);
    }

    #[test]
    fn coasting_stops_after_the_bound() {
        let mut flywheel = SyncFlywheel::default();
        flywheel.on_sync();
        for _ in 0..MAX_COASTED_SYNCS {
            flywheel.expect_next_after(LDU_SYMBOLS);
            assert_eq!(coasts_within(&mut flywheel, LDU_SYMBOLS + 1).len(), 1);
        }
        flywheel.expect_next_after(LDU_SYMBOLS);
        assert!(coasts_within(&mut flywheel, 2 * LDU_SYMBOLS).is_empty());
        // A detected sync restarts the count.
        flywheel.on_sync();
        flywheel.expect_next_after(LDU_SYMBOLS);
        assert_eq!(coasts_within(&mut flywheel, 2 * LDU_SYMBOLS).len(), 1);
    }

    #[test]
    fn disarm_cancels_the_expected_sync() {
        let mut flywheel = SyncFlywheel::default();
        flywheel.on_sync();
        flywheel.expect_next_after(LDU_SYMBOLS);
        flywheel.disarm();
        assert!(coasts_within(&mut flywheel, 2 * LDU_SYMBOLS).is_empty());
    }

    #[test]
    fn flywheel_parameters_set_the_tolerance_and_the_bound() {
        let mut late = SyncFlywheel::new(4, MAX_COASTED_SYNCS);
        late.on_sync();
        late.expect_next_after(LDU_SYMBOLS);
        assert_eq!(
            coasts_within(&mut late, 2 * LDU_SYMBOLS),
            vec![LDU_SYMBOLS + 4]
        );

        let mut never = SyncFlywheel::new(SYNC_TOLERANCE_SYMBOLS, 0);
        never.on_sync();
        never.expect_next_after(LDU_SYMBOLS);
        assert!(coasts_within(&mut never, 2 * LDU_SYMBOLS).is_empty());
    }
}
