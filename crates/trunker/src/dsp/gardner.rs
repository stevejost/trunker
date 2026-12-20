//! Gardner timing error detector with PI loop filter.
//!
//! Recovers symbol timing from a complex baseband signal using the
//! Gardner algorithm. Processes one input sample at a time and produces
//! a symbol-rate output when a symbol instant is passed.
//!
//! The Gardner TED computes `e = Re{(last - current) · conj(midpoint)}`,
//! where `midpoint` is the sample halfway between two symbol instants.
//! The error is divided by the mean symbol power, so the loop gains do
//! not depend on the signal level at the loop's input (#163). A PI loop
//! filter adjusts the sampling phase (`mu`) and the estimated samples
//! per symbol (`omega`).
//!
//! The loop changes gear at the first frame sync (#116): until then it
//! acquires with a high proportional gain and `omega` held at its centre
//! (nominal, or a clock-error seed); after it, it tracks with the
//! tracking gains.

use num_complex::Complex;

use super::agc::WarmStartPower;
use super::interpolator::lagrange4_complex;
use crate::params::GardnerParams;

/// Nominal samples per symbol: the 24 kHz IF over 4800 baud
/// (TIA-102.BAAA-B §8.2).
pub const NOMINAL_OMEGA: f32 = 5.0;

/// Slope of the normalised detector's S-curve near lock, in error per
/// sample of timing error, on the measured SRRCS pulse (#164) through the
/// spec receive filter (test `detector_slope_is_the_documented_one`; see
/// [`GAIN_MU`]).
pub(crate) const DETECTOR_SLOPE: f64 = 0.68;

/// Proportional gain while tracking: samples of timing correction per
/// unit of normalised error.
///
/// The normalised detector's S-curve has a slope of about 0.68 per sample
/// of timing error near lock on the measured SRRCS pulse (#164) through
/// the spec receive filter (test `detector_slope_is_the_documented_one`),
/// so each symbol corrects 0.012 × 0.68 ≈ 0.8% of a timing error: a time
/// constant of about 120 symbols (25 ms) and a loop noise bandwidth of
/// about 10 Hz. The #163 sweep over the SRRCS clips was flat from 0.006
/// to 0.016 (voice impaired 2.8 to 3.2%) and worse above (3.6% at 0.025,
/// 4.7% at 0.05); 0.012 is the middle of the flat range. Before #163 the
/// error was not normalised: 0.025 on symbols of the nominal power
/// (about 3.05 after the AGC and the receive filter) was 0.076 in these
/// units, six times this gain, and more on strong symbols.
///
/// The control channel (`p25 cc`, and the trunk decoder's) tracks with
/// this gain; voice channels track with [`VOICE_GAIN_MU`] (#201).
pub const GAIN_MU: f32 = 0.012;

/// Proportional gain while tracking on a voice channel, in the units of
/// [`GAIN_MU`] (#201); see
/// [`ReceiverParams::for_voice`](crate::params::ReceiverParams::for_voice).
///
/// Each symbol corrects 0.003 × 0.68 ≈ 0.2% of a timing error: a time
/// constant of about 490 symbols (100 ms) on the proportional path, and a
/// loop noise bandwidth of about 3.3 Hz (2.5 Hz from the proportional
/// path; the integrator, [`GAIN_OMEGA`], adds the rest at damping 0.87).
///
/// Slow on purpose. What the weak simulcast channels lose is single voice
/// codewords inside short frequency-selective nulls, which decorrelate in
/// about 20 ms. Inside a null the detector's output is mostly noise; a
/// loop that follows it ([`GAIN_MU`]: 25 ms, 10 Hz) leaves the timing off
/// as the signal comes back, and one that averages over the null does
/// not. The symbol clock itself needs no speed: once seeded from the LO
/// error it is off by under a ppm, which the proportional path alone
/// holds to about 0.001 sample. On 24 kHz IF clips around the 81
/// codewords that only trunker lost on RUSH, 0.003 left 47 of them
/// impaired against 62 at 0.012 (44 with the slower AGC,
/// [`agc::VOICE_ALPHA`](super::agc::VOICE_ALPHA)), and the grid of both
/// was a flat plateau from 0.002 to 0.006. The #163 sweep, which scored
/// all impaired voice, was flat from 0.006 to 0.016 and worse above: its
/// lowest point, 0.006, was already its best, and the fade events carry
/// the trend further down.
///
/// The cost is in steps and in clock error. The loop tracks at this gain
/// from the first frame sync until a sync-timeout reset (0.5 s), so a
/// step in timing after lock (a slip in a deep null, a sync loss shorter
/// than the reset, a change of the dominant simulcast transmitter) is
/// followed slowly: a one-sample step is back within 0.25 sample after
/// 526 symbols (110 ms) and within 0.1 after 2,716 (0.57 s), past an
/// overshoot of 0.17 sample from the integrator, against 171 and 270
/// symbols at [`GAIN_MU`] (test
/// `recovers_from_a_timing_step_while_tracking`). And on a voice pipeline
/// not seeded with the clock error (before the trunk decoder's first LO
/// estimate, and on the bench) the proportional path alone leaves a
/// static error of 0.12 sample at 50 ppm and 0.25 at the 100 ppm limit
/// (0.03 and 0.06 at [`GAIN_MU`]) until the integrator removes it, about
/// 0.5 to 1 s after lock. Every recording (and the lab's RSPdx-R2) is
/// within 0.6 ppm, so the gold decodes measure neither cost.
///
/// The control channel keeps [`GAIN_MU`]: with both slow loops on it, the
/// lab's live control channel decoded about 4.5% fewer TSBKs at a higher
/// phase error in 3 of 4 ABBA pairs, though no recording showed it.
pub const VOICE_GAIN_MU: f32 = 0.003;

/// Proportional gain until the first frame sync: each symbol corrects
/// about 7% of a timing error, so a loop started half a symbol off
/// settles within 0.25 sample in about 35 symbols (7 ms), early in the
/// 82 ms header data unit (#116). The tracking gain alone would take
/// about 280 symbols (60 ms), and the voice tracking gain about 1100
/// (235 ms), well past the header data unit.
pub const ACQUISITION_GAIN_MU: f32 = 0.1;

/// Integral gain while tracking: samples per symbol of rate correction
/// per unit of normalised error.
///
/// Small on purpose. The sample clock of a receiver is off by a few ppm
/// at most once corrected (0.56 ppm on the SRRCS recordings), and the
/// proportional path alone holds a 100 ppm offset to 0.06 sample of
/// static timing error. The integrator only has to remove that error,
/// slowly: its time constant is GAIN_MU / GAIN_OMEGA = 6000 symbols
/// (1.25 s), so symbol noise hardly moves omega (damping 3.5; with
/// [`VOICE_GAIN_MU`], 1500 symbols, 0.31 s, and damping 0.87). The
/// #163 sweep found every integral gain from 0 to 1e-5 equal within the
/// noise, and 8e-5 worse. Before #163 the effective integral gain at the
/// nominal level was about 170 times this (3.3e-4), and it swung omega
/// across its whole ±0.002 clamp on weak channels: pinned at 10 to 17% of
/// their frame syncs, with 4 symbol slips a minute.
pub const GAIN_OMEGA: f32 = 2e-6;

/// Largest deviation of omega from its centre, in samples per symbol:
/// 100 ppm of the 5 samples per symbol, enough for an uncorrected
/// RTL-SDR; a larger offset needs a clock-error seed
/// ([`GardnerTed::seed_clock_error_ppm`]), which moves the centre. (Before
/// #163 this was ±0.002 samples, ±400 ppm, documented as a relative
/// limit.)
pub const OMEGA_LIMIT_SAMPLES: f32 = 5e-4;

/// The normalised timing error is clipped to ± this. Inside data units it
/// clips 0.0% of the symbols of the SRRCS control channels, 0.2% on a
/// strong voice channel and 2 to 3.4% on the weak ones (9 to 16% before
/// #163, when the error was not normalised).
pub const ERROR_CLIP: f32 = 1.0;

/// Smoothing factor of the symbol power the error is divided by, per
/// symbol (about 100 symbols, 21 ms: slower than the control channel's
/// AGC, so a fade does not modulate the loop gain). A voice channel's
/// AGC ([`agc::VOICE_ALPHA`](super::agc::VOICE_ALPHA), 200 symbols) is
/// the slower of the two, so there symbols in a fade's null, weaker than
/// the mean, steer the loop less than strong ones (#201).
pub const POWER_ALPHA: f32 = 0.01;

/// Size of the sample delay line. Must hold the 4 samples around the
/// midpoint, half a symbol before the on-time point.
const DELAY_LINE_SIZE: usize = 12;

/// Whole samples from the newest input sample back to the older of the
/// two samples the on-time point is interpolated between. The 4-point
/// interpolator needs one newer sample than those two.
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
    /// Position of the next on-time instant, in input samples after the
    /// sample [`ON_TIME_OFFSET`] back from the newest. The symbol is
    /// taken when it falls to (0, 1].
    mu: f32,
    /// Estimated samples per symbol.
    omega: f32,
    /// Centre of omega's range: nominal, or the clock-error seed.
    omega_center: f32,
    /// Previous on-time symbol sample (for Gardner error computation).
    last_sample: Complex<f32>,
    /// Whether the first frame sync has been found: tracking gains, and
    /// omega free to move.
    tracking: bool,
    /// The loop gains and limits.
    params: GardnerParams,
    /// Mean |on-time symbol|², the error's normaliser.
    power: WarmStartPower,
    /// Timing error of the latest symbol before normalisation and the
    /// clip. Measurement only.
    last_raw_error: f32,
    /// Timing error of the latest symbol as the loop used it.
    last_error: f32,
    /// Where the latest symbol was interpolated, (0, 1] between its two
    /// neighbouring samples. Measurement only.
    last_fraction: f32,
}

impl GardnerTed {
    /// Create a new Gardner TED with default P25 parameters.
    pub fn new() -> Self {
        Self::with_params(&GardnerParams::default())
    }

    /// Create a Gardner TED with the given loop parameters.
    pub fn with_params(params: &GardnerParams) -> Self {
        Self {
            delay_line: [Complex::new(0.0, 0.0); DELAY_LINE_SIZE],
            write_index: 0,
            mu: NOMINAL_OMEGA,
            omega: NOMINAL_OMEGA,
            omega_center: NOMINAL_OMEGA,
            last_sample: Complex::new(0.0, 0.0),
            tracking: false,
            params: *params,
            power: WarmStartPower::new(params.power_alpha, 0.0),
            last_raw_error: 0.0,
            last_error: 0.0,
            last_fraction: 0.0,
        }
    }

    /// Centre omega on the symbol rate of a sample clock that runs
    /// `ppm` parts per million fast (negative: slow) against its nominal
    /// rate: 5 · (1 + ppm·10⁻⁶) samples per symbol. The clock ratio is
    /// common to every channel of a receiver, so one estimate (from the
    /// control channel) serves all. A non-finite `ppm` is ignored.
    pub fn seed_clock_error_ppm(&mut self, ppm: f32) {
        if ppm.is_finite() {
            self.omega_center = NOMINAL_OMEGA * (1.0 + ppm * 1e-6);
            self.omega = self.omega_center;
        }
    }

    /// The demodulator found a frame sync: change from acquisition to
    /// tracking.
    pub fn on_lock(&mut self) {
        self.tracking = true;
    }

    /// Proportional gain in force.
    pub fn gain_mu(&self) -> f32 {
        if self.tracking {
            self.params.gain_mu
        } else {
            self.params.acquisition_gain_mu
        }
    }

    /// Position of the next on-time instant, in input samples (see the
    /// field); a symbol is taken when it falls to (0, 1].
    pub fn mu(&self) -> f32 {
        self.mu
    }

    /// Current estimated samples per symbol.
    ///
    /// Within [`GardnerParams::omega_limit`] of its centre (5.0, or the
    /// clock-error seed), and held at the centre until the first frame
    /// sync.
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

    /// Where the latest symbol was interpolated: (0, 1] between the two
    /// samples around its on-time instant.
    pub fn last_fraction(&self) -> f32 {
        self.last_fraction
    }

    /// The timing error is clipped to ± this.
    pub fn error_clip(&self) -> f32 {
        self.params.error_clip
    }

    /// How far the latest symbol's on-time instant lies before the newest
    /// input sample, in input samples.
    pub fn on_time_delay(&self) -> f32 {
        ON_TIME_OFFSET as f32 - self.last_fraction
    }

    /// Process one complex input sample.
    ///
    /// Returns `Some(symbol)` when a symbol instant is passed, or `None`
    /// when more input samples are needed.
    #[inline]
    pub fn process(&mut self, sample: Complex<f32>) -> Option<Complex<f32>> {
        self.push_sample(sample);
        self.mu -= 1.0;
        if self.mu > 1.0 {
            return None;
        }

        // mu is in (0, 1] unless a correction larger than a symbol came
        // from out-of-range parameters; then take the nearest sample.
        let fraction = self.mu.max(0.0);
        self.last_fraction = fraction;
        let on_time_delay = ON_TIME_OFFSET as f32 - fraction;
        let on_time = self.interpolate(on_time_delay);
        let midpoint = self.interpolate(on_time_delay + self.omega / 2.0);
        let error = gardner_error(self.last_sample, on_time, midpoint);
        self.last_raw_error = error;
        self.last_sample = on_time;
        self.update_loop(error, on_time);
        Some(on_time)
    }

    /// Push a sample into the circular delay line; a non-finite sample
    /// is pushed as zero, so it cannot poison the loop state.
    fn push_sample(&mut self, sample: Complex<f32>) {
        self.delay_line[self.write_index] = if sample.is_finite() {
            sample
        } else {
            Complex::new(0.0, 0.0)
        };
        self.write_index = (self.write_index + 1) % DELAY_LINE_SIZE;
    }

    /// The signal `delay` input samples before the newest sample
    /// (`delay` at least 1, so the interpolator has a newer sample).
    fn interpolate(&self, delay: f32) -> Complex<f32> {
        // The older of the two samples around the point, and how far the
        // point lies after it: (0, 1].
        let offset = delay.floor() as usize + 1;
        let fraction = offset as f32 - delay;
        let base = self.write_index + 2 * DELAY_LINE_SIZE - 1 - offset;
        let samples = [
            self.delay_line[(base - 1) % DELAY_LINE_SIZE],
            self.delay_line[base % DELAY_LINE_SIZE],
            self.delay_line[(base + 1) % DELAY_LINE_SIZE],
            self.delay_line[(base + 2) % DELAY_LINE_SIZE],
        ];
        lagrange4_complex(samples, fraction)
    }

    /// Update omega and mu via the PI loop filter, from the unclipped
    /// error of the symbol `on_time`.
    fn update_loop(&mut self, error: f32, on_time: Complex<f32>) {
        let power = self.power.update(on_time.norm_sqr());
        let clip = self.params.error_clip;
        let error = (error / power.max(f32::MIN_POSITIVE)).clamp(-clip, clip);
        self.last_error = error;
        if self.tracking {
            let limit = self.params.omega_limit;
            let deviation = self.omega + self.params.gain_omega * error - self.omega_center;
            self.omega = self.omega_center + deviation.clamp(-limit, limit);
        }
        self.mu += self.omega + self.gain_mu() * error;
    }
}

/// Gardner timing error, unnormalised:
/// `Re{(last - on_time) · conj(midpoint)}`.
fn gardner_error(last: Complex<f32>, on_time: Complex<f32>, midpoint: Complex<f32>) -> f32 {
    ((last - on_time) * midpoint.conj()).re
}

impl Default for GardnerTed {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::cqpsk_mod::{TransmitPulse, cqpsk_modulate_with};
    use crate::dsp::cqpsk_rx_filter::CqpskRxFilter;
    use crate::p25::types::Dibit;
    use rand::rngs::SmallRng;
    use rand::{Rng, SeedableRng};
    use rand_distr::{Distribution, Normal};

    /// Samples per symbol of the synthetic signals.
    const SAMPLES_PER_SYMBOL: usize = 5;

    /// What the timing loop sees: random dibits sent with the pulse
    /// measured on the SRRCS air (#164), sampled by a clock `clock_ppm`
    /// fast and `delay` samples late, with white noise at an Es/N0, then
    /// the spec receive filter.
    struct Received {
        samples: Vec<Complex<f32>>,
        /// Received samples per transmitted sample: 1 + ppm·10⁻⁶.
        clock_ratio: f64,
        /// Delay of the received signal, in transmitted samples.
        delay: f64,
        /// Group delay of the receive filter, in received samples.
        filter_delay: f64,
    }

    impl Received {
        fn new(
            symbols: usize,
            esn0_db: Option<f64>,
            clock_ppm: f64,
            delay: f64,
            seed: u64,
        ) -> Self {
            let mut rng = SmallRng::seed_from_u64(seed);
            let dibits: Vec<Dibit> = (0..symbols)
                .map(|_| Dibit::new(rng.random_range(0..4)))
                .collect();
            let sent =
                cqpsk_modulate_with(&dibits, SAMPLES_PER_SYMBOL, TransmitPulse::MeasuredSrrcs);
            let clock_ratio = 1.0 + clock_ppm * 1e-6;
            let mut received = resample(&sent, clock_ratio, delay);
            if let Some(esn0_db) = esn0_db {
                let power =
                    sent.iter().map(|s| f64::from(s.norm_sqr())).sum::<f64>() / sent.len() as f64;
                let noise_power = power * SAMPLES_PER_SYMBOL as f64 / 10f64.powf(esn0_db / 10.0);
                let noise = Normal::new(0.0, (noise_power / 2.0).sqrt()).unwrap();
                for sample in &mut received {
                    let i = noise.sample(&mut rng) as f32;
                    let q = noise.sample(&mut rng) as f32;
                    *sample += Complex::new(i, q);
                }
            }
            let taps = CqpskRxFilter::Spec.coefficients();
            Self {
                samples: filter(&received, &taps),
                clock_ratio,
                delay,
                filter_delay: (taps.len() - 1) as f64 / 2.0,
            }
        }

        /// Timing error of an on-time instant at received sample
        /// `position` against the nearest true symbol instant, in
        /// samples, and that symbol's index.
        fn timing(&self, position: f64) -> (f64, i64) {
            let sent = (position - self.filter_delay) / self.clock_ratio - self.delay;
            let symbol = (sent / SAMPLES_PER_SYMBOL as f64).round();
            let truth = (symbol * SAMPLES_PER_SYMBOL as f64 + self.delay) * self.clock_ratio
                + self.filter_delay;
            (position - truth, symbol as i64)
        }
    }

    /// `sent` as read by a receiver whose clock runs `clock_ratio` times
    /// the sender's and which starts `delay` sent samples late (4-point
    /// Lagrange interpolation; zero outside).
    fn resample(sent: &[Complex<f32>], clock_ratio: f64, delay: f64) -> Vec<Complex<f32>> {
        let zero = Complex::new(0.0, 0.0);
        let length = (sent.len() as f64 * clock_ratio) as usize;
        (0..length)
            .map(|n| {
                let position = n as f64 / clock_ratio - delay;
                let whole = position.floor();
                let at = |k: f64| {
                    let index = whole + k;
                    if index < 0.0 {
                        zero
                    } else {
                        sent.get(index as usize).copied().unwrap_or(zero)
                    }
                };
                let samples = [at(-1.0), at(0.0), at(1.0), at(2.0)];
                lagrange4_complex(samples, (position - whole) as f32)
            })
            .collect()
    }

    /// Causal FIR filter.
    fn filter(signal: &[Complex<f32>], taps: &[f32]) -> Vec<Complex<f32>> {
        (0..signal.len())
            .map(|n| {
                taps.iter()
                    .enumerate()
                    .filter_map(|(i, &tap)| Some(signal[n.checked_sub(i)?] * tap))
                    .sum()
            })
            .collect()
    }

    /// One symbol out of the loop: its timing error (samples), the
    /// index of the symbol it is nearest, and omega after it.
    #[derive(Debug, Clone, Copy)]
    struct Decision {
        error: f64,
        symbol: i64,
        omega: f32,
    }

    /// Run `received` through `gardner`, telling it it is locked after
    /// `lock_after` symbols.
    fn run(gardner: &mut GardnerTed, received: &Received, lock_after: usize) -> Vec<Decision> {
        let mut decisions = Vec::new();
        for (n, &sample) in received.samples.iter().enumerate() {
            if gardner.process(sample).is_some() {
                let (error, symbol) =
                    received.timing(n as f64 - f64::from(gardner.on_time_delay()));
                decisions.push(Decision {
                    error,
                    symbol,
                    omega: gardner.omega(),
                });
                if decisions.len() == lock_after {
                    gardner.on_lock();
                }
            }
        }
        decisions
    }

    /// Symbols until the timing error, averaged over 8 symbols, stays
    /// within `tolerance` samples.
    fn settling_symbols(decisions: &[Decision], tolerance: f64) -> usize {
        let averages: Vec<f64> = decisions
            .windows(8)
            .map(|w| w.iter().map(|d| d.error).sum::<f64>() / 8.0)
            .collect();
        averages
            .iter()
            .rposition(|average| average.abs() > tolerance)
            .map_or(0, |last| last + 8)
    }

    /// Symbols skipped or repeated: steps of the nearest symbol index
    /// other than one.
    fn slips(decisions: &[Decision]) -> usize {
        decisions
            .windows(2)
            .filter(|w| w[1].symbol - w[0].symbol != 1)
            .count()
    }

    /// RMS timing error over `decisions`, in samples.
    fn rms_error(decisions: &[Decision]) -> f64 {
        (decisions.iter().map(|d| d.error * d.error).sum::<f64>() / decisions.len() as f64).sqrt()
    }

    #[test]
    fn produces_one_symbol_per_five_samples() {
        let received = Received::new(2_000, None, 0.0, 0.0, 1);
        let decisions = run(&mut GardnerTed::new(), &received, 0);
        let expected = received.samples.len() / SAMPLES_PER_SYMBOL;
        assert!(
            decisions.len().abs_diff(expected) <= 1,
            "{}",
            decisions.len()
        );
    }

    #[test]
    fn symbols_are_taken_where_the_bookkeeping_says() {
        // On a ramp the interpolator is exact, so every symbol's value is
        // its on-time position: newest sample index minus the delay. The
        // fraction must stay in (0, 1].
        let mut gardner = GardnerTed::new();
        for n in 0..400 {
            if let Some(symbol) = gardner.process(Complex::new(n as f32, 0.0)) {
                let position = n as f32 - gardner.on_time_delay();
                assert!(
                    (symbol.re - position).abs() < 1e-3,
                    "{symbol} at {position}"
                );
                let fraction = gardner.last_fraction();
                assert!(fraction > 0.0 && fraction <= 1.0, "{fraction}");
            }
        }
    }

    /// Mean normalised error of the open loop (no gains) with the
    /// on-time instant `offset` samples late, on a noise-free signal.
    fn open_loop_error(offset: f64) -> f64 {
        let received = Received::new(4_000, None, 0.0, 0.0, 2);
        let params = GardnerParams {
            gain_mu: 0.0,
            acquisition_gain_mu: 0.0,
            gain_omega: 0.0,
            error_clip: 100.0,
            ..GardnerParams::default()
        };
        let mut gardner = GardnerTed::with_params(&params);
        // The first instant lies at input sample mu − 3: the sample where
        // mu falls to (0, 1], less ON_TIME_OFFSET, plus the fraction.
        let (first, _) = received.timing(f64::from(gardner.mu) - 3.0);
        gardner.mu += (offset - first) as f32;
        let mut sum = 0.0;
        let mut count = 0;
        for (n, &sample) in received.samples.iter().enumerate() {
            if gardner.process(sample).is_some() && n > 500 {
                let (error, _) = received.timing(n as f64 - f64::from(gardner.on_time_delay()));
                assert!((error - offset).abs() < 1e-3, "{error} vs {offset}");
                sum += f64::from(gardner.last_error());
                count += 1;
            }
        }
        sum / f64::from(count)
    }

    #[test]
    fn detector_slope_is_the_documented_one() {
        // The S-curve of the normalised detector on the measured pulse
        // and the spec receive filter: about 0.68 of error per sample of
        // timing error near lock (see GAIN_MU). A late instant gives a
        // negative error, which pulls the next instant earlier.
        let late = open_loop_error(0.25);
        let early = open_loop_error(-0.25);
        let slope = (early - late) / 0.5;
        assert!((slope - DETECTOR_SLOPE).abs() < 0.02, "slope {slope}");
        assert!(open_loop_error(0.0).abs() < 0.01);
    }

    /// Signal delays (in samples) that put the loop's first instant
    /// `initial_error` samples late: the first instant is at sample 2 and
    /// the receive filter delays the signal by 25 samples.
    fn delay_for_initial_error(initial_error: f64) -> f64 {
        (2.0 - 25.0 - initial_error).rem_euclid(SAMPLES_PER_SYMBOL as f64)
    }

    /// Symbols the loop takes to settle within 0.25 sample from
    /// `initial_error` samples off, at 20 dB.
    fn acquisition_symbols(params: &GardnerParams, initial_error: f64) -> usize {
        let delay = delay_for_initial_error(initial_error);
        let received = Received::new(1_000, Some(20.0), 0.0, delay, 3);
        let decisions = run(&mut GardnerTed::with_params(params), &received, usize::MAX);
        // The signal starts at the filter's output: skip its first ramp.
        assert!(
            (decisions[8].error - initial_error).abs() < 0.3,
            "{decisions:?}"
        );
        settling_symbols(&decisions, 0.25)
    }

    #[test]
    fn acquires_from_two_samples_off_within_ten_milliseconds() {
        // 10 ms is 48 symbols: an eighth of the 82 ms header data unit.
        for initial_error in [-2.0, 2.0] {
            let settled = acquisition_symbols(&GardnerParams::default(), initial_error);
            assert!(
                settled <= 48,
                "{initial_error}: settled after {settled} symbols"
            );
        }
    }

    #[test]
    fn the_tracking_gain_alone_would_acquire_far_slower() {
        let params = GardnerParams {
            acquisition_gain_mu: GAIN_MU,
            ..GardnerParams::default()
        };
        let settled = acquisition_symbols(&params, 2.0);
        assert!(settled > 96, "settled after {settled} symbols");
    }

    #[test]
    fn follows_a_50_ppm_clock_to_the_right_omega() {
        for ppm in [-50.0, 50.0] {
            let received = Received::new(40_000, Some(20.0), ppm, 0.0, 4);
            let decisions = run(&mut GardnerTed::new(), &received, 200);
            let tail = &decisions[30_000..];
            let omega = tail.iter().map(|d| f64::from(d.omega)).sum::<f64>() / tail.len() as f64;
            let expected = f64::from(NOMINAL_OMEGA) * (1.0 + ppm * 1e-6);
            assert!(
                (omega - expected).abs() < 2e-5,
                "{ppm} ppm: omega {omega}, want {expected}"
            );
            assert_eq!(slips(&decisions[200..]), 0, "{ppm} ppm");
        }
    }

    #[test]
    fn no_slips_over_100k_symbols_at_8_db() {
        let received = Received::new(100_000, Some(8.0), 0.0, 0.0, 5);
        let decisions = run(&mut GardnerTed::new(), &received, 200);
        assert_eq!(slips(&decisions[200..]), 0);
    }

    #[test]
    fn jitter_is_below_0_15_samples_at_12_db() {
        let received = Received::new(20_000, Some(12.0), 0.0, 0.0, 6);
        let decisions = run(&mut GardnerTed::new(), &received, 200);
        let jitter = rms_error(&decisions[1_000..]);
        assert!(jitter < 0.15, "jitter {jitter} samples");
    }

    #[test]
    fn omega_is_held_at_its_centre_until_lock() {
        let received = Received::new(2_000, Some(8.0), 50.0, 0.0, 7);
        let decisions = run(&mut GardnerTed::new(), &received, usize::MAX);
        assert!(decisions.iter().all(|d| d.omega == NOMINAL_OMEGA));
    }

    #[test]
    fn omega_stays_within_the_limit_of_its_centre() {
        // A far too high integral gain on noise drives omega to the clamp:
        // it must stop at exactly the limit, in samples.
        let params = GardnerParams {
            gain_omega: 0.01,
            ..GardnerParams::default()
        };
        let received = Received::new(4_000, Some(0.0), 0.0, 0.0, 8);
        let decisions = run(&mut GardnerTed::with_params(&params), &received, 1);
        let deviation = |d: &Decision| (d.omega - NOMINAL_OMEGA).abs();
        let largest = decisions.iter().map(deviation).fold(0.0, f32::max);
        // Within one f32 step at 5.0 (4.8e-7).
        assert!((largest - OMEGA_LIMIT_SAMPLES).abs() < 5e-7, "{largest}");
    }

    #[test]
    fn a_clock_seed_moves_the_centre_and_the_limit() {
        let mut gardner = GardnerTed::new();
        gardner.seed_clock_error_ppm(200.0);
        let centre = NOMINAL_OMEGA * (1.0 + 200e-6);
        assert_eq!(gardner.omega(), centre);
        gardner.seed_clock_error_ppm(f32::NAN);
        assert_eq!(gardner.omega(), centre, "a non-finite seed is ignored");
        // A 200 ppm clock is beyond the limit around nominal, not around
        // the seed.
        let received = Received::new(20_000, Some(20.0), 200.0, 0.0, 9);
        let decisions = run(&mut gardner, &received, 200);
        let omega = decisions.last().map(|d| d.omega).unwrap_or_default();
        assert!((omega - centre).abs() < OMEGA_LIMIT_SAMPLES, "{omega}");
        assert_eq!(slips(&decisions[200..]), 0);
    }

    #[test]
    fn non_finite_input_does_not_poison_the_loop() {
        let mut gardner = GardnerTed::new();
        let received = Received::new(400, None, 0.0, 0.0, 10);
        for (n, &sample) in received.samples.iter().enumerate() {
            let sample = if n % 97 == 0 {
                Complex::new(f32::NAN, f32::INFINITY)
            } else {
                sample
            };
            if let Some(symbol) = gardner.process(sample) {
                assert!(symbol.is_finite());
            }
        }
        assert!(gardner.omega().is_finite() && gardner.mu().is_finite());
    }

    #[test]
    fn the_error_does_not_depend_on_the_level() {
        let received = Received::new(1_000, Some(15.0), 0.0, 1.0, 11);
        let errors = |scale: f32| {
            let mut gardner = GardnerTed::new();
            received
                .samples
                .iter()
                .filter_map(|&sample| {
                    gardner
                        .process(sample * scale)
                        .map(|_| gardner.last_error())
                })
                .collect::<Vec<f32>>()
        };
        let reference = errors(1.0);
        for scale in [1e-3, 30.0] {
            let scaled = errors(scale);
            let worst = reference
                .iter()
                .zip(&scaled)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f32::max);
            assert!(worst < 1e-3, "scale {scale}: {worst}");
        }
    }

    #[test]
    fn error_is_clipped_to_the_clip() {
        let params = GardnerParams {
            error_clip: 0.01,
            ..GardnerParams::default()
        };
        let mut gardner = GardnerTed::with_params(&params);
        let mut beyond = false;
        for &sample in &Received::new(400, Some(10.0), 0.0, 2.0, 12).samples {
            if gardner.process(sample).is_some() {
                assert!(gardner.last_error().abs() <= 0.01);
                beyond |= gardner.last_raw_error().abs() > 0.01;
            }
        }
        assert!(beyond, "the raw error reached past the clip");
    }

    /// Run a noise-free signal through a loop tracking with `gain_mu`,
    /// locked after 200 symbols, and drop one input sample once it has
    /// tracked for 2,000 more: the loop's instants step one sample late.
    /// Returns the symbols until the error, averaged over 8 symbols, stays
    /// within 0.25 and within 0.1 sample, and the error's largest swing
    /// past zero (samples early).
    fn timing_step_recovery(gain_mu: f32) -> (usize, usize, f64) {
        const STEP_SYMBOL: usize = 2_200;
        let received = Received::new(8_000, None, 0.0, 0.0, 13);
        let mut gardner = GardnerTed::with_params(&GardnerParams {
            gain_mu,
            ..GardnerParams::default()
        });
        let mut decisions = Vec::new();
        let mut skipped = false;
        for (n, &sample) in received.samples.iter().enumerate() {
            if decisions.len() == STEP_SYMBOL && !skipped {
                skipped = true;
                continue;
            }
            if gardner.process(sample).is_some() {
                let (error, symbol) =
                    received.timing(n as f64 - f64::from(gardner.on_time_delay()));
                decisions.push(Decision {
                    error,
                    symbol,
                    omega: gardner.omega(),
                });
                if decisions.len() == 200 {
                    gardner.on_lock();
                }
            }
        }
        // Skip the 3 symbols whose interpolator straddles the gap.
        let after = &decisions[STEP_SYMBOL + 3..];
        assert!(
            (after[0].error - 1.0).abs() < 0.1,
            "step {}",
            after[0].error
        );
        let overshoot = after.iter().map(|d| -d.error).fold(0.0, f64::max);
        (
            settling_symbols(after, 0.25),
            settling_symbols(after, 0.1),
            overshoot,
        )
    }

    #[test]
    fn recovers_from_a_timing_step_while_tracking() {
        // The cost of the voice channel's slow tracking gain (see
        // VOICE_GAIN_MU): 526 symbols to within 0.25 sample and 2,716 to
        // within 0.1, past an overshoot of 0.17 sample; at GAIN_MU, 171
        // and 270, past 0.02. The bounds keep a later retune from making
        // either worse unnoticed.
        let (quarter, tenth, overshoot) = timing_step_recovery(VOICE_GAIN_MU);
        assert!(quarter <= 600, "within 0.25 sample after {quarter} symbols");
        assert!(tenth <= 3_200, "within 0.1 sample after {tenth} symbols");
        assert!(overshoot < 0.2, "overshoot {overshoot} sample");
        let (quarter, tenth, overshoot) = timing_step_recovery(GAIN_MU);
        assert!(quarter <= 200, "within 0.25 sample after {quarter} symbols");
        assert!(tenth <= 320, "within 0.1 sample after {tenth} symbols");
        assert!(overshoot < 0.05, "overshoot {overshoot} sample");
    }

    #[test]
    fn acquisition_gain_holds_until_lock() {
        let mut gardner = GardnerTed::new();
        assert_eq!(gardner.gain_mu(), ACQUISITION_GAIN_MU);
        gardner.on_lock();
        assert_eq!(gardner.gain_mu(), GAIN_MU);
    }
}
