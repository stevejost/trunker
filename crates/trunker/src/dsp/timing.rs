//! Symbol timing recovery via frame sync locking.
//!
//! For MVP, uses frame sync detection to establish symbol timing
//! rather than a PLL. Once the sync pattern is found at a particular
//! sample offset, symbols are extracted every 5 samples from that point.

use crate::p25::consts::SYMBOL_RATE;
use crate::p25::soft::{SoftDibit, SymbolGeometry};
use crate::p25::types::Dibit;

use super::probe::{NoProbe, Probe};
use super::slicer::DibitSlicer;
use super::sync::{SYNC_DIBITS, SyncDetector, outer_levels_from_sync};
use crate::params::ReceiverParams;

/// Number of baseband samples per symbol at 24 kHz output rate.
const SAMPLES_PER_SYMBOL: usize = 5; // 24000 / 4800

/// Soft levels per unit of slicer threshold spread (`upper - lower`):
/// the outer levels (±3) sit 0.75 spreads either side of mid, so one
/// spread is 4 levels.
const SOFT_LEVELS_PER_THRESHOLD_SPREAD: f32 = 4.0;

/// Maximum symbols to try at one timing offset before rotating.
pub const SEARCH_WINDOW_SYMBOLS: usize = SYNC_DIBITS * 4;

/// Symbol timing recovery and frame synchronization.
///
/// Processes baseband samples (at 24 kHz, 5 samples per symbol) and
/// produces synchronized dibits. Uses frame sync detection to lock
/// timing and calibrate the dibit slicer.
#[derive(Debug)]
pub struct SymbolTiming {
    slicer: DibitSlicer,
    sync_detector: SyncDetector,
    sample_count: usize,
    /// Sample offset within the symbol period (0..4).
    timing_offset: usize,
    /// Whether we've locked to a frame sync.
    locked: bool,
    /// Symbols tested at current offset without finding sync.
    search_symbols: usize,
    /// Buffer of symbol-rate samples for threshold calibration.
    sync_samples: Vec<f32>,
    /// Baseband sample at the latest decision point. Measurement only.
    last_sample: f32,
    /// Symbols tried at one sampling phase before moving to the next.
    search_window_symbols: usize,
}

impl SymbolTiming {
    /// Create a new symbol timing recovery block.
    pub fn new() -> Self {
        Self::with_params(&ReceiverParams::default())
    }

    /// Create a symbol timing block from `params`: it tries
    /// `c4fm.search_window_symbols` at each sampling phase and accepts
    /// frame syncs with at most `sync.c4fm_max_bit_errors` of 48 bits
    /// wrong.
    pub fn with_params(params: &ReceiverParams) -> Self {
        Self {
            slicer: DibitSlicer::new(),
            sync_detector: SyncDetector::new(params.sync.c4fm_max_bit_errors),
            sample_count: 0,
            timing_offset: 0,
            locked: false,
            search_symbols: 0,
            sync_samples: Vec::with_capacity(SYNC_DIBITS),
            last_sample: 0.0,
            search_window_symbols: params.c4fm.search_window_symbols,
        }
    }

    /// Bit errors of the latest 24 dibits against the frame sync.
    pub fn sync_bit_errors(&self) -> u32 {
        self.sync_detector.error_count()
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
        self.locked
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
        self.sample_count += 1;

        // Only process samples at the current timing offset.
        if (self.sample_count % SAMPLES_PER_SYMBOL) != self.timing_offset {
            return None;
        }

        self.last_sample = sample;
        let dibit = self.slicer.slice(sample);
        probe.slicer(self.last_soft_level(), dibit);
        self.sync_samples.push(sample);

        if self.sync_detector.feed(dibit) {
            self.locked = true;
            // The sync's last symbol keeps the soft level it was sliced
            // with, before the slicer is recalibrated.
            let symbol = self.soft_symbol(dibit);
            self.calibrate_from_sync();
            return Some(SymbolEvent::SyncDetected(symbol));
        }

        if self.locked {
            // Keep sync_samples bounded while tracking.
            if self.sync_samples.len() > SYNC_DIBITS * 2 {
                self.sync_samples
                    .drain(..self.sync_samples.len() - SYNC_DIBITS);
            }
            return Some(SymbolEvent::Symbol(self.soft_symbol(dibit)));
        }

        // Search mode: rotate through timing offsets.
        self.search_symbols += 1;
        if self.search_symbols >= self.search_window_symbols {
            self.timing_offset = (self.timing_offset + 1) % SAMPLES_PER_SYMBOL;
            self.search_symbols = 0;
            self.sync_detector.reset();
            self.sync_samples.clear();
        }

        None
    }

    /// The latest symbol, decided as `dibit`, with its soft level.
    fn soft_symbol(&self, dibit: Dibit) -> SoftDibit {
        SoftDibit::new(dibit, self.last_soft_level(), SymbolGeometry::Linear)
    }

    /// Calibrate slicer thresholds from the sync pattern samples.
    fn calibrate_from_sync(&mut self) {
        if let Some((positive, negative)) = outer_levels_from_sync(&self.sync_samples) {
            self.slicer.calibrate(positive, negative);
        }
    }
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
        use super::super::sync::sync_pattern_to_dibits;
        sync_pattern_to_dibits().to_vec()
    }

    #[test]
    fn detects_sync_in_clean_signal() {
        let mut timing = SymbolTiming::new();
        // Calibrate with known levels so slicing works.
        timing.set_initial_thresholds(3.0, -3.0);

        let pattern = sync_dibits();
        let baseband = dibits_to_baseband(&pattern);

        let mut found_sync = false;
        for sample in baseband {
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

        let sync = sync_dibits();
        let data = vec![
            Dibit::new(0b01),
            Dibit::new(0b00),
            Dibit::new(0b10),
            Dibit::new(0b11),
        ];

        let mut all_dibits: Vec<Dibit> = sync;
        all_dibits.extend_from_slice(&data);
        let baseband = dibits_to_baseband(&all_dibits);

        let mut symbols = Vec::new();
        for sample in baseband {
            if let Some(SymbolEvent::Symbol(symbol)) = timing.process(sample) {
                symbols.push(symbol.dibit());
            }
        }

        // After sync, we should get our 4 data dibits.
        assert!(
            symbols.len() >= 4,
            "expected >= 4 symbols, got {}",
            symbols.len()
        );

        let last_four: Vec<_> = symbols.iter().rev().take(4).rev().collect();
        assert_eq!(last_four[0].bits(), 0b01);
        assert_eq!(last_four[1].bits(), 0b00);
        assert_eq!(last_four[2].bits(), 0b10);
        assert_eq!(last_four[3].bits(), 0b11);
    }

    #[test]
    fn locks_timing_after_sync() {
        let mut timing = SymbolTiming::new();
        timing.set_initial_thresholds(3.0, -3.0);

        let pattern = sync_dibits();
        let baseband = dibits_to_baseband(&pattern);

        for sample in baseband {
            timing.process(sample);
        }

        assert!(timing.is_locked(), "should be locked after sync");
    }

    #[test]
    fn soft_level_is_scaled_by_the_calibrated_outer_level() {
        let mut timing = SymbolTiming::new();
        timing.set_initial_thresholds(1.5, -1.5);
        // A sync at half amplitude calibrates the outer levels to +/-1.5.
        let half: Vec<f32> = dibits_to_baseband(&sync_dibits())
            .into_iter()
            .map(|sample| sample * 0.5)
            .collect();
        for sample in half {
            timing.process(sample);
        }
        assert!(timing.is_locked());
        // 0.6 is 1.2 levels at half amplitude.
        let mut symbol = None;
        for _ in 0..SAMPLES_PER_SYMBOL {
            if let Some(SymbolEvent::Symbol(soft)) = timing.process(0.6) {
                symbol = Some(soft);
            }
        }
        let symbol = symbol.expect("one symbol per symbol period");
        assert!((timing.last_soft_level() - 1.2).abs() < 1e-5);
        assert_eq!(symbol.level(), timing.last_soft_level());
        assert_eq!(symbol.geometry(), SymbolGeometry::Linear);
        assert_eq!(symbol.dibit(), Dibit::new(0b00));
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
