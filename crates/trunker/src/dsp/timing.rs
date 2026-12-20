//! C4FM symbol timing (TIA-102.BAAA-B §8.6 clock recovery), with the
//! frame sync as its timing reference.
//!
//! The input is the integrate-and-dump output (`fm_demod`), 5 samples per
//! symbol, in levels. Until the first frame sync all 5 sampling phases
//! are sliced and searched for the sync at once, so the receiver locks on
//! the first sync it can read, at whichever phase reads it. From then on
//! it decides one symbol per symbol period, interpolated between the
//! samples, and every frame sync measures where the eye is widest: the
//! sync's samples are scored on a grid of fractions of a sample by how
//! cleanly they sit on their two outer levels. A second-order loop follows
//! that optimum, so it averages the noise of single syncs and still
//! follows a transmitter clock that is off.
//!
//! The decision instant matters: the §8.3 raised cosine (roll-off 0.2) has
//! a narrow eye, and a tenth of a symbol off it lets in about 0.4 levels
//! of inter-symbol interference.

use std::collections::VecDeque;

use crate::p25::consts::SYMBOL_RATE;
use crate::p25::soft::SoftDibit;
use crate::p25::types::Dibit;

use super::fm_demod::SAMPLES_PER_SYMBOL;
use super::interpolator::lagrange4_real;
use super::probe::{NoProbe, Probe};
use super::slicer::DibitSlicer;
use super::sync::{
    SYNC_DIBITS, SYNC_NEGATIVE_INDICES, SYNC_POSITIVE_INDICES, SyncDetector, outer_levels_from_sync,
};
use crate::params::ReceiverParams;

/// Soft levels per unit of slicer threshold spread (`upper - lower`):
/// the outer levels (±3) sit 0.75 spreads either side of mid, so one
/// spread is 4 levels.
const SOFT_LEVELS_PER_THRESHOLD_SPREAD: f32 = 4.0;

/// Levels per turn of phase: the integrate-and-dump output is a phase
/// change, ±π at ±4 levels, so it is known only modulo 8 levels.
const TURN_LEVELS: f32 = 8.0;

/// Furthest from the decision instant a frame sync's timing is scored,
/// in samples either way: a whole symbol period in all.
const SCORE_SPAN_SAMPLES: f32 = 2.5;

/// Points of the grid a frame sync's timing is scored on, per sample.
const SCORE_POINTS_PER_SAMPLE: f32 = 10.0;

/// Samples a decision waits after its scheduled sample, for the samples
/// after it: the frame sync scoring reaches [`SCORE_SPAN_SAMPLES`] later,
/// and its interpolation one sample beyond that.
const DECISION_DELAY_SAMPLES: usize = 4;

/// Baseband samples kept: one frame sync, scored over its whole span.
const HISTORY_SAMPLES: usize = SYNC_DIBITS * SAMPLES_PER_SYMBOL + 2 * DECISION_DELAY_SAMPLES;

/// Share of a frame sync's timing error (the measured optimum less the
/// decision instant) that moves the decision instant. Measured on the
/// gold recordings: higher gains follow the noise of single syncs (0.7
/// cost the CC capture 18 TSBKs), lower ones lag a symbol clock error.
const TIMING_GAIN: f32 = 0.3;

/// Share of a frame sync's timing error, spread over the symbols since
/// the last one, that adds to the drift: it follows a transmitter symbol
/// clock that is off (±100 ppm is half a sample every 1000 symbols).
const DRIFT_GAIN: f32 = 0.02;

/// Largest drift the loop follows, in samples per symbol: 0.01 is 2000
/// ppm of symbol clock error, twenty times ±100 ppm. The bound keeps the
/// countdown arithmetic in `measure` sound: with a drift under half a
/// sample per symbol, `follow_drift` holds the offset within ±½.
const MAX_DRIFT_SAMPLES_PER_SYMBOL: f32 = 0.01;

/// Most bit errors a frame sync may have, of 48, for the slicer to be
/// calibrated from it. A sync is detected with up to 3, but each is a
/// symbol on the wrong level, often an outer symbol wrapped past ±4: one
/// +3 read as −3.9 moves the mid about 0.3 levels and compresses the
/// spread about 10% for the whole data unit. The levels are absolute (±3
/// is 1800 Hz, BAAA-B §8.6), so a sync skipped costs little. Measured
/// through the C4FM path: the weak four's impaired share 1.60 → 1.49%
/// on RUSH, 851.85's 9.16 → 8.95% on OLD, the control channel capture
/// unchanged at every carrier offset tried.
const CALIBRATION_MAX_SYNC_BIT_ERRORS: u32 = 0;

/// Share of each sample's distance from the slicer mid that moves the mid
/// before the first frame sync (per sample, so about 100 symbols): a
/// carrier offset moves every level, and the slicer must follow it to
/// read the sync.
const SEARCH_OFFSET_GAIN: f32 = 0.002;

/// Symbol timing recovery and frame synchronization.
///
/// Processes baseband samples (at 24 kHz, 5 samples per symbol, in
/// levels) and produces synchronized dibits. Frame syncs lock and track
/// the decision instant and calibrate the dibit slicer.
#[derive(Debug)]
pub struct SymbolTiming {
    slicer: DibitSlicer,
    /// One frame sync detector per sampling phase while searching; once
    /// locked, the first one follows the decided symbols.
    sync_detectors: [SyncDetector; SAMPLES_PER_SYMBOL],
    /// Samples processed.
    sample_count: usize,
    /// The latest [`HISTORY_SAMPLES`] baseband samples, as received.
    history: VecDeque<f32>,
    /// The decision instant, once a frame sync has locked it.
    lock: Option<Lock>,
    /// The latest symbol's decision value, unwrapped around the slicer
    /// mid.
    last_sample: f32,
}

/// The locked decision instant and the loop that tracks it.
#[derive(Debug, Clone, Copy)]
struct Lock {
    /// Samples until the next decision, counting the next sample as 1.
    /// Each decision is made [`DECISION_DELAY_SAMPLES`] after its
    /// scheduled sample.
    countdown: usize,
    /// The decision instant: where the eye's optimum lies from the
    /// scheduled sample, in samples (within ±½ after every update).
    offset: f32,
    /// How fast the optimum moves, in samples per symbol.
    drift: f32,
    /// Symbols decided since the loop last measured.
    symbols_since_measure: u32,
    /// Whether a frame sync has been measured since the lock.
    measured: bool,
}

impl SymbolTiming {
    /// Create a new symbol timing block.
    pub fn new() -> Self {
        Self::with_params(&ReceiverParams::default())
    }

    /// Create a symbol timing block from `params`: it accepts frame syncs
    /// with at most `sync.c4fm_max_bit_errors` of 48 bits wrong.
    pub fn with_params(params: &ReceiverParams) -> Self {
        let max_errors = params.sync.c4fm_max_bit_errors;
        Self {
            slicer: DibitSlicer::new(),
            sync_detectors: std::array::from_fn(|_| SyncDetector::new(max_errors)),
            sample_count: 0,
            history: VecDeque::with_capacity(HISTORY_SAMPLES + 1),
            lock: None,
            last_sample: 0.0,
        }
    }

    /// Bit errors of the latest 24 dibits against the frame sync (at
    /// one sampling phase while searching).
    pub fn sync_bit_errors(&self) -> u32 {
        self.sync_detectors[0].error_count()
    }

    /// Return the output symbol rate in hertz.
    pub fn symbol_rate() -> u32 {
        SYMBOL_RATE
    }

    /// Set initial slicer thresholds before sync is acquired.
    ///
    /// Use estimated outer deviation levels to bootstrap the slicer.
    /// Once a frame sync is found, thresholds are recalibrated
    /// automatically from the measured sync symbol amplitudes.
    pub fn set_initial_thresholds(&mut self, positive_avg: f32, negative_avg: f32) {
        self.slicer.calibrate(positive_avg, negative_avg);
    }

    /// Whether timing is currently locked to a frame sync.
    pub fn is_locked(&self) -> bool {
        self.lock.is_some()
    }

    /// Return the current slicer thresholds as (upper, mid, lower).
    pub fn slicer_thresholds(&self) -> (f32, f32, f32) {
        self.slicer.thresholds()
    }

    /// The latest symbol's soft level on the 4-level scale: the sample
    /// at the decision point, scaled so the outer levels calibrated from
    /// the frame sync are at ±3 (one level = 600 Hz of deviation).
    ///
    /// Returns 0.0 while the slicer is uncalibrated (no spread between
    /// its thresholds).
    pub fn last_soft_level(&self) -> f32 {
        let (upper, mid, lower) = self.slicer.thresholds();
        let spread = upper - lower;
        if spread <= f32::EPSILON {
            return 0.0;
        }
        // The inner thresholds sit 2/3 of the way to the outer levels, so
        // the outer levels are 0.75 * spread from mid: 3 levels.
        SOFT_LEVELS_PER_THRESHOLD_SPREAD * (self.last_sample - mid) / spread
    }

    /// Process one baseband sample.
    ///
    /// Returns `Some(SymbolEvent)` when a symbol is extracted or
    /// frame sync is detected. Returns `None` for inter-symbol samples.
    pub fn process(&mut self, sample: f32) -> Option<SymbolEvent> {
        self.process_probed(sample, &mut NoProbe)
    }

    /// [`process`](Self::process), reporting each decision to `probe`.
    #[inline]
    pub fn process_probed<P: Probe>(&mut self, sample: f32, probe: &mut P) -> Option<SymbolEvent> {
        let phase = self.sample_count % SAMPLES_PER_SYMBOL;
        self.sample_count += 1;
        self.history.push_back(sample);
        if self.history.len() > HISTORY_SAMPLES {
            self.history.pop_front();
        }
        let Some(mut lock) = self.lock else {
            return self.search(phase);
        };
        lock.countdown -= 1;
        let event = (lock.countdown == 0).then(|| {
            lock.countdown = SAMPLES_PER_SYMBOL;
            let event = self.decide(&mut lock, probe);
            lock.follow_drift();
            event
        });
        self.lock = Some(lock);
        event
    }

    /// Decide the symbol at the lock's decision instant.
    fn decide<P: Probe>(&mut self, lock: &mut Lock, probe: &mut P) -> SymbolEvent {
        probe.c4fm_timing(DECISION_DELAY_SAMPLES as f32 - lock.offset);
        self.last_sample = self.level_at(lock.offset).unwrap_or(0.0);
        let dibit = self.slicer.slice(self.last_sample);
        probe.slicer(self.last_soft_level(), dibit);
        // The sync's last symbol keeps the soft level it was sliced with,
        // before the slicer is recalibrated.
        let symbol = self.soft_symbol(dibit);
        if self.sync_detectors[0].feed(dibit) {
            self.measure(lock);
            return SymbolEvent::SyncDetected(symbol);
        }
        SymbolEvent::Symbol(symbol)
    }

    /// Before lock: slice the sample [`DECISION_DELAY_SAMPLES`] old for
    /// its sampling phase's sync detector, and lock that phase if it
    /// completes a frame sync. The slicer mid follows the mean level
    /// meanwhile.
    fn search(&mut self, phase: usize) -> Option<SymbolEvent> {
        let level = self.level_at(0.0)?;
        self.follow_offset(level);
        let dibit = self.slicer.slice(level);
        if !self.sync_detectors[phase].feed(dibit) {
            return None;
        }
        self.sync_detectors.swap(0, phase);
        self.last_sample = level;
        let symbol = self.soft_symbol(dibit);
        let mut lock = Lock {
            countdown: SAMPLES_PER_SYMBOL,
            offset: 0.0,
            drift: 0.0,
            symbols_since_measure: 0,
            measured: false,
        };
        self.measure(&mut lock);
        self.lock = Some(lock);
        Some(SymbolEvent::SyncDetected(symbol))
    }

    /// Move the slicer mid [`SEARCH_OFFSET_GAIN`] of the way to `level`,
    /// keeping its spread.
    fn follow_offset(&mut self, level: f32) {
        let (_, mid, _) = self.slicer.thresholds();
        self.slicer
            .recentre(mid + SEARCH_OFFSET_GAIN * (level - mid));
    }

    /// A frame sync was just decided: score its timing, update the loop,
    /// move the next decisions to the sample nearest the optimum, and
    /// calibrate the slicer from the sync at the new decision instant.
    fn measure(&mut self, lock: &mut Lock) {
        if let Some(optimum) = self.sync_optimum() {
            let error = optimum - lock.offset;
            if lock.measured {
                lock.offset += TIMING_GAIN * error;
                let symbols = lock.symbols_since_measure.max(1) as f32;
                lock.drift = (lock.drift + DRIFT_GAIN * error / symbols)
                    .clamp(-MAX_DRIFT_SAMPLES_PER_SYMBOL, MAX_DRIFT_SAMPLES_PER_SYMBOL);
            } else {
                lock.offset = optimum;
                lock.measured = true;
            }
            lock.symbols_since_measure = 0;
        }
        let instant = lock.offset;
        let step = instant.round();
        // The instant lies within ±SCORE_SPAN_SAMPLES: the optimum does,
        // and between syncs follow_drift keeps the offset within ±½
        // because the drift is clamped well below a sample per symbol.
        // So |step| <= 3 (2.5 rounded away from zero), and follow_drift
        // takes at most 1 more: the countdown stays >= 1.
        lock.countdown = (lock.countdown as isize + step as isize) as usize;
        lock.offset -= step;
        self.calibrate_from_sync(instant);
    }

    /// Where the latest frame sync's eye is widest, in samples from its
    /// scheduled sample (within ±[`SCORE_SPAN_SAMPLES`]). `None` if the
    /// history does not hold the sync over the whole span.
    fn sync_optimum(&self) -> Option<f32> {
        let points = (SCORE_SPAN_SAMPLES * SCORE_POINTS_PER_SAMPLE) as i32;
        let spread: Vec<f32> = (-points..=points)
            .map(|point| {
                let levels = self.sync_levels(point as f32 / SCORE_POINTS_PER_SAMPLE)?;
                sync_spread(&levels)
            })
            .collect::<Option<_>>()?;
        let best = (0..spread.len()).min_by(|&a, &b| spread[a].total_cmp(&spread[b]))?;
        let fraction = match (best.checked_sub(1), spread.get(best + 1)) {
            (Some(before), Some(&after)) => vertex(spread[before], spread[best], after),
            _ => 0.0,
        };
        Some((best as f32 - points as f32 + fraction) / SCORE_POINTS_PER_SAMPLE)
    }

    /// The latest frame sync's 24 levels at `instant` samples from its
    /// scheduled sample. `None` if the history does not hold them.
    fn sync_levels(&self, instant: f32) -> Option<[f32; SYNC_DIBITS]> {
        let mut levels = [0.0; SYNC_DIBITS];
        for (symbol, level) in levels.iter_mut().enumerate() {
            let symbols_back = (SYNC_DIBITS - 1 - symbol) * SAMPLES_PER_SYMBOL;
            *level = self.level_at(instant - symbols_back as f32)?;
        }
        Some(levels)
    }

    /// The baseband level at `instant` samples from the scheduled sample
    /// ([`DECISION_DELAY_SAMPLES`] before the newest), interpolated
    /// (4-point Lagrange) and unwrapped around the slicer mid. `None` if
    /// the history does not hold the four samples.
    ///
    /// The four samples are unwrapped against each other first: between
    /// the symbol instants the raised cosine overshoots, and the phase
    /// change over a symbol can pass ±π although at the instants it does
    /// not.
    fn level_at(&self, instant: f32) -> Option<f32> {
        let scheduled = self.history.len().checked_sub(1 + DECISION_DELAY_SAMPLES)?;
        let position = scheduled as f32 + instant;
        let base = position.floor();
        let first: usize = (base as isize - 1).try_into().ok()?;
        let mut samples = [0.0; 4];
        let mut previous = *self.history.get(first + 1)?;
        for (offset, slot) in samples.iter_mut().enumerate() {
            let sample = *self.history.get(first + offset)?;
            *slot = previous + wrap(sample - previous);
            previous = *slot;
        }
        Some(self.unwrap(lagrange4_real(samples, position - base)))
    }

    /// `sample` moved by whole turns to within half a turn of the slicer
    /// mid: a phase change is known only modulo 2π, and a carrier offset
    /// moves every level, so an outer symbol near ±4 can wrap.
    fn unwrap(&self, sample: f32) -> f32 {
        let (_, mid, _) = self.slicer.thresholds();
        mid + wrap(sample - mid)
    }

    /// The latest symbol, decided as `dibit`, with its soft level.
    fn soft_symbol(&self, dibit: Dibit) -> SoftDibit {
        SoftDibit::new(dibit, self.last_soft_level())
    }

    /// Calibrate the slicer from the latest frame sync's levels at
    /// `instant` samples from its scheduled sample, if the sync was read
    /// with no bit errors (see [`CALIBRATION_MAX_SYNC_BIT_ERRORS`]).
    fn calibrate_from_sync(&mut self, instant: f32) {
        if self.sync_detectors[0].error_count() > CALIBRATION_MAX_SYNC_BIT_ERRORS {
            return;
        }
        let Some(levels) = self.sync_levels(instant) else {
            return;
        };
        if let Some((positive, negative)) = outer_levels_from_sync(&levels) {
            self.slicer.calibrate(positive, negative);
        }
    }
}

impl Lock {
    /// One symbol decided: the optimum moves by the drift, and when it is
    /// more than half a sample from the next scheduled sample, so does
    /// that sample.
    fn follow_drift(&mut self) {
        self.symbols_since_measure = self.symbols_since_measure.saturating_add(1);
        self.offset += self.drift;
        if self.offset > 0.5 {
            self.countdown += 1;
            self.offset -= 1.0;
        } else if self.offset < -0.5 {
            self.countdown -= 1;
            self.offset += 1.0;
        }
    }
}

/// `levels` moved by whole turns to within half a turn of zero.
fn wrap(levels: f32) -> f32 {
    let half_turn = TURN_LEVELS / 2.0;
    (levels + half_turn).rem_euclid(TURN_LEVELS) - half_turn
}

/// How far a frame sync's levels spread about its two outer levels,
/// relative to their separation: the spread of the +3 levels about their
/// mean plus that of the −3 levels about theirs, over the squared
/// distance between the means. Inter-symbol interference and noise raise
/// it; at the widest point of the eye it is smallest.
fn sync_spread(levels: &[f32; SYNC_DIBITS]) -> Option<f32> {
    let (positive, negative) = outer_levels_from_sync(levels)?;
    let scatter = |indices: &[usize], centre: f32| -> f32 {
        indices.iter().map(|&i| (levels[i] - centre).powi(2)).sum()
    };
    let total =
        scatter(&SYNC_POSITIVE_INDICES, positive) + scatter(&SYNC_NEGATIVE_INDICES, negative);
    Some(total / (positive - negative).powi(2).max(f32::EPSILON))
}

/// The vertex of the parabola through (−1, `before`), (0, `at`) and
/// (1, `after`), clamped to ±½: where between the grid points the
/// minimum lies.
fn vertex(before: f32, at: f32, after: f32) -> f32 {
    let curvature = before - 2.0 * at + after;
    if curvature <= f32::EPSILON {
        return 0.0;
    }
    (0.5 * (before - after) / curvature).clamp(-0.5, 0.5)
}

impl Default for SymbolTiming {
    fn default() -> Self {
        Self::new()
    }
}

/// Events produced by the symbol timing recovery block (and the CQPSK
/// demodulator). Each carries the symbol's hard decision and soft level.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SymbolEvent {
    /// Frame sync pattern detected, ending with this symbol. Subsequent
    /// symbols belong to the new data unit.
    SyncDetected(SoftDibit),
    /// A symbol was extracted at the correct timing point.
    Symbol(SoftDibit),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::sync::sync_pattern_to_dibits;

    /// Build a baseband signal from a dibit sequence at 5 samples/symbol.
    fn dibits_to_baseband(dibits: &[Dibit]) -> Vec<f32> {
        dibits
            .iter()
            .flat_map(|d| {
                let level = match d.bits() {
                    0b01 => 3.0,
                    0b00 => 1.0,
                    0b10 => -1.0,
                    0b11 => -3.0,
                    _ => 0.0,
                };
                std::iter::repeat_n(level, SAMPLES_PER_SYMBOL)
            })
            .collect()
    }

    fn sync_dibits() -> Vec<Dibit> {
        sync_pattern_to_dibits().to_vec()
    }

    /// The frame sync, then `after`, as baseband.
    fn sync_then(after: &[Dibit]) -> Vec<f32> {
        let mut dibits = sync_dibits();
        dibits.extend_from_slice(after);
        dibits_to_baseband(&dibits)
    }

    /// A +1 symbol (dibit 00): a decision waits for the samples after its
    /// instant, so a test signal ends with one.
    const TAIL: Dibit = Dibit::new(0b00);

    #[test]
    fn detects_sync_in_clean_signal() {
        let mut timing = SymbolTiming::new();
        // Calibrate with known levels so slicing works.
        timing.set_initial_thresholds(3.0, -3.0);

        let mut found_sync = false;
        for sample in sync_then(&[TAIL]) {
            if let Some(SymbolEvent::SyncDetected(_)) = timing.process(sample) {
                found_sync = true;
            }
        }
        assert!(found_sync, "should detect sync in clean signal");
    }

    #[test]
    fn extracts_symbols_after_sync() {
        let mut timing = SymbolTiming::new();
        timing.set_initial_thresholds(3.0, -3.0);

        let data = [
            Dibit::new(0b01),
            Dibit::new(0b00),
            Dibit::new(0b10),
            Dibit::new(0b11),
        ];
        let mut symbols = Vec::new();
        for sample in sync_then(&[data.as_slice(), &[TAIL]].concat()) {
            if let Some(SymbolEvent::Symbol(symbol)) = timing.process(sample) {
                symbols.push(symbol.dibit());
            }
        }
        // After the sync, the 4 data dibits, then the tail's decision is
        // still to come.
        assert_eq!(symbols, data);
    }

    #[test]
    fn locks_timing_after_sync() {
        let mut timing = SymbolTiming::new();
        timing.set_initial_thresholds(3.0, -3.0);

        for sample in sync_then(&[TAIL]) {
            timing.process(sample);
        }
        assert!(timing.is_locked(), "should be locked after sync");
    }

    #[test]
    fn soft_level_is_scaled_by_the_calibrated_outer_level() {
        let mut timing = SymbolTiming::new();
        timing.set_initial_thresholds(1.5, -1.5);
        // A sync at half amplitude calibrates the outer levels to +/-1.5.
        for sample in dibits_to_baseband(&sync_dibits()) {
            timing.process(sample * 0.5);
        }
        // 0.6 is 1.2 levels at half amplitude. The sync is found
        // DECISION_DELAY_SAMPLES into it, the next symbol a symbol later.
        let symbol = (0..DECISION_DELAY_SAMPLES + SAMPLES_PER_SYMBOL)
            .filter_map(|_| match timing.process(0.6) {
                Some(SymbolEvent::Symbol(soft)) => Some(soft),
                _ => None,
            })
            .next()
            .expect("one symbol per symbol period");
        assert!(timing.is_locked());
        assert!((timing.last_soft_level() - 1.2).abs() < 1e-5);
        assert_eq!(symbol.level(), timing.last_soft_level());
        assert_eq!(symbol.dibit(), Dibit::new(0b00));
    }

    /// Between two symbol instants the raised cosine overshoots past ±4
    /// levels, where the phase change wraps; the interpolation unwraps
    /// the samples against each other first.
    #[test]
    fn interpolates_across_a_wrapped_sample() {
        let mut timing = SymbolTiming::new();
        timing.set_initial_thresholds(3.0, -3.0);
        // 3.2, 3.7, 4.1, 3.7 as the phase change reads them; the
        // interpolation is at 1.5, then come the samples it waits for.
        let wrapped = 4.1 - TURN_LEVELS;
        timing.history = [3.2, 3.7, wrapped, 3.7, 3.0, 3.0].into();
        assert_eq!(timing.history.len(), 2 + DECISION_DELAY_SAMPLES);
        let level = timing.level_at(0.5).expect("the history holds it");
        assert!((level - 3.95).abs() < 0.05, "{level}");
    }

    /// A sync read with a bit error does not calibrate the slicer: here
    /// one of its +3 symbols arrives wrapped, at −3.9 levels.
    #[test]
    fn a_sync_with_a_bit_error_does_not_calibrate() {
        let spread_after = |wrapped: bool| {
            let mut timing = SymbolTiming::new();
            timing.set_initial_thresholds(3.0, -3.0);
            let mut levels: Vec<f32> = sync_dibits()
                .iter()
                .map(|dibit| if dibit.bits() == 0b01 { 2.7 } else { -2.7 })
                .collect();
            if wrapped {
                levels[SYNC_POSITIVE_INDICES[5]] = -3.9;
            }
            levels.push(1.0);
            let samples = levels
                .iter()
                .flat_map(|&level| std::iter::repeat_n(level, SAMPLES_PER_SYMBOL));
            for sample in samples {
                timing.process(sample);
            }
            assert!(timing.is_locked());
            let (upper, _, lower) = timing.slicer_thresholds();
            upper - lower
        };
        // 0.9 of the nominal levels: a clean sync calibrates to it.
        assert!((spread_after(false) - 3.6).abs() < 1e-3);
        assert!((spread_after(true) - 4.0).abs() < 1e-3);
    }

    #[test]
    fn soft_level_is_zero_before_calibration() {
        let mut timing = SymbolTiming::new();
        for _ in 0..SAMPLES_PER_SYMBOL {
            timing.process(2.0);
        }
        assert_eq!(timing.last_soft_level(), 0.0);
    }

    #[test]
    fn symbol_rate_is_4800() {
        assert_eq!(SymbolTiming::symbol_rate(), 4800);
    }
}
