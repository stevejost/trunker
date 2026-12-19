//! DC offset removal.
//!
//! [`IqDcBlocker`] removes the receiver's own DC from the raw wideband IQ,
//! before the channelizer (#169).

use num_complex::Complex;

/// Corner (−3 dB) of the wideband IQ DC blocker, hertz (#169): 0.5 Hz.
///
/// The blocker's step response decays as exp(−2π·f_c·t): 27 dB a second
/// at 0.5 Hz. A step in the receiver's DC (a gain change, a dongle
/// warming up) 10 dB under the carrier, 11 dB more than the U8 midpoint
/// error on the CC capture (−21 dBc), is under −60 dBc 1.8 s later.
///
/// A lower corner takes less of a channel that sits on 0 Hz (`p25 cc`
/// tuned to the channel, live or on a capture centred on it). The notch's
/// noise bandwidth is π·f_c; a 4800-baud signal has about 1/4800 of its
/// power per hertz near its centre, so the notch takes π·f_c / 4800 of
/// it: −35 dB at 0.5 Hz. Measured on the CC capture (centred on the CC,
/// its DC set by hand with the dongle's 127.4 midpoint), both modulations
/// keep all 1,226 TSBKs, in order, at every corner tried (0.3, 0.5, 1 and
/// 2 Hz), and only the notch shows: CQPSK EVM 8.90% without the blocker,
/// 9.01, 9.10, 9.31 and 9.72%; C4FM 5.86%, then 5.90, 5.94, 6.03 and
/// 6.23%. 0.5 Hz is about the lowest corner that takes the step above
/// under −60 dBc within 2 s (#169's test needs 25 dB a second).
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
/// The estimate is warmed up before it is used. For its first
/// 1 / (1 − a) samples (the pole's time constant, 1 / (2π·f_c) = 0.32 s
/// at 0.5 Hz) it is the mean of every sample so far, and the samples pass
/// unchanged. Then the mean is subtracted whole and the pole takes over
/// with no step in its gain (1 / n has come down to 1 − a). Two starts
/// were rejected (#169 review):
///
/// - Started from zero, DC present from the first sample (every live
///   start) decays at only 27 dB a second, so DC well above a weak
///   carrier at the centre stays on it for a second or more.
/// - Subtracting the mean from the first sample removes that DC at once,
///   but on a channel at 0 Hz the early mean is mostly the channel's own
///   signal: its error is about P / (4800·t) for a 4800-baud channel of
///   power P averaged for t seconds (measured on the wideband capture:
///   −17 dBc at 20 ms, −31 dBc at 0.1 s), far above the receiver's DC
///   (−39 dBc there), and it cost that capture its first TSDU.
///
/// Held for one time constant, the mean is about as close as the pole's
/// steady state (−32 against −35 dBc by that formula) when it is first
/// used, and before that the channel sees its input exactly as without a
/// blocker. DC of any size is gone 0.32 s after the start.
///
/// Written so, once warm, the only dependence from one sample to the
/// next is one multiply-add per component (the estimate's): about 1.4 ns
/// a sample (measured, #169; docs/DECODER.md). The estimate is kept in
/// f64: at 6 MS/s, 1 − a is about 5e-7, and an f32 estimate would round
/// its updates away.
#[derive(Debug, Clone)]
pub struct IqDcBlocker {
    /// The pole a.
    pole: f64,
    /// Share of each input added to the DC estimate once warm, 1 − a.
    gain: f64,
    /// Samples the warm-up mean holds so far.
    averaged: u64,
    /// Samples the warm-up mean takes before the pole does: 1 / (1 − a).
    warm_up_samples: u64,
    /// The DC estimate m, in the input's units.
    dc: Complex<f64>,
}

impl IqDcBlocker {
    /// A blocker for IQ at `sample_rate` hertz with its −3 dB corner at
    /// `corner_hz` hertz, its estimate warmed up by the mean of the
    /// samples in its first time constant.
    pub fn new(sample_rate: f64, corner_hz: f64) -> Self {
        let pole = (-std::f64::consts::TAU * corner_hz / sample_rate).exp();
        let gain = 1.0 - pole;
        Self {
            pole,
            gain,
            averaged: 0,
            // At most 1 / (1 − a), so the last mean's gain is no
            // smaller than the pole's.
            warm_up_samples: (1.0 / gain).floor() as u64,
            dc: Complex::default(),
        }
    }

    /// Remove the DC estimate from one sample and update the estimate.
    /// During the warm-up the sample passes unchanged.
    #[inline]
    pub fn process(&mut self, sample: Complex<f32>) -> Complex<f32> {
        let input = Complex::new(f64::from(sample.re), f64::from(sample.im));
        if self.averaged < self.warm_up_samples {
            // The running mean: m[n] = m[n−1] + (x[n] − m[n−1]) / (n + 1).
            self.averaged += 1;
            self.dc += (input - self.dc) / self.averaged as f64;
            return sample;
        }
        let output = input - self.dc;
        self.dc = self.dc * self.pole + input * self.gain;
        Complex::new(output.re as f32, output.im as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unit complex tone at `hz`, sample `n` at `sample_rate`.
    fn tone(sample_rate: f64, hz: f64, n: usize) -> Complex<f32> {
        let turns = (hz * n as f64 / sample_rate).rem_euclid(1.0);
        let z = Complex::from_polar(1.0, std::f64::consts::TAU * turns);
        Complex::new(z.re as f32, z.im as f32)
    }

    /// The carrier under the DC in the step tests, hertz.
    const CARRIER_HZ: f64 = 10_000.0;

    /// Samples in 100 cycles of [`CARRIER_HZ`] at `sample_rate`: whole
    /// cycles, over which the carrier averages to zero.
    fn carrier_window(sample_rate: f64) -> usize {
        (100.0 * sample_rate / CARRIER_HZ) as usize
    }

    /// Run a unit carrier at [`CARRIER_HZ`] plus `dc(n)` through a fresh
    /// blocker; the output's mean over each of `windows`, in dBc. Only
    /// the window sums are kept.
    fn residual_dc_db(
        sample_rate: f64,
        dc: impl Fn(usize) -> Complex<f32>,
        windows: &[std::ops::Range<usize>],
    ) -> Vec<f64> {
        let mut blocker = IqDcBlocker::new(sample_rate, IQ_DC_BLOCK_CORNER_HZ);
        let end = windows.iter().map(|w| w.end).max().unwrap_or(0);
        let mut sums = vec![Complex::<f64>::default(); windows.len()];
        for n in 0..end {
            let out = blocker.process(tone(sample_rate, CARRIER_HZ, n) + dc(n));
            for (sum, window) in sums.iter_mut().zip(windows) {
                if window.contains(&n) {
                    *sum += Complex::new(f64::from(out.re), f64::from(out.im));
                }
            }
        }
        sums.iter()
            .zip(windows)
            .map(|(sum, window)| 20.0 * (sum / window.len() as f64).norm().log10())
            .collect()
    }

    /// A DC step 10 dB under a unit carrier is below −60 dBc 2 s later
    /// (#169), at the production rates. The residual DC is the output's
    /// mean over whole cycles of the carrier, which average it to zero.
    #[test]
    fn a_dc_step_is_below_minus_60_dbc_within_2_s() {
        // After the warm-up (0.32 s), so the pole alone removes it.
        const STEP_SECONDS: f64 = 0.5;
        const SETTLE_SECONDS: f64 = 2.0;
        // −10 dBc: |step| = 10^(−10/20).
        let step = Complex::new(0.6_f32, -0.8) * 10_f32.powf(-0.5);
        for sample_rate in [2_400_000.0, 6_000_000.0] {
            let step_at = (STEP_SECONDS * sample_rate) as usize;
            let measure_at = step_at + (SETTLE_SECONDS * sample_rate) as usize;
            let window = carrier_window(sample_rate);
            let dc = |n| {
                if n >= step_at {
                    step
                } else {
                    Complex::default()
                }
            };
            let db = residual_dc_db(
                sample_rate,
                dc,
                &[step_at..step_at + window, measure_at..measure_at + window],
            );
            // Just after the step the DC is still there: the test sees it.
            assert!(db[0] > -10.5, "{sample_rate} S/s: {:.1} dBc", db[0]);
            assert!(
                db[1] < -60.0,
                "{sample_rate} S/s: DC {:.1} dBc 2 s after the step",
                db[1]
            );
        }
    }

    /// During the warm-up every sample passes exactly as it came, DC and
    /// all: a channel at 0 Hz starts as it would with no blocker (#169
    /// review).
    #[test]
    fn the_warm_up_passes_its_samples_unchanged() {
        let sample_rate = 24_000.0;
        let dc = Complex::new(0.3_f32, -0.1);
        let mut blocker = IqDcBlocker::new(sample_rate, IQ_DC_BLOCK_CORNER_HZ);
        for n in 0..blocker.warm_up_samples as usize {
            let sample = tone(sample_rate, 1_000.0, n) + dc;
            assert_eq!(blocker.process(sample), sample, "sample {n}");
        }
        let sample = tone(sample_rate, 1_000.0, 0) + dc;
        assert_ne!(blocker.process(sample), sample, "after the warm-up");
    }

    /// DC present from the first sample, 6 dB above the carrier, is below
    /// −40 dBc as soon as the warm-up's mean is applied (0.32 s; #169
    /// review). The pole alone, started from zero, would have left it at
    /// −2.7 dBc there (e^−1 of it), and taken another 1.4 s to −40 dBc.
    #[test]
    fn dc_from_the_first_sample_is_gone_after_the_warm_up() {
        // +6 dBc: twice the carrier.
        let dc = Complex::new(1.2_f32, 1.6);
        for sample_rate in [2_400_000.0, 6_000_000.0] {
            let warm_up = IqDcBlocker::new(sample_rate, IQ_DC_BLOCK_CORNER_HZ).warm_up_samples;
            let window = carrier_window(sample_rate);
            let before = warm_up as usize - window..warm_up as usize;
            let after = warm_up as usize..warm_up as usize + window;
            let db = residual_dc_db(sample_rate, |_| dc, &[before, after]);
            assert!(db[0] > 5.5, "{sample_rate} S/s: {:.1} dBc before", db[0]);
            assert!(db[1] < -40.0, "{sample_rate} S/s: {:.1} dBc after", db[1]);
        }
    }

    /// The warm-up hands over to the pole with no step: the gain of its
    /// last mean, 1 / n, is no smaller than 1 − a, and close to it.
    #[test]
    fn the_warm_up_ends_at_the_poles_gain() {
        for sample_rate in [24_000.0, 2_400_000.0, 6_000_000.0] {
            let blocker = IqDcBlocker::new(sample_rate, IQ_DC_BLOCK_CORNER_HZ);
            let last_gain = 1.0 / blocker.warm_up_samples as f64;
            assert!(last_gain >= blocker.gain, "{sample_rate} S/s");
            assert!(last_gain < blocker.gain * 1.001, "{sample_rate} S/s");
            // The time constant, 1 / (2π·f_c), in seconds.
            let seconds = blocker.warm_up_samples as f64 / sample_rate;
            let time_constant = 1.0 / (std::f64::consts::TAU * IQ_DC_BLOCK_CORNER_HZ);
            assert!((seconds - time_constant).abs() < 0.001, "{seconds} s");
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

    /// The estimate converges on a small DC step at 6 MS/s, where each
    /// update moves it by 5e-7 of the residual: an f32 estimate of 1e-3
    /// would stop moving once the residual fell under about 2e-4 (its
    /// resolution, 1.2e-10, over 5e-7), 14 dB down. The step comes after
    /// the warm-up, whose mean would otherwise take the DC whole.
    #[test]
    fn the_iq_blocker_converges_on_a_small_dc_at_6_ms() {
        let sample_rate = 6_000_000.0;
        let dc = Complex::new(1e-3_f32, -1e-3);
        let mut blocker = IqDcBlocker::new(sample_rate, IQ_DC_BLOCK_CORNER_HZ);
        for _ in 0..(0.5 * sample_rate) as usize {
            blocker.process(Complex::default());
        }
        let mut last = Complex::default();
        for _ in 0..(3.0 * sample_rate) as usize {
            last = blocker.process(dc);
        }
        assert!(last.norm() < 1e-3 * 1e-3, "left {last}");
    }
}
