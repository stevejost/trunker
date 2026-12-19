//! CQPSK demodulation pipeline for P25 simulcast.
//!
//! Assembles the CQPSK sub-blocks into a complete demodulation path:
//! AFC rotator -> AGC -> receive filter -> Gardner -> DiffDecoder -> Costas -> arg -> rescale -> slicer
//!
//! The receive filter is flat over the TIA-102.BAAA-B transmitted spectrum
//! (see `cqpsk_rx_filter`, #155).
//!
//! Input: complex IQ samples at the IF rate (24 kHz).
//! Output: frame sync events and dibits (same `SymbolEvent` as C4FM).

use std::f32::consts::FRAC_PI_4;

use num_complex::Complex;

use super::afc::Afc;
use super::agc::Agc;
use super::costas::CostasLoop;
use super::cqpsk_rx_filter::{CqpskRxFilter, nominal_symbol_power, rx_filter_coefficients};
use super::diff_decoder::DifferentialDecoder;
use super::fir_filter::ComplexFirFilter;
use super::gardner::GardnerTed;
use super::probe::{NoProbe, Probe};
use super::quality::level_error;
use super::slicer::DibitSlicer;
use super::sync::{
    LDU_SYMBOLS, QuadrantRotation, SYNC_DIBITS, SyncDetector, outer_levels_from_sync,
};
use super::timing::SymbolEvent;
use crate::p25::soft::{SoftDibit, SymbolGeometry};
use crate::params::ReceiverParams;

/// Most bit errors in a frame sync whose symbols recalibrate the slicer:
/// 3, as strict as the frame sync rule before #156.
///
/// A sync with more errors (up to
/// [`CQPSK_MAX_SYNC_BIT_ERRORS`](super::sync::CQPSK_MAX_SYNC_BIT_ERRORS)) still
/// frames its data unit, but it was most likely received in a fade, and
/// slicer levels taken from it are wrong for the whole unit. Calibrating
/// from them made RUSH's weak four channels repeat 11% more frames.
pub const CALIBRATION_MAX_SYNC_BIT_ERRORS: u32 = 3;

/// Costas loop alpha for CQPSK: 0.008, OP25's loop bandwidth figure.
/// Re-swept with the AFC (#108, #162): 0.004 and 0.012 are equal within
/// the noise on the bench's clips.
pub const COSTAS_ALPHA: f32 = 0.008;

/// Costas loop beta for CQPSK: 0, a first-order loop (#108).
///
/// The loop's "phase" is already a frequency (a rotation per symbol), and
/// the AFC's rotator integrates it (#162), so an integral path adds
/// nothing: alpha²/4 and 0 decoded the same on the clips and on RUSH1M
/// and OLD (one frame of 16,027 on RUSH1M).
pub const COSTAS_BETA: f32 = 0.0;

/// Symbols after a (re)start during which a rotated frame sync is not
/// acted on: 72.
///
/// The first symbols come from a receive filter, timing loop and slicer
/// that are still settling: the filter's 51 taps (10 symbols), the timing
/// loop's acquisition (within 48 symbols, #163), and a whole sync's 24
/// symbols must then pass through the sync detector. A rotated match among
/// them is junk. On RUSH one, 27 symbols after a seeded 852.25 MHz voice
/// pipeline spawned, stepped its Costas loop by π, and the clean call's
/// TDULCs, HDU and first LDU were lost.
pub const ROTATED_SYNC_SETTLE_SYMBOLS: u32 = 72;

/// Symbols after a frame sync during which a rotated frame sync is not
/// acted on: 3456, 0.72 s, four LDUs (TIA-102.BAAA-B §7.2.2: an LDU is
/// 864 symbols, [`LDU_SYMBOLS`]).
///
/// A pipeline that found a true sync within the last four LDUs is in the
/// right quadrant; a rotated pattern there is a false match, and stepping
/// on it would throw a locked loop off by a quadrant or two. A loop that
/// really is off a quadrant finds no true sync at all, so the guard
/// delays its correction by at most four LDUs.
pub const ROTATED_SYNC_GUARD_SYMBOLS: u32 = 4 * LDU_SYMBOLS;

/// Rescale factor: converts arg() output (radians) to 4-level deviation.
/// At +/-pi/4 and +/-3pi/4, this maps to +/-1 and +/-3.
const RESCALE: f32 = 1.0 / FRAC_PI_4;

/// A CQPSK demodulator's loop state, for logging
/// ([`CqpskDemodulator::diagnostics`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CqpskDiagnostics {
    /// AGC gain (linear).
    pub agc_gain: f32,
    /// Costas loop phase, in radians.
    pub costas_phase: f32,
    /// Costas loop frequency, in radians per symbol.
    pub costas_frequency: f32,
    /// Whether a frame sync has been found since the last (re)start.
    pub locked: bool,
}

/// CQPSK demodulator for P25 simulcast signals.
///
/// Processes complex IQ samples at the IF rate and produces
/// synchronized dibits compatible with the protocol decoder.
#[derive(Debug)]
pub struct CqpskDemodulator {
    /// The parameters every stage was built from, kept across resets.
    params: ReceiverParams,
    /// Removes the carrier offset ahead of the AGC (#162); kept across
    /// resets.
    afc: Afc,
    /// Whether the pipeline has a data unit open (set before each sample
    /// by [`set_in_data_unit`](Self::set_in_data_unit)).
    in_data_unit: bool,
    agc: Agc,
    rx_filter: ComplexFirFilter,
    /// Group delay of the receive filter, in IF samples.
    rx_filter_delay: f32,
    gardner: GardnerTed,
    diff_decoder: DifferentialDecoder,
    costas: CostasLoop,
    slicer: DibitSlicer,
    sync_detector: SyncDetector,
    locked: bool,
    /// Symbol-rate samples (rescaled to 4-level) for sync calibration.
    sync_samples: Vec<f32>,
    /// Symbols since the demodulator was built or reset (saturating).
    symbols: u32,
    /// Symbols since the last frame sync, true or rotated (saturating);
    /// kept across resets.
    symbols_since_sync: u32,
    /// Sample clock error the timing loop was seeded with, in ppm; kept
    /// across resets (the clock does not change when tracking is lost).
    clock_error_ppm: Option<f32>,
    /// Level error of the latest symbol (see [`level_error`]), in levels
    /// (one level = 45° of phase). Measurement only.
    last_level_error: f32,
}

impl CqpskDemodulator {
    /// Create a new CQPSK demodulator with the production parameters
    /// ([`ReceiverParams::production`]: the defaults, and the process's
    /// receive filter).
    pub fn new() -> Self {
        Self::with_params(&ReceiverParams::production())
    }

    /// Create a new CQPSK demodulator with default parameters and the
    /// given receive filter.
    pub fn with_rx_filter(rx_filter: CqpskRxFilter) -> Self {
        let mut params = ReceiverParams::default();
        params.rx_filter.kind = rx_filter;
        Self::with_params(&params)
    }

    /// Create a CQPSK demodulator from `params` (the AGC, receive filter,
    /// Gardner, Costas and sync parts).
    pub fn with_params(params: &ReceiverParams) -> Self {
        // Bootstrap slicer with expected output levels.
        // After rescaling, the 4 constellation points map to +/-3, +/-1.
        let mut slicer = DibitSlicer::new();
        slicer.calibrate(3.0, -3.0);
        let coefficients = rx_filter_coefficients(&params.rx_filter);
        let nominal_power = nominal_symbol_power(params.agc.reference, &coefficients);

        Self {
            params: *params,
            afc: Afc::new(&params.afc),
            in_data_unit: false,
            agc: Agc::new(params.agc.alpha, params.agc.reference),
            rx_filter_delay: (coefficients.len() - 1) as f32 / 2.0,
            rx_filter: ComplexFirFilter::from_coefficients(coefficients),
            gardner: GardnerTed::with_params(&params.gardner),
            diff_decoder: DifferentialDecoder::new(),
            costas: CostasLoop::with_params(&params.costas, nominal_power),
            slicer,
            sync_detector: SyncDetector::new(params.sync.cqpsk_max_bit_errors),
            locked: false,
            sync_samples: Vec::with_capacity(SYNC_DIBITS * 2),
            symbols: 0,
            symbols_since_sync: u32::MAX,
            clock_error_ppm: None,
            last_level_error: 0.0,
        }
    }

    /// Level error of the latest symbol (see [`level_error`]), in levels:
    /// one level is 45° of phase.
    pub fn last_level_error(&self) -> f32 {
        self.last_level_error
    }

    /// The receive filter this demodulator uses.
    pub fn rx_filter(&self) -> CqpskRxFilter {
        self.params.rx_filter.kind
    }

    /// Bit errors of the latest 24 dibits against the frame sync.
    pub fn sync_bit_errors(&self) -> u32 {
        self.sync_detector.error_count()
    }

    /// Whether the demodulator has locked to a frame sync.
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// Return the current slicer thresholds as (upper, mid, lower).
    pub fn slicer_thresholds(&self) -> (f32, f32, f32) {
        self.slicer.thresholds()
    }

    /// Return the current Costas loop phase and frequency estimates.
    ///
    /// Returns `(phase_radians, frequency_radians_per_symbol)`: the loop
    /// updates once per symbol.
    pub fn costas_state(&self) -> (f32, f32) {
        (self.costas.phase(), self.costas.frequency())
    }

    /// The carrier is known to be `offset_hz` hertz from the channel
    /// centre (the caller measured the receiver's LO error): start the
    /// AFC there, with no coarse acquisition.
    pub fn seed_carrier_offset(&mut self, offset_hz: f64) {
        self.afc.seed(offset_hz);
    }

    /// The carrier offset the AFC's rotator removes, in hertz: once
    /// [`carrier_settled`](Self::carrier_settled), the receiver's smooth
    /// estimate of the carrier.
    pub fn carrier_offset_hz(&self) -> f64 {
        self.afc.offset_hz()
    }

    /// The whole carrier estimate at this symbol, in hertz: the rotator's
    /// offset plus what the Costas loop holds (which jitters by tens of
    /// hertz from symbol to symbol).
    #[cfg(test)]
    pub(crate) fn carrier_estimate_hz(&self) -> f64 {
        self.afc.offset_hz() + super::afc::rotation_offset_hz(f64::from(self.costas.phase()))
    }

    /// Whether the rotator's offset is settled (see [`Afc::is_settled`]).
    pub fn carrier_settled(&self) -> bool {
        self.afc.is_settled()
    }

    /// Tell the demodulator whether a data unit is open: inside one the
    /// Costas loop always runs and the AFC tracks it, outside one a
    /// rotated frame sync is looked for and an idle loop is held (#108).
    pub fn set_in_data_unit(&mut self, open: bool) {
        self.in_data_unit = open;
    }

    /// Seed the timing loop with the receiver's sample clock error, in
    /// parts per million (positive: the clock runs fast, so there are
    /// more samples per symbol). See
    /// [`GardnerTed::seed_clock_error_ppm`]. The seed is kept across
    /// resets.
    pub fn seed_clock_error_ppm(&mut self, ppm: f32) {
        self.clock_error_ppm = Some(ppm);
        self.gardner.seed_clock_error_ppm(ppm);
    }

    /// The sample clock error the timing loop was seeded with, in ppm,
    /// if it was.
    pub fn clock_error_ppm(&self) -> Option<f32> {
        self.clock_error_ppm
    }

    /// Diagnostic state, for logging before a reset.
    pub fn diagnostics(&self) -> CqpskDiagnostics {
        let (costas_phase, costas_frequency) = self.costas_state();
        CqpskDiagnostics {
            agc_gain: self.agc.gain(),
            costas_phase,
            costas_frequency,
            locked: self.locked,
        }
    }

    /// Replace the entire demodulator with a fresh cold-start instance.
    ///
    /// Called when the pipeline has been unable to find frame sync
    /// for an extended period, indicating the carrier tracking has
    /// diverged. A full replacement guarantees identical state to a
    /// cold start — a cold AGC (its running mean starts again), bootstrap
    /// slicer thresholds, clean receive filter (of the same kind), fresh
    /// Costas + Gardner (the Gardner back in acquisition, centred on the
    /// clock-error seed if one was given).
    ///
    /// The AFC is kept (see [`Afc::restart`]): the oscillator did not
    /// jump. So is the count of symbols since the last frame sync, which
    /// guards against rotated syncs.
    pub fn reset_tracking(&mut self) {
        let fresh = Self::with_params(&self.params);
        let old = std::mem::replace(self, fresh);
        self.afc = old.afc;
        self.afc.restart();
        self.symbols_since_sync = old.symbols_since_sync;
        if let Some(ppm) = old.clock_error_ppm {
            self.seed_clock_error_ppm(ppm);
        }
    }

    /// Like [`reset_tracking`](Self::reset_tracking), but keep the AGC
    /// power estimate.
    ///
    /// The channel power does not change when carrier or timing tracking
    /// is lost, so a seeded voice channel keeps its gain (averaged over
    /// the whole time since it started) and only restarts the tracking
    /// loops. A cold AGC would start again from the running mean (see
    /// [`Agc`]), which is right but noisier at first.
    pub fn reset_tracking_keep_agc(&mut self) {
        let agc = std::mem::take(&mut self.agc);
        self.reset_tracking();
        self.agc = agc;
    }

    /// Process one complex IF sample through the CQPSK chain.
    ///
    /// Returns `Some(SymbolEvent)` at symbol boundaries, or `None`
    /// for inter-symbol samples.
    pub fn process(&mut self, sample: Complex<f32>) -> Option<SymbolEvent> {
        self.process_probed(sample, &mut NoProbe)
    }

    /// [`process`](Self::process), reporting every stage's output to
    /// `probe`.
    #[inline]
    pub fn process_probed<P: Probe>(
        &mut self,
        sample: Complex<f32>,
        probe: &mut P,
    ) -> Option<SymbolEvent> {
        // AFC -> AGC -> receive filter -> Gardner (symbol-rate output).
        let derotated = self.afc.derotate(sample);
        let normalized = self.agc.process(derotated);
        probe.agc(normalized, &self.agc);
        let filtered = self.rx_filter.process(normalized);
        probe.rx_filter(filtered);
        self.afc.observe(filtered);
        let symbol = self.gardner.process(filtered)?;
        probe.gardner(
            &self.gardner,
            self.gardner.on_time_delay() + self.rx_filter_delay,
        );

        // DiffDecoder(complex) -> Costas -> arg -> rescale.
        let diff_complex = self.diff_decoder.process_complex(symbol);
        self.costas
            .set_held(self.afc.holds_costas(self.in_data_unit));
        let corrected = self.costas.process(diff_complex);
        probe.carrier(diff_complex, &self.costas, self.afc.offset_hz());
        self.afc.on_symbol(&mut self.costas, self.in_data_unit);
        self.process_level(corrected.arg() * RESCALE, probe)
    }

    /// Slice one symbol's rescaled level (in levels, ±1 and ±3 ideal) to
    /// a dibit, look for the frame sync and calibrate the slicer from it.
    fn process_level<P: Probe>(&mut self, level: f32, probe: &mut P) -> Option<SymbolEvent> {
        self.last_level_error = level_error(level);
        self.symbols = self.symbols.saturating_add(1);
        self.symbols_since_sync = self.symbols_since_sync.saturating_add(1);
        let dibit = self.slicer.slice(level);
        probe.slicer(level, dibit);
        self.sync_samples.push(level);
        // The phase change in levels, on its circle: unlike the hard
        // decision, independent of the slicer's calibration.
        let symbol = SoftDibit::new(dibit, level, SymbolGeometry::Circular);

        // Trim sync_samples unconditionally to prevent unbounded growth
        // when the demodulator has not yet locked.
        if self.sync_samples.len() > SYNC_DIBITS * 2 {
            self.sync_samples
                .drain(..self.sync_samples.len() - SYNC_DIBITS);
        }

        // Feed to sync detector.
        if self.sync_detector.feed(dibit) {
            self.on_sync();
            let sync = &self.params.sync;
            if sync.calibrate_slicer
                && self.sync_detector.error_count() <= sync.calibration_max_bit_errors
            {
                self.calibrate_from_sync();
            }
            return Some(SymbolEvent::SyncDetected(symbol));
        }
        if let Some(rotation) = self.rotated_sync() {
            self.on_rotated_sync(rotation);
            return Some(SymbolEvent::SyncDetected(symbol));
        }

        if self.locked {
            return Some(SymbolEvent::Symbol(symbol));
        }

        None
    }

    /// A frame sync was detected: the carrier estimate is confirmed.
    fn on_sync(&mut self) {
        self.locked = true;
        self.gardner.on_lock();
        self.afc.on_sync(&self.costas);
        self.costas.mark_sync();
        self.symbols_since_sync = 0;
    }

    /// The quadrant rotation of a frame sync just received rotated, if
    /// one was and may be acted on (see
    /// [`accepts_rotated_sync`](Self::accepts_rotated_sync)).
    fn rotated_sync(&self) -> Option<QuadrantRotation> {
        if !self.accepts_rotated_sync() {
            return None;
        }
        self.sync_detector.rotated_match()
    }

    /// Whether a rotated frame sync may step the Costas loop (#108): only
    /// outside a data unit, once the receiver has settled
    /// ([`ROTATED_SYNC_SETTLE_SYMBOLS`]), and when no frame sync came in
    /// the last [`ROTATED_SYNC_GUARD_SYMBOLS`].
    fn accepts_rotated_sync(&self) -> bool {
        !self.in_data_unit
            && self.symbols >= ROTATED_SYNC_SETTLE_SYMBOLS
            && self.symbols_since_sync >= ROTATED_SYNC_GUARD_SYMBOLS
    }

    /// A frame sync arrived rotated by `rotation`: the Costas loop locked
    /// that far off. Step it back at once, and frame the data unit (its
    /// NID decides whether it is real). The rotated sync symbols do not
    /// recalibrate the slicer.
    fn on_rotated_sync(&mut self, rotation: QuadrantRotation) {
        tracing::debug!(
            ?rotation,
            costas_phase = self.costas.phase(),
            carrier_offset_hz = self.afc.offset_hz(),
            "rotated frame sync: stepping the Costas loop"
        );
        self.costas.step(rotation.radians());
        self.on_sync();
    }

    /// Calibrate slicer thresholds from the sync pattern samples.
    fn calibrate_from_sync(&mut self) {
        if let Some((positive, negative)) = outer_levels_from_sync(&self.sync_samples) {
            self.slicer.calibrate(positive, negative);
        }
    }
}

impl Default for CqpskDemodulator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::cqpsk_mod::TransmitPulse;
    use crate::dsp::quality::SymbolQuality;
    use crate::pipeline::Modulation;

    #[test]
    fn demodulator_produces_events() {
        let mut demod = CqpskDemodulator::new();

        // Feed enough samples to see some output (even if no sync).
        let mut event_count = 0;
        for i in 0..1000 {
            let phase = i as f32 * 0.3;
            let sample = Complex::from_polar(1.0, phase);
            if demod.process(sample).is_some() {
                event_count += 1;
            }
        }

        // Gardner should produce ~1000/5 = 200 symbols, but since
        // the signal is not a valid P25 signal, no syncs will be found
        // and no events will be emitted (locked == false).
        // This test verifies the pipeline doesn't crash.
        assert_eq!(event_count, 0, "random signal should not produce events");
    }

    #[test]
    fn rescale_maps_constellation_to_four_levels() {
        use std::f32::consts::PI;
        // +3pi/4 (135 deg) * RESCALE = 3.0
        assert!((3.0 * PI / 4.0 * RESCALE - 3.0).abs() < 1e-5);
        // +pi/4 (45 deg) * RESCALE = 1.0
        assert!((PI / 4.0 * RESCALE - 1.0).abs() < 1e-5);
        // -pi/4 (-45 deg) * RESCALE = -1.0
        assert!((-PI / 4.0 * RESCALE - (-1.0)).abs() < 1e-5);
        // -3pi/4 (-135 deg) * RESCALE = -3.0
        assert!((-3.0 * PI / 4.0 * RESCALE - (-3.0)).abs() < 1e-5);
    }

    #[test]
    fn default_slicer_thresholds_are_set() {
        let demod = CqpskDemodulator::new();
        let (upper, mid, lower) = demod.slicer_thresholds();
        // Calibrated with positive=3.0, negative=-3.0
        assert!((mid - 0.0).abs() < 1e-6, "mid should be 0: got {mid}");
        assert!(upper > 0.0, "upper should be positive: got {upper}");
        assert!(lower < 0.0, "lower should be negative: got {lower}");
    }

    /// Feed a weak tone so the AGC gain climbs well above unity and the
    /// Costas loop moves away from its cold state.
    fn run_on_weak_tone(demod: &mut CqpskDemodulator) {
        for i in 0..5_000 {
            let sample = Complex::from_polar(3e-3, i as f32 * 0.3);
            let _ = demod.process(sample);
        }
    }

    #[test]
    fn reset_tracking_keep_agc_keeps_gain_and_resets_loops() {
        let mut demod = CqpskDemodulator::new();
        run_on_weak_tone(&mut demod);
        demod.costas.step(0.5);
        let gain_before = demod.diagnostics().agc_gain;
        assert!(gain_before > 10.0, "weak tone gain: {gain_before}");

        demod.reset_tracking_keep_agc();

        let after = demod.diagnostics();
        assert_eq!(after.agc_gain, gain_before, "AGC estimate is kept");
        assert_eq!(
            (after.costas_phase, after.costas_frequency),
            (0.0, 0.0),
            "Costas restarts cold"
        );
        assert!(!after.locked);
    }

    #[test]
    fn reset_tracking_restarts_agc_at_unity() {
        let mut demod = CqpskDemodulator::new();
        run_on_weak_tone(&mut demod);

        demod.reset_tracking();

        let after = demod.diagnostics();
        assert!(
            (after.agc_gain - 1.0).abs() < 1e-6,
            "cold AGC gain: {}",
            after.agc_gain
        );
        assert_eq!((after.costas_phase, after.costas_frequency), (0.0, 0.0));
        assert!(!after.locked);
    }

    /// Run random dibits from a transmitter with `pulse`, with white
    /// Gaussian noise at `esn0_db`, through a demodulator with `rx_filter`
    /// and return the quality sums of every symbol after the loops settle.
    fn measured_quality(
        esn0_db: f64,
        rx_filter: CqpskRxFilter,
        pulse: TransmitPulse,
    ) -> SymbolQuality {
        use crate::dsp::cqpsk_mod::cqpsk_modulate_with;
        use crate::p25::types::Dibit;
        use rand::rngs::SmallRng;
        use rand::{Rng, SeedableRng};
        use rand_distr::{Distribution, Normal};

        const SAMPLES_PER_SYMBOL: usize = 5;
        const SETTLE_SYMBOLS: u32 = 2_000;
        let mut rng = SmallRng::seed_from_u64(135);
        let dibits: Vec<Dibit> = (0..20_000)
            .map(|_| Dibit::new(rng.random_range(0..4)))
            .collect();
        let clean = cqpsk_modulate_with(&dibits, SAMPLES_PER_SYMBOL, pulse);
        let signal_power =
            clean.iter().map(|c| f64::from(c.norm_sqr())).sum::<f64>() / clean.len() as f64;
        let noise_power = signal_power * SAMPLES_PER_SYMBOL as f64 / 10f64.powf(esn0_db / 10.0);
        let noise = Normal::new(0.0, (noise_power / 2.0).sqrt()).unwrap();

        let mut demod = CqpskDemodulator::with_rx_filter(rx_filter);
        let mut quality = SymbolQuality::default();
        let mut previous = demod.last_level_error();
        let mut symbols = 0;
        for sample in clean {
            let i = noise.sample(&mut rng) as f32;
            let q = noise.sample(&mut rng) as f32;
            demod.process(sample + Complex::new(i, q));
            // The level error only changes at a symbol, and on a noisy
            // signal two symbols never share one exactly.
            let current = demod.last_level_error();
            if current != previous {
                symbols += 1;
                if symbols > SETTLE_SYMBOLS {
                    quality.add(current, 1.0);
                }
                previous = current;
            }
        }
        quality
    }

    /// SNR estimate of the spec-filter demodulator at `esn0_db`, on the
    /// measured on-air pulse.
    fn estimated_snr_db(esn0_db: f64) -> f64 {
        let quality = measured_quality(esn0_db, CqpskRxFilter::Spec, TransmitPulse::MeasuredSrrcs);
        quality.metrics(Modulation::Cqpsk).snr_est_db.unwrap()
    }

    /// Raw RMS phase error (no floor removed) at `esn0_db`, in degrees.
    fn phase_error_deg(esn0_db: f64, rx_filter: CqpskRxFilter, pulse: TransmitPulse) -> f64 {
        let quality = measured_quality(esn0_db, rx_filter, pulse);
        quality
            .metrics(Modulation::Cqpsk)
            .phase_error_rms_deg
            .unwrap()
    }

    /// Largest error of the SNR estimate from 10 to 30 dB Es/N0, in dB, as
    /// documented on `cqpsk_snr_estimate_db`.
    const SNR_ESTIMATE_TOLERANCE_DB: f64 = 0.25;

    #[test]
    fn snr_estimate_tracks_es_n0_from_10_to_30_db() {
        for esn0_db in [10.0, 12.0, 16.0, 20.0, 24.0, 30.0] {
            let estimate = estimated_snr_db(esn0_db);
            assert!(
                (estimate - esn0_db).abs() <= SNR_ESTIMATE_TOLERANCE_DB,
                "Es/N0 {esn0_db} dB estimated as {estimate:.2} dB"
            );
        }
    }

    #[test]
    fn snr_estimate_saturates_high_below_10_db() {
        // The phase error cannot grow without bound, so at low SNR the
        // estimate stops falling and reads high (about 8 dB).
        let estimate = estimated_snr_db(4.0);
        assert!(
            estimate > 4.0 + 3.0 && estimate < estimated_snr_db(10.0),
            "Es/N0 4 dB estimated as {estimate:.2} dB"
        );
    }

    /// The floor subtracted by the SNR estimate is the phase error of the
    /// spec chain on a noise-free signal with the measured on-air pulse.
    #[test]
    fn spec_chain_phase_error_floor_matches_the_constant() {
        use crate::dsp::quality::CQPSK_PHASE_ERROR_FLOOR_RAD;
        let floor_deg = CQPSK_PHASE_ERROR_FLOOR_RAD.to_degrees();
        let measured = phase_error_deg(80.0, CqpskRxFilter::Spec, TransmitPulse::MeasuredSrrcs);
        assert!(
            (measured - floor_deg).abs() < 0.1,
            "{measured:.2} vs {floor_deg:.2} deg"
        );
    }

    /// The BAAA-B raised cosine, documented: the spec chain's floor on it
    /// is about 1.5°, more than the measured pulse's. The Gardner
    /// detector's pattern jitter grows as the excess bandwidth shrinks,
    /// and α = 0.2 has far less than the Gaussian. (2.0° before the timing
    /// loop's level plan, #163, when its effective gain was six times
    /// higher.)
    #[test]
    fn spec_chain_phase_error_floor_on_a_baaa_b_signal() {
        let measured = phase_error_deg(80.0, CqpskRxFilter::Spec, TransmitPulse::RaisedCosine(0.2));
        assert!((1.3..1.7).contains(&measured), "{measured:.2} deg");
    }

    /// Regression guard that documents #155: on a BAAA-B signal the RRC
    /// receive filter's own ISI holds the phase error near 5 degrees,
    /// however clean the signal. (12° before #163: the timing loop's
    /// pattern jitter on the RRC's ISI, at six times today's effective
    /// gain, more than doubled it. 5.8° with the AFC rotator ahead of
    /// the AGC, #162.)
    #[test]
    fn rrc_chain_is_isi_limited_on_a_baaa_b_signal() {
        let rrc = phase_error_deg(40.0, CqpskRxFilter::Rrc, TransmitPulse::RaisedCosine(0.2));
        assert!(
            (4.7..6.2).contains(&rrc),
            "RRC chain at 40 dB: {rrc:.2} deg"
        );
    }

    #[test]
    fn the_clock_seed_survives_resets() {
        let mut demod = CqpskDemodulator::new();
        demod.seed_clock_error_ppm(150.0);
        let seeded = demod.gardner.omega();
        assert!((seeded - 5.0 * (1.0 + 150e-6)).abs() < 1e-6, "{seeded}");
        demod.reset_tracking();
        assert_eq!(demod.gardner.omega(), seeded);
        demod.reset_tracking_keep_agc();
        assert_eq!(demod.gardner.omega(), seeded);
        let mut unseeded = CqpskDemodulator::new();
        unseeded.reset_tracking();
        assert_eq!(unseeded.gardner.omega(), 5.0);
    }

    #[test]
    fn resets_return_the_timing_loop_to_acquisition() {
        let mut demod = CqpskDemodulator::new();
        demod.gardner.on_lock();
        assert_eq!(demod.gardner.gain_mu(), crate::dsp::gardner::GAIN_MU);
        demod.reset_tracking_keep_agc();
        assert_eq!(
            demod.gardner.gain_mu(),
            crate::dsp::gardner::ACQUISITION_GAIN_MU
        );
    }

    #[test]
    fn resets_keep_the_receive_filter() {
        let mut demod = CqpskDemodulator::with_rx_filter(CqpskRxFilter::Rrc);
        demod.reset_tracking();
        assert_eq!(demod.rx_filter(), CqpskRxFilter::Rrc);
        demod.reset_tracking_keep_agc();
        assert_eq!(demod.rx_filter(), CqpskRxFilter::Rrc);
        assert_eq!(CqpskDemodulator::new().rx_filter(), CqpskRxFilter::Spec);
    }

    #[test]
    fn level_error_starts_at_zero() {
        assert_eq!(CqpskDemodulator::new().last_level_error(), 0.0);
    }

    /// Ideal rescaled level of each dibit of the frame sync.
    fn sync_levels() -> Vec<f32> {
        crate::dsp::sync::sync_pattern_to_dibits()
            .iter()
            .map(|dibit| if dibit.bits() == 0b01 { 3.0 } else { -3.0 })
            .collect()
    }

    /// Feed `levels` to a fresh demodulator; return its slicer thresholds
    /// and whether the last level ended a frame sync.
    fn thresholds_after(levels: &[f32]) -> ((f32, f32, f32), bool) {
        let mut demod = CqpskDemodulator::new();
        let mut synced = false;
        for &level in levels {
            synced = matches!(
                demod.process_level(level, &mut NoProbe),
                Some(SymbolEvent::SyncDetected(_))
            );
        }
        (demod.slicer_thresholds(), synced)
    }

    /// The sync levels scaled by 0.8 (a weaker signal), with the levels
    /// at `flipped` sent with the wrong sign (+3 and -3 are dibits 01 and
    /// 11, so each costs 1 bit error).
    fn scaled_sync_levels(flipped: &[usize]) -> Vec<f32> {
        let mut levels: Vec<f32> = sync_levels().iter().map(|l| l * 0.8).collect();
        for &i in flipped {
            levels[i] = -levels[i];
        }
        levels
    }

    #[test]
    fn clean_sync_calibrates_the_slicer() {
        // Three flipped symbols: 3 bit errors, within the calibration limit.
        let (thresholds, synced) = thresholds_after(&scaled_sync_levels(&[0, 5, 9]));
        assert!(synced);
        assert_ne!(thresholds, CqpskDemodulator::new().slicer_thresholds());
    }

    #[test]
    fn symbols_carry_the_rescaled_phase_as_a_circular_soft_level() {
        let mut demod = CqpskDemodulator::new();
        for &level in &sync_levels() {
            demod.process_level(level, &mut NoProbe);
        }
        match demod.process_level(-3.7, &mut NoProbe) {
            Some(SymbolEvent::Symbol(symbol)) => {
                assert_eq!(symbol.level(), -3.7);
                assert_eq!(symbol.geometry(), SymbolGeometry::Circular);
                assert_eq!(symbol.dibit().bits(), 0b11);
            }
            other => panic!("expected a symbol, got {other:?}"),
        }
    }

    #[test]
    fn sync_with_more_than_3_bit_errors_frames_but_does_not_calibrate() {
        // Four flipped symbols: 4 bit errors, a sync but not a clean one.
        let (thresholds, synced) = thresholds_after(&scaled_sync_levels(&[0, 5, 9, 12]));
        assert!(synced);
        assert_eq!(thresholds, CqpskDemodulator::new().slicer_thresholds());
    }

    /// Random dibits with the measured on-air pulse at the IF, `offset_hz`
    /// off, with white noise at 20 dB Es/N0, `seed` choosing the data.
    fn offset_signal(offset_hz: f64, symbols: usize, seed: u64) -> Vec<Complex<f32>> {
        use crate::dsp::cqpsk_mod::cqpsk_modulate_with;
        use crate::p25::types::Dibit;
        use rand::rngs::SmallRng;
        use rand::{Rng, SeedableRng};
        use rand_distr::{Distribution, Normal};

        const SAMPLES_PER_SYMBOL: usize = 5;
        const ESN0_DB: f64 = 20.0;
        let mut rng = SmallRng::seed_from_u64(seed);
        let dibits: Vec<Dibit> = (0..symbols)
            .map(|_| Dibit::new(rng.random_range(0..4)))
            .collect();
        let clean = cqpsk_modulate_with(&dibits, SAMPLES_PER_SYMBOL, TransmitPulse::MeasuredSrrcs);
        let power = clean.iter().map(|c| f64::from(c.norm_sqr())).sum::<f64>() / clean.len() as f64;
        let noise_power = power * SAMPLES_PER_SYMBOL as f64 / 10f64.powf(ESN0_DB / 10.0);
        let noise = Normal::new(0.0, (noise_power / 2.0).sqrt()).unwrap();
        clean
            .into_iter()
            .enumerate()
            .map(|(n, sample)| {
                let phase = std::f64::consts::TAU * offset_hz * n as f64 / 24_000.0;
                let noisy =
                    Complex::new(noise.sample(&mut rng) as f32, noise.sample(&mut rng) as f32);
                sample * Complex::from_polar(1.0, phase as f32) + noisy
            })
            .collect()
    }

    /// IF samples in 100 ms.
    const IF_SAMPLES_100_MS: usize = 2_400;
    /// Largest error of the carrier estimate 100 ms after a cold start
    /// (#162), in hertz.
    const COLD_START_RESIDUAL_HZ: f64 = 20.0;

    /// After a cold start's sync timeout, the demodulator acquires any
    /// carrier offset up to ±3 kHz, five times the Costas loop's own
    /// ±600 Hz, and holds it within 20 Hz 100 ms after the reset: 75 ms of
    /// coarse acquisition, then the Costas loop takes the residual.
    #[test]
    fn restart_acquires_offsets_to_3_khz_within_100_ms() {
        for step in -12..=12 {
            let offset_hz = f64::from(step) * 250.0;
            for seed in 0..4 {
                let mut demod = CqpskDemodulator::new();
                demod.reset_tracking();
                let signal = offset_signal(offset_hz, IF_SAMPLES_100_MS / 5, seed);
                for sample in signal {
                    demod.process(sample);
                }
                let error = demod.carrier_estimate_hz() - offset_hz;
                assert!(
                    error.abs() < COLD_START_RESIDUAL_HZ,
                    "{offset_hz} Hz (data {seed}): {error:.1} Hz off after 100 ms"
                );
            }
        }
    }

    #[test]
    fn resets_keep_the_carrier_estimate() {
        let mut demod = CqpskDemodulator::new();
        demod.seed_carrier_offset(-321.0);
        demod.reset_tracking();
        assert_eq!(demod.carrier_offset_hz(), -321.0);
        assert!(demod.carrier_settled());
        demod.reset_tracking_keep_agc();
        assert_eq!(demod.carrier_offset_hz(), -321.0);
        assert!(!demod.afc.is_acquiring());
        let mut cold = CqpskDemodulator::new();
        cold.reset_tracking();
        assert!(
            cold.afc.is_acquiring(),
            "an unconfirmed estimate is acquired again"
        );
    }

    #[test]
    fn rotated_syncs_wait_for_the_settle_and_four_ldus_after_a_sync() {
        let mut demod = CqpskDemodulator::new();
        assert!(!demod.accepts_rotated_sync(), "still settling");
        demod.symbols = ROTATED_SYNC_SETTLE_SYMBOLS;
        assert!(demod.accepts_rotated_sync(), "settled, no sync yet");
        demod.set_in_data_unit(true);
        assert!(!demod.accepts_rotated_sync(), "inside a data unit");
        demod.set_in_data_unit(false);

        demod.on_sync();
        demod.symbols_since_sync = ROTATED_SYNC_GUARD_SYMBOLS - 1;
        assert!(
            !demod.accepts_rotated_sync(),
            "a sync came within four LDUs"
        );
        demod.symbols_since_sync = ROTATED_SYNC_GUARD_SYMBOLS;
        assert!(demod.accepts_rotated_sync());
    }

    #[test]
    fn resets_keep_the_symbols_since_the_last_sync() {
        let mut demod = CqpskDemodulator::new();
        demod.on_sync();
        demod.symbols_since_sync = 100;
        demod.reset_tracking();
        assert_eq!((demod.symbols, demod.symbols_since_sync), (0, 100));
        demod.reset_tracking_keep_agc();
        assert_eq!((demod.symbols, demod.symbols_since_sync), (0, 100));
    }

    #[test]
    fn costas_is_a_first_order_loop_at_op25s_bandwidth() {
        assert!((COSTAS_ALPHA - 0.008).abs() < 1e-6);
        assert_eq!(COSTAS_BETA, 0.0);
    }
}
