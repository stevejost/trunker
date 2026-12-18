//! Order-4 Costas loop for QPSK/CQPSK carrier and phase recovery.
//!
//! Tracks residual carrier frequency offset and phase error in the
//! complex baseband signal. The phase detector uses the QPSK decision-
//! directed formula: `sgn(I)*Q - sgn(Q)*I`, which produces zero error
//! when the constellation is aligned to the decision axes.
//!
//! The loop filter is a second-order proportional-integral controller
//! that corrects both phase and frequency offsets.
//!
//! In the CQPSK demodulator the loop runs once per symbol on the
//! differential products, so its "phase" is the rotation of each product
//! by the residual carrier offset, θ₀ = 2π·Δf/4800 rad per symbol: a
//! frequency estimate. The order-4 detector has stable points at
//! θ₀ + k·π/2, and only θ₀ ± π/4 is the right one (#108). So the phase is
//! limited to ± [`MAX_PHASE`] around a reference (the seed, or the phase
//! at the last frame sync), the loop can be held between transmissions,
//! and a rotated frame sync steps it by whole quadrants.

use std::f32::consts::{FRAC_PI_4, PI, TAU};

use num_complex::Complex;

use super::cqpsk_rx_filter::default_nominal_symbol_power;
use crate::params::CostasParams;

/// Proportional gain for the loop filter.
///
/// Controls how quickly the loop reacts to phase errors.
const DEFAULT_ALPHA: f32 = 0.02234;

/// Integral gain for the loop filter.
///
/// Controls frequency acquisition speed. Smaller than alpha for
/// stability.
const DEFAULT_BETA: f32 = 0.000253;

/// Largest distance of the phase from its reference, in radians: π/4.
///
/// The right stable point lies within π/4 of the true rotation and the
/// others π/2 apart (#108), so a phase limited to π/4 around a reference
/// taken at a frame sync cannot walk into another quadrant's basin. The
/// old limit, ±π/2 around 0, held two wrong basins on each side.
pub const MAX_PHASE: f32 = FRAC_PI_4;

/// Maximum frequency accumulator magnitude, in radians per update (one
/// update per symbol in the CQPSK demodulator).
///
/// Prevents unbounded drift from noise or signal disruptions (e.g.,
/// SDR overflows). Without this clamp, the frequency accumulator can
/// grow until the phase is permanently pegged at its clamp limit.
pub const MAX_FREQUENCY: f32 = 0.01;

/// The detector output is clipped to ± this many nominal product
/// magnitudes: 1 (#116). A symbol at the nominal level gives at most one
/// nominal magnitude (√2·sin(π/4)) anywhere in the right quadrant, so
/// only a symbol above the nominal level, as in an AGC overshoot at a
/// keyup, is clipped; OP25 clips its error to ±1 at its unit level. It
/// measured neutral on the clips (0, 1 and 2) and on RUSH1M and OLD.
pub const ERROR_CLIP: f32 = 1.0;

/// Number of consecutive updates at the frequency clamp limit before
/// the loop resets to allow re-acquisition. When the frequency
/// accumulator is pinned at ±MAX_FREQUENCY for this many updates,
/// the loop is stuck ("clamp-walled") and cannot recover without
/// a reset.
pub const CLAMP_WALL_THRESHOLD: u32 = 100;

/// Order-4 Costas loop for QPSK carrier recovery.
///
/// Applies a phase correction to each input sample via an NCO
/// (numerically controlled oscillator), then computes the phase error
/// from the corrected constellation point and updates the loop state.
#[derive(Debug)]
pub struct CostasLoop {
    /// Proportional gain.
    alpha: f32,
    /// Integral gain.
    beta: f32,
    /// Phase accumulator (radians).
    phase: f32,
    /// The phase is limited to ± `max_phase` around this (radians): the
    /// seed, or the phase at the last frame sync.
    reference: f32,
    /// Whether updates are suspended: the loop keeps its state and still
    /// corrects its input.
    held: bool,
    /// Frequency accumulator (radians per update).
    frequency: f32,
    /// Consecutive updates where frequency was clamped to ±max_frequency.
    clamp_count: u32,
    /// Phase limit around `reference`, ± radians.
    max_phase: f32,
    /// Frequency clamp, ± radians per update.
    max_frequency: f32,
    /// Updates at the frequency clamp before the loop resets.
    clamp_wall: u32,
    /// With a normalised detector, the product magnitude its output is
    /// scaled to: the detector is divided by the sample's magnitude and
    /// multiplied by this.
    detector_reference: Option<f32>,
    /// The detector output is clipped to ± this (`None`: no clip): the
    /// error clip times the nominal product magnitude.
    error_limit: Option<f32>,
    /// Detector output of the latest update. Measurement only.
    last_error: f32,
}

impl CostasLoop {
    /// Create a new Costas loop with the given loop gains.
    pub fn new(alpha: f32, beta: f32) -> Self {
        let params = CostasParams {
            alpha,
            beta,
            ..CostasParams::default()
        };
        Self::with_params(&params, default_nominal_symbol_power())
    }

    /// Create a Costas loop with the given parameters.
    /// `nominal_magnitude` is the magnitude of the loop's input (the
    /// differential products, |symbol|²) at the nominal level; a
    /// normalised detector is scaled to it.
    pub fn with_params(params: &CostasParams, nominal_magnitude: f32) -> Self {
        Self {
            alpha: params.alpha,
            beta: params.beta,
            phase: 0.0,
            reference: 0.0,
            held: false,
            frequency: 0.0,
            clamp_count: 0,
            max_phase: params.max_phase,
            max_frequency: params.max_frequency,
            clamp_wall: params.clamp_wall_symbols,
            detector_reference: params.normalize_detector.then_some(nominal_magnitude),
            error_limit: (params.error_clip > 0.0).then_some(params.error_clip * nominal_magnitude),
            last_error: 0.0,
        }
    }

    /// Process one complex sample through the Costas loop.
    ///
    /// Returns the phase-corrected sample. The internal NCO tracks
    /// residual carrier offset so the output constellation is aligned.
    /// A held loop corrects the sample but does not update.
    #[inline]
    pub fn process(&mut self, sample: Complex<f32>) -> Complex<f32> {
        let corrected = sample * Complex::from_polar(1.0, -self.phase);
        let error = self.detect(corrected);
        self.last_error = error;
        if !self.held {
            self.advance(error);
        }
        corrected
    }

    /// Suspend (`true`) or resume (`false`) the loop's updates. A held
    /// loop keeps its phase and frequency (#108).
    pub fn set_held(&mut self, held: bool) {
        self.held = held;
    }

    /// Whether the loop's updates are suspended.
    pub fn is_held(&self) -> bool {
        self.held
    }

    /// The phase the loop is limited around, in radians.
    pub fn reference(&self) -> f32 {
        self.reference
    }

    /// A frame sync was just detected: the current phase is right, so it
    /// becomes the reference the phase is limited around.
    pub fn mark_sync(&mut self) {
        self.reference = self.phase;
    }

    /// Move the phase and its reference by `radians`: a quadrant step
    /// after a rotated frame sync, or the part of the phase the AFC takes
    /// over into its rotator.
    ///
    /// The phase is a rotation per symbol, so it means the same modulo
    /// 2π: the stepped phase is wrapped into (-π, π], and the reference
    /// moves by the same amount. Two half-turn steps therefore return to
    /// where they started rather than reaching 2π, which the AFC would
    /// take for a carrier 4800 Hz further off.
    pub fn step(&mut self, radians: f32) {
        let stepped = wrap_to_pi(self.phase + radians);
        self.reference += stepped - self.phase;
        self.phase = stepped;
    }

    /// Return the current frequency estimate in radians per update.
    pub fn frequency(&self) -> f32 {
        self.frequency
    }

    /// Return the current phase estimate in radians.
    pub fn phase(&self) -> f32 {
        self.phase
    }

    /// Detector output of the latest update.
    pub fn last_error(&self) -> f32 {
        self.last_error
    }

    /// Seed the loop with an initial phase and frequency estimate. The
    /// phase becomes the reference the phase is limited around.
    pub fn seed(&mut self, phase: f32, frequency: f32) {
        self.phase = phase;
        self.reference = phase;
        self.frequency = frequency.clamp(-self.max_frequency, self.max_frequency);
        self.clamp_count = 0;
    }

    /// The detector output for `corrected`: the phase error, normalised
    /// if the loop is set to.
    fn detect(&self, corrected: Complex<f32>) -> f32 {
        let error = self.scale(Self::phase_error(corrected), corrected);
        match self.error_limit {
            Some(limit) => error.clamp(-limit, limit),
            None => error,
        }
    }

    /// The detector output `error` of `corrected`, normalised if the
    /// detector is.
    #[inline]
    fn scale(&self, error: f32, corrected: Complex<f32>) -> f32 {
        let Some(reference) = self.detector_reference else {
            return error;
        };
        let magnitude = corrected.norm();
        if magnitude > 0.0 {
            (error / magnitude).clamp(-1.0, 1.0) * reference
        } else {
            0.0
        }
    }

    /// QPSK phase error detector: `sgn(I)*Q - sgn(Q)*I`.
    ///
    /// This is the standard decision-directed error for order-4 loops.
    /// It produces zero when the sample sits exactly on a constellation
    /// point axis and a signed error proportional to the angular offset.
    fn phase_error(sample: Complex<f32>) -> f32 {
        let i = sample.re;
        let q = sample.im;
        signum(i) * q - signum(q) * i
    }

    /// Reset phase, reference and frequency to zero for re-acquisition.
    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.reference = 0.0;
        self.frequency = 0.0;
        self.clamp_count = 0;
    }

    /// Advance the loop filter and NCO by one sample.
    fn advance(&mut self, error: f32) {
        self.frequency += self.beta * error;
        self.frequency = self
            .frequency
            .clamp(-self.max_frequency, self.max_frequency);

        // Detect clamp-wall: frequency pinned at the limit means the
        // loop cannot track the signal and is stuck. Restart from the
        // reference to allow re-acquisition.
        if self.frequency.abs() >= self.max_frequency {
            self.clamp_count += 1;
            if self.clamp_count >= self.clamp_wall {
                self.phase = self.reference;
                self.frequency = 0.0;
                self.clamp_count = 0;
                return;
            }
        } else {
            self.clamp_count = 0;
        }

        self.phase += self.frequency + self.alpha * error;
        self.phase = self.phase.clamp(
            self.reference - self.max_phase,
            self.reference + self.max_phase,
        );
    }
}

impl Default for CostasLoop {
    fn default() -> Self {
        Self::new(DEFAULT_ALPHA, DEFAULT_BETA)
    }
}

/// Signum function that returns +1.0 for non-negative values.
fn signum(x: f32) -> f32 {
    if x >= 0.0 { 1.0 } else { -1.0 }
}

/// `radians` wrapped into (-π, π].
fn wrap_to_pi(radians: f32) -> f32 {
    let wrapped = (radians + PI).rem_euclid(TAU) - PI;
    if wrapped == -PI { PI } else { wrapped }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::{FRAC_PI_2, PI};

    /// Generate a QPSK signal at the given frequency offset (Hz) and
    /// phase offset (radians), at `samples_per_symbol` samples per symbol.
    fn generate_qpsk_signal(
        num_symbols: usize,
        samples_per_symbol: usize,
        freq_offset_hz: f32,
        sample_rate: f32,
        phase_offset: f32,
    ) -> Vec<Complex<f32>> {
        let freq_offset_rad = 2.0 * PI * freq_offset_hz / sample_rate;
        let phases = [
            PI / 4.0,        // 45 deg (QPSK point)
            3.0 * PI / 4.0,  // 135 deg
            -3.0 * PI / 4.0, // -135 deg
            -PI / 4.0,       // -45 deg
        ];

        let mut samples = Vec::with_capacity(num_symbols * samples_per_symbol);
        for i in 0..num_symbols {
            let constellation_phase = phases[i % 4];
            for j in 0..samples_per_symbol {
                let sample_idx = (i * samples_per_symbol + j) as f32;
                let phase = constellation_phase + phase_offset + freq_offset_rad * sample_idx;
                samples.push(Complex::from_polar(1.0, phase));
            }
        }
        samples
    }

    #[test]
    fn locks_with_zero_offset() {
        let mut costas = CostasLoop::default();
        let samples_per_symbol = 5;
        let signal = generate_qpsk_signal(200, samples_per_symbol, 0.0, 24_000.0, 0.0);

        let mut last_output = Complex::new(0.0, 0.0);
        for &sample in &signal {
            last_output = costas.process(sample);
        }

        // With no offset, the loop should stay near zero phase/freq.
        assert!(
            costas.phase().abs() < 0.1,
            "phase should be near zero: got {}",
            costas.phase()
        );
        assert!(
            costas.frequency().abs() < 0.001,
            "frequency should be near zero: got {}",
            costas.frequency()
        );
        // Output should still be a valid constellation point.
        assert!(
            last_output.norm() > 0.5,
            "output magnitude too low: {}",
            last_output.norm()
        );
    }

    #[test]
    fn corrects_frequency_offset() {
        let mut costas = CostasLoop::default();
        let sample_rate = 24_000.0;
        let freq_offset = 50.0; // Hz
        let samples_per_symbol = 5;
        let signal = generate_qpsk_signal(500, samples_per_symbol, freq_offset, sample_rate, 0.0);

        // Let the loop settle.
        for &sample in &signal[..signal.len() / 2] {
            costas.process(sample);
        }

        // Measure phase error over the settled portion.
        let expected_freq_rad = 2.0 * PI * freq_offset / sample_rate;
        let freq_estimate = costas.frequency();

        // The loop should have acquired the frequency offset.
        assert!(
            (freq_estimate - expected_freq_rad).abs() < 0.01,
            "frequency estimate should be near {expected_freq_rad:.5}: got {freq_estimate:.5}"
        );
    }

    #[test]
    fn corrects_phase_offset() {
        let phase_offset = 30.0_f32.to_radians();
        let mut costas = CostasLoop::default();
        let samples_per_symbol = 5;
        let signal = generate_qpsk_signal(300, samples_per_symbol, 0.0, 24_000.0, phase_offset);

        // Let the loop settle.
        for &sample in &signal {
            costas.process(sample);
        }

        // The accumulated phase should have converged toward the offset.
        let phase_est = costas.phase();
        assert!(
            (phase_est - phase_offset).abs() < 0.15,
            "phase estimate should be near {phase_offset:.3}: got {phase_est:.3}"
        );
    }

    #[test]
    fn error_signal_near_zero_when_locked() {
        let mut costas = CostasLoop::default();
        let samples_per_symbol = 5;
        let signal = generate_qpsk_signal(400, samples_per_symbol, 0.0, 24_000.0, 0.0);

        // Let the loop settle first.
        for &sample in &signal[..signal.len() / 2] {
            costas.process(sample);
        }

        // Measure error on the settled portion (at symbol centers).
        let mut error_sum = 0.0_f32;
        let mut count = 0;
        for (i, &sample) in signal[signal.len() / 2..].iter().enumerate() {
            let corrected = costas.process(sample);
            if i % samples_per_symbol == samples_per_symbol / 2 {
                let error = CostasLoop::phase_error(corrected);
                error_sum += error.abs();
                count += 1;
            }
        }

        let mean_error = error_sum / count as f32;
        assert!(
            mean_error < 0.1,
            "mean phase error should be small when locked: got {mean_error}"
        );
    }

    #[test]
    fn phase_error_is_zero_on_constellation_points() {
        // QPSK constellation points at +/-45, +/-135 degrees should
        // produce zero phase error.
        let points = [
            Complex::new(1.0, 1.0),   // +45 deg
            Complex::new(-1.0, 1.0),  // +135 deg
            Complex::new(-1.0, -1.0), // -135 deg
            Complex::new(1.0, -1.0),  // -45 deg
        ];

        for point in &points {
            let error = CostasLoop::phase_error(*point);
            assert!(
                error.abs() < 1e-6,
                "error should be zero on constellation: point={point}, error={error}"
            );
        }
    }

    #[test]
    fn phase_error_sign_indicates_direction() {
        // Slightly rotated clockwise from +45 deg constellation point
        // should give a positive error (telling the loop to rotate back).
        let slightly_cw = Complex::from_polar(1.0, 0.6); // ~34 deg (below +45)
        let error_cw = CostasLoop::phase_error(slightly_cw);

        let slightly_ccw = Complex::from_polar(1.0, 0.9); // ~51 deg (above +45)
        let error_ccw = CostasLoop::phase_error(slightly_ccw);

        // Errors should have opposite signs around the constellation point.
        assert!(
            error_cw * error_ccw < 0.0,
            "errors should have opposite signs: cw={error_cw}, ccw={error_ccw}"
        );
    }

    #[test]
    fn default_uses_expected_constants() {
        let costas = CostasLoop::default();
        assert!((costas.alpha - DEFAULT_ALPHA).abs() < 1e-6);
        assert!((costas.beta - DEFAULT_BETA).abs() < 1e-6);
    }

    #[test]
    fn seed_sets_phase_and_frequency() {
        let mut costas = CostasLoop::default();
        costas.seed(0.3, 0.001);
        assert!((costas.phase() - 0.3).abs() < 1e-6);
        assert!((costas.frequency() - 0.001).abs() < 1e-6);
    }

    /// Differential products at symbol rate: the ±45°/±135° points of a
    /// pseudo-random dibit stream, each rotated by `rotation` rad.
    fn differential_products(count: usize, rotation: f32) -> Vec<Complex<f32>> {
        let points = [PI / 4.0, 3.0 * PI / 4.0, -3.0 * PI / 4.0, -PI / 4.0];
        let mut state: u32 = 0x2545_F491;
        (0..count)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let point = points[(state >> 30) as usize];
                Complex::from_polar(1.0, point + rotation)
            })
            .collect()
    }

    #[test]
    fn seed_sets_the_reference_and_the_phase_stays_near_it() {
        let mut costas = CostasLoop::default();
        costas.seed(3.0, 0.0);
        assert_eq!((costas.phase(), costas.reference()), (3.0, 3.0));
        // Products rotated by 0.5 rad pull the loop towards 0.5 + k·π/2;
        // the nearest such point to 3.0 is 0.5 + π = 3.64, within π/4.
        for product in differential_products(2_000, 0.5) {
            costas.process(product);
            assert!((costas.phase() - 3.0).abs() <= MAX_PHASE + 1e-6);
        }
    }

    #[test]
    fn locks_to_the_rotation_of_differential_products() {
        let mut costas = CostasLoop::new(0.008, 0.008 * 0.008 / 4.0);
        for product in differential_products(2_000, 0.6) {
            costas.process(product);
        }
        assert!((costas.phase() - 0.6).abs() < 0.02, "{}", costas.phase());
    }

    #[test]
    fn phase_cannot_reach_a_wrong_quadrant() {
        // The products are rotated by 1.2 rad, more than π/4 from the
        // reference 0: the loop's nearest stable point, 1.2 - π/2 = -0.37,
        // is the wrong quadrant, and the one at 1.2 is beyond the limit.
        // The loop is held at the limit's edge instead of anywhere a
        // quadrant away (the cure is the AFC, which keeps it near 0).
        let mut costas = CostasLoop::new(0.008, 0.0);
        for product in differential_products(2_000, 1.2) {
            costas.process(product);
            assert!(costas.phase().abs() <= MAX_PHASE + 1e-6);
        }
    }

    #[test]
    fn mark_sync_moves_the_limit_with_the_phase() {
        let mut costas = CostasLoop::new(0.008, 0.0);
        for product in differential_products(1_000, 0.6) {
            costas.process(product);
        }
        costas.mark_sync();
        assert_eq!(costas.reference(), costas.phase());
        // Now the loop may follow the rotation up to 0.6 + π/4.
        for product in differential_products(3_000, 1.2) {
            costas.process(product);
        }
        assert!((costas.phase() - 1.2).abs() < 0.05, "{}", costas.phase());
    }

    #[test]
    fn held_loop_keeps_its_state_and_still_corrects() {
        let mut costas = CostasLoop::default();
        costas.seed(0.4, 0.001);
        costas.set_held(true);
        assert!(costas.is_held());
        for product in differential_products(500, -0.3) {
            let corrected = costas.process(product);
            assert!(
                (corrected.arg() - (product * Complex::from_polar(1.0, -0.4)).arg()).abs() < 1e-5
            );
        }
        assert_eq!((costas.phase(), costas.frequency()), (0.4, 0.001));
        costas.set_held(false);
        costas.process(differential_products(1, -0.3)[0]);
        assert_ne!(costas.phase(), 0.4, "a released loop updates again");
    }

    #[test]
    fn step_moves_phase_and_reference_together() {
        let mut costas = CostasLoop::default();
        costas.seed(0.2, 0.0);
        costas.step(FRAC_PI_2);
        assert!((costas.phase() - (0.2 + FRAC_PI_2)).abs() < 1e-6);
        assert!((costas.reference() - (0.2 + FRAC_PI_2)).abs() < 1e-6);
    }

    #[test]
    fn steps_wrap_the_phase_so_two_half_turns_return() {
        let mut costas = CostasLoop::default();
        costas.seed(-0.02, 0.0);
        costas.step(PI);
        assert!((costas.phase() - (PI - 0.02)).abs() < 1e-6);
        costas.step(PI);
        assert!((costas.phase() + 0.02).abs() < 1e-5, "{}", costas.phase());
        assert!((costas.reference() + 0.02).abs() < 1e-5);
    }

    #[test]
    fn seed_clamps_frequency_to_max() {
        let mut costas = CostasLoop::default();
        costas.seed(0.0, 1.0); // far exceeds MAX_FREQUENCY (0.01)
        assert!(costas.frequency() <= MAX_FREQUENCY + 1e-6);
        assert!(costas.frequency() >= -MAX_FREQUENCY - 1e-6);
    }

    #[test]
    fn clamp_wall_resets_loop() {
        let mut costas = CostasLoop::new(0.008, 0.000016);
        // Force frequency to the clamp wall.
        costas.seed(0.0, MAX_FREQUENCY);

        // Feed samples that drive the error in the same direction,
        // keeping frequency pinned at the clamp.
        let bad_sample = Complex::new(0.0, 1.0);
        for _ in 0..CLAMP_WALL_THRESHOLD + 1 {
            costas.process(bad_sample);
        }

        // After exceeding the threshold, the loop should have reset.
        assert!(
            costas.frequency().abs() < MAX_FREQUENCY,
            "frequency should have been reset, got {}",
            costas.frequency()
        );
    }

    #[test]
    fn reset_clears_state() {
        let mut costas = CostasLoop::default();
        costas.seed(0.5, 0.005);
        costas.reset();
        assert!((costas.phase()).abs() < 1e-6);
        assert!((costas.reference()).abs() < 1e-6);
        assert!((costas.frequency()).abs() < 1e-6);
    }

    #[test]
    fn seeded_loop_acquires_faster_than_cold() {
        let sample_rate = 24_000.0;
        let freq_offset = 30.0; // Hz
        let phase_offset = 0.4; // radians
        let samples_per_symbol = 5;
        let signal = generate_qpsk_signal(
            200,
            samples_per_symbol,
            freq_offset,
            sample_rate,
            phase_offset,
        );

        // Cold start: measure samples to reach low error.
        let mut cold = CostasLoop::default();
        let cold_acquisition = measure_acquisition(&mut cold, &signal, samples_per_symbol);

        // Seeded start: pre-load with the known offsets.
        let expected_freq_rad = 2.0 * PI * freq_offset / sample_rate;
        let mut seeded = CostasLoop::default();
        seeded.seed(phase_offset, expected_freq_rad);
        let seeded_acquisition = measure_acquisition(&mut seeded, &signal, samples_per_symbol);

        // Frequency-only seed (phase=0): matches what channel_manager does.
        let mut freq_only = CostasLoop::default();
        freq_only.seed(0.0, expected_freq_rad);
        let freq_only_acquisition =
            measure_acquisition(&mut freq_only, &signal, samples_per_symbol);

        println!(
            "Cold: {cold_acquisition} symbols, Freq-only seed: {freq_only_acquisition} symbols, Full seed: {seeded_acquisition} symbols"
        );
        assert!(
            seeded_acquisition < cold_acquisition,
            "seeded ({seeded_acquisition}) should acquire faster than cold ({cold_acquisition})"
        );
        assert!(
            freq_only_acquisition < cold_acquisition,
            "freq-only ({freq_only_acquisition}) should acquire faster than cold ({cold_acquisition})"
        );
    }

    /// Count the number of symbols until the mean phase error drops below
    /// a threshold, as a proxy for acquisition time.
    fn measure_acquisition(
        costas: &mut CostasLoop,
        signal: &[Complex<f32>],
        samples_per_symbol: usize,
    ) -> usize {
        let threshold = 0.15;
        let window = 10; // symbols to average over
        let mut errors: Vec<f32> = Vec::new();
        let mut symbol_count = 0;

        for (i, &sample) in signal.iter().enumerate() {
            let corrected = costas.process(sample);
            if i % samples_per_symbol == samples_per_symbol / 2 {
                errors.push(CostasLoop::phase_error(corrected).abs());
                symbol_count += 1;

                if errors.len() >= window {
                    let recent: f32 =
                        errors[errors.len() - window..].iter().sum::<f32>() / window as f32;
                    if recent < threshold {
                        return symbol_count;
                    }
                }
            }
        }
        symbol_count // didn't converge within signal length
    }

    #[test]
    fn with_default_params_matches_new() {
        let mut from_params = CostasLoop::with_params(&CostasParams::default(), 3.0);
        let mut from_gains = CostasLoop::new(
            crate::dsp::cqpsk_demod::COSTAS_ALPHA,
            crate::dsp::cqpsk_demod::COSTAS_BETA,
        );
        for n in 0..500 {
            let sample = Complex::from_polar(1.0, 0.3 + 0.01 * n as f32);
            assert_eq!(from_params.process(sample), from_gains.process(sample));
        }
    }

    #[test]
    fn error_clip_bounds_the_detector_at_a_multiple_of_the_nominal() {
        const NOMINAL: f32 = 3.0;
        let clipped = CostasParams {
            error_clip: 1.0,
            ..CostasParams::default()
        };
        let detector = |params: &CostasParams, level: f32, phase_error: f32| {
            let mut costas = CostasLoop::with_params(params, NOMINAL);
            costas.process(Complex::from_polar(
                level,
                std::f32::consts::FRAC_PI_4 + phase_error,
            ));
            costas.last_error()
        };
        let plain = CostasParams {
            error_clip: 0.0,
            ..CostasParams::default()
        };
        // A symbol at the nominal level 0.2 rad off is inside the clip.
        assert_eq!(
            detector(&clipped, NOMINAL, 0.2),
            detector(&plain, NOMINAL, 0.2)
        );
        // An overshoot of twice the level, as after a keyup, is clipped.
        assert!(detector(&plain, 2.0 * NOMINAL, 0.6) > NOMINAL);
        assert_eq!(detector(&clipped, 2.0 * NOMINAL, 0.6), NOMINAL);
        assert_eq!(detector(&clipped, 2.0 * NOMINAL, -0.6), -NOMINAL);
    }

    #[test]
    fn normalized_detector_is_level_free_and_gain_neutral_at_nominal() {
        /// Magnitude of the products at the nominal level.
        const NOMINAL: f32 = 3.0;
        let normalized = CostasParams {
            normalize_detector: true,
            ..CostasParams::default()
        };
        let sample = |level: f32| Complex::from_polar(level, std::f32::consts::FRAC_PI_4 + 0.2);
        let detector = |params: &CostasParams, level: f32| {
            let mut costas = CostasLoop::with_params(params, NOMINAL);
            costas.process(sample(level));
            costas.last_error()
        };
        let plain = CostasParams::default();
        assert!((detector(&plain, 10.0) / detector(&plain, 1.0) - 10.0).abs() < 1e-3);
        let (strong, weak) = (detector(&normalized, 10.0), detector(&normalized, 1.0));
        assert!(
            (strong - weak).abs() < 1e-5 && strong.abs() <= NOMINAL,
            "{strong} {weak}"
        );
        let (at_nominal, unnormalized) =
            (detector(&normalized, NOMINAL), detector(&plain, NOMINAL));
        assert!(
            (at_nominal - unnormalized).abs() < 1e-5,
            "{at_nominal} vs {unnormalized}"
        );
    }
}
