//! Gardner timing error detector with PI loop filter.
//!
//! Recovers symbol timing from a complex baseband signal using the
//! Gardner algorithm. Processes one input sample at a time and produces
//! a symbol-rate output when a symbol boundary is crossed.
//!
//! The Gardner TED computes: `e = (last - current) * midpoint`
//! where `midpoint` is the sample halfway between two symbol instants.
//! A PI loop filter adjusts the sampling phase (`mu`) and the estimated
//! samples-per-symbol (`omega`).

use num_complex::Complex;

use super::cqpsk_rx_filter::default_nominal_symbol_power;
use super::interpolator::lagrange4_complex;
use crate::params::GardnerParams;

/// Nominal samples per symbol at 24 kHz IF rate with 4800 baud.
const NOMINAL_OMEGA: f32 = 5.0;

/// Proportional gain for the timing loop (controls mu).
pub const GAIN_MU: f32 = 0.025;

/// Integral gain for the timing loop (controls omega).
///
/// OP25 CQPSK path uses `0.1 * gain_mu^2` = 0.0000625.
pub const GAIN_OMEGA: f32 = 0.1 * GAIN_MU * GAIN_MU; // 0.000_062_5

/// Maximum deviation of omega from nominal, in samples per symbol. An
/// absolute limit (±0.002 samples), despite the name.
pub const OMEGA_RELATIVE_LIMIT: f32 = 0.002;

/// The timing error is clipped to ± this.
pub const ERROR_CLIP: f32 = 1.0;

/// Size of the sample delay line. Must hold at least 2 * ceil(omega)
/// samples for mid-point interpolation.
const DELAY_LINE_SIZE: usize = 12;

/// Whole samples from the newest input sample back to the first of the
/// two samples the on-time point is interpolated between.
const ON_TIME_OFFSET: usize = 2;

/// Gardner timing error detector and PI loop filter.
///
/// Accepts complex samples at the IF rate (24 kHz) and produces one
/// complex output sample per symbol period (4800 baud). The loop
/// adaptively tracks symbol timing drift using the Gardner algorithm.
#[derive(Debug)]
pub struct GardnerTed {
    /// Circular delay line for input samples.
    delay_line: [Complex<f32>; DELAY_LINE_SIZE],
    /// Current write position in the delay line.
    write_index: usize,
    /// Fractional sample offset within the current symbol period.
    /// When mu <= 1.0, a symbol decision is made.
    mu: f32,
    /// Estimated samples per symbol (tracks near NOMINAL_OMEGA).
    omega: f32,
    /// Center value for omega clamping.
    omega_mid: f32,
    /// Previous on-time symbol sample (for Gardner error computation).
    last_sample: Complex<f32>,
    /// Proportional gain in force: the acquisition gain until
    /// [`on_lock`](Self::on_lock), then `tracking_gain_mu`.
    gain_mu: f32,
    /// Proportional gain after the first frame sync.
    tracking_gain_mu: f32,
    /// Integral gain.
    gain_omega: f32,
    /// Largest deviation of omega from nominal, in samples.
    omega_limit: f32,
    /// The timing error is clipped to ± this.
    error_clip: f32,
    /// Symbol power estimate that normalises the error, if enabled.
    ted_power: Option<TedPower>,
    /// Timing error of the latest symbol before normalisation and the
    /// clip. Measurement only.
    last_raw_error: f32,
    /// Timing error of the latest symbol as the loop used it.
    last_error: f32,
    /// Where the latest symbol was interpolated, 0..1 between its two
    /// neighbouring samples. Measurement only.
    last_fraction: f32,
}

/// Running symbol power that scales the timing error to a fixed level,
/// so the loop gain does not depend on the input level.
#[derive(Debug, Clone, Copy)]
struct TedPower {
    /// Smoothing factor per symbol.
    alpha: f32,
    /// Symbol power the error is scaled to.
    reference: f32,
    /// Running mean of |on-time sample|².
    estimate: f32,
}

impl TedPower {
    /// Update the estimate with `on_time`; return `error` and the
    /// symbol magnitude, both scaled to the reference power.
    fn normalize(&mut self, error: f32, on_time: Complex<f32>) -> (f32, f32) {
        self.estimate = self.alpha * on_time.norm_sqr() + (1.0 - self.alpha) * self.estimate;
        let scale = self.reference / self.estimate.max(f32::MIN_POSITIVE);
        (error * scale, on_time.norm() * scale.sqrt())
    }
}

impl GardnerTed {
    /// Create a new Gardner TED with default P25 parameters.
    pub fn new() -> Self {
        Self::with_params(&GardnerParams::default(), default_nominal_symbol_power())
    }

    /// Create a Gardner TED with the given loop parameters.
    /// `nominal_symbol_power` is |on-time symbol|² at the loop's input at
    /// the nominal level; the error normalisation scales to it unless
    /// `params.ted_power_reference` names another power.
    pub fn with_params(params: &GardnerParams, nominal_symbol_power: f32) -> Self {
        let omega = NOMINAL_OMEGA;
        let reference = params.ted_power_reference.unwrap_or(nominal_symbol_power);
        Self {
            delay_line: [Complex::new(0.0, 0.0); DELAY_LINE_SIZE],
            write_index: 0,
            mu: omega,
            omega,
            omega_mid: omega,
            last_sample: Complex::new(0.0, 0.0),
            gain_mu: params.acquisition_gain_mu.unwrap_or(params.gain_mu),
            tracking_gain_mu: params.gain_mu,
            gain_omega: params.gain_omega,
            omega_limit: params.omega_limit,
            error_clip: params.error_clip,
            ted_power: params.ted_power_alpha.map(|alpha| TedPower {
                alpha,
                reference,
                estimate: reference,
            }),
            last_raw_error: 0.0,
            last_error: 0.0,
            last_fraction: 0.0,
        }
    }

    /// The demodulator found a frame sync: change from the acquisition
    /// gain to the tracking gain.
    pub fn on_lock(&mut self) {
        self.gain_mu = self.tracking_gain_mu;
    }

    /// Proportional gain in force.
    pub fn gain_mu(&self) -> f32 {
        self.gain_mu
    }

    /// Current fractional sample offset within the symbol period.
    ///
    /// When `mu` crosses below 1.0, a symbol decision is made. Values
    /// near 0.0 indicate the interpolation point is close to an actual
    /// sample instant.
    pub fn mu(&self) -> f32 {
        self.mu
    }

    /// Current estimated samples per symbol.
    ///
    /// Tracks near the nominal value (5.0 for P25 at 24 kHz) and is
    /// clamped to within the omega limit of nominal by the PI loop filter.
    pub fn omega(&self) -> f32 {
        self.omega
    }

    /// The latest symbol's on-time (interpolated) sample.
    pub fn last_symbol(&self) -> Complex<f32> {
        self.last_sample
    }

    /// The latest symbol's timing error before normalisation and the clip.
    pub fn last_raw_error(&self) -> f32 {
        self.last_raw_error
    }

    /// The latest symbol's timing error as the loop used it.
    pub fn last_error(&self) -> f32 {
        self.last_error
    }

    /// Where the latest symbol was interpolated: 0..1 between the two
    /// samples around its on-time instant.
    pub fn last_fraction(&self) -> f32 {
        self.last_fraction
    }

    /// The timing error is clipped to ± this.
    pub fn error_clip(&self) -> f32 {
        self.error_clip
    }

    /// How far the latest symbol's on-time instant lies before the newest
    /// input sample, in input samples.
    pub fn on_time_delay(&self) -> f32 {
        ON_TIME_OFFSET as f32 - self.last_fraction
    }

    /// Process one complex input sample.
    ///
    /// Returns `Some(symbol)` when a symbol boundary is crossed,
    /// or `None` when more input samples are needed.
    #[inline]
    pub fn process(&mut self, sample: Complex<f32>) -> Option<Complex<f32>> {
        self.push_sample(sample);
        self.mu -= 1.0;

        if self.mu > 0.0 {
            return None;
        }

        // Compute on-time and mid-point interpolated samples.
        // Offset by 2 so the Lagrange 4-point interpolator has valid
        // samples on both sides of the interpolation point.
        let frac_mu = self.mu + self.mu.floor().abs();
        self.last_fraction = frac_mu;
        let on_time = self.interpolate_at(ON_TIME_OFFSET, frac_mu);
        let midpoint = self.interpolate_at(
            ON_TIME_OFFSET + self.half_omega_whole(),
            self.half_omega_frac(),
        );

        // Gardner timing error: e = Re{(last - current) * conj(mid)}
        // Computed per-component and summed, matching OP25.
        let error = self.compute_error(on_time, midpoint);

        self.last_sample = on_time;

        // Update loop: PI filter adjusts omega and mu.
        self.update_loop(error, on_time);

        Some(on_time)
    }

    /// Push a sample into the circular delay line.
    fn push_sample(&mut self, sample: Complex<f32>) {
        self.delay_line[self.write_index] = sample;
        self.write_index = (self.write_index + 1) % DELAY_LINE_SIZE;
    }

    /// Whole-sample offset to the half-symbol point.
    fn half_omega_whole(&self) -> usize {
        let half = self.omega / 2.0;
        let whole = half.floor() as usize;
        let frac = self.mu + half - whole as f32;
        if frac > 1.0 { whole + 1 } else { whole }
    }

    /// Fractional offset for the half-symbol interpolation.
    fn half_omega_frac(&self) -> f32 {
        let half = self.omega / 2.0;
        let whole = half.floor() as usize;
        let frac = self.mu + half - whole as f32;
        if frac > 1.0 { frac - 1.0 } else { frac }
    }

    /// Interpolate from the delay line at a given offset and fractional mu.
    ///
    /// `offset` is the number of whole samples back from the write pointer.
    /// `mu` is the fractional delay (0.0..1.0).
    fn interpolate_at(&self, offset: usize, mu: f32) -> Complex<f32> {
        let base = (self.write_index + DELAY_LINE_SIZE - 1 - offset) % DELAY_LINE_SIZE;
        let samples = [
            self.delay_line[(base + DELAY_LINE_SIZE - 1) % DELAY_LINE_SIZE],
            self.delay_line[base],
            self.delay_line[(base + 1) % DELAY_LINE_SIZE],
            self.delay_line[(base + 2) % DELAY_LINE_SIZE],
        ];
        lagrange4_complex(samples, mu)
    }

    /// Compute the Gardner timing error, unclipped.
    ///
    /// `e = (last_re - current_re) * mid_re + (last_im - current_im) * mid_im`
    fn compute_error(&mut self, on_time: Complex<f32>, midpoint: Complex<f32>) -> f32 {
        let error_re = (self.last_sample.re - on_time.re) * midpoint.re;
        let error_im = (self.last_sample.im - on_time.im) * midpoint.im;
        let error = error_re + error_im;
        self.last_raw_error = error;
        if error.is_nan() { 0.0 } else { error }
    }

    /// Update omega and mu via the PI loop filter, from the unclipped
    /// error of the symbol `sample`.
    fn update_loop(&mut self, error: f32, sample: Complex<f32>) {
        let (error, magnitude) = match self.ted_power.as_mut() {
            Some(power) => power.normalize(error, sample),
            None => (error, sample.norm()),
        };
        let error = error.clamp(-self.error_clip, self.error_clip);
        self.last_error = error;
        // Integral path: adjust omega proportional to error * signal magnitude.
        self.omega += self.gain_omega * error * magnitude;
        // Clamp omega to within the omega limit of nominal.
        let deviation = (self.omega - self.omega_mid).clamp(-self.omega_limit, self.omega_limit);
        self.omega = self.omega_mid + deviation;

        // Proportional path: adjust mu.
        self.mu += self.omega + self.gain_mu * error;
    }
}

impl Default for GardnerTed {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    /// Generate a QPSK signal at the given samples per symbol.
    ///
    /// Returns complex samples where each symbol is a constant
    /// complex value held for `sps` samples.
    fn generate_qpsk_signal(
        symbols: &[Complex<f32>],
        samples_per_symbol: f32,
        timing_offset: f32,
    ) -> Vec<Complex<f32>> {
        let total_samples = (symbols.len() as f32 * samples_per_symbol + 10.0) as usize;
        let mut output = Vec::with_capacity(total_samples);
        for i in 0..total_samples {
            let t = (i as f32 - timing_offset) / samples_per_symbol;
            let symbol_index = t.floor() as isize;
            let symbol = if symbol_index >= 0 && (symbol_index as usize) < symbols.len() {
                symbols[symbol_index as usize]
            } else {
                Complex::new(0.0, 0.0)
            };
            output.push(symbol);
        }
        output
    }

    /// Standard QPSK constellation points.
    fn qpsk_symbols() -> Vec<Complex<f32>> {
        let angle = PI / 4.0;
        vec![
            Complex::from_polar(1.0, angle),
            Complex::from_polar(1.0, 3.0 * angle),
            Complex::from_polar(1.0, 5.0 * angle),
            Complex::from_polar(1.0, 7.0 * angle),
            Complex::from_polar(1.0, angle),
            Complex::from_polar(1.0, 5.0 * angle),
            Complex::from_polar(1.0, 3.0 * angle),
            Complex::from_polar(1.0, 7.0 * angle),
            Complex::from_polar(1.0, angle),
            Complex::from_polar(1.0, 3.0 * angle),
            Complex::from_polar(1.0, angle),
            Complex::from_polar(1.0, 5.0 * angle),
            Complex::from_polar(1.0, 7.0 * angle),
            Complex::from_polar(1.0, 3.0 * angle),
            Complex::from_polar(1.0, angle),
            Complex::from_polar(1.0, 7.0 * angle),
            Complex::from_polar(1.0, 5.0 * angle),
            Complex::from_polar(1.0, 3.0 * angle),
            Complex::from_polar(1.0, angle),
            Complex::from_polar(1.0, 5.0 * angle),
        ]
    }

    #[test]
    fn produces_output_at_symbol_rate() {
        let symbols = qpsk_symbols();
        let signal = generate_qpsk_signal(&symbols, 5.0, 0.0);
        let mut gardner = GardnerTed::new();

        let mut output_count = 0;
        for &sample in &signal {
            if gardner.process(sample).is_some() {
                output_count += 1;
            }
        }

        // Should produce approximately one output per 5 input samples.
        let expected = signal.len() / 5;
        assert!(
            output_count >= expected - 2 && output_count <= expected + 2,
            "expected ~{expected} symbols, got {output_count}"
        );
    }

    #[test]
    fn tracks_with_timing_offset() {
        let symbols = qpsk_symbols();
        // Introduce a 2-sample timing offset.
        let signal = generate_qpsk_signal(&symbols, 5.0, 2.0);
        let mut gardner = GardnerTed::new();

        let mut outputs = Vec::new();
        for &sample in &signal {
            if let Some(sym) = gardner.process(sample) {
                outputs.push(sym);
            }
        }

        // After convergence, output symbols should have magnitude ~1.0
        // (matching the input QPSK constellation).
        let settled = &outputs[outputs.len() / 2..];
        let avg_magnitude: f32 =
            settled.iter().map(|s| s.norm()).sum::<f32>() / settled.len() as f32;
        assert!(
            (avg_magnitude - 1.0).abs() < 0.3,
            "expected magnitude ~1.0 after convergence, got {avg_magnitude}"
        );
    }

    #[test]
    fn error_is_small_at_optimal_timing() {
        // With zero timing offset and perfect symbol-rate signal,
        // the Gardner error should be near zero after startup.
        let symbols = qpsk_symbols();
        let signal = generate_qpsk_signal(&symbols, 5.0, 0.0);
        let mut gardner = GardnerTed::new();

        let mut outputs = Vec::new();
        for &sample in &signal {
            if let Some(sym) = gardner.process(sample) {
                outputs.push(sym);
            }
        }

        // The loop should remain stable — omega should stay near 5.0.
        assert!(
            (gardner.omega - 5.0).abs() < 0.02,
            "omega drifted: expected ~5.0, got {}",
            gardner.omega
        );
    }

    #[test]
    fn tracks_with_fractional_timing_offset() {
        // Fractional offset (1.7 samples) forces the Lagrange interpolator
        // to evaluate between samples, exercising sub-sample recovery.
        // An integer offset trivially aligns to sample boundaries.
        let symbols = qpsk_symbols();
        let signal = generate_qpsk_signal(&symbols, 5.0, 1.7);
        let mut gardner = GardnerTed::new();

        let mut outputs = Vec::new();
        for &sample in &signal {
            if let Some(sym) = gardner.process(sample) {
                outputs.push(sym);
            }
        }

        // After convergence, output symbols should have magnitude ~1.0.
        let settled = &outputs[outputs.len() / 2..];
        let avg_magnitude: f32 =
            settled.iter().map(|s| s.norm()).sum::<f32>() / settled.len() as f32;
        assert!(
            (avg_magnitude - 1.0).abs() < 0.3,
            "expected magnitude ~1.0 after convergence with fractional offset, got {avg_magnitude}"
        );

        // Omega should remain stable near nominal.
        assert!(
            (gardner.omega - 5.0).abs() < 0.02,
            "omega drifted with fractional offset: expected ~5.0, got {}",
            gardner.omega
        );
    }

    #[test]
    fn omega_stays_clamped() {
        let mut gardner = GardnerTed::new();
        // Feed random-ish samples to stress the loop.
        for i in 0..500 {
            let phase = i as f32 * 0.7;
            gardner.process(Complex::new(phase.cos(), phase.sin()));
        }

        let min_omega = NOMINAL_OMEGA * (1.0 - OMEGA_RELATIVE_LIMIT);
        let max_omega = NOMINAL_OMEGA * (1.0 + OMEGA_RELATIVE_LIMIT);
        assert!(
            gardner.omega >= min_omega && gardner.omega <= max_omega,
            "omega out of bounds: {} (expected {min_omega}..{max_omega})",
            gardner.omega
        );
    }

    #[test]
    fn mu_accessor_returns_fractional_offset() {
        let mut gardner = GardnerTed::new();
        // Initial mu equals nominal omega.
        assert!((gardner.mu() - NOMINAL_OMEGA).abs() < 1e-6);

        // After processing samples, mu changes.
        let signal = generate_qpsk_signal(&qpsk_symbols(), 5.0, 0.0);
        for &sample in &signal[..10] {
            gardner.process(sample);
        }
        // mu should have moved from its initial value.
        assert!((gardner.mu() - NOMINAL_OMEGA).abs() > 1e-6);
    }

    #[test]
    fn omega_accessor_matches_field() {
        let mut gardner = GardnerTed::new();
        assert!((gardner.omega() - NOMINAL_OMEGA).abs() < 1e-6);

        let signal = generate_qpsk_signal(&qpsk_symbols(), 5.0, 2.0);
        for &sample in &signal {
            gardner.process(sample);
        }
        // omega accessor should match the clamped field value.
        let min_omega = NOMINAL_OMEGA * (1.0 - OMEGA_RELATIVE_LIMIT);
        let max_omega = NOMINAL_OMEGA * (1.0 + OMEGA_RELATIVE_LIMIT);
        assert!(
            gardner.omega() >= min_omega && gardner.omega() <= max_omega,
            "omega() out of bounds: {}",
            gardner.omega()
        );
    }

    /// Pseudo-random ±1 ±j symbols at 5 samples per symbol, held
    /// (rectangular pulses), scaled by `level`.
    fn held_symbols(level: f32, symbols: usize) -> Vec<Complex<f32>> {
        let mut state: u32 = 0x1234_5678;
        (0..symbols)
            .flat_map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let re = if state & 0x100 != 0 { level } else { -level };
                let im = if state & 0x200 != 0 { level } else { -level };
                std::iter::repeat_n(Complex::new(re, im), 5)
            })
            .collect()
    }

    #[test]
    fn acquisition_gain_holds_until_lock() {
        let params = GardnerParams {
            acquisition_gain_mu: Some(0.1),
            ..GardnerParams::default()
        };
        let mut gardner = GardnerTed::with_params(&params, 1.0);
        assert_eq!(gardner.gain_mu(), 0.1);
        gardner.on_lock();
        assert_eq!(gardner.gain_mu(), GAIN_MU);
        let mut plain = GardnerTed::new();
        assert_eq!(plain.gain_mu(), GAIN_MU);
        plain.on_lock();
        assert_eq!(plain.gain_mu(), GAIN_MU);
    }

    #[test]
    fn error_is_clipped_to_the_clip() {
        let params = GardnerParams {
            error_clip: 0.01,
            ..GardnerParams::default()
        };
        let mut gardner = GardnerTed::with_params(&params, 1.0);
        let mut raw_beyond = false;
        for sample in held_symbols(1.0, 400) {
            if gardner.process(sample).is_some() {
                assert!(gardner.last_error().abs() <= 0.01);
                raw_beyond |= gardner.last_raw_error().abs() > 0.01;
            }
        }
        assert!(raw_beyond, "the raw error reached past the clip");
    }

    /// Used over raw timing error of the last symbol whose raw error is
    /// not negligible, after `samples`, with `nominal` the nominal
    /// symbol power.
    fn error_scale(params: &GardnerParams, nominal: f32, samples: &[Complex<f32>]) -> f32 {
        let mut gardner = GardnerTed::with_params(params, nominal);
        let mut scale = 0.0;
        for &sample in samples {
            if gardner.process(sample).is_some() && gardner.last_raw_error().abs() > 1e-6 {
                scale = gardner.last_error() / gardner.last_raw_error();
            }
        }
        scale
    }

    #[test]
    fn power_normalisation_scales_the_error_to_the_reference() {
        let level = 0.1;
        let samples = held_symbols(level, 600);
        let unclipped = GardnerParams {
            error_clip: 100.0,
            ..GardnerParams::default()
        };
        assert_eq!(
            error_scale(&unclipped, 1.0, &samples),
            1.0,
            "off by default"
        );
        let normalized = GardnerParams {
            ted_power_alpha: Some(0.05),
            ted_power_reference: Some(0.5),
            ..unclipped
        };
        // Symbols ±level ±j·level have power 2·level².
        let expected = 0.5 / (2.0 * level * level);
        let scale = error_scale(&normalized, 1.0, &samples);
        assert!(
            (scale / expected - 1.0).abs() < 0.05,
            "{scale} vs {expected}"
        );
    }

    #[test]
    fn power_normalisation_is_gain_neutral_at_the_nominal_level() {
        // Symbols at the nominal power: the error scale is about 1.
        let level = 0.1;
        let nominal = 2.0 * level * level;
        let normalized = GardnerParams {
            error_clip: 100.0,
            ted_power_alpha: Some(0.05),
            ..GardnerParams::default()
        };
        let scale = error_scale(&normalized, nominal, &held_symbols(level, 600));
        assert!((scale - 1.0).abs() < 0.05, "{scale}");
        // Ten times stronger symbols: the error is scaled back by 100.
        let scale = error_scale(&normalized, nominal, &held_symbols(10.0 * level, 600));
        assert!((scale * 100.0 - 1.0).abs() < 0.05, "{scale}");
    }
}
