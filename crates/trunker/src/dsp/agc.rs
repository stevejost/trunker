//! Automatic gain control for CQPSK demodulation.
//!
//! Normalizes complex input samples to a target RMS amplitude using
//! an exponential moving average of the signal power. CQPSK has a
//! varying envelope (unlike constant-envelope C4FM), so the Costas
//! loop requires consistent amplitude to function correctly.

use num_complex::Complex;

/// Default smoothing factor for the RMS power estimate.
///
/// Controls how quickly the AGC tracks power changes. A value of 0.005
/// gives a time constant of 1/alpha = 200 samples, 8.3 ms at the 24 kHz
/// IF (40 symbols), a one-pole low-pass with its corner at
/// alpha x 24 kHz / 2 pi = 19 Hz. It smooths over many symbols to avoid
/// injecting gain noise into the Costas loop during fades.
/// Too fast (e.g., 0.45) pumps gain sample-by-sample and destabilizes
/// CQPSK carrier recovery.
///
/// Kept by the #163 sweep: with the cold start fixed and the timing error
/// normalised, 0.0005, 0.001, 0.002 and 0.005 are equal within the
/// noise on the SRRCS clips (voice impaired 2.8 to 3.0%), and a slower
/// AGC follows a keyup more slowly (to within 2× of the reference in 57
/// samples at 0.005, 288 at 0.001).
///
/// The control channel uses it; voice channels use [`VOICE_ALPHA`] (#201).
pub const DEFAULT_ALPHA: f32 = 0.005;

/// Smoothing factor of a voice channel's power estimate (#201); see
/// [`ReceiverParams::for_voice`](crate::params::ReceiverParams::for_voice).
///
/// A time constant of 1/alpha = 1000 samples, 42 ms at the 24 kHz IF
/// (200 symbols), a one-pole low-pass with its corner at 3.8 Hz.
///
/// Slow on purpose: the AGC holds its gain through the short
/// frequency-selective simulcast nulls (they decorrelate in about 20 ms)
/// instead of raising the noise in them. The phase decisions do not
/// depend on the gain, but the loops do: the Costas detector is not
/// normalised, so with a steady gain the symbols in a null, which are
/// weak, steer the carrier loop less. On 24 kHz IF clips around the 81
/// voice codewords that only trunker lost on RUSH, this with the slower
/// timing loop ([`gardner::VOICE_GAIN_MU`](super::gardner::VOICE_GAIN_MU))
/// left 44 of them impaired against 47 with the timing loop alone and 62
/// before; the grid of both was a flat plateau over 0.0005 to 0.002.
/// The #172 RUSH1M clips also ranked 0.001 and 0.002 above 0.005.
///
/// The cost is in steps of level. After a step up from noise (a keyup)
/// the output is too loud until the estimate catches up, within 2x of
/// the reference after ln(0.75)/ln(1 - alpha) = 288 samples (60 symbols,
/// 12 ms), against 57 at [`DEFAULT_ALPHA`]. A voice pipeline starts a
/// median 447 ms before the first header data unit's NID (#201), so it is
/// in the EMA by then; the Gardner error is normalised and the Costas
/// detector clipped
/// ([`CostasParams::error_clip`](crate::params::CostasParams::error_clip)),
/// so the overshoot cannot kick either loop far. After a step down the
/// output is too quiet for longer: from 20 dB above the signal to within
/// 2x of its amplitude takes ln(100/3)/alpha = 3500 samples (0.15 s),
/// against 700 at [`DEFAULT_ALPHA`].
///
/// The control channel keeps [`DEFAULT_ALPHA`]: with both slow loops on
/// it, the lab's live control channel decoded about 4.5% fewer TSBKs at a
/// higher phase error in 3 of 4 ABBA pairs, though no recording showed it.
pub const VOICE_ALPHA: f32 = 0.001;

/// Default target RMS amplitude after normalization (full scale 1.0).
pub const DEFAULT_REFERENCE: f32 = 0.85;

/// Minimum RMS power estimate to avoid division by zero.
const MIN_POWER: f32 = 1e-12;

/// Mean power that needs no starting guess: the running mean of every
/// sample so far until that would weight a new sample less than `alpha`,
/// then an exponential moving average of smoothing factor `alpha`. In
/// other words the weight of sample n (from 0) is max(alpha, 1/(n+1)).
///
/// A fixed seed is wrong by orders of magnitude on a real channel (about
/// -44 dBFS against a seed of 0 dB), and an EMA of alpha 0.005 needs
/// about 2000 samples (81 ms at the 24 kHz IF) to forget it (#116); the
/// running mean is right from the first sample and as smooth as the EMA
/// after 1/alpha samples.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WarmStartPower {
    /// Smoothing factor of the EMA, per sample (0..1].
    alpha: f32,
    /// Samples averaged so far; stops counting once the EMA takes over.
    samples: u32,
    /// Samples whose running-mean weight 1/n is above `alpha`.
    running_mean_samples: u32,
    /// The estimate, or the seed before the first sample.
    estimate: f32,
}

impl WarmStartPower {
    /// An estimate that reads `seed` until the first sample.
    pub(crate) fn new(alpha: f32, seed: f32) -> Self {
        Self {
            alpha,
            samples: 0,
            running_mean_samples: ((1.0 / alpha).ceil() as u32).saturating_sub(1),
            estimate: seed,
        }
    }

    /// Add one sample's `power`; return the new estimate.
    #[inline]
    pub(crate) fn update(&mut self, power: f32) -> f32 {
        let weight = if self.samples < self.running_mean_samples {
            self.samples += 1;
            1.0 / self.samples as f32
        } else {
            self.alpha
        };
        self.estimate += weight * (power - self.estimate);
        self.estimate
    }

    /// The current estimate.
    pub(crate) fn value(&self) -> f32 {
        self.estimate
    }
}

/// RMS-based automatic gain control for complex samples.
///
/// Tracks the input signal power (see [`WarmStartPower`]: the running
/// mean, then an exponential moving average) and scales samples so the
/// output RMS converges to the reference level.
#[derive(Debug)]
pub struct Agc {
    /// Target RMS amplitude.
    reference: f32,
    /// Mean of |sample|^2.
    power: WarmStartPower,
}

impl Agc {
    /// Create a new AGC with the given smoothing factor and reference level.
    ///
    /// * `alpha` - Smoothing factor for power tracking (0..1). Higher
    ///   values adapt faster.
    /// * `reference` - Target RMS amplitude for the output signal.
    ///
    /// The gain is unity until the first sample, which sets it.
    pub fn new(alpha: f32, reference: f32) -> Self {
        Self {
            reference,
            power: WarmStartPower::new(alpha, reference * reference),
        }
    }

    /// Restart the power estimate: the next sample sets the gain again,
    /// as after [`new`](Self::new).
    ///
    /// Call this when the signal path is being reset for re-acquisition
    /// so the AGC starts fresh instead of holding stale gain.
    pub fn reset(&mut self) {
        *self = Self::new(self.power.alpha, self.reference);
    }

    /// Current gain factor applied to input samples.
    ///
    /// Computed as `reference / sqrt(power_estimate)`. Higher values
    /// indicate weaker input signal being boosted.
    pub fn gain(&self) -> f32 {
        self.reference / self.power.value().max(MIN_POWER).sqrt()
    }

    /// Process one complex sample, returning the gain-normalized output.
    #[inline]
    pub fn process(&mut self, sample: Complex<f32>) -> Complex<f32> {
        self.power.update(sample.norm_sqr());
        sample * self.gain()
    }
}

impl Default for Agc {
    fn default() -> Self {
        Self::new(DEFAULT_ALPHA, DEFAULT_REFERENCE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Number of samples needed for AGC with slow alpha (0.005) to settle.
    /// Time constant is ~1/alpha = 200 samples. Convergence from the initial
    /// power estimate to a very different target needs ~10x time constants.
    const SETTLE_SAMPLES: usize = 2000;

    #[test]
    fn constant_amplitude_converges_to_reference() {
        let reference = 0.85;
        let mut agc = Agc::default();
        let input = Complex::new(2.0, 0.0);

        let mut output = Complex::new(0.0, 0.0);
        for _ in 0..SETTLE_SAMPLES {
            output = agc.process(input);
        }

        let output_rms = output.norm();
        assert!(
            (output_rms - reference).abs() < 0.05,
            "expected output RMS near {reference}, got {output_rms}"
        );
    }

    #[test]
    fn small_amplitude_is_boosted() {
        let reference = 0.85;
        let mut agc = Agc::default();
        let input = Complex::new(0.1, 0.0);

        let mut output = Complex::new(0.0, 0.0);
        for _ in 0..SETTLE_SAMPLES {
            output = agc.process(input);
        }

        let output_rms = output.norm();
        assert!(
            output_rms > input.norm(),
            "small input should be boosted: input={}, output={}",
            input.norm(),
            output_rms
        );
        assert!(
            (output_rms - reference).abs() < 0.05,
            "expected output RMS near {reference}, got {output_rms}"
        );
    }

    #[test]
    fn varying_amplitude_tracks() {
        let reference = 0.85;
        let mut agc = Agc::default();

        // Start with amplitude 1.0.
        for _ in 0..SETTLE_SAMPLES {
            agc.process(Complex::new(1.0, 0.0));
        }

        // Switch to amplitude 5.0 and let it adapt.
        let mut output = Complex::new(0.0, 0.0);
        for _ in 0..SETTLE_SAMPLES {
            output = agc.process(Complex::new(5.0, 0.0));
        }

        let output_rms = output.norm();
        assert!(
            (output_rms - reference).abs() < 0.1,
            "AGC should track amplitude change: got {output_rms}"
        );
    }

    #[test]
    fn zero_input_does_not_produce_nan_or_inf() {
        let mut agc = Agc::default();

        for _ in 0..100 {
            let output = agc.process(Complex::new(0.0, 0.0));
            assert!(
                output.re.is_finite(),
                "output.re is not finite: {}",
                output.re
            );
            assert!(
                output.im.is_finite(),
                "output.im is not finite: {}",
                output.im
            );
        }
    }

    #[test]
    fn complex_input_preserves_phase() {
        let mut agc = Agc::default();
        let phase = std::f32::consts::FRAC_PI_4;
        let input = Complex::from_polar(2.0, phase);

        let mut output = Complex::new(0.0, 0.0);
        for _ in 0..SETTLE_SAMPLES {
            output = agc.process(input);
        }

        let output_phase = output.arg();
        assert!(
            (output_phase - phase).abs() < 1e-5,
            "phase should be preserved: expected {phase}, got {output_phase}"
        );
    }

    #[test]
    fn default_uses_expected_constants() {
        let agc = Agc::default();
        assert!((agc.power.alpha - DEFAULT_ALPHA).abs() < 1e-6);
        assert!((agc.reference - DEFAULT_REFERENCE).abs() < 1e-6);
    }

    #[test]
    fn gain_accessor_matches_applied_gain() {
        let reference = 0.85;
        let mut agc = Agc::default();
        let input = Complex::new(2.0, 0.0);

        for _ in 0..SETTLE_SAMPLES {
            agc.process(input);
        }

        // After settling on constant input of amplitude 2.0,
        // power_estimate converges to 4.0, so gain ~ 0.85 / 2.0 = 0.425.
        let gain = agc.gain();
        let expected = reference / 2.0;
        assert!(
            (gain - expected).abs() < 0.05,
            "expected gain near {expected}, got {gain}"
        );
    }

    #[test]
    fn slow_alpha_reduces_gain_variance() {
        let reference = 0.85;
        let mut slow_agc = Agc::new(DEFAULT_ALPHA, reference);
        let mut fast_agc = Agc::new(0.45, reference);

        // Feed alternating amplitudes to simulate fading.
        let mut slow_gains = Vec::new();
        let mut fast_gains = Vec::new();
        for i in 0..SETTLE_SAMPLES {
            let amplitude = if i % 20 < 10 { 1.0 } else { 3.0 };
            let sample = Complex::new(amplitude, 0.0);
            slow_agc.process(sample);
            fast_agc.process(sample);
            slow_gains.push(slow_agc.gain());
            fast_gains.push(fast_agc.gain());
        }

        // Compute variance of gain over last 500 samples.
        let slow_tail = &slow_gains[500..];
        let fast_tail = &fast_gains[500..];
        let slow_var = variance(slow_tail);
        let fast_var = variance(fast_tail);

        assert!(
            slow_var < fast_var,
            "slow AGC should have less gain variance: slow={slow_var:.6}, fast={fast_var:.6}"
        );
    }

    /// Amplitude of a -44 dBFS channel, the level of a real SRRCS voice
    /// channel at the IF (#116).
    const WEAK_CHANNEL_AMPLITUDE: f32 = 0.0063;

    #[test]
    fn cold_start_gain_is_right_from_the_first_sample() {
        let mut agc = Agc::default();
        assert_eq!(agc.gain(), 1.0, "unity until the first sample");
        let output = agc.process(Complex::new(WEAK_CHANNEL_AMPLITUDE, 0.0));
        assert!(
            (output.norm() - DEFAULT_REFERENCE).abs() < 1e-4,
            "{}",
            output.norm()
        );
    }

    #[test]
    fn cold_start_is_the_running_mean_until_alpha_takes_over() {
        let mut power = WarmStartPower::new(0.25, 100.0);
        // Weights 1, 1/2, 1/3: the mean of 1, 2 and 6, whatever the seed.
        for sample in [1.0, 2.0, 6.0] {
            power.update(sample);
        }
        assert!((power.value() - 3.0).abs() < 1e-6, "{}", power.value());
        // From the fourth sample on 1/(n+1) = 0.25 is not above alpha:
        // the EMA.
        power.update(7.0);
        assert!((power.value() - 4.0).abs() < 1e-6, "{}", power.value());
        power.update(0.0);
        assert!((power.value() - 3.0).abs() < 1e-6, "{}", power.value());
    }

    #[test]
    fn reset_restarts_the_running_mean() {
        let mut agc = Agc::default();
        for _ in 0..SETTLE_SAMPLES {
            agc.process(Complex::new(1.0, 0.0));
        }
        agc.reset();
        assert_eq!(agc.gain(), 1.0);
        let output = agc.process(Complex::new(WEAK_CHANNEL_AMPLITUDE, 0.0));
        assert!((output.norm() - DEFAULT_REFERENCE).abs() < 1e-4);
    }

    #[test]
    fn a_keyup_after_noise_is_followed_at_alpha() {
        // 30 dB of step after the running mean has handed over to the
        // EMA: the gain falls at the EMA's rate, so the output overshoots
        // for a while (the cost of a smooth gain during fades).
        let mut agc = Agc::default();
        for _ in 0..SETTLE_SAMPLES {
            agc.process(Complex::new(WEAK_CHANNEL_AMPLITUDE / 31.6, 0.0));
        }
        let keyup = Complex::new(WEAK_CHANNEL_AMPLITUDE, 0.0);
        let first = agc.process(keyup).norm();
        assert!(first > 10.0 * DEFAULT_REFERENCE, "{first}");
        // Within 2x of the reference after ln(0.75)/ln(1 - alpha) ≈ 57
        // samples.
        let overshoot = (0..60).map(|_| agc.process(keyup).norm()).last();
        assert!(
            overshoot.is_some_and(|level| level < 2.0 * DEFAULT_REFERENCE),
            "{overshoot:?}"
        );
    }

    #[test]
    fn a_voice_agc_follows_a_keyup_more_slowly() {
        // The voice channel's alpha (#201): within 2x of the reference
        // after ln(0.75)/ln(1 - alpha) ≈ 288 samples (60 symbols, see
        // VOICE_ALPHA), and not before 250.
        let mut agc = Agc::new(VOICE_ALPHA, DEFAULT_REFERENCE);
        for _ in 0..5 * SETTLE_SAMPLES {
            agc.process(Complex::new(WEAK_CHANNEL_AMPLITUDE / 31.6, 0.0));
        }
        let keyup = Complex::new(WEAK_CHANNEL_AMPLITUDE, 0.0);
        let levels: Vec<f32> = (0..291).map(|_| agc.process(keyup).norm()).collect();
        assert!(levels[0] > 10.0 * DEFAULT_REFERENCE, "{}", levels[0]);
        assert!(levels[250] > 2.0 * DEFAULT_REFERENCE, "{}", levels[250]);
        assert!(levels[290] < 2.0 * DEFAULT_REFERENCE, "{}", levels[290]);
    }

    /// Compute variance of a slice of f32 values.
    fn variance(values: &[f32]) -> f32 {
        let n = values.len() as f32;
        let mean = values.iter().sum::<f32>() / n;
        values.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / n
    }
}
