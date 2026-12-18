//! Automatic frequency control (AFC) of the CQPSK receiver (#162).
//!
//! The receiver's local oscillator is off by some parts per million, so
//! every carrier arrives a few hundred hertz from where it should (SRRCS
//! recordings: +346 to +600 Hz at 852 to 853 MHz). The differential
//! decoder turns an offset Δf into a rotation of every product by
//! θ₀ = 2π·Δf/4800 rad, and the Costas loop after it locks to the right
//! quadrant only while |θ₀| < π/4, |Δf| < 600 Hz (#108). [`Afc`] takes
//! the offset out at the 24 kHz IF, ahead of the AGC, with a rotator, so
//! the Costas loop only sees a residual near 0. It estimates the offset
//! two ways:
//!
//! - **Coarse acquisition** (a cold pipeline that found no frame sync
//!   within its sync timeout): the lag-one autocorrelation of the receive
//!   filter's output,
//!   R(1) = Σ y[n]·y*[n-1], over blocks of [`COARSE_BLOCK_SAMPLES`]. For
//!   a spectrum symmetric about its carrier Δf (π/4-DQPSK with random
//!   data, any real symmetric pulse), R(1) = e^{j2πΔf/fs}·r with r real
//!   and positive, so arg R(1)·fs/2π is Δf, unambiguous to ±12 kHz. Noise
//!   and the receive filter's skirt are symmetric about the rotator's
//!   frequency, not the carrier's, so each block underestimates; the
//!   rotator takes every block's estimate and the iteration converges on
//!   the carrier. A power law cannot reach ±3 kHz here: the eighth power
//!   that strips the eight π/4-DQPSK phases puts 8·Δf on the 24 kHz IF
//!   (unambiguous only to ±1.5 kHz), and the fourth power of the
//!   symbol-rate differential leaves the Costas loop's own ±600 Hz.
//!
//!   A fresh pipeline does not acquire: the Costas loop alone takes
//!   ±600 Hz, and a lock a whole quadrant off is caught by the rotated
//!   frame syncs, so a receiver as close as the SRRCS ones (±600 Hz) syncs
//!   on its first frames. Acquiring at once would hold the Costas loop
//!   for 75 ms, and on OLD the control channel's first TSDU was lost to
//!   that. Only a start that found no sync acquires, after its sync
//!   timeout ([`Afc::restart`]): a receiver 1 to 3 kHz off loses one
//!   timeout.
//! - **Tracking** (once a frame sync confirms the estimate, or the caller
//!   seeded it): inside data units, a small share of the Costas phase is
//!   moved into the rotator each symbol, so the rotator follows the
//!   carrier with a time constant of 1/[`TRACKING_GAIN`] symbols and the
//!   Costas loop stays centred in its basin.
//!
//! [`LoError`] expresses an offset measured on a known carrier as the
//! receiver's LO error in ppm, so it can be applied to every channel.

use std::f64::consts::TAU;

use num_complex::Complex;

use super::costas::CostasLoop;
use super::nco::Nco;
use crate::p25::consts::SYMBOL_RATE;
use crate::p25::types::Frequency;
use crate::params::AfcParams;
use crate::pipeline::CHANNEL_RATE;

/// IF samples per coarse acquisition block: 360 (15 ms, 72 symbols).
///
/// The estimate's noise is mostly the data's own: each symbol advances
/// the phase by ±45° or ±135°, ±600 or ±1800 Hz for one symbol, so a
/// block of N symbols scatters by about 1300/√N Hz (±150 Hz here), well
/// inside the Costas loop's ±600 Hz basin, which then takes out the
/// rest. Short blocks leave the Costas loop time to settle: a cold start
/// is within 20 Hz of the carrier 100 ms after it begins.
pub const COARSE_BLOCK_SAMPLES: u32 = 360;

/// Coarse acquisition blocks after a cold start found no sync within its
/// timeout: 5 (75 ms).
///
/// The receive filter's skirt makes a block's estimate low by a share
/// that grows with the offset (a fifth at 3 kHz), so three blocks take
/// 3 kHz to the estimate's noise; the last two are averaged in.
pub const COARSE_BLOCKS: u32 = 5;

/// Coarse blocks whose whole estimate the rotator takes: 3. Each pulls
/// the offset in by a factor of five or more; after them the residual is
/// down to the estimate's own noise, and later blocks are averaged in
/// (gains 1/2, 1/3, ...).
const PULL_IN_BLOCKS: u32 = 3;

/// Share of the Costas phase moved into the rotator per symbol inside a
/// data unit: 1/2400, a time constant of 0.5 s.
///
/// The Costas phase on a simulcast channel wanders by about ±0.05 rad
/// (±40 Hz) from symbol to symbol; averaged over 0.5 s the rotator moves
/// by a few hertz, far inside the ±600 Hz basin, and still follows any
/// oscillator drift (tens of hertz per minute) with no lag worth having.
pub const TRACKING_GAIN: f32 = 1.0 / 2_400.0;

/// Consecutive symbols outside any data unit after which the Costas loop
/// of a confirmed pipeline is held: 360 (75 ms, one TSDU).
///
/// Between transmissions a voice channel carries noise, on which the
/// loop random-walks; held, it keeps the phase the last sync confirmed
/// (#108). Inside a data unit it always runs, and so does it in the short
/// gaps between the data units of a call: the next frame sync arrives
/// within a few dozen symbols of the last data unit's end, and its
/// symbols are tracked. (Counting from the last sync instead would hold
/// the loop on every sync of a call, since LDUs are 1728 symbols apart;
/// measured on RUSH1M 852.7375 that costs 0.4 points of impairment.)
pub const COSTAS_HOLD_SYMBOLS: u32 = 360;

/// Symbols after a frame sync during which a rotated frame sync is not
/// acted on: 3456, two LDUs (TIA-102.BAAA-B §8.2: an LDU is 1728
/// symbols).
///
/// A pipeline that found a true sync within the last two frames is in the
/// right quadrant; a rotated pattern there is a false match, and stepping
/// on it would throw a locked loop off by a quadrant or two. A loop that
/// really is off a quadrant finds no true sync at all, so the guard
/// delays its correction by at most two frames.
pub const ROTATED_SYNC_GUARD_SYMBOLS: u32 = 2 * 1_728;

/// Time constants of tracking after which a synced estimate counts as
/// settled: 3. The rotator then carries all but e⁻³ (5%) of what the
/// Costas loop held when the sync confirmed it (at most the coarse
/// acquisition's ±150 Hz, so under 8 Hz, 0.01 ppm at 850 MHz).
const SETTLING_TIME_CONSTANTS: f32 = 3.0;

/// IF sample rate in hertz, as f64.
const IF_RATE_HZ: f64 = CHANNEL_RATE as f64;

/// Hertz of carrier offset per radian of differential rotation per symbol.
const HZ_PER_RADIAN_PER_SYMBOL: f64 = SYMBOL_RATE as f64 / TAU;

/// One part per million.
const PER_MILLION: f64 = 1e-6;

/// A receiver's local oscillator error, in parts per million: a carrier
/// at frequency `f` arrives `ppm × f / 10⁶` hertz above its nominal
/// frequency.
///
/// With the tuner and the sample clock on one reference, as in every SDR
/// here, the apparent offset of a channel is the error times the
/// channel's own frequency; the difference from the error times the
/// tuned centre frequency is a few parts in a thousand of the offset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoError {
    ppm: f64,
}

impl LoError {
    /// The error that puts a carrier at `frequency` `offset_hz` hertz off.
    /// `None` for a zero frequency (unknown).
    pub fn from_offset(offset_hz: f64, frequency: Frequency) -> Option<Self> {
        let hz = frequency.hz() as f64;
        (hz > 0.0).then(|| Self {
            ppm: offset_hz / (hz * PER_MILLION),
        })
    }

    /// The error in parts per million.
    pub fn ppm(self) -> f64 {
        self.ppm
    }

    /// The offset of a carrier at `frequency`, in hertz.
    pub fn offset_hz(self, frequency: Frequency) -> f64 {
        self.ppm * PER_MILLION * frequency.hz() as f64
    }

    /// The sample clock error this LO error implies, in parts per million
    /// as [`GardnerTed::seed_clock_error_ppm`](super::gardner::GardnerTed::seed_clock_error_ppm)
    /// takes it (positive: the clock runs fast, more samples per symbol).
    ///
    /// The tuner and the ADC share one reference. A reference δ fast tunes
    /// the LO δ·f high, so every carrier arrives δ·f low (an LO error of
    /// -δ), and it takes samples δ fast (a clock error of +δ): the clock
    /// error is the LO error negated. Measured on RUSH: LO error
    /// +0.52 ppm, symbol instants on the control channel 4.9999974 IF
    /// samples apart (-0.51 ppm).
    pub fn clock_error_ppm(self) -> f32 {
        -self.ppm as f32
    }
}

/// Automatic frequency control at the 24 kHz IF: a rotator, its coarse
/// acquisition and its tracking (see the module documentation).
#[derive(Debug)]
pub struct Afc {
    /// Shifts the carrier at `offset_hz` to 0 Hz.
    rotator: Nco,
    /// The carrier offset the rotator removes, in hertz.
    offset_hz: f64,
    /// Coarse acquisition in progress, if any.
    coarse: Option<CoarseAcquisition>,
    /// Whether the offset is known: seeded, or confirmed by a frame sync.
    confirmed: bool,
    /// Consecutive symbols outside any data unit since the last frame
    /// sync (saturating).
    idle_symbols: u32,
    /// Symbols since the last frame sync (saturating).
    symbols_since_sync: u32,
    /// Symbols tracked inside data units since the offset was confirmed
    /// (saturating; seeded offsets start settled).
    tracked_symbols: u32,
    params: AfcParams,
}

/// The state of a coarse acquisition.
#[derive(Debug, Default)]
struct CoarseAcquisition {
    /// Blocks finished.
    blocks: u32,
    /// Samples in the current block.
    samples: u32,
    /// Σ y[n]·y*[n-1] over the current block.
    sum: Complex<f64>,
    /// The previous receive filter output.
    previous: Complex<f32>,
}

impl Afc {
    /// A cold AFC: offset 0, the Costas loop free, no coarse acquisition
    /// until a [`restart`](Self::restart) finds the offset still unknown.
    pub fn new(params: &AfcParams) -> Self {
        Self {
            rotator: Nco::new(0.0, IF_RATE_HZ),
            offset_hz: 0.0,
            coarse: None,
            confirmed: false,
            idle_symbols: u32::MAX,
            symbols_since_sync: u32::MAX,
            tracked_symbols: 0,
            params: *params,
        }
    }

    /// The carrier is known to be `offset_hz` from the channel centre:
    /// start there, confirmed, with no coarse acquisition.
    pub fn seed(&mut self, offset_hz: f64) {
        self.retune(offset_hz);
        self.coarse = None;
        self.confirmed = true;
        self.tracked_symbols = u32::MAX;
    }

    /// The carrier offset the rotator removes, in hertz.
    pub fn offset_hz(&self) -> f64 {
        self.offset_hz
    }

    /// Whether coarse acquisition is in progress. The Costas loop should
    /// be held meanwhile: the rotator still moves.
    pub fn is_acquiring(&self) -> bool {
        self.coarse.is_some()
    }

    /// Whether the offset is known (seeded, or confirmed by a sync).
    pub fn is_confirmed(&self) -> bool {
        self.confirmed
    }

    /// Whether the rotator's offset is a settled estimate of the carrier:
    /// seeded, or confirmed and then tracked inside data units for
    /// [`SETTLING_TIME_CONSTANTS`] time constants. Until then the Costas
    /// loop still holds part of the offset, and it jitters by tens of
    /// hertz from symbol to symbol, so only the rotator is reported.
    pub fn is_settled(&self) -> bool {
        let gain = self.params.tracking_gain;
        let settling = if gain > 0.0 {
            (SETTLING_TIME_CONSTANTS / gain).ceil() as u32
        } else {
            0
        };
        self.confirmed && self.tracked_symbols >= settling
    }

    /// Shift one IF sample by the estimated offset.
    #[inline]
    pub fn derotate(&mut self, sample: Complex<f32>) -> Complex<f32> {
        self.rotator.shift(sample)
    }

    /// Feed one receive filter output to coarse acquisition, if it is in
    /// progress; at the end of a block, retune to its estimate.
    #[inline]
    pub fn observe(&mut self, filtered: Complex<f32>) {
        let Some(coarse) = &mut self.coarse else {
            return;
        };
        let product = filtered * coarse.previous.conj();
        coarse.sum += Complex::new(f64::from(product.re), f64::from(product.im));
        coarse.previous = filtered;
        coarse.samples += 1;
        if coarse.samples >= self.params.coarse_block_samples {
            self.end_coarse_block();
        }
    }

    /// Retune by the finished block's estimate and start the next block,
    /// or end acquisition after the last.
    fn end_coarse_block(&mut self) {
        let Some(coarse) = &mut self.coarse else {
            return;
        };
        coarse.blocks += 1;
        let gain = 1.0 / f64::from(coarse.blocks.saturating_sub(PULL_IN_BLOCKS).max(1));
        let step_hz = gain * coarse.sum.arg() * IF_RATE_HZ / TAU;
        coarse.samples = 0;
        coarse.sum = Complex::new(0.0, 0.0);
        if coarse.blocks >= self.params.coarse_blocks {
            self.coarse = None;
        }
        self.retune(self.offset_hz + step_hz);
    }

    /// Whether the Costas loop should be held at the current symbol:
    /// during coarse acquisition, and, once the offset is known, outside
    /// a data unit after [`COSTAS_HOLD_SYMBOLS`] consecutive symbols
    /// outside one (`params.costas_hold_symbols`; 0 never holds).
    pub fn holds_costas(&self, in_data_unit: bool) -> bool {
        if self.is_acquiring() {
            return true;
        }
        let hold_after = self.params.costas_hold_symbols;
        self.confirmed && !in_data_unit && hold_after > 0 && self.idle_symbols >= hold_after
    }

    /// After the Costas loop updated on a symbol: inside a data unit, move
    /// a share of its phase into the rotator.
    pub fn on_symbol(&mut self, costas: &mut CostasLoop, in_data_unit: bool) {
        self.symbols_since_sync = self.symbols_since_sync.saturating_add(1);
        if !in_data_unit {
            self.idle_symbols = self.idle_symbols.saturating_add(1);
            return;
        }
        self.idle_symbols = 0;
        if self.confirmed {
            self.tracked_symbols = self.tracked_symbols.saturating_add(1);
        }
        if self.is_acquiring() {
            return;
        }
        let share = self.params.tracking_gain * costas.phase();
        if share != 0.0 {
            costas.step(-share);
            self.retune(self.offset_hz + f64::from(share) * HZ_PER_RADIAN_PER_SYMBOL);
        }
    }

    /// A frame sync was detected: the offset is confirmed and coarse
    /// acquisition, if any, is over.
    pub fn on_sync(&mut self) {
        self.confirmed = true;
        self.coarse = None;
        self.idle_symbols = 0;
        self.symbols_since_sync = 0;
    }

    /// Whether a rotated frame sync may step the Costas loop: only when
    /// no true sync came in the last [`ROTATED_SYNC_GUARD_SYMBOLS`].
    pub fn accepts_rotated_sync(&self) -> bool {
        self.symbols_since_sync >= ROTATED_SYNC_GUARD_SYMBOLS
    }

    /// The pipeline restarted its tracking after a sync timeout. A
    /// confirmed offset is kept (the oscillator did not jump); an
    /// unconfirmed one is acquired (coarse acquisition, unless
    /// `params.coarse_blocks` is 0), from where it is.
    pub fn restart(&mut self) {
        self.idle_symbols = u32::MAX;
        if !self.confirmed && self.params.coarse_blocks > 0 {
            self.coarse = Some(CoarseAcquisition::default());
        }
    }

    /// Set the rotator to `offset_hz`.
    fn retune(&mut self, offset_hz: f64) {
        self.offset_hz = offset_hz;
        self.rotator.set_offset(offset_hz, IF_RATE_HZ);
    }
}

/// The carrier offset `costas` holds, in hertz: its phase is a rotation
/// per symbol.
pub fn costas_offset_hz(costas: &CostasLoop) -> f64 {
    f64::from(costas.phase()) * HZ_PER_RADIAN_PER_SYMBOL
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::cqpsk_mod::{TransmitPulse, cqpsk_modulate_with};
    use crate::dsp::cqpsk_rx_filter::rx_filter_coefficients;
    use crate::dsp::rrc_filter::ComplexRrcFilter;
    use crate::p25::types::Dibit;
    use crate::params::RxFilterParams;

    /// Pseudo-random dibits.
    fn random_dibits(count: usize, seed: u32) -> Vec<Dibit> {
        let mut state = seed;
        (0..count)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                Dibit::new((state >> 30) as u8)
            })
            .collect()
    }

    /// A CQPSK signal at the IF with the measured on-air pulse, `offset_hz`
    /// off.
    fn offset_signal(offset_hz: f64, symbols: usize) -> Vec<Complex<f32>> {
        let samples_per_symbol = (CHANNEL_RATE / SYMBOL_RATE) as usize;
        let clean = cqpsk_modulate_with(
            &random_dibits(symbols, 7),
            samples_per_symbol,
            TransmitPulse::MeasuredSrrcs,
        );
        clean
            .into_iter()
            .enumerate()
            .map(|(n, sample)| {
                let phase = TAU * offset_hz * n as f64 / IF_RATE_HZ;
                sample * Complex::from_polar(1.0, phase as f32)
            })
            .collect()
    }

    /// Run coarse acquisition on `signal` (rotator, receive filter, AFC),
    /// as after a cold start's sync timeout, and return the offset
    /// estimate after it ends.
    fn acquire(signal: &[Complex<f32>]) -> (Afc, usize) {
        let mut afc = Afc::new(&AfcParams::default());
        afc.restart();
        let mut filter =
            ComplexRrcFilter::from_coefficients(rx_filter_coefficients(&RxFilterParams::default()));
        let mut used = 0;
        for &sample in signal {
            if !afc.is_acquiring() {
                break;
            }
            let derotated = afc.derotate(sample);
            afc.observe(filter.process(derotated));
            used += 1;
        }
        (afc, used)
    }

    /// Largest error of a finished coarse acquisition on a clean signal,
    /// in hertz: the estimate's own noise from the random data (about
    /// 1300 Hz/√symbols), a quarter of the Costas loop's ±600 Hz basin.
    /// The Costas loop then takes out the rest.
    const CLEAN_ACQUISITION_ERROR_HZ: f64 = 150.0;

    #[test]
    fn coarse_acquisition_finds_offsets_up_to_3_khz_in_75_ms() {
        for offset_hz in [
            -3_000.0, -1_150.0, -760.0, 0.0, 446.0, 760.0, 1_150.0, 3_000.0,
        ] {
            let (afc, used) = acquire(&offset_signal(offset_hz, 1_000));
            assert!(!afc.is_acquiring());
            assert_eq!(used, (COARSE_BLOCK_SAMPLES * COARSE_BLOCKS) as usize);
            assert!(
                (afc.offset_hz() - offset_hz).abs() < CLEAN_ACQUISITION_ERROR_HZ,
                "{offset_hz} Hz acquired as {:.1} Hz",
                afc.offset_hz()
            );
        }
    }

    #[test]
    fn coarse_acquisition_on_silence_stays_put() {
        let (afc, _) = acquire(&vec![Complex::new(0.0, 0.0); 3_000]);
        assert_eq!(afc.offset_hz(), 0.0);
    }

    #[test]
    fn a_fresh_afc_leaves_the_costas_loop_free_until_a_restart() {
        let mut afc = Afc::new(&AfcParams::default());
        assert!(!afc.is_acquiring() && !afc.is_confirmed());
        assert!(!afc.holds_costas(false), "the Costas loop acquires alone");
        afc.restart();
        assert!(afc.is_acquiring(), "no sync within the timeout: acquire");
        assert!(afc.holds_costas(false));
    }

    #[test]
    fn seeded_afc_does_not_acquire_and_is_confirmed() {
        let mut afc = Afc::new(&AfcParams::default());
        afc.seed(-250.0);
        assert!(!afc.is_acquiring() && afc.is_confirmed());
        assert_eq!(afc.offset_hz(), -250.0);
        afc.restart();
        assert!(!afc.is_acquiring(), "a known offset is kept on restart");
    }

    #[test]
    fn unconfirmed_restart_acquires_again_and_sync_ends_acquisition() {
        let mut afc = Afc::new(&AfcParams::default());
        afc.restart();
        afc.on_sync();
        assert!(!afc.is_acquiring() && afc.is_confirmed());
        afc.restart();
        assert!(!afc.is_acquiring(), "a confirmed offset is kept");
        let mut cold = Afc::new(&AfcParams::default());
        cold.restart();
        cold.coarse = None;
        cold.restart();
        assert!(cold.is_acquiring(), "acquired again");
    }

    #[test]
    fn no_coarse_blocks_means_no_acquisition() {
        let params = AfcParams {
            coarse_blocks: 0,
            ..AfcParams::default()
        };
        let mut afc = Afc::new(&params);
        assert!(!afc.is_acquiring());
        afc.restart();
        assert!(!afc.is_acquiring());
    }

    #[test]
    fn derotate_moves_the_offset_to_0_hz() {
        let mut afc = Afc::new(&AfcParams::default());
        afc.seed(500.0);
        let mut previous = None;
        for n in 0..240 {
            let phase = TAU * 500.0 * f64::from(n) / IF_RATE_HZ;
            let out = afc.derotate(Complex::from_polar(1.0, phase as f32));
            if let Some(previous) = previous {
                let rotation: Complex<f32> = out * Complex::<f32>::conj(&previous);
                assert!(rotation.arg().abs() < 1e-4);
            }
            previous = Some(out);
        }
    }

    #[test]
    fn tracking_moves_the_costas_phase_into_the_rotator() {
        let mut afc = Afc::new(&AfcParams::default());
        afc.seed(0.0);
        let mut costas = CostasLoop::default();
        costas.seed(0.1, 0.0);
        let total = |afc: &Afc, costas: &CostasLoop| {
            afc.offset_hz() + f64::from(costas.phase()) * HZ_PER_RADIAN_PER_SYMBOL
        };
        let before = total(&afc, &costas);
        for _ in 0..4_800 {
            afc.on_symbol(&mut costas, true);
        }
        let after = total(&afc, &costas);
        assert!(
            (after - before).abs() < 1e-3,
            "the sum is kept: {before} {after}"
        );
        // After 2 time constants, 1 - e^-2 of the phase has moved.
        let moved = afc.offset_hz() / (0.1 * HZ_PER_RADIAN_PER_SYMBOL);
        assert!((moved - (1.0 - (-2.0f64).exp())).abs() < 0.01, "{moved}");
        assert!((costas.reference() - costas.phase()).abs() < 1e-6);
    }

    #[test]
    fn tracking_waits_for_a_data_unit() {
        let mut afc = Afc::new(&AfcParams::default());
        afc.seed(0.0);
        let mut costas = CostasLoop::default();
        costas.seed(0.1, 0.0);
        for _ in 0..1_000 {
            afc.on_symbol(&mut costas, false);
        }
        assert_eq!((afc.offset_hz(), costas.phase()), (0.0, 0.1));
    }

    #[test]
    fn costas_is_held_while_acquiring_and_when_idle_after_a_sync() {
        let mut afc = Afc::new(&AfcParams::default());
        let mut costas = CostasLoop::default();
        afc.restart();
        assert!(afc.holds_costas(false), "acquiring");
        afc.on_sync();
        assert!(!afc.holds_costas(false), "just synced");
        for _ in 0..COSTAS_HOLD_SYMBOLS {
            afc.on_symbol(&mut costas, false);
        }
        assert!(afc.holds_costas(false), "idle since the sync");
        assert!(!afc.holds_costas(true), "never inside a data unit");
    }

    #[test]
    fn a_synced_estimate_settles_after_three_time_constants_of_tracking() {
        let mut afc = Afc::new(&AfcParams::default());
        let mut costas = CostasLoop::default();
        afc.on_sync();
        assert!(afc.is_confirmed() && !afc.is_settled());
        for _ in 0..1_000 {
            afc.on_symbol(&mut costas, false);
        }
        assert!(!afc.is_settled(), "idle symbols do not track");
        for _ in 1..7_200 {
            afc.on_symbol(&mut costas, true);
        }
        assert!(!afc.is_settled());
        afc.on_symbol(&mut costas, true);
        assert!(afc.is_settled(), "3 × 2400 symbols tracked");
        let mut seeded = Afc::new(&AfcParams::default());
        seeded.seed(12.0);
        assert!(seeded.is_settled());
    }

    #[test]
    fn rotated_syncs_are_ignored_for_two_ldus_after_a_sync() {
        let mut afc = Afc::new(&AfcParams::default());
        let mut costas = CostasLoop::default();
        assert!(afc.accepts_rotated_sync(), "no sync yet");
        afc.on_sync();
        for _ in 1..ROTATED_SYNC_GUARD_SYMBOLS {
            afc.on_symbol(&mut costas, true);
        }
        assert!(!afc.accepts_rotated_sync(), "a sync came within two LDUs");
        afc.on_symbol(&mut costas, false);
        assert!(afc.accepts_rotated_sync());
    }

    #[test]
    fn costas_runs_in_the_gaps_between_the_data_units_of_a_call() {
        let mut afc = Afc::new(&AfcParams::default());
        let mut costas = CostasLoop::default();
        afc.on_sync();
        // An LDU: 1728 symbols, far more than the hold, inside a data unit.
        for _ in 0..1_728 {
            afc.on_symbol(&mut costas, true);
        }
        // The next frame sync's symbols, after the LDU closed.
        for _ in 0..24 {
            afc.on_symbol(&mut costas, false);
            assert!(!afc.holds_costas(false), "a call's sync is tracked");
        }
    }

    #[test]
    fn unconfirmed_costas_is_never_held_after_acquisition() {
        let params = AfcParams {
            coarse_blocks: 0,
            ..AfcParams::default()
        };
        let afc = Afc::new(&params);
        assert!(!afc.holds_costas(false));
    }

    /// A receiver whose one reference runs `reference_ppm` fast, tuned to
    /// `tuned`: the offset at which a carrier on `tuned` arrives, and the
    /// IF samples it takes per symbol.
    fn shared_reference_receiver(reference_ppm: f64, tuned: Frequency) -> (f64, f64) {
        let lo_hz = tuned.hz() as f64 * (1.0 + reference_ppm * PER_MILLION);
        let offset_hz = tuned.hz() as f64 - lo_hz;
        let samples_per_symbol =
            IF_RATE_HZ * (1.0 + reference_ppm * PER_MILLION) / f64::from(SYMBOL_RATE);
        (offset_hz, samples_per_symbol)
    }

    #[test]
    fn clock_error_is_the_lo_error_negated() {
        use crate::dsp::gardner::GardnerTed;
        let cc = Frequency::from_hz(853_450_000);
        for reference_ppm in [-40.0, -0.52, 0.0, 0.52, 40.0] {
            let (offset_hz, samples_per_symbol) = shared_reference_receiver(reference_ppm, cc);
            let lo = LoError::from_offset(offset_hz, cc).unwrap();
            assert!((lo.ppm() + reference_ppm).abs() < 1e-6, "{reference_ppm}");
            let mut gardner = GardnerTed::new();
            gardner.seed_clock_error_ppm(lo.clock_error_ppm());
            let omega = f64::from(gardner.omega());
            assert!(
                (omega - samples_per_symbol).abs() < 1e-6,
                "{reference_ppm} ppm: omega {omega}, want {samples_per_symbol}"
            );
        }
    }

    #[test]
    fn lo_error_scales_with_frequency() {
        let cc = Frequency::from_hz(853_450_000);
        let lo = LoError::from_offset(446.0, cc).unwrap();
        assert!((lo.ppm() - 0.522_585).abs() < 1e-5, "{}", lo.ppm());
        assert!((lo.offset_hz(cc) - 446.0).abs() < 1e-9);
        let voice = Frequency::from_hz(851_625_000);
        assert!((lo.offset_hz(voice) - 445.046).abs() < 1e-3);
        assert_eq!(LoError::from_offset(446.0, Frequency::from_hz(0)), None);
    }
}
