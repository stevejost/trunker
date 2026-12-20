//! Fast-convolution channelizer (#145): one FFT of the wideband stream
//! per block, from which every channel (control and voice) takes its own
//! bins and turns them into its 24 kHz IF.
//!
//! The per-channel DDC it replaces shifted every channel to 0 Hz with an
//! NCO and ran the decimation cascade on it at the full input rate, so its
//! cost grew with the number of channels (about 28 ns per input sample per
//! channel at 6 MS/s, 0.17 of a core each). Here the full-rate work is one
//! FFT per block for the whole band; a channel costs a few hundred bins, a
//! 128-point inverse FFT and a phase rotation at the IF rate.
//!
//! The output is the DDC's, computed another way: the same filter, the
//! same decimation, the same phase, to within 1e-4 of the signal's RMS
//! (float rounding and the −120 dB fold floor). Only the instant within
//! each D input samples at which the IF is sampled differs (n = mD here,
//! mD − 1 in the DDC), and each block's IF arrives when the block is
//! complete: L / Fs later, 4.5 ms at 6 MS/s and 5.0 ms at 2.4 MS/s, on
//! top of the filter's own delay, which the DDC had too. The input's last
//! partial block is not filtered: up to L − 1 samples at the end of a
//! file (about 5 ms) are not decoded, where the DDC decoded all but the
//! last D − 1.
//!
//! The forward and inverse FFTs are rustfft's, whose planner picks SIMD
//! kernels for the CPU at run time (AVX and FMA, SSE4.1, NEON or scalar).
//! Their rounding differs, so a decode is byte for byte repeatable on one
//! machine, but another CPU may differ in the last bits of the IF and so
//! in a few marginal frames: the gold digests are those of an x86_64
//! host with AVX and FMA.
//!
//! # Method (overlap-save)
//!
//! With input rate Fs = D × 24 kHz, a block is N = D × M samples: V
//! samples of history and L = N − V new ones. Its N-point spectrum U is
//! computed once. A channel f_c hertz from the centre is centred on bin
//! k_c = round(f_c / Δ), Δ = Fs / N = 24 kHz / M:
//!
//! - **Filter.** The channel filter h is the DDC's decimation cascade
//!   ([`DecimationConfig`]) as one filter of P taps at the input rate (by
//!   the noble identity the cascade *is* that filter followed by
//!   decimation), so the receive response is unchanged, including the
//!   droop that is part of a good cascade with the CQPSK receive filter
//!   (#164, #165). The channel's weights are the N-point DFT of h shifted
//!   to f_c exactly (h modulated by the residual δ = f_c − k_c·Δ), so the
//!   filter is centred on the channel, not on its nearest bin.
//! - **Overlap.** With V ≥ P − 1 the block's circular convolution equals
//!   the linear one on its last L samples, which are the ones kept. L is a
//!   multiple of D, so every block yields L / D IF samples.
//! - **Decimation.** Keeping every D-th sample folds the spectrum onto M
//!   bins (24 kHz): bin k_c + r adds into slot r mod M of an M-point
//!   inverse FFT. Only the bins where the filter is above −120 dB
//!   ([`FOLD_FLOOR`]) are folded; the rest would add nothing. That is
//!   ±36 kHz at 6 MS/s; at 2.4 MS/s it is ±252 kHz, because the cascade
//!   there has images around ±240 kHz that its first stage leaves at
//!   −75 dB, and the DDC folded those in too.
//! - **Phase.** The inverse FFT leaves the channel at δ and restarts the
//!   phase of the k_c·Δ shift every block. A rotation per IF sample puts
//!   both right: the output is exp(−j2π·f_c·n / Fs)·(h ∗ x)[n] at
//!   n = b·L + m·D (block b, IF sample m), as the NCO and cascade
//!   computed it. The phase at a block's start is f_c·b·L / Fs turns =
//!   k_c·b·L / N + δ·b·L / Fs: the first part is computed exactly in
//!   integers and the second is small, so the phase stays continuous
//!   from block to block (to about 1e-7 turns after a year live).
//!
//! The derivation: with C = U·H, the block's circular convolution at its
//! valid samples is
//!
//! ```text
//! c[V + mD] = exp(j2π·k_c·m/M) · Σ_r C[k_c + r]·exp(j2π(k_c + r)V/N)/N · exp(j2π·r·m/M)
//! ```
//!
//! and exp(j2π·r·m/M) depends on r mod M only, so the sum is an
//! unnormalised M-point inverse FFT of the folded bins. The factor
//! exp(j2π(k_c + r)V/N)/N goes into the weights once.
//!
//! The global LO correction (#162) is part of the channel's offset: the
//! caller tunes a channel to its nominal offset plus the LO error there,
//! and the bin choice and the rotation apply it.
//!
//! # DC blocker
//!
//! Before a sample goes into a block, [`IqDcBlocker`] removes the
//! receiver's own DC from it (#169): every source's samples pass through
//! here, and a channel tuned to the capture's centre has that DC on its
//! carrier. The blocker is the only thing ahead of the filter bank; the
//! equivalence with the DDC above is the filter bank's, and its tests
//! feed the bank directly.

use std::f64::consts::TAU;
use std::sync::Arc;

use num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::dsp::dc_block::{IQ_DC_BLOCK_CORNER_HZ, IqDcBlocker};
use crate::params::DecimationParams;
use crate::pipeline::{CHANNEL_RATE, DecimationConfig, DecimationError};

/// Fewest bins in a channel's IF (M): 128, a bin spacing of 187.5 Hz.
/// Every count gives the same output; this one keeps a block short
/// (4.5 ms of new samples at 6 MS/s) while the overlap stays a small
/// share of it (15% at 6 MS/s, 5% at 2.4 MS/s).
const MIN_CHANNEL_BINS: usize = 128;

/// Filter response, relative to 0 Hz, below which a bin is not folded
/// into a channel's IF: −120 dB.
const FOLD_FLOOR: f32 = 1e-6;

/// The overlap in IF samples, and the channel bins M, of a channelizer
/// whose channel filter has `taps` taps at `decimation` input samples per
/// IF sample: blocks of at least twice the overlap.
fn block_shape(taps: usize, decimation: usize) -> (usize, usize) {
    let overlap_if = (taps - 1).div_ceil(decimation);
    let channel_bins = (2 * overlap_if).next_power_of_two().max(MIN_CHANNEL_BINS);
    (overlap_if, channel_bins)
}

/// The shared half of the channelizer: the blocks of the wideband stream
/// and their spectra.
pub struct Channelizer {
    /// Removes the receiver's DC from each sample before it is blocked.
    dc_blocker: IqDcBlocker,
    /// Input sample rate, hertz.
    sample_rate: f64,
    /// Input samples per IF sample (D).
    decimation: usize,
    /// Slots of a channel's inverse FFT (M).
    channel_bins: usize,
    /// Bins folded into a channel's IF: an odd number of M, or all N.
    folded_bins: usize,
    /// New input samples per block (L), a multiple of `decimation`.
    new_per_block: usize,
    /// The channel filter at the input rate (h), unit gain at 0 Hz.
    prototype: Vec<f32>,
    /// N-point forward FFT.
    forward: Arc<dyn Fft<f32>>,
    /// M-point inverse FFT, shared by every channel.
    inverse: Arc<dyn Fft<f32>>,
    /// The block being filled: N − L samples of history, then the new
    /// samples.
    window: Vec<Complex<f32>>,
    /// New samples in `window` so far.
    filled: usize,
    /// Spectrum of the last complete block.
    spectrum: Vec<Complex<f32>>,
    /// Scratch space of the forward FFT.
    scratch: Vec<Complex<f32>>,
    /// Blocks completed so far.
    blocks: u64,
}

impl Channelizer {
    /// A channelizer for input at `sample_rate` (hertz, a multiple of
    /// 24 kHz) whose channel filter is the decimation cascade `params`
    /// describes.
    pub fn new(sample_rate: u32, params: &DecimationParams) -> Result<Self, DecimationError> {
        let config = DecimationConfig::compute_with(sample_rate, CHANNEL_RATE, params)?;
        let prototype = cascade_impulse_response(&config);
        let decimation = config.total_decimation();
        let (overlap_if, channel_bins) = block_shape(prototype.len(), decimation);
        let block_len = decimation * channel_bins;
        let mut planner = FftPlanner::new();
        let forward = planner.plan_fft_forward(block_len);
        let inverse = planner.plan_fft_inverse(channel_bins);
        let scratch = vec![Complex::default(); forward.get_inplace_scratch_len()];
        let sample_rate = f64::from(sample_rate);
        let response = shifted_response(&prototype, forward.as_ref(), sample_rate, 0.0);
        Ok(Self {
            dc_blocker: IqDcBlocker::new(sample_rate, IQ_DC_BLOCK_CORNER_HZ),
            sample_rate,
            decimation,
            channel_bins,
            folded_bins: bins_to_fold(&response, channel_bins),
            new_per_block: decimation * (channel_bins - overlap_if),
            prototype,
            forward,
            inverse,
            window: vec![Complex::default(); block_len],
            filled: 0,
            spectrum: vec![Complex::default(); block_len],
            scratch,
            blocks: 0,
        })
    }

    /// The FFT length N of the channelizer [`new`](Self::new) builds for
    /// `sample_rate` and `params`, without building it.
    pub fn block_len(
        sample_rate: u32,
        params: &DecimationParams,
    ) -> Result<usize, DecimationError> {
        let config = DecimationConfig::compute_with(sample_rate, CHANNEL_RATE, params)?;
        let decimation = config.total_decimation();
        let (_, channel_bins) = block_shape(cascade_impulse_response(&config).len(), decimation);
        Ok(decimation * channel_bins)
    }

    /// Add one wideband sample, its DC removed. Returns `true` when it
    /// completes a block, whose spectrum the channels'
    /// [`ChannelTap::extract`] then read.
    #[inline]
    pub fn push(&mut self, sample: Complex<f32>) -> bool {
        let sample = self.dc_blocker.process(sample);
        self.push_to_filter_bank(sample)
    }

    /// [`push`](Self::push) without the DC blocker: the sample goes
    /// straight into the block.
    #[inline]
    fn push_to_filter_bank(&mut self, sample: Complex<f32>) -> bool {
        let overlap = self.window.len() - self.new_per_block;
        self.window[overlap + self.filled] = sample;
        self.filled += 1;
        if self.filled < self.new_per_block {
            return false;
        }
        self.spectrum.copy_from_slice(&self.window);
        self.forward
            .process_with_scratch(&mut self.spectrum, &mut self.scratch);
        self.window.copy_within(self.new_per_block.., 0);
        self.filled = 0;
        self.blocks += 1;
        true
    }

    /// The channel `offset_hz` hertz from the centre (its nominal offset
    /// plus any LO correction), ready to extract from the next block.
    pub fn tap(&self, offset_hz: f64) -> ChannelTap {
        ChannelTap::new(self, offset_hz)
    }

    /// Input samples per block (L): a block's IF covers this many.
    pub fn samples_per_block(&self) -> usize {
        self.new_per_block
    }

    /// IF samples each channel gets per block (L / D).
    pub fn if_samples_per_block(&self) -> usize {
        self.new_per_block / self.decimation
    }

    /// Whether a block has been completed, so a tap can extract one.
    pub fn has_block(&self) -> bool {
        self.blocks > 0
    }

    /// Input samples per IF sample (D).
    pub fn decimation(&self) -> usize {
        self.decimation
    }

    /// The N-point forward FFT of the last complete block, unnormalised:
    /// bin k is k·Fs/N hertz from the centre (k ≥ N/2 below it).
    pub fn last_spectrum(&self) -> &[Complex<f32>] {
        &self.spectrum
    }

    /// Input sample rate, hertz.
    pub fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Index (from 0) of the first input sample of the last complete
    /// block: IF sample m of that block is the filter output at input
    /// sample `block_start() + m·D`.
    pub fn block_start(&self) -> u64 {
        self.last_block() * self.new_per_block as u64
    }

    /// Index (from 0) of the last complete block.
    fn last_block(&self) -> u64 {
        self.blocks.saturating_sub(1)
    }

    /// Slots of a channel's inverse FFT (M).
    #[cfg(test)]
    fn channel_bins(&self) -> usize {
        self.channel_bins
    }

    /// The channel filter at the input rate, unit gain at 0 Hz.
    #[cfg(test)]
    pub(crate) fn prototype(&self) -> &[f32] {
        &self.prototype
    }
}

/// The N-point DFT (`forward`) of the channel filter `prototype` at
/// `sample_rate` hertz, shifted by `residual_hz`: h[j]·exp(j2π·δ·j / Fs),
/// zero-padded to the block length.
fn shifted_response(
    prototype: &[f32],
    forward: &dyn Fft<f32>,
    sample_rate: f64,
    residual_hz: f64,
) -> Vec<Complex<f32>> {
    let step = TAU * residual_hz / sample_rate;
    let mut response = vec![Complex::default(); forward.len()];
    for (j, (out, &tap)) in response.iter_mut().zip(prototype).enumerate() {
        *out = to_f32(Complex::from_polar(f64::from(tap), step * j as f64));
    }
    let mut scratch = vec![Complex::default(); forward.get_inplace_scratch_len()];
    forward.process_with_scratch(&mut response, &mut scratch);
    response
}

/// The bins a channel folds, given the filter's unshifted `response`
/// over the block: the `channel_bins` (M) around it, and M more on each
/// side until the filter is below [`FOLD_FLOOR`]; at most all N.
fn bins_to_fold(response: &[Complex<f32>], channel_bins: usize) -> usize {
    let block_len = response.len();
    let widest = (0..block_len / 2)
        .filter(|&r| {
            response[r].norm() > FOLD_FLOOR || response[block_len - 1 - r].norm() > FOLD_FLOOR
        })
        .max()
        .unwrap_or(0)
        + 1;
    let windows_each_side = widest
        .saturating_sub(channel_bins / 2)
        .div_ceil(channel_bins);
    ((2 * windows_each_side + 1) * channel_bins).min(block_len)
}

/// One bin of the spectrum a channel folds into its IF.
struct FoldedBin {
    /// Index of the bin in the block's spectrum.
    bin: usize,
    /// Slot of the channel's inverse FFT it adds into.
    slot: usize,
    /// The channel filter there, times the overlap phase and the 1/N of
    /// the inverse transform.
    weight: Complex<f32>,
}

/// One channel's half of the channelizer: its bins, weights and phase.
pub struct ChannelTap {
    /// Offset of the channel from the centre, hertz.
    #[cfg(test)]
    offset_hz: f64,
    /// The bins folded into the channel's IF.
    bins: Vec<FoldedBin>,
    /// k_c·L mod N: the whole turns of the k_c·Δ shift per block, in
    /// N-ths of a turn (exact).
    bin_phase_per_block: u64,
    /// Block length (N).
    block_len: u64,
    /// The residual δ's turns per block, δ·L / Fs.
    residual_turns_per_block: f64,
    /// The residual δ's turns per IF sample, δ·D / Fs.
    residual_turns_per_sample: f64,
    inverse: Arc<dyn Fft<f32>>,
    work: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    /// IF samples per block, copied from the channelizer.
    if_per_block: usize,
}

impl ChannelTap {
    /// The tap of the channel `offset_hz` from the centre of `channelizer`.
    fn new(channelizer: &Channelizer, offset_hz: f64) -> Self {
        let block_len = channelizer.spectrum.len() as i64;
        let slots = channelizer.channel_bins as i64;
        let sample_rate = channelizer.sample_rate;
        let bin_hz = sample_rate / block_len as f64;
        let centre_bin = (offset_hz / bin_hz).round() as i64;
        let residual_hz = offset_hz - centre_bin as f64 * bin_hz;
        let response = shifted_response(
            &channelizer.prototype,
            channelizer.forward.as_ref(),
            sample_rate,
            residual_hz,
        );
        let new_per_block = channelizer.new_per_block as i64;
        let overlap = block_len - new_per_block;
        let half = channelizer.folded_bins as i64 / 2;
        let bins = (-half..channelizer.folded_bins as i64 - half)
            .map(|r| {
                // exp(j2π(k_c + r)V/N), from an exact integer phase.
                let turns = ((centre_bin + r) * overlap).rem_euclid(block_len) as f64;
                let overlap_phase =
                    Complex::from_polar(1.0 / block_len as f64, TAU * turns / block_len as f64);
                let filter = response[r.rem_euclid(block_len) as usize];
                FoldedBin {
                    bin: (centre_bin + r).rem_euclid(block_len) as usize,
                    slot: r.rem_euclid(slots) as usize,
                    weight: to_f32(to_f64(filter) * overlap_phase),
                }
            })
            .collect();
        let inverse = Arc::clone(&channelizer.inverse);
        let scratch = vec![Complex::default(); inverse.get_inplace_scratch_len()];
        Self {
            #[cfg(test)]
            offset_hz,
            bins,
            bin_phase_per_block: (centre_bin * new_per_block).rem_euclid(block_len) as u64,
            block_len: block_len as u64,
            residual_turns_per_block: residual_hz * new_per_block as f64 / sample_rate,
            residual_turns_per_sample: residual_hz * channelizer.decimation as f64 / sample_rate,
            inverse,
            work: vec![Complex::default(); channelizer.channel_bins],
            scratch,
            if_per_block: channelizer.if_samples_per_block(),
        }
    }

    /// Append this channel's IF samples of the last complete block of
    /// `channelizer` (the one this tap was made from) to `out`:
    /// [`Channelizer::if_samples_per_block`] samples at 24 kHz.
    pub fn extract(&mut self, channelizer: &Channelizer, out: &mut Vec<Complex<f32>>) {
        self.work.fill(Complex::default());
        for folded in &self.bins {
            self.work[folded.slot] += channelizer.spectrum[folded.bin] * folded.weight;
        }
        self.inverse
            .process_with_scratch(&mut self.work, &mut self.scratch);
        // Phase of exp(−j2π·f_c·n/Fs) at the block's first sample, then
        // the residual's advance per IF sample, in turns.
        let start_turns = self.block_start_turns(channelizer.last_block());
        let rotated = self.work[..self.if_per_block]
            .iter()
            .enumerate()
            .map(|(m, &value)| {
                let turns = start_turns + m as f64 * self.residual_turns_per_sample;
                value * to_f32(Complex::from_polar(1.0, -TAU * turns))
            });
        out.extend(rotated);
    }

    /// The phase f_c·b·L / Fs of the channel's shift at the start of
    /// block b, in turns from 0 to 1: k_c·b·L / N exactly, plus
    /// δ·b·L / Fs (|δ| ≤ Δ/2), whose rounding error is about 1e-7 turns
    /// after a year of blocks (the absolute sample index cost 0.004 turns
    /// by then).
    fn block_start_turns(&self, block: u64) -> f64 {
        // Both factors are below N, so the product fits.
        let bin_turns = (self.bin_phase_per_block * (block % self.block_len)) % self.block_len;
        let residual_turns = (self.residual_turns_per_block * block as f64).rem_euclid(1.0);
        (bin_turns as f64 / self.block_len as f64 + residual_turns).rem_euclid(1.0)
    }

    /// Offset of the channel from the centre, hertz.
    #[cfg(test)]
    pub(crate) fn offset_hz(&self) -> f64 {
        self.offset_hz
    }
}

/// One channel of a wideband stream at the 24 kHz IF, for decoders that
/// follow a single channel (`p25 cc`, the bench).
pub struct SingleChannel {
    channelizer: Channelizer,
    tap: ChannelTap,
    if_samples: Vec<Complex<f32>>,
}

impl SingleChannel {
    /// The channel `offset_hz` from the centre of input at `sample_rate`,
    /// through the decimation cascade `params` describes.
    pub fn new(
        sample_rate: u32,
        offset_hz: f64,
        params: &DecimationParams,
    ) -> Result<Self, DecimationError> {
        let channelizer = Channelizer::new(sample_rate, params)?;
        let tap = channelizer.tap(offset_hz);
        Ok(Self {
            if_samples: Vec::with_capacity(channelizer.if_samples_per_block()),
            channelizer,
            tap,
        })
    }

    /// Add one wideband sample: the channel's IF samples of the block it
    /// completes, if it completes one, else nothing.
    #[inline]
    pub fn push(&mut self, sample: Complex<f32>) -> &[Complex<f32>] {
        self.if_samples.clear();
        if self.channelizer.push(sample) {
            self.tap.extract(&self.channelizer, &mut self.if_samples);
        }
        &self.if_samples
    }

    /// Input samples per IF sample (D).
    pub fn decimation(&self) -> usize {
        self.channelizer.decimation()
    }
}

/// The decimation cascade as one filter at the input rate: the stages'
/// taps convolved, each spread to the rate it runs at. By the noble
/// identity, filtering with it and keeping every D-th sample is the
/// cascade.
fn cascade_impulse_response(config: &DecimationConfig) -> Vec<f32> {
    let mut response = vec![1.0_f64];
    let mut stride = 1;
    for (filter, stage) in config.filters().iter().zip(&config.stages) {
        let taps = filter.coefficients();
        let mut next = vec![0.0; response.len() + (taps.len() - 1) * stride];
        for (k, &tap) in taps.iter().enumerate() {
            for (i, &value) in response.iter().enumerate() {
                next[i + k * stride] += f64::from(tap) * value;
            }
        }
        response = next;
        stride *= stage.decimation_factor;
    }
    response.into_iter().map(|value| value as f32).collect()
}

fn to_f32(z: Complex<f64>) -> Complex<f32> {
    Complex::new(z.re as f32, z.im as f32)
}

fn to_f64(z: Complex<f32>) -> Complex<f64> {
    Complex::new(f64::from(z.re), f64::from(z.im))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::cqpsk_rx_filter::CqpskRxFilter;
    use crate::dsp::filter;
    use crate::dsp::nco::Nco;

    const RATE_6M: u32 = 6_000_000;
    const RATE_2M4: u32 = 2_400_000;

    /// Channel offsets tried: off the bin grid on both sides, the RUSH1M
    /// control channel, and one bin from the centre.
    const OFFSETS_HZ: [f64; 3] = [-903_128.0, 853_450_000.0 - 852_771_968.0, 187.5];

    fn channelizer(sample_rate: u32) -> Channelizer {
        Channelizer::new(sample_rate, &DecimationParams::default()).unwrap()
    }

    /// Zero-phase magnitude of real taps at `hz` for `sample_rate`.
    fn magnitude(taps: &[f32], sample_rate: f64, hz: f64) -> f64 {
        let w = TAU * hz / sample_rate;
        let sum: Complex<f64> = taps
            .iter()
            .enumerate()
            .map(|(n, &tap)| Complex::from_polar(f64::from(tap), -w * n as f64))
            .sum();
        sum.norm()
    }

    /// Run `samples` through the filter bank (without the DC blocker) and
    /// one tap at `offset_hz`; all IF samples out.
    fn run(sample_rate: u32, offset_hz: f64, samples: &[Complex<f32>]) -> Vec<Complex<f32>> {
        let mut channelizer = channelizer(sample_rate);
        let mut tap = channelizer.tap(offset_hz);
        let mut out = Vec::new();
        for &sample in samples {
            if channelizer.push_to_filter_bank(sample) {
                tap.extract(&channelizer, &mut out);
            }
        }
        out
    }

    /// The same channel through the per-channel DDC (NCO and cascade).
    fn ddc(sample_rate: u32, offset_hz: f64, samples: &[Complex<f32>]) -> Vec<Complex<f32>> {
        let mut nco = Nco::new(offset_hz, f64::from(sample_rate));
        let mut filters = DecimationConfig::compute(sample_rate).unwrap().filters();
        samples
            .iter()
            .filter_map(|&s| filter::decimate(&mut filters, nco.shift(s)))
            .collect()
    }

    /// A unit complex tone at `hz`, `count` samples at `sample_rate`.
    fn tone(sample_rate: u32, hz: f64, count: usize) -> Vec<Complex<f32>> {
        (0..count)
            .map(|n| {
                let turns = (hz * n as f64 / f64::from(sample_rate)).rem_euclid(1.0);
                to_f32(Complex::from_polar(1.0, TAU * turns))
            })
            .collect()
    }

    /// Deterministic white noise, uniform in the unit square.
    fn noise(count: usize) -> Vec<Complex<f32>> {
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 40) as f32 / (1u64 << 24) as f32 - 0.5
        };
        (0..count).map(|_| Complex::new(next(), next())).collect()
    }

    #[test]
    fn block_sizes_at_the_supported_rates() {
        for (rate, decimation, new_per_block) in [
            (RATE_2M4, 100, 12_100),
            (RATE_6M, 250, 27_250),
            (48_000, 2, 2 * 103),
        ] {
            let channelizer = channelizer(rate);
            assert_eq!(channelizer.decimation(), decimation, "{rate}");
            assert_eq!(channelizer.channel_bins(), MIN_CHANNEL_BINS, "{rate}");
            assert_eq!(channelizer.samples_per_block(), new_per_block, "{rate}");
            let overlap = decimation * MIN_CHANNEL_BINS - new_per_block;
            assert!(overlap >= channelizer.prototype().len() - 1, "{rate}");
            let block_len = Channelizer::block_len(rate, &DecimationParams::default()).unwrap();
            assert_eq!(block_len, channelizer.last_spectrum().len(), "{rate}");
        }
    }

    /// The bins folded reach to where the filter is below the floor: at
    /// 2.4 MS/s that includes the cascade's images around ±240 kHz
    /// (−75 dB, its first stage's stopband), which the DDC folded in too.
    #[test]
    fn folding_reaches_the_filter_floor() {
        for rate in [RATE_2M4, RATE_6M, 48_000] {
            let channelizer = channelizer(rate);
            let folded = channelizer.folded_bins;
            let block_len = channelizer.decimation() * channelizer.channel_bins();
            let response = shifted_response(
                channelizer.prototype(),
                channelizer.forward.as_ref(),
                channelizer.sample_rate,
                0.0,
            );
            let outside = (folded / 2 + 1..block_len - folded / 2)
                .map(|k| response[k].norm())
                .fold(0.0_f32, f32::max);
            assert!(outside <= FOLD_FLOOR, "{rate}: {outside:e} outside");
            assert!(
                folded == block_len || (folded / MIN_CHANNEL_BINS) % 2 == 1,
                "{rate}: {folded}"
            );
        }
    }

    #[test]
    fn a_rate_that_is_not_a_multiple_of_the_if_is_refused() {
        let error = Channelizer::new(2_000_000, &DecimationParams::default()).err();
        assert!(matches!(error, Some(DecimationError::NotDivisible { .. })));
    }

    #[test]
    fn long_filters_get_longer_blocks() {
        let params = DecimationParams {
            primary_ref_taps: 4_001.0,
            ..DecimationParams::default()
        };
        let channelizer = Channelizer::new(RATE_6M, &params).unwrap();
        let block_len = channelizer.decimation() * channelizer.channel_bins();
        let overlap = block_len - channelizer.samples_per_block();
        assert!(channelizer.channel_bins() > MIN_CHANNEL_BINS);
        assert!(overlap >= channelizer.prototype().len() - 1);
        assert!(channelizer.samples_per_block() >= overlap);
    }

    /// The prototype is the cascade: unit gain, and a response that is
    /// the product of the stages' responses (the SIR guard in
    /// `cqpsk_rx_filter` evaluates it).
    #[test]
    fn the_prototype_is_the_cascade() {
        for rate in [RATE_2M4, RATE_6M] {
            let config = DecimationConfig::compute(rate).unwrap();
            let prototype = cascade_impulse_response(&config);
            let sum: f32 = prototype.iter().sum();
            assert!((sum - 1.0).abs() < 1e-5, "{rate}: gain {sum}");
            for hz in [0.0, 1_000.0, 2_880.0, 4_000.0, 6_000.0, 9_000.0, 12_000.0] {
                let stages: f64 = config
                    .filters()
                    .iter()
                    .zip(&config.stages)
                    .map(|(f, s)| magnitude(f.coefficients(), f64::from(s.input_rate), hz))
                    .product();
                let whole = magnitude(&prototype, f64::from(rate), hz);
                assert!(
                    (whole - stages).abs() < 1e-5,
                    "{rate} at {hz} Hz: {whole} vs {stages}"
                );
            }
        }
    }

    /// The channelizer's IF is the DDC's, sample for sample, on white
    /// noise (every frequency at once, aliases included). The DDC samples
    /// one input sample earlier (n = mD − 1), so the channelizer is given
    /// one leading zero; that sample also turns the NCO by f_c / Fs.
    #[test]
    fn the_if_is_the_ddcs() {
        for rate in [RATE_2M4, RATE_6M] {
            for offset_hz in OFFSETS_HZ {
                let input = noise(5 * channelizer(rate).samples_per_block());
                let delayed: Vec<Complex<f32>> = std::iter::once(Complex::default())
                    .chain(input.iter().copied())
                    .collect();
                let channelized = run(rate, offset_hz, &delayed);
                let reference = ddc(rate, offset_hz, &input);
                let turn = to_f32(Complex::from_polar(1.0, TAU * offset_hz / f64::from(rate)));
                let rms = (reference.iter().map(|s| s.norm_sqr()).sum::<f32>()
                    / reference.len() as f32)
                    .sqrt();
                for (m, (&ours, &theirs)) in channelized[1..].iter().zip(&reference).enumerate() {
                    let error = (ours * turn - theirs).norm() / rms;
                    assert!(
                        error < 1e-4,
                        "{rate} S/s, offset {offset_hz}: IF sample {m} off by {error:e} of RMS"
                    );
                }
            }
        }
    }

    /// For a tone the IF is the ideal one: the tone moved down by the
    /// offset, scaled by the filter and delayed by its (P − 1)/2 samples,
    /// with the phase continuous across blocks.
    #[test]
    fn a_tone_comes_out_scaled_delayed_and_continuous() {
        for rate in [RATE_2M4, RATE_6M] {
            let reference = channelizer(rate);
            let prototype = reference.prototype();
            let delay = (prototype.len() - 1) as f64 / 2.0;
            let decimation = reference.decimation() as f64;
            for (offset_hz, tone_hz) in OFFSETS_HZ.into_iter().zip([1_000.0, -2_345.6, 4_000.0]) {
                let input = tone(rate, offset_hz + tone_hz, 6 * reference.samples_per_block());
                let gain = magnitude(prototype, f64::from(rate), tone_hz);
                // The first block's filter starts on zeros.
                let out = run(rate, offset_hz, &input);
                for (m, &value) in out
                    .iter()
                    .enumerate()
                    .skip(reference.if_samples_per_block())
                {
                    let n = m as f64 * decimation;
                    let turns = (tone_hz * (n - delay) / f64::from(rate)).rem_euclid(1.0);
                    let error = (to_f64(value) - Complex::from_polar(gain, TAU * turns)).norm();
                    assert!(
                        error < 1e-5,
                        "{rate} S/s, offset {offset_hz}: IF sample {m} off by {error:e}"
                    );
                }
            }
        }
    }

    /// Mean power, dB, of `samples` after their first block, through the
    /// CQPSK receive filter `rx`.
    fn power_db(samples: &[Complex<f32>], skip: usize, rx: &[f32]) -> f64 {
        let filtered: Vec<Complex<f32>> = samples[skip..]
            .windows(rx.len())
            .map(|w| w.iter().zip(rx).map(|(&s, &t)| s * t).sum())
            .collect();
        let power: f64 = filtered.iter().map(|s| f64::from(s.norm_sqr())).sum();
        10.0 * (power / filtered.len() as f64).max(1e-30).log10()
    }

    /// Adjacent channels (12.5 and 25 kHz away), the frequencies the
    /// decimation folds onto the channel's passband (25 and −47 kHz alias
    /// onto ±1 kHz, 18.75 and 36 kHz onto its edges), the 2.4 MS/s
    /// cascade's image region (241 kHz), the channel's mirror image and
    /// far signals are rejected as by the DDC, and at least 80 dB below an
    /// on-channel tone after the receive filter.
    #[test]
    fn adjacent_and_out_of_band_signals_are_rejected_as_by_the_ddc() {
        let rx = CqpskRxFilter::Spec.coefficients();
        let offset_hz = OFFSETS_HZ[1];
        for rate in [RATE_2M4, RATE_6M] {
            let count = 6 * channelizer(rate).samples_per_block();
            let skip = channelizer(rate).if_samples_per_block();
            let level = |tone_hz: f64| {
                let input = tone(rate, offset_hz + tone_hz, count);
                let ours = power_db(&run(rate, offset_hz, &input), skip, &rx);
                let theirs = power_db(&ddc(rate, offset_hz, &input), skip, &rx);
                (ours, theirs)
            };
            let (on_channel, _) = level(0.0);
            for tone_hz in [
                12_500.0,
                -12_500.0,
                18_750.0,
                -25_000.0,
                25_000.0,
                36_000.0,
                -47_000.0,
                -100_000.0,
                241_000.0,
                -2.0 * offset_hz,
            ] {
                let (ours, theirs) = level(tone_hz);
                let (ours, theirs) = (ours - on_channel, theirs - on_channel);
                assert!(ours <= -80.0, "{rate} S/s, {tone_hz} Hz: {ours:.1} dB");
                assert!(
                    (ours - theirs).abs() < 0.5 || ours.max(theirs) < -120.0,
                    "{rate} S/s, {tone_hz} Hz: {ours:.1} dB, DDC {theirs:.1} dB"
                );
            }
        }
    }

    /// A single channel is the DC blocker, applied once, then the filter
    /// bank and its tap. The input runs past the blocker's warm-up (0.32 s,
    /// during which it passes samples unchanged) and carries a DC, so no
    /// blocker, or two, would give a different IF.
    #[test]
    fn a_single_channel_is_its_tap() {
        let rate = 48_000;
        let dc = Complex::new(0.2_f32, -0.1);
        let input: Vec<Complex<f32>> = noise(rate as usize).into_iter().map(|s| s + dc).collect();
        let mut single =
            SingleChannel::new(rate, OFFSETS_HZ[2], &DecimationParams::default()).unwrap();
        let mut out = Vec::new();
        for &sample in &input {
            out.extend_from_slice(single.push(sample));
        }
        let block = |samples: &[Complex<f32>]| {
            let mut blocker = IqDcBlocker::new(f64::from(rate), IQ_DC_BLOCK_CORNER_HZ);
            samples
                .iter()
                .map(|&s| blocker.process(s))
                .collect::<Vec<_>>()
        };
        let once = block(&input);
        assert_eq!(out, run(rate, OFFSETS_HZ[2], &once));
        assert_ne!(out, run(rate, OFFSETS_HZ[2], &input));
        assert_ne!(out, run(rate, OFFSETS_HZ[2], &block(&once)));
        let six = SingleChannel::new(RATE_6M, OFFSETS_HZ[1], &DecimationParams::default()).unwrap();
        assert_eq!(six.decimation(), 250);
    }

    /// A channel at the capture's centre loses the receiver's DC (#169):
    /// a constant offset under a tone 1 kHz up is gone from its IF once
    /// the blocker has settled, where the filter bank alone passes it.
    #[test]
    fn a_channel_at_the_centre_loses_the_receivers_dc() {
        const SECONDS: usize = 4;
        let rate = 48_000;
        let dc = Complex::new(0.05_f32, -0.02);
        let input: Vec<Complex<f32>> = tone(rate, 1_000.0, SECONDS * rate as usize)
            .into_iter()
            .map(|s| s + dc)
            .collect();
        let mut single = SingleChannel::new(rate, 0.0, &DecimationParams::default()).unwrap();
        let mut blocked = Vec::new();
        for &sample in &input {
            blocked.extend_from_slice(single.push(sample));
        }
        let unblocked = run(rate, 0.0, &input);
        // The last second: whole cycles of the tone, which average out.
        let mean = |samples: &[Complex<f32>]| {
            let tail = &samples[samples.len() - CHANNEL_RATE as usize..];
            tail.iter().sum::<Complex<f32>>().norm() / tail.len() as f32
        };
        assert!((mean(&unblocked) - dc.norm()).abs() < 1e-3 * dc.norm());
        assert!(mean(&blocked) < 1e-3 * dc.norm(), "{}", mean(&blocked));
    }

    /// Blocks in a year of live input at 6 MS/s.
    const BLOCKS_PER_YEAR_6M: u64 = 365 * 86_400 * RATE_6M as u64 / 27_250;

    /// The phase at a block's start matches f_c·b·L mod Fs (in integers,
    /// for a whole-hertz offset), and advances by f_c·L / Fs from one
    /// block to the next, to within 1e-6 turns (0.0004°) after a year of
    /// blocks. From the absolute sample index in f64 it was 0.004 turns
    /// off by then.
    #[test]
    fn the_block_phase_stays_exact_and_continuous_for_a_year() {
        let channelizer = channelizer(RATE_6M);
        let offset_hz: u64 = 853_450_000 - 852_771_968;
        let tap = channelizer.tap(offset_hz as f64);
        let new_per_block = channelizer.samples_per_block() as u128;
        // The shift's turns per block, f_c·L / Fs.
        let per_block = (offset_hz as f64 * new_per_block as f64 / f64::from(RATE_6M)).fract();
        for block in [0, 1, 12_345, BLOCKS_PER_YEAR_6M, BLOCKS_PER_YEAR_6M + 1] {
            let exact =
                (u128::from(offset_hz) * u128::from(block) * new_per_block) % u128::from(RATE_6M);
            let exact_turns = exact as f64 / f64::from(RATE_6M);
            let turns = tap.block_start_turns(block);
            let error = (turns - exact_turns + 0.5).rem_euclid(1.0) - 0.5;
            assert!(error.abs() < 1e-6, "block {block}: off by {error:e} turns");

            let run_on = tap.block_start_turns(block) + per_block;
            let jump = (tap.block_start_turns(block + 1) - run_on + 0.5).rem_euclid(1.0) - 0.5;
            assert!(jump.abs() < 1e-6, "block {block}: jumps {jump:e} turns");
        }
    }

    #[test]
    fn a_tap_reports_its_offset() {
        assert_eq!(channelizer(RATE_6M).tap(-1_234.5).offset_hz(), -1_234.5);
    }
}
