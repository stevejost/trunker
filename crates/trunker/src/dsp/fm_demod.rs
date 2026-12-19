//! C4FM front end: the frequency detector and integrate-and-dump filter
//! of TIA-102.BAAA-B §8.6, as one block.
//!
//! §8.6 specifies the receiver as a frequency detector followed by an
//! integrate-and-dump filter, |D(f)| = sin(πf/4800) / (πf/4800) with flat
//! group delay, and then clock recovery. The transmitter (§8.4) shapes
//! the frequency with the §8.3 raised cosine and the shaping filter
//! |P(f)| = (πf/4800) / sin(πf/4800), so D(f) cancels P(f) and the
//! cascade is the Nyquist raised cosine: no inter-symbol interference at
//! the symbol instants.
//!
//! Integrating the instantaneous frequency over one symbol period is the
//! carrier's phase change across it, so the detector and the filter
//! together are `arg(z[n] · conj(z[n - 5]))` at 5 samples per symbol. This
//! equals the sum of five per-sample discriminator outputs modulo 2π, but
//! it never slips a turn inside the symbol: a per-sample discriminator
//! clicks where the envelope nearly reaches zero, as it does on the ±135°
//! transitions of CQPSK (LSM) simulcast, and a click becomes a whole turn
//! of error in the sum.

use std::f32::consts::FRAC_PI_4;

use num_complex::Complex;

use crate::p25::consts::DEVIATION_INNER_HZ;

/// C4FM deviation of one level, in hertz: the ±1 symbols' 600 Hz
/// (BAAA-B §8.2 Table 20), 45° over one symbol.
pub const HERTZ_PER_LEVEL: f32 = DEVIATION_INNER_HZ;

/// IF samples per symbol: the 24 kHz IF at 4800 symbols/s.
pub const SAMPLES_PER_SYMBOL: usize = 5;

/// Levels per radian of phase change over a symbol: ±45° is ±1 and
/// ±135° is ±3 (BAAA-B §8.2 Table 20; C4FM's 600 Hz per level for one
/// 4800 Bd symbol is 45°).
const LEVELS_PER_RADIAN: f32 = 1.0 / FRAC_PI_4;

/// Frequency detector plus integrate-and-dump filter (BAAA-B §8.6).
///
/// Each output is the carrier's phase change over the last symbol period,
/// in levels (±1 and ±3 ideal at the nominal deviation, ±4 at ±π).
#[derive(Debug)]
pub struct FmDemodulator {
    /// The last [`SAMPLES_PER_SYMBOL`] IF samples, oldest at `oldest`.
    history: [Complex<f32>; SAMPLES_PER_SYMBOL],
    /// Index of the oldest sample in `history`.
    oldest: usize,
}

impl FmDemodulator {
    /// A detector with an all-zero history.
    pub fn new() -> Self {
        Self {
            history: [Complex::new(0.0, 0.0); SAMPLES_PER_SYMBOL],
            oldest: 0,
        }
    }

    /// Take one IF sample and return the phase change over the symbol
    /// period that ends at it, in levels.
    pub fn process(&mut self, sample: Complex<f32>) -> f32 {
        let symbol_ago = std::mem::replace(&mut self.history[self.oldest], sample);
        self.oldest = (self.oldest + 1) % SAMPLES_PER_SYMBOL;
        let product = sample * symbol_ago.conj();
        product.im.atan2(product.re) * LEVELS_PER_RADIAN
    }
}

impl Default for FmDemodulator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    /// IF sample rate of the tests, hertz.
    const IF_RATE: f32 = 24_000.0;

    /// Unit-amplitude complex exponential at `frequency_hz`.
    fn complex_tone(frequency_hz: f32, num_samples: usize) -> Vec<Complex<f32>> {
        (0..num_samples)
            .map(|n| Complex::from_polar(1.0, 2.0 * PI * frequency_hz * n as f32 / IF_RATE))
            .collect()
    }

    /// The detector's output on `samples` after its history has filled.
    fn settled_outputs(samples: &[Complex<f32>]) -> Vec<f32> {
        let mut demod = FmDemodulator::new();
        let outputs: Vec<f32> = samples.iter().map(|&s| demod.process(s)).collect();
        outputs[SAMPLES_PER_SYMBOL..].to_vec()
    }

    #[test]
    fn a_steady_carrier_is_level_zero() {
        let outputs = settled_outputs(&[Complex::new(0.3, -0.4); 50]);
        assert!(outputs.iter().all(|level| level.abs() < 1e-6));
    }

    #[test]
    fn the_four_deviations_are_the_four_levels() {
        for (deviation_hz, level) in [(1800.0, 3.0), (600.0, 1.0), (-600.0, -1.0), (-1800.0, -3.0)]
        {
            for output in settled_outputs(&complex_tone(deviation_hz, 100)) {
                assert!(
                    (output - level).abs() < 1e-3,
                    "{deviation_hz} Hz: expected {level}, got {output}"
                );
            }
        }
    }

    #[test]
    fn the_output_is_independent_of_amplitude() {
        let loud = settled_outputs(&complex_tone(600.0, 40));
        let quiet: Vec<Complex<f32>> = complex_tone(600.0, 40)
            .into_iter()
            .map(|sample| sample * 1e-3)
            .collect();
        for (a, b) in loud.iter().zip(settled_outputs(&quiet)) {
            assert!((a - b).abs() < 1e-3);
        }
    }

    /// A step in frequency appears in full after one symbol period: the
    /// output is the mean frequency over the last five samples.
    #[test]
    fn a_frequency_step_is_integrated_over_one_symbol() {
        let mut phase = 0.0f32;
        let samples: Vec<Complex<f32>> = (0..40)
            .map(|n| {
                let hz = if n < 20 { 600.0 } else { -1800.0 };
                phase += 2.0 * PI * hz / IF_RATE;
                Complex::from_polar(1.0, phase)
            })
            .collect();
        let mut demod = FmDemodulator::new();
        let outputs: Vec<f32> = samples.iter().map(|&s| demod.process(s)).collect();
        // Output n integrates the frequency of samples n-4..=n.
        for (steps_in, n) in (20..=24).enumerate() {
            let new = (steps_in + 1) as f32;
            let expected = (-3.0 * new + 1.0 * (5.0 - new)) / 5.0;
            assert!(
                (outputs[n] - expected).abs() < 1e-3,
                "sample {n}: expected {expected}, got {}",
                outputs[n]
            );
        }
    }

    /// Near zero amplitude a per-sample discriminator can slip a whole
    /// turn; the phase change over the symbol depends only on its ends.
    #[test]
    fn a_dip_inside_the_symbol_does_not_slip_a_turn() {
        // +135° over the symbol, through a deep dip in the middle whose
        // noise turns the per-sample phase the wrong way.
        let symbol = [
            Complex::from_polar(1.0, 0.0),
            Complex::from_polar(0.5, 1.0),
            Complex::from_polar(1e-3, -2.5),
            Complex::from_polar(1e-3, 2.0),
            Complex::from_polar(0.5, 2.0),
            Complex::from_polar(1.0, 3.0 * FRAC_PI_4),
        ];
        let mut demod = FmDemodulator::new();
        let mut last = 0.0;
        for sample in symbol {
            last = demod.process(sample);
        }
        assert!((last - 3.0).abs() < 1e-3, "got {last}");
    }
}
