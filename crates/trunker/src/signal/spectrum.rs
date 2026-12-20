//! The band spectrum (design §3.1) and the spectral channel measurements
//! (§3.2): power and noise density from the channelizer's own FFT.
//!
//! The channelizer already takes an N-point FFT of every block of the
//! wideband stream. Every [`BLOCK_STRIDE`]th one is windowed here with a
//! periodic Hann in the frequency domain, exact for the N-sample block,
//! and its power summed per bin of the usable band: 200 ms of them make a
//! spectrum row, and a second of them the channel measurements.

use num_complex::Complex;
use trunker_wire::SpectrumAxis;

use crate::p25::types::Frequency;
use crate::sdr::passband::UsableBand;

/// Only every this many channelizer blocks is measured. Consecutive
/// blocks overlap by at most half (the overlap-save history), so these
/// never do, and the cost is a quarter.
pub(crate) const BLOCK_STRIDE: u64 = 4;

/// Most columns of a spectrum row.
const MAX_COLUMNS: usize = 2_048;

/// PSD of spectrum level 0, in dBFS/Hz: below any radio's noise floor
/// (an SDRplay's is about −107 dBFS/Hz, an 8-bit radio's higher).
const MIN_DBFS_HZ: f64 = -150.0;

/// dB per spectrum level step: 0 to 255 covers −150 to −22.5 dBFS/Hz, so
/// a CW interferer of −9 dBFS in a 2250 Hz column at 6 MS/s still reads
/// below the top.
const STEP_DB: f64 = 0.5;

/// Highest spectrum level.
const MAX_LEVEL: f64 = 255.0;

/// Milliseconds of signal each spectrum row averages.
pub(crate) const ROW_INTERVAL_MS: u32 = 200;

/// Power gain of the periodic Hann window: the mean of w², 3/8.
const HANN_POWER_GAIN: f64 = 0.375;

/// A channel's power is the PSD summed within this distance of its
/// carrier, in hertz: the receive filter's first zero (#165).
const CHANNEL_POWER_HALF_WIDTH_HZ: f64 = 6_000.0;

/// Reference bins for a channel's noise density lie this far from its
/// carrier or further, in hertz: past half a 12.5 kHz channel.
const REFERENCE_INNER_HZ: f64 = 6_250.0;

/// ... and no further than this, in hertz.
const REFERENCE_OUTER_HZ: f64 = 100_000.0;

/// Bins within this distance of any known channel's carrier are no
/// reference, in hertz.
const CHANNEL_EXCLUSION_HZ: f64 = 6_250.0;

/// Bins within this distance of the capture centre are no reference: a
/// zero-IF radio's DC and its residue, in hertz.
const DC_EXCLUSION_HZ: f64 = 2_000.0;

/// Fewest reference bins a noise density needs.
const MIN_REFERENCE_BINS: usize = 64;

/// The noise density is this percentile of the reference bins: low
/// enough to step around carriers nobody announced.
const NOISE_PERCENTILE: f64 = 0.2;

/// The standard normal quantile of [`NOISE_PERCENTILE`].
const NOISE_PERCENTILE_Z: f64 = -0.8416;

/// Where the band's bins fall in the channelizer's FFT and in the rows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SpectrumLayout {
    /// FFT length N.
    block_len: usize,
    /// Bin spacing Δ = Fs/N, hertz.
    bin_hz: f64,
    /// Signed index (k·Δ from the centre) of the first band bin.
    first_bin: i64,
    /// Bins in the usable band.
    bins: usize,
    /// Columns of a row.
    columns: usize,
    /// Bins per column.
    bins_per_column: usize,
    /// Band bins left out below the first column (the remainder of the
    /// split, half below and half above).
    trim_low: usize,
}

impl SpectrumLayout {
    /// The layout of the usable `band` of a channelizer with `block_len`
    /// FFT bins at `sample_rate` hertz.
    pub(crate) fn new(sample_rate: f64, block_len: usize, band: &UsableBand) -> Self {
        let bin_hz = sample_rate / block_len as f64;
        let half = (band.edge_hz() / bin_hz).floor() as i64;
        let half = half.min(block_len as i64 / 2 - 1).max(0);
        let bins = (2 * half + 1) as usize;
        let columns = bins.min(MAX_COLUMNS);
        let bins_per_column = bins / columns;
        let trim_low = (bins - bins_per_column * columns) / 2;
        Self {
            block_len,
            bin_hz,
            first_bin: -half,
            bins,
            columns,
            bins_per_column,
            trim_low,
        }
    }

    /// The rows' axis for a radio tuned to `center`.
    pub(crate) fn axis(&self, center: Frequency) -> SpectrumAxis {
        let first_bin = self.first_bin + self.trim_low as i64;
        SpectrumAxis {
            first_hz: center.hz() as f64 + (first_bin as f64 - 0.5) * self.bin_hz,
            column_hz: self.bins_per_column as f64 * self.bin_hz,
            columns: self.columns as u32,
            min_dbfs_hz: MIN_DBFS_HZ,
            step_db: STEP_DB,
            interval_ms: ROW_INTERVAL_MS,
        }
    }

    /// Bin spacing, hertz.
    #[cfg(test)]
    pub(crate) fn bin_hz(&self) -> f64 {
        self.bin_hz
    }

    /// Offset from the centre of band bin `index`, hertz.
    fn offset_hz(&self, index: usize) -> f64 {
        (self.first_bin + index as i64) as f64 * self.bin_hz
    }

    /// FFT bin of band bin `index`.
    fn fft_bin(&self, index: usize) -> usize {
        (self.first_bin + index as i64).rem_euclid(self.block_len as i64) as usize
    }
}

/// Sums of windowed bin power over some spectra.
#[derive(Debug, Clone, Default)]
struct PowerSums {
    /// Σ|Xh[k]|² per band bin.
    sum: Vec<f64>,
    /// Spectra summed.
    spectra: u32,
}

impl PowerSums {
    fn new(bins: usize) -> Self {
        Self {
            sum: vec![0.0; bins],
            spectra: 0,
        }
    }

    fn add(&mut self, other: &Self) {
        for (sum, value) in self.sum.iter_mut().zip(&other.sum) {
            *sum += value;
        }
        self.spectra += other.spectra;
    }

    fn clear(&mut self) {
        self.sum.fill(0.0);
        self.spectra = 0;
    }
}

/// The usable band's power spectral density, averaged per row and per
/// second.
#[derive(Debug, Clone)]
pub(crate) struct BandSpectrum {
    layout: SpectrumLayout,
    /// PSD per |Xh|², 1/(3/8·N²·Δ): 0 dBFS is `|x|²` of 1.0.
    scale: f64,
    /// The row being summed.
    row: PowerSums,
    /// The second being summed: the rows taken in it.
    second: PowerSums,
}

impl BandSpectrum {
    /// An empty spectrum of `layout`.
    pub(crate) fn new(layout: SpectrumLayout) -> Self {
        let n = layout.block_len as f64;
        let scale = 1.0 / (HANN_POWER_GAIN * n * n * layout.bin_hz);
        let bins = layout.bins;
        Self {
            layout,
            scale,
            row: PowerSums::new(bins),
            second: PowerSums::new(bins),
        }
    }

    /// Add one block's spectrum (the channelizer's N-point FFT), Hann
    /// windowed: Xh[k] = X[k]/2 − (X[k−1] + X[k+1])/4.
    pub(crate) fn add_block(&mut self, spectrum: &[Complex<f32>]) {
        let n = spectrum.len();
        // The layout is made for the channelizer's own N (`SignalControl`).
        debug_assert_eq!(n, self.layout.block_len, "spectrum of another channelizer");
        if n != self.layout.block_len {
            return;
        }
        for (index, sum) in self.row.sum.iter_mut().enumerate() {
            let k = self.layout.fft_bin(index);
            let below = spectrum[(k + n - 1) % n];
            let above = spectrum[(k + 1) % n];
            let windowed = spectrum[k] * 0.5 - (below + above) * 0.25;
            *sum += f64::from(windowed.norm_sqr());
        }
        self.row.spectra += 1;
    }

    /// The row summed so far as levels per column, or `None` with no
    /// spectrum in it. The row's sums move on to the second's.
    pub(crate) fn take_row(&mut self) -> Option<Vec<u8>> {
        if self.row.spectra == 0 {
            return None;
        }
        let per_spectrum = self.scale / f64::from(self.row.spectra);
        let layout = &self.layout;
        let start = layout.trim_low;
        let levels = self.row.sum[start..start + layout.columns * layout.bins_per_column]
            .chunks(layout.bins_per_column)
            .map(|column| {
                let psd = column.iter().sum::<f64>() * per_spectrum / column.len() as f64;
                level(psd)
            })
            .collect();
        self.second.add(&self.row);
        self.row.clear();
        Some(levels)
    }

    /// The second's mean PSD per bin, or `None` with no spectrum in it.
    pub(crate) fn take_second(&mut self) -> Option<SecondSpectrum> {
        if self.second.spectra == 0 {
            return None;
        }
        let per_spectrum = self.scale / f64::from(self.second.spectra);
        let psd = self
            .second
            .sum
            .iter()
            .map(|sum| sum * per_spectrum)
            .collect();
        let spectra = self.second.spectra;
        self.second.clear();
        Some(SecondSpectrum {
            layout: self.layout.clone(),
            psd,
            spectra,
        })
    }

    /// Forget everything summed.
    pub(crate) fn clear(&mut self) {
        self.row.clear();
        self.second.clear();
    }
}

/// A PSD (linear, per hertz) as a spectrum level, clamped to 0..=255.
fn level(psd: f64) -> u8 {
    if psd <= 0.0 {
        return 0;
    }
    let level = ((10.0 * psd.log10() - MIN_DBFS_HZ) / STEP_DB).round();
    // Clamped to 0..=255, so the cast is exact.
    level.clamp(0.0, MAX_LEVEL) as u8
}

/// A second's mean PSD over the usable band.
#[derive(Debug, Clone)]
pub(crate) struct SecondSpectrum {
    layout: SpectrumLayout,
    /// Mean PSD per band bin, `|x|²` per hertz.
    psd: Vec<f64>,
    /// Spectra averaged (K).
    spectra: u32,
}

/// A channel's spectral measurement over a second.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Spectral {
    /// Power within ±6 kHz of the carrier, signal plus noise, `|x|²`.
    pub power: f64,
    /// Noise density around the carrier, `|x|²` per hertz; `None` with
    /// too few reference bins.
    pub noise_density: Option<f64>,
    /// Width of the band `power` sums, hertz.
    pub band_hz: f64,
}

impl Spectral {
    /// Signal power: `power` less the noise in its band, `|x|²`.
    pub(crate) fn carrier_power(&self) -> Option<f64> {
        Some(self.power - self.noise_density? * self.band_hz)
    }
}

impl SecondSpectrum {
    /// The carrier `offset_hz` from the centre (as tapped: nominal plus
    /// the LO correction); `channels` are the offsets of every known
    /// channel, which are no reference for the noise.
    pub(crate) fn measure(&self, offset_hz: f64, channels: &[f64]) -> Spectral {
        let mut power = 0.0;
        let mut band_bins = 0;
        let mut reference = Vec::new();
        for (index, &psd) in self.psd.iter().enumerate() {
            let frequency = self.layout.offset_hz(index);
            let distance = (frequency - offset_hz).abs();
            if distance <= CHANNEL_POWER_HALF_WIDTH_HZ {
                power += psd;
                band_bins += 1;
            } else if is_reference(frequency, distance, channels) {
                reference.push(psd);
            }
        }
        let bin_hz = self.layout.bin_hz;
        Spectral {
            power: power * bin_hz,
            noise_density: noise_density(&mut reference, self.spectra),
            band_hz: f64::from(band_bins) * bin_hz,
        }
    }
}

/// Whether a bin at `frequency` (offset from the centre), `distance` from
/// the carrier measured, is a noise reference for it.
fn is_reference(frequency: f64, distance: f64, channels: &[f64]) -> bool {
    (REFERENCE_INNER_HZ..=REFERENCE_OUTER_HZ).contains(&distance)
        && frequency.abs() > DC_EXCLUSION_HZ
        && channels
            .iter()
            .all(|channel| (frequency - channel).abs() > CHANNEL_EXCLUSION_HZ)
}

/// The noise density of reference bins averaged over `spectra` spectra:
/// their 20th percentile, over that percentile's bias for a mean of
/// `spectra` exponential powers (Gamma(K)/K, Wilson–Hilferty).
fn noise_density(reference: &mut [f64], spectra: u32) -> Option<f64> {
    if reference.len() < MIN_REFERENCE_BINS || spectra == 0 {
        return None;
    }
    reference.sort_by(f64::total_cmp);
    let index = (NOISE_PERCENTILE * (reference.len() - 1) as f64).round() as usize;
    let k = f64::from(spectra);
    let spread = 1.0 / (9.0 * k);
    let bias = (1.0 - spread + NOISE_PERCENTILE_Z * spread.sqrt()).powi(3);
    Some(reference[index] / bias)
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use rand_distr::{Distribution, Normal};

    use super::*;
    use crate::dsp::channelizer::Channelizer;
    use crate::dsp::cqpsk_mod::cqpsk_modulate;
    use crate::p25::types::Dibit;
    use crate::params::ReceiverParams;
    use crate::sdr::passband::Passband;

    /// Wideband rate of the tests: N = 512, Δ = 187.5 Hz.
    const RATE: u32 = 96_000;

    fn channelizer() -> Channelizer {
        Channelizer::new(RATE, &ReceiverParams::production().decimation).unwrap()
    }

    fn layout() -> SpectrumLayout {
        let channelizer = channelizer();
        let band = UsableBand::new(RATE, Passband::Flat);
        SpectrumLayout::new(f64::from(RATE), channelizer.last_spectrum().len(), &band)
    }

    /// `signal` through a channelizer, every [`BLOCK_STRIDE`]th block into
    /// a spectrum; the rows taken and the second.
    fn analyse(signal: &[Complex<f32>]) -> (Vec<Vec<u8>>, SecondSpectrum) {
        let mut channelizer = channelizer();
        let mut spectrum = BandSpectrum::new(layout());
        let mut blocks = 0u64;
        let mut rows = Vec::new();
        for &sample in signal {
            if channelizer.push(sample) {
                blocks += 1;
                if blocks.is_multiple_of(BLOCK_STRIDE) {
                    spectrum.add_block(channelizer.last_spectrum());
                }
            }
        }
        rows.extend(spectrum.take_row());
        (rows, spectrum.take_second().unwrap())
    }

    fn tone(offset_hz: f64, dbfs: f64, samples: usize) -> Vec<Complex<f32>> {
        let amplitude = 10f64.powf(dbfs / 20.0);
        (0..samples)
            .map(|n| {
                let phase = std::f64::consts::TAU * offset_hz * n as f64 / f64::from(RATE);
                Complex::new(
                    (amplitude * phase.cos()) as f32,
                    (amplitude * phase.sin()) as f32,
                )
            })
            .collect()
    }

    /// Complex white noise of power `power` (`|x|²`).
    fn noise(power: f64, samples: usize, seed: u64) -> Vec<Complex<f32>> {
        let mut rng = StdRng::seed_from_u64(seed);
        let normal = Normal::new(0.0, (power / 2.0).sqrt() as f32).unwrap();
        (0..samples)
            .map(|_| Complex::new(normal.sample(&mut rng), normal.sample(&mut rng)))
            .collect()
    }

    fn add(signals: &[Vec<Complex<f32>>]) -> Vec<Complex<f32>> {
        let length = signals.iter().map(Vec::len).min().unwrap_or(0);
        (0..length)
            .map(|n| signals.iter().map(|signal| signal[n]).sum())
            .collect()
    }

    /// Random-data CQPSK of power `power` at `offset_hz`.
    fn cqpsk(offset_hz: f64, power: f64, samples: usize, seed: u64) -> Vec<Complex<f32>> {
        let mut rng = StdRng::seed_from_u64(seed);
        let symbols = samples / 20 + 1;
        let dibits: Vec<Dibit> = (0..symbols)
            .map(|_| Dibit::new(rand::Rng::random_range(&mut rng, 0..4)))
            .collect();
        let baseband = cqpsk_modulate(&dibits, 20, 0.2);
        let measured: f64 = baseband
            .iter()
            .map(|x| f64::from(x.norm_sqr()))
            .sum::<f64>()
            / baseband.len() as f64;
        let gain = (power / measured).sqrt();
        let carrier = tone(offset_hz, 0.0, samples);
        baseband
            .iter()
            .zip(carrier)
            .map(|(x, c)| x * c * gain as f32)
            .collect()
    }

    fn db(power: f64) -> f64 {
        10.0 * power.log10()
    }

    #[test]
    fn layout_covers_the_usable_band() {
        let layout = layout();
        let band = UsableBand::new(RATE, Passband::Flat);
        assert_eq!(layout.bin_hz(), 187.5);
        assert!(layout.bins <= MAX_COLUMNS);
        assert_eq!(layout.columns, layout.bins);
        let axis = layout.axis(Frequency::from_hz(851_000_000));
        let top = axis.first_hz + f64::from(axis.columns) * axis.column_hz;
        assert!((851_000_000.0 - axis.first_hz - band.edge_hz()).abs() < 187.5);
        assert!((top - 851_000_000.0 - band.edge_hz()).abs() < 187.5);
    }

    #[test]
    fn wide_bands_fold_bins_into_columns() {
        let band = UsableBand::new(6_000_000, Passband::Flat);
        let layout = SpectrumLayout::new(6e6, 32_000, &band);
        assert_eq!(layout.columns, MAX_COLUMNS);
        assert_eq!(layout.bins_per_column, layout.bins / MAX_COLUMNS);
        let used = layout.columns * layout.bins_per_column;
        assert!(layout.trim_low <= (layout.bins - used).div_ceil(2));
    }

    #[test]
    fn a_tone_lands_in_its_column_with_its_power() {
        for offset in [-20_062.5, 9_000.0] {
            let (rows, second) = analyse(&tone(offset, -30.0, RATE as usize));
            let row = &rows[0];
            let axis = layout().axis(Frequency::from_hz(0));
            let column = ((offset - axis.first_hz) / axis.column_hz) as usize;
            let peak = (0..row.len()).max_by_key(|&index| row[index]).unwrap();
            assert!(peak.abs_diff(column) <= 1, "{offset}: {peak} vs {column}");
            let power = second.measure(offset, &[]).power;
            assert!((db(power) + 30.0).abs() < 0.2, "{offset}: {}", db(power));
        }
    }

    #[test]
    fn white_noise_reads_its_density() {
        let power = 1e-4;
        let (rows, second) = analyse(&noise(power, 2 * RATE as usize, 1));
        let density = power / f64::from(RATE);
        let measured = second.measure(10_000.0, &[]).noise_density.unwrap();
        assert!((db(measured) - db(density)).abs() < 0.3, "{}", db(measured));
        let expected = ((db(density) - MIN_DBFS_HZ) / STEP_DB).round();
        let median = {
            let mut row = rows[0].clone();
            row.sort_unstable();
            f64::from(row[row.len() / 2])
        };
        assert!((median - expected).abs() <= 3.0, "{median} vs {expected}");
    }

    #[test]
    fn levels_clamp_at_both_ends() {
        assert_eq!(level(0.0), 0);
        assert_eq!(level(1e-30), 0);
        assert_eq!(level(1.0), 255);
        assert_eq!(level(10f64.powf(-12.0)), 60);
    }

    /// Es/N0 of a CQPSK carrier of power `power` in white noise of
    /// density `density`: C/(N0·4800).
    fn snr_db(spectral: &Spectral) -> f64 {
        db(spectral.carrier_power().unwrap() / (spectral.noise_density.unwrap() * 4_800.0))
    }

    #[test]
    fn snr_reads_es_over_n0() {
        let carrier = 1e-3;
        for target in [10.0, 20.0, 30.0] {
            let density = carrier / (4_800.0 * 10f64.powf(target / 10.0));
            let samples = 2 * RATE as usize;
            let signal = add(&[
                cqpsk(12_500.0, carrier, samples, 2),
                noise(density * f64::from(RATE), samples, 3),
            ]);
            let (_, second) = analyse(&signal);
            let measured = snr_db(&second.measure(12_500.0, &[12_500.0]));
            assert!((measured - target).abs() < 1.0, "{target}: {measured}");
        }
    }

    #[test]
    fn unknown_carriers_on_half_the_reference_do_not_raise_the_noise() {
        let carrier = 1e-3;
        let density = carrier / (4_800.0 * 100.0);
        let samples = 2 * RATE as usize;
        let mut signals = vec![
            cqpsk(0.0, carrier, samples, 4),
            noise(density * f64::from(RATE), samples, 5),
        ];
        for (index, offset) in [-31_250.0, -18_750.0, 18_750.0, 31_250.0, 25_000.0]
            .into_iter()
            .enumerate()
        {
            signals.push(cqpsk(offset, carrier, samples, 10 + index as u64));
        }
        let (_, second) = analyse(&add(&signals));
        let measured = snr_db(&second.measure(0.0, &[0.0]));
        assert!((measured - 20.0).abs() < 1.0, "{measured}");
    }

    #[test]
    fn too_few_reference_bins_give_no_noise() {
        let (_, second) = analyse(&noise(1e-4, RATE as usize, 6));
        let everywhere: Vec<f64> = (-8..=8).map(|n| f64::from(n) * 6_250.0).collect();
        assert_eq!(second.measure(0.0, &everywhere).noise_density, None);
    }
}
