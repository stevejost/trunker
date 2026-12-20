//! Demodulator quality measurement (#135): symbol decision error and
//! channel power.
//!
//! Both demodulators produce a soft symbol level on the same 4-level
//! scale, with the ideal symbols at the odd levels ±1 and ±3:
//!
//! - CQPSK: `arg(z) · 4/π` of the differential symbol, so one level is
//!   45° of phase.
//! - C4FM: the integrate-and-dump output (the phase change over one
//!   symbol) at the decision instant, scaled so the outer levels
//!   calibrated from the frame sync sit at ±3; one level is 600 Hz of
//!   deviation.
//!
//! [`SymbolQuality`] sums the squared distance of each soft level from
//! the nearest ideal level, and the channel power, so EVM, RMS phase or
//! deviation error and an SNR estimate can be derived for any span of
//! symbols. Sums merge, so a call's or a channel's figures are exact
//! aggregates, not averages of averages.

use std::f64::consts::FRAC_PI_4;

use super::cqpsk_rx_filter::RX_EFFECTIVE_NOISE_BANDWIDTH_DB;
use crate::pipeline::Modulation;

/// Largest ideal symbol level on the 4-level scale.
const OUTER_LEVEL: f32 = 3.0;

/// Phase of one level step for CQPSK, in degrees (π/4 rad).
const CQPSK_DEGREES_PER_LEVEL: f64 = 45.0;

/// Deviation of one level step for C4FM, in hertz (TIA-102.BAAA: the
/// ±1 and ±3 symbols deviate ±600 Hz and ±1800 Hz).
const C4FM_HERTZ_PER_LEVEL: f64 = 600.0;

/// Mean squared ideal C4FM level, (1² + 3²) / 2: the RMS of the ideal
/// levels ±1 and ±3 is √5.
const C4FM_MEAN_SQUARED_LEVEL: f64 = 5.0;

/// RMS phase error of the CQPSK demodulator on a noise-free signal, in
/// radians (1.1°).
///
/// Measured by modulating random dibits with the measured on-air pulse
/// (`TransmitPulse::MeasuredSrrcs`, #164) and running them through
/// `CqpskDemodulator` with the default receive filter (#165), at Es/N0 of
/// 80 dB: 1.08° (1.25° at 40 dB, where the noise adds 0.6°). It comes
/// from the demodulator itself (Gardner timing jitter, Costas loop noise
/// and the ISI left by the pulse and the 51-tap filter), so it is
/// subtracted before the phase error is turned into an SNR estimate.
/// Before #165 it was 4.1°, measured on the BAAA-B raised cosine through
/// the 2880/3840 Hz filter (2.0° through the #165 filter); before #155,
/// with the RRC receive filter, 6.3° on an RRC test signal and 11.8° on
/// a BAAA-B one.
pub const CQPSK_PHASE_ERROR_FLOOR_RAD: f64 = 1.1 * std::f64::consts::PI / 180.0;

/// Largest SNR estimate, in dB: the estimate when the measured phase error
/// is at or below the floor.
const MAX_SNR_ESTIMATE_DB: f64 = 40.0;

/// Distance of a soft symbol level from the nearest ideal level (±1 or
/// ±3), in levels.
///
/// The result lies in [-1, 1] for any level inside ±4; beyond ±3 it
/// grows with the level.
pub fn level_error(level: f32) -> f32 {
    let nearest = (2.0 * (level / 2.0).floor() + 1.0).clamp(-OUTER_LEVEL, OUTER_LEVEL);
    level - nearest
}

/// Running sums of symbol decision error and channel power.
///
/// Cheap enough to run on every symbol: one multiply-add per sum and
/// no allocation.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SymbolQuality {
    /// Symbols measured.
    symbols: u64,
    /// Sum of squared level errors (see [`level_error`]), in levels².
    sum_level_error_sq: f64,
    /// Sum of channel power at each symbol, `|x|²` with 0 dBFS = 1.0.
    sum_power: f64,
}

impl SymbolQuality {
    /// Add one symbol with its level error (levels) and channel power
    /// (`|x|²`, linear, 0 dBFS = 1.0).
    pub fn add(&mut self, level_error: f32, power: f32) {
        self.symbols += 1;
        self.sum_level_error_sq += f64::from(level_error) * f64::from(level_error);
        self.sum_power += f64::from(power);
    }

    /// Add another span's sums to this one.
    pub fn merge(&mut self, other: &Self) {
        self.symbols += other.symbols;
        self.sum_level_error_sq += other.sum_level_error_sq;
        self.sum_power += other.sum_power;
    }

    /// Return the sums so far and start again from zero.
    pub fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    /// The symbols added since `earlier`, a copy of these sums taken
    /// before; all of these sums when they were taken since (fewer
    /// symbols than `earlier`).
    pub(crate) fn since(&self, earlier: &Self) -> Self {
        if self.symbols < earlier.symbols {
            return *self;
        }
        Self {
            symbols: self.symbols - earlier.symbols,
            sum_level_error_sq: self.sum_level_error_sq - earlier.sum_level_error_sq,
            sum_power: self.sum_power - earlier.sum_power,
        }
    }

    /// Number of symbols measured.
    pub fn symbols(&self) -> u64 {
        self.symbols
    }

    /// Derive the quality figures of these symbols for a modulation.
    ///
    /// Every figure is `None` when no symbol was measured, and each one
    /// that does not apply to the modulation is always `None`.
    pub fn metrics(&self, modulation: Modulation) -> SymbolMetrics {
        if self.symbols == 0 {
            return SymbolMetrics::default();
        }
        let symbols = self.symbols as f64;
        let mean_square = self.sum_level_error_sq / symbols;
        let rms = mean_square.sqrt();
        let power_dbfs = power_to_db(self.sum_power / symbols);
        match modulation {
            Modulation::Cqpsk => {
                let phase_error_rad = FRAC_PI_4 * rms;
                let evm = phase_error_rad;
                SymbolMetrics {
                    evm_pct: Some(100.0 * evm),
                    evm_db: amplitude_to_db(evm),
                    phase_error_rms_deg: Some(CQPSK_DEGREES_PER_LEVEL * rms),
                    deviation_error_rms_hz: None,
                    snr_est_db: Some(cqpsk_snr_estimate_db(phase_error_rad)),
                    power_dbfs,
                }
            }
            Modulation::C4fm => {
                let evm = (mean_square / C4FM_MEAN_SQUARED_LEVEL).sqrt();
                SymbolMetrics {
                    evm_pct: Some(100.0 * evm),
                    evm_db: amplitude_to_db(evm),
                    phase_error_rms_deg: None,
                    deviation_error_rms_hz: Some(C4FM_HERTZ_PER_LEVEL * rms),
                    snr_est_db: None,
                    power_dbfs,
                }
            }
        }
    }
}

/// SNR estimate in dB from the RMS phase error of CQPSK symbols, in
/// radians.
///
/// At high SNR, differential detection gives a phase error variance of
/// about B/(Es/N0), where B is the receive filter's effective noise
/// bandwidth in symbol rates. The demodulator's own floor
/// ([`CQPSK_PHASE_ERROR_FLOOR_RAD`]) is removed first, and B
/// ([`RX_EFFECTIVE_NOISE_BANDWIDTH_DB`]) added back. Calibrated against a
/// synthetic signal with the measured on-air pulse and known noise, the
/// estimate is within 0.25 dB of Es/N0 from 10 to 30 dB. It reads about
/// 1 dB high at 8 dB, and below that the phase error saturates and the
/// estimate stays near 8 dB. Above about 30 dB the floor dominates, and
/// the figure means only "very clean"; it is capped at 40 dB. With the
/// old RRC receive filter (the hidden `--cqpsk-rx-filter rrc`) the floor
/// and B are not the RRC's, so the estimate is off.
///
/// On air this is a modulation error ratio (MER, an SINR): simulcast
/// delay spread and co-channel interference count as noise, not only
/// thermal noise.
pub fn cqpsk_snr_estimate_db(phase_error_rms_rad: f64) -> f64 {
    let floor = CQPSK_PHASE_ERROR_FLOOR_RAD * CQPSK_PHASE_ERROR_FLOOR_RAD;
    let noise = phase_error_rms_rad * phase_error_rms_rad - floor;
    if noise <= 0.0 {
        return MAX_SNR_ESTIMATE_DB;
    }
    (RX_EFFECTIVE_NOISE_BANDWIDTH_DB - 10.0 * noise.log10()).min(MAX_SNR_ESTIMATE_DB)
}

/// Quality figures derived from [`SymbolQuality`] sums.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SymbolMetrics {
    /// RMS error vector magnitude, in percent of the ideal symbol. For
    /// CQPSK this is phase EVM: the RMS distance of `z/|z|` from the ideal
    /// point (small-angle), since decisions use only the phase.
    pub evm_pct: Option<f64>,
    /// EVM in dB (`20·log10(evm)`); `None` for a perfect signal.
    pub evm_db: Option<f64>,
    /// RMS phase error in degrees (CQPSK only).
    pub phase_error_rms_deg: Option<f64>,
    /// RMS deviation error in hertz (C4FM only).
    pub deviation_error_rms_hz: Option<f64>,
    /// SNR (MER) estimate in dB (CQPSK only); see
    /// [`cqpsk_snr_estimate_db`].
    pub snr_est_db: Option<f64>,
    /// Mean channel power in dBFS (0 dBFS = `|x|²` of 1.0, which is
    /// int16 full scale for WAV input and 1.0 for CF32); `None` for no
    /// power at all.
    pub power_dbfs: Option<f64>,
}

/// Linear power (`|x|²`) in dB, or `None` for zero or negative power.
pub fn power_to_db(power: f64) -> Option<f64> {
    (power > 0.0).then(|| 10.0 * power.log10())
}

/// Linear amplitude ratio in dB, or `None` for zero or negative.
fn amplitude_to_db(amplitude: f64) -> Option<f64> {
    (amplitude > 0.0).then(|| 20.0 * amplitude.log10())
}

/// Running sum of channel power over samples, for the idle power of a
/// voice channel.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PowerMeter {
    /// Samples measured.
    samples: u64,
    /// Sum of `|x|²` over the samples (0 dBFS = 1.0).
    sum_power: f64,
}

impl PowerMeter {
    /// Add one sample's power (`|x|²`, linear).
    pub fn add(&mut self, power: f32) {
        self.samples += 1;
        self.sum_power += f64::from(power);
    }

    /// Add another meter's sums to this one.
    pub fn merge(&mut self, other: &Self) {
        self.samples += other.samples;
        self.sum_power += other.sum_power;
    }

    /// Number of samples measured.
    pub fn samples(&self) -> u64 {
        self.samples
    }

    /// Return the sums so far and start again from zero.
    pub fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    /// Mean power (`|x|²`, linear, 0 dBFS = 1.0), or 0.0 with no samples.
    pub fn mean(&self) -> f64 {
        if self.samples == 0 {
            return 0.0;
        }
        self.sum_power / self.samples as f64
    }

    /// Mean power in dBFS, or `None` with no samples or no power.
    pub fn dbfs(&self) -> Option<f64> {
        power_to_db(self.mean())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_error_is_zero_on_ideal_levels() {
        for level in [-3.0, -1.0, 1.0, 3.0] {
            assert_eq!(level_error(level), 0.0, "level {level}");
        }
    }

    #[test]
    fn level_error_measures_from_the_nearest_ideal_level() {
        assert!((level_error(0.25) - (-0.75)).abs() < 1e-6);
        assert!((level_error(-0.25) - 0.75).abs() < 1e-6);
        assert!((level_error(1.5) - 0.5).abs() < 1e-6);
        assert!((level_error(2.5) - (-0.5)).abs() < 1e-6);
        assert!((level_error(-2.5) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn level_error_beyond_the_outer_level_is_from_the_outer_level() {
        assert!((level_error(4.0) - 1.0).abs() < 1e-6);
        assert!((level_error(-4.0) - (-1.0)).abs() < 1e-6);
        assert!((level_error(5.0) - 2.0).abs() < 1e-6);
    }

    #[test]
    fn no_symbols_give_no_metrics() {
        let quality = SymbolQuality::default();
        assert_eq!(quality.metrics(Modulation::Cqpsk), SymbolMetrics::default());
        assert_eq!(quality.metrics(Modulation::C4fm), SymbolMetrics::default());
    }

    #[test]
    fn ideal_symbols_have_zero_evm() {
        let mut quality = SymbolQuality::default();
        for level in [-3.0, -1.0, 1.0, 3.0] {
            quality.add(level_error(level), 1.0);
        }
        let metrics = quality.metrics(Modulation::Cqpsk);
        assert_eq!(metrics.evm_pct, Some(0.0));
        assert_eq!(metrics.evm_db, None, "a perfect signal has no EVM in dB");
        assert_eq!(metrics.phase_error_rms_deg, Some(0.0));
        assert_eq!(metrics.power_dbfs, Some(0.0));
    }

    #[test]
    fn cqpsk_metrics_follow_the_phase_error() {
        let mut quality = SymbolQuality::default();
        // 0.2 levels = 9 degrees of phase on every symbol.
        quality.add(0.2, 0.01);
        quality.add(-0.2, 0.01);
        let metrics = quality.metrics(Modulation::Cqpsk);
        let phase_rad = 0.2 * FRAC_PI_4;
        assert!((metrics.phase_error_rms_deg.unwrap() - 9.0).abs() < 1e-4);
        assert!((metrics.evm_pct.unwrap() - 100.0 * phase_rad).abs() < 1e-4);
        assert!((metrics.evm_db.unwrap() - 20.0 * phase_rad.log10()).abs() < 1e-4);
        assert!((metrics.power_dbfs.unwrap() - (-20.0)).abs() < 1e-4);
        assert_eq!(metrics.deviation_error_rms_hz, None);
        let expected_snr = cqpsk_snr_estimate_db(phase_rad);
        assert!((metrics.snr_est_db.unwrap() - expected_snr).abs() < 1e-4);
    }

    #[test]
    fn c4fm_metrics_follow_the_deviation_error() {
        let mut quality = SymbolQuality::default();
        quality.add(0.5, 1.0);
        quality.add(-0.5, 1.0);
        let metrics = quality.metrics(Modulation::C4fm);
        assert!((metrics.deviation_error_rms_hz.unwrap() - 300.0).abs() < 1e-3);
        let evm = (0.25_f64 / 5.0).sqrt();
        assert!((metrics.evm_pct.unwrap() - 100.0 * evm).abs() < 1e-4);
        assert_eq!(metrics.phase_error_rms_deg, None);
        assert_eq!(metrics.snr_est_db, None);
    }

    #[test]
    fn snr_estimate_removes_the_floor_and_adds_the_noise_bandwidth() {
        // 0.1 rad of noise on top of the floor: 20 dB through an RRC, plus
        // the receive filter's effective noise bandwidth.
        let total = (0.01 + CQPSK_PHASE_ERROR_FLOOR_RAD.powi(2)).sqrt();
        let expected = 20.0 + RX_EFFECTIVE_NOISE_BANDWIDTH_DB;
        assert!((cqpsk_snr_estimate_db(total) - expected).abs() < 1e-9);
    }

    #[test]
    fn snr_estimate_is_capped_at_and_below_the_floor() {
        assert_eq!(cqpsk_snr_estimate_db(0.0), MAX_SNR_ESTIMATE_DB);
        assert_eq!(
            cqpsk_snr_estimate_db(CQPSK_PHASE_ERROR_FLOOR_RAD),
            MAX_SNR_ESTIMATE_DB
        );
        // Just above the floor the estimate would exceed the cap.
        let barely = CQPSK_PHASE_ERROR_FLOOR_RAD * 1.000_001;
        assert_eq!(cqpsk_snr_estimate_db(barely), MAX_SNR_ESTIMATE_DB);
        assert!(cqpsk_snr_estimate_db(0.2) < MAX_SNR_ESTIMATE_DB);
    }

    #[test]
    fn merge_and_take_keep_exact_sums() {
        let mut first = SymbolQuality::default();
        first.add(0.5, 2.0);
        let mut second = SymbolQuality::default();
        second.add(-0.5, 4.0);
        second.add(0.0, 0.0);
        first.merge(&second);
        assert_eq!(first.symbols(), 3);
        let metrics = first.metrics(Modulation::Cqpsk);
        assert!(
            (metrics.phase_error_rms_deg.unwrap() - 45.0 * (0.5_f64 / 3.0).sqrt()).abs() < 1e-9
        );
        assert!((metrics.power_dbfs.unwrap() - 10.0 * 2.0_f64.log10()).abs() < 1e-9);

        let taken = first.take();
        assert_eq!(taken.symbols(), 3);
        assert_eq!(first, SymbolQuality::default());
    }

    #[test]
    fn power_meter_averages_power() {
        let mut meter = PowerMeter::default();
        assert_eq!(meter.dbfs(), None);
        meter.add(1e-4);
        let mut other = PowerMeter::default();
        other.add(1e-4);
        meter.merge(&other);
        assert_eq!(meter.samples(), 2);
        assert!((meter.dbfs().unwrap() - (-40.0)).abs() < 1e-6);
    }

    #[test]
    fn power_meter_take_returns_the_mean_and_restarts() {
        let mut meter = PowerMeter::default();
        assert_eq!(meter.mean(), 0.0, "no samples");
        meter.add(1.0);
        meter.add(3.0);
        let taken = meter.take();
        assert_eq!(taken.mean(), 2.0);
        assert_eq!(meter, PowerMeter::default());
    }

    #[test]
    fn power_meter_with_zero_power_has_no_dbfs() {
        let mut meter = PowerMeter::default();
        meter.add(0.0);
        assert_eq!(meter.dbfs(), None);
    }
}
