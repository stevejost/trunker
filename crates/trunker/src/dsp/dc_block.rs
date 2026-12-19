//! DC offset removal filters.
//!
//! [`DcBlocker`] removes slowly-drifting DC offset from FM demodulator
//! output using a single-pole IIR high-pass filter. This is critical when
//! the SDR center frequency is not perfectly aligned with the P25
//! carrier, which manifests as a DC offset in the discriminator output.
//!
//! [`IqDcBlocker`] removes the receiver's own DC from the raw wideband IQ,
//! before the channelizer (#169).

use num_complex::Complex;

/// Default pole: -3 dB at about 3.8 Hz at the 24 kHz IF.
pub const DEFAULT_ALPHA: f32 = 0.999;

/// Single-pole IIR DC blocking filter.
///
/// Implements `y[n] = x[n] - x[n-1] + alpha * y[n-1]` where alpha
/// controls the cutoff frequency. Alpha close to 1.0 gives a very
/// low cutoff (removes only DC), while smaller values remove more
/// low-frequency content.
///
/// At 24 kHz sample rate with alpha = 0.999, the -3dB cutoff is
/// approximately 3.8 Hz, well below the 4800 baud symbol rate.
#[derive(Debug)]
pub struct DcBlocker {
    alpha: f32,
    prev_input: f32,
    prev_output: f32,
}

impl DcBlocker {
    /// Create a new DC blocking filter.
    ///
    /// `alpha` controls the cutoff frequency: higher values (closer to 1.0)
    /// mean lower cutoff. Typical values: 0.999 for slow drift removal,
    /// 0.995 for faster tracking.
    pub fn new(alpha: f32) -> Self {
        Self {
            alpha,
            prev_input: 0.0,
            prev_output: 0.0,
        }
    }

    /// Process one sample through the DC blocking filter.
    #[inline]
    pub fn process(&mut self, input: f32) -> f32 {
        let output = input - self.prev_input + self.alpha * self.prev_output;
        self.prev_input = input;
        self.prev_output = output;
        output
    }
}

impl Default for DcBlocker {
    fn default() -> Self {
        Self::new(DEFAULT_ALPHA)
    }
}

/// Corner (−3 dB) of the wideband IQ DC blocker, hertz (#169): 0.5 Hz.
///
/// The blocker's step response decays as exp(−2π·f_c·t): 27 dB a second
/// at 0.5 Hz. A step in the receiver's DC (a gain change, a dongle
/// warming up) 10 dB under the carrier, twice the U8 midpoint error #169
/// measured on the CC capture (−21 dBc), is under −60 dBc 1.8 s later.
///
/// A lower corner takes less of a channel that sits on 0 Hz (`p25 cc`
/// tuned to the channel, live or on a capture centred on it). The notch's
/// noise bandwidth is π·f_c; a 4800-baud signal has about 1/4800 of its
/// power per hertz near its centre, so the notch takes π·f_c / 4800 of
/// it: −35 dB at 0.5 Hz. Measured on the CC capture (centred on the CC,
/// its DC set by hand with the dongle's 127.4 midpoint), CQPSK keeps all
/// 1226 TSBKs at every corner tried (0.3 to 2 Hz) while its EVM rises
/// 8.90 → 9.10% at 0.5 Hz (9.31% at 1 Hz); C4FM, whose discriminator
/// is sensitive to small additions where the envelope is low, falls
/// 932 → 921 TSBKs at 0.5 Hz (926 at 0.4, 918 at 0.6, 902 at 1 Hz, 881
/// at 2 Hz). 0.5 Hz is the low end of #169's 0.5 to 1 Hz.
pub const IQ_DC_BLOCK_CORNER_HZ: f64 = 0.5;

/// One-pole DC blocker for the raw wideband IQ (#169).
///
/// The receiver's own DC (LO leakage, ADC offset, or the U8 midpoint of
/// a dongle whose zero is not the byte midpoint) lands on 0 Hz, which is
/// a channel's centre whenever the capture is tuned to one. This removes
/// it before the channelizer, for every source: y[n] = x[n] − m[n−1],
/// with the running DC estimate m[n] = a·m[n−1] + (1 − a)·x[n]. That is
/// H(z) = (1 − z⁻¹) / (1 − a·z⁻¹): a zero on DC and a pole at
/// a = exp(−2π·f_c / Fs), so a step decays as exp(−2π·f_c·t).
///
/// Written so, the only dependence from one sample to the next is one
/// multiply-add per component (the estimate's), about 1 ns a sample.
/// The estimate is kept in f64: at 6 MS/s, 1 − a is about 5e-7, and an
/// f32 estimate would round its updates away.
#[derive(Debug, Clone)]
pub struct IqDcBlocker {
    /// The pole a.
    pole: f64,
    /// Share of each input added to the DC estimate, 1 − a.
    gain: f64,
    /// The DC estimate m, in the input's units.
    dc: Complex<f64>,
}

impl IqDcBlocker {
    /// A blocker for IQ at `sample_rate` hertz with its −3 dB corner at
    /// `corner_hz` hertz, starting from a DC estimate of zero.
    pub fn new(sample_rate: f64, corner_hz: f64) -> Self {
        let pole = (-std::f64::consts::TAU * corner_hz / sample_rate).exp();
        Self {
            pole,
            gain: 1.0 - pole,
            dc: Complex::default(),
        }
    }

    /// Remove the DC estimate from one sample and update the estimate.
    #[inline]
    pub fn process(&mut self, sample: Complex<f32>) -> Complex<f32> {
        let input = Complex::new(f64::from(sample.re), f64::from(sample.im));
        let output = input - self.dc;
        self.dc = self.dc * self.pole + input * self.gain;
        Complex::new(output.re as f32, output.im as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_dc_offset() {
        let mut filter = DcBlocker::new(0.999);
        let dc_offset = 0.5;

        // Feed constant DC. After settling, output should be near zero.
        for _ in 0..10_000 {
            filter.process(dc_offset);
        }

        let output = filter.process(dc_offset);
        assert!(output.abs() < 0.01, "DC should be removed: got {output}");
    }

    #[test]
    fn preserves_ac_signal() {
        let mut filter = DcBlocker::new(0.999);
        let sample_rate = 24_000.0;
        let tone_hz = 4800.0; // Symbol rate
        let num_samples = 10_000;

        // Let filter settle with the tone.
        for i in 0..num_samples {
            let t = i as f32 / sample_rate;
            let input = (2.0 * std::f32::consts::PI * tone_hz * t).sin();
            filter.process(input);
        }

        // Measure output amplitude over one cycle.
        let mut max_output: f32 = 0.0;
        for i in num_samples..(num_samples + 5) {
            let t = i as f32 / sample_rate;
            let input = (2.0 * std::f32::consts::PI * tone_hz * t).sin();
            let output = filter.process(input);
            max_output = max_output.max(output.abs());
        }

        // Signal at 4800 Hz should pass through with minimal attenuation.
        assert!(
            max_output > 0.9,
            "4800 Hz tone was attenuated: max = {max_output}"
        );
    }

    #[test]
    fn removes_dc_preserves_ac() {
        let mut filter = DcBlocker::new(0.999);
        let sample_rate = 24_000.0;
        let tone_hz = 2400.0;
        let dc_offset = 1.5;
        let amplitude = 0.5;

        // Let filter settle.
        for i in 0..20_000 {
            let t = i as f32 / sample_rate;
            let input = dc_offset + amplitude * (2.0 * std::f32::consts::PI * tone_hz * t).sin();
            filter.process(input);
        }

        // Measure output: should be centered near zero with ~0.5 amplitude.
        let mut min_out: f32 = f32::MAX;
        let mut max_out: f32 = f32::MIN;
        for i in 20_000..20_100 {
            let t = i as f32 / sample_rate;
            let input = dc_offset + amplitude * (2.0 * std::f32::consts::PI * tone_hz * t).sin();
            let output = filter.process(input);
            min_out = min_out.min(output);
            max_out = max_out.max(output);
        }

        let center = (max_out + min_out) / 2.0;
        let measured_amplitude = (max_out - min_out) / 2.0;

        assert!(
            center.abs() < 0.05,
            "output should be centered near zero: center = {center}"
        );
        assert!(
            (measured_amplitude - amplitude).abs() < 0.05,
            "amplitude should be preserved: got {measured_amplitude}"
        );
    }

    /// A unit complex tone at `hz`, sample `n` at `sample_rate`.
    fn tone(sample_rate: f64, hz: f64, n: usize) -> Complex<f32> {
        let turns = (hz * n as f64 / sample_rate).rem_euclid(1.0);
        let z = Complex::from_polar(1.0, std::f64::consts::TAU * turns);
        Complex::new(z.re as f32, z.im as f32)
    }

    /// The mean of `samples`, in f64.
    fn mean(samples: &[Complex<f32>]) -> Complex<f64> {
        let sum: Complex<f64> = samples
            .iter()
            .map(|s| Complex::new(f64::from(s.re), f64::from(s.im)))
            .sum();
        sum / samples.len() as f64
    }

    /// A DC step 10 dB under a unit carrier is below −60 dBc 2 s later
    /// (#169), at the production rates. The residual DC is the output's
    /// mean over whole cycles of the carrier, which average it to zero.
    #[test]
    fn a_dc_step_is_below_minus_60_dbc_within_2_s() {
        const STEP_SECONDS: f64 = 0.5;
        const SETTLE_SECONDS: f64 = 2.0;
        const CARRIER_HZ: f64 = 10_000.0;
        // −10 dBc: |step| = 10^(−10/20).
        let step = Complex::new(0.6_f32, -0.8) * 10_f32.powf(-0.5);
        for sample_rate in [2_400_000.0, 6_000_000.0] {
            let mut blocker = IqDcBlocker::new(sample_rate, IQ_DC_BLOCK_CORNER_HZ);
            let step_at = (STEP_SECONDS * sample_rate) as usize;
            let measure_at = step_at + (SETTLE_SECONDS * sample_rate) as usize;
            // 100 carrier cycles.
            let window = (100.0 * sample_rate / CARRIER_HZ) as usize;
            let output: Vec<Complex<f32>> = (0..measure_at + window)
                .map(|n| {
                    let dc = if n >= step_at {
                        step
                    } else {
                        Complex::default()
                    };
                    blocker.process(tone(sample_rate, CARRIER_HZ, n) + dc)
                })
                .collect();
            let residual_db = 20.0 * mean(&output[measure_at..]).norm().log10();
            assert!(
                residual_db < -60.0,
                "{sample_rate} S/s: DC {residual_db:.1} dBc 2 s after the step"
            );
            // Just after the step the DC is still there: the test sees it.
            let early_db = 20.0 * mean(&output[step_at..step_at + window]).norm().log10();
            assert!(early_db > -10.5, "{sample_rate} S/s: {early_db:.1} dBc");
        }
    }

    /// The corner is where the response is 3 dB down, and a few hundred
    /// hertz from DC the signal passes untouched.
    #[test]
    fn the_iq_blocker_passes_everything_but_dc() {
        // The response depends on f_c / Fs only; a low rate keeps it quick.
        let sample_rate = 48_000.0;
        let gain_at = |hz: f64| {
            let mut blocker = IqDcBlocker::new(sample_rate, IQ_DC_BLOCK_CORNER_HZ);
            let settle = (10.0 * sample_rate) as usize;
            let cycles = (2.0 * sample_rate) as usize;
            let mut power = 0.0;
            for n in 0..settle + cycles {
                let out = blocker.process(tone(sample_rate, hz, n));
                if n >= settle {
                    power += f64::from(out.norm_sqr());
                }
            }
            10.0 * (power / cycles as f64).log10()
        };
        let corner_db = gain_at(IQ_DC_BLOCK_CORNER_HZ);
        assert!((corner_db + 3.01).abs() < 0.05, "corner {corner_db:.3} dB");
        for hz in [-300.0, 300.0, 4_000.0] {
            let db = gain_at(hz);
            assert!(db.abs() < 0.001, "{hz} Hz: {db:.4} dB");
        }
    }

    /// The estimate converges on a small DC at 6 MS/s, where each update
    /// moves it by 5e-7 of the residual: an f32 estimate of 1e-3 would
    /// stop moving once the residual fell under about 2e-4 (its
    /// resolution, 1.2e-10, over 5e-7), 14 dB down.
    #[test]
    fn the_iq_blocker_converges_on_a_small_dc_at_6_ms() {
        let sample_rate = 6_000_000.0;
        let dc = Complex::new(1e-3_f32, -1e-3);
        let mut blocker = IqDcBlocker::new(sample_rate, IQ_DC_BLOCK_CORNER_HZ);
        let mut last = Complex::default();
        for _ in 0..(3.0 * sample_rate) as usize {
            last = blocker.process(dc);
        }
        assert!(last.norm() < 1e-3 * 1e-3, "left {last}");
    }
}
