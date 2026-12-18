//! CQPSK receive filter (#155).
//!
//! TIA-102.BAAA-B §8.5 filters the CQPSK I and Q signals with the Nyquist
//! raised cosine filter of §8.3: |H(f)| = 1 to 1920 Hz, a cosine taper to
//! zero at 2880 Hz (α = 0.2 at 4800 symbols/s). That *full* raised cosine
//! is already free of intersymbol interference (ISI) on its own, so the
//! receiver must not shape the pulse again. Its filter has to be flat
//! wherever the transmitted spectrum is non-zero, up to 2880 Hz, and may
//! only reject noise and adjacent energy above that. BAAA-B does not
//! specify a CQPSK receive filter (§8.6 covers only the discriminator
//! receiver).
//!
//! [`CqpskRxFilter::Spec`] is that filter: flat to 2880 Hz, then a cosine
//! taper to zero at 3840 Hz. [`CqpskRxFilter::Rrc`] is the root raised
//! cosine we used before #155. It is the matched filter for a *root*
//! raised cosine transmitter, which P25 does not use. The cascade of the
//! BAAA-B transmit filter and the RRC is not Nyquist: its symbol
//! signal-to-ISI ratio is about 22 dB, against more than 40 dB with the
//! spec filter. The RRC is kept only for live A/B comparison.

use std::f32::consts::{FRAC_PI_4, PI};
use std::sync::OnceLock;

use super::rrc_filter::design_rrc;
use crate::params::RxFilterParams;

/// IF sample rate of the CQPSK demodulator, in hertz.
const IF_SAMPLE_RATE_HZ: f32 = 24_000.0;

/// IF samples per symbol: 24 kHz over the P25 symbol rate of 4800
/// symbols/s (TIA-102.BAAA-B §8.2).
const SAMPLES_PER_SYMBOL: usize = 5;

/// Upper edge of the receive filter's flat passband, in hertz. The
/// transmit filter reaches zero here (TIA-102.BAAA-B §8.3), so a receive
/// filter flat to this edge passes the whole transmitted spectrum
/// unchanged.
pub const RX_PASSBAND_EDGE_HZ: f32 = 2880.0;

/// Frequency where the receive filter's cosine taper reaches zero, in
/// hertz. A design choice, not a BAAA-B figure: the taper is 960 Hz wide,
/// as wide as the transmit filter's own taper (1920 to 2880 Hz).
pub const RX_STOPBAND_EDGE_HZ: f32 = 3840.0;

/// Taps of the receive filter at the 24 kHz IF: ±5 symbols, the same
/// span and cost as the RRC it replaced.
pub const RX_TAPS: usize = 51;

/// Equivalent noise bandwidth of the spec receive filter relative to the
/// symbol rate, in dB: 6173 Hz against 4800 Hz. White noise reaches the
/// symbol decisions 1.09 dB stronger than through an RRC (whose noise
/// bandwidth is the symbol rate), so the SNR estimate adds it back.
pub const SPEC_RX_NOISE_BANDWIDTH_DB: f64 = 1.09;

/// Roll-off of the RRC receive filter used before #155 (as OP25).
const RRC_ROLLOFF: f32 = 0.2;

/// Below this, a denominator of the raised cosine formula counts as zero
/// and its limit is used instead.
const SINGULARITY_TOLERANCE: f32 = 1e-4;

/// Receive filter of the CQPSK demodulator.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CqpskRxFilter {
    /// Flat over the whole BAAA-B transmitted spectrum (to 2880 Hz),
    /// tapering to zero at 3840 Hz. The default since #155.
    #[default]
    Spec,
    /// Root raised cosine, α = 0.2: the filter used before #155. Its
    /// cascade with the BAAA-B transmitter leaves about 22 dB of ISI.
    /// For live A/B comparison only.
    Rrc,
}

impl CqpskRxFilter {
    /// Unit-energy FIR coefficients at the 24 kHz IF ([`RX_TAPS`] taps).
    pub fn coefficients(self) -> Vec<f32> {
        rx_filter_coefficients(&RxFilterParams {
            kind: self,
            ..RxFilterParams::default()
        })
    }
}

/// Unit-energy FIR coefficients at the 24 kHz IF of the receive filter
/// `params` describes.
pub fn rx_filter_coefficients(params: &RxFilterParams) -> Vec<f32> {
    match params.kind {
        CqpskRxFilter::Spec => design_spec_rx(
            params.passband_edge_hz,
            params.stopband_edge_hz,
            params.taps,
        ),
        CqpskRxFilter::Rrc => design_rrc(SAMPLES_PER_SYMBOL, RRC_ROLLOFF, params.taps),
    }
}

/// Error setting the process-wide CQPSK receive filter.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RxFilterError {
    /// The process-wide filter was already chosen.
    #[error("CQPSK receive filter already set to {current:?}; cannot change it to {requested:?}")]
    AlreadySet {
        /// The filter in force.
        current: CqpskRxFilter,
        /// The filter asked for.
        requested: CqpskRxFilter,
    },
}

/// The receive filter every CQPSK demodulator in this process uses, when
/// chosen at start-up (the hidden `--cqpsk-rx-filter` option).
///
/// Temporary: this global, [`CqpskRxFilter::Rrc`], [`RxFilterError`] and
/// the hidden option exist only for the live A/B of #155, and are to be
/// removed once it is done. If the switch has to outlive that A/B, move it
/// into `PipelineConfig` (next to `nid_integrity`) instead of keeping a
/// process-wide global.
static PROCESS_RX_FILTER: OnceLock<CqpskRxFilter> = OnceLock::new();

/// Choose the receive filter for every CQPSK demodulator built from now
/// on in this process. Call it once, at start-up, before any pipeline is
/// built. It exists for the live A/B of the old RRC against the spec
/// filter; without it every demodulator uses [`CqpskRxFilter::Spec`].
pub fn set_process_rx_filter(filter: CqpskRxFilter) -> Result<(), RxFilterError> {
    set_once(&PROCESS_RX_FILTER, filter)
}

/// The receive filter for CQPSK demodulators in this process: the one
/// chosen with [`set_process_rx_filter`], or [`CqpskRxFilter::Spec`].
pub fn process_rx_filter() -> CqpskRxFilter {
    chosen(&PROCESS_RX_FILTER)
}

/// Store `filter` in `cell` unless a filter is already there.
fn set_once(cell: &OnceLock<CqpskRxFilter>, filter: CqpskRxFilter) -> Result<(), RxFilterError> {
    cell.set(filter)
        .map_err(|requested| RxFilterError::AlreadySet {
            current: chosen(cell),
            requested,
        })
}

/// The filter in `cell`, or the default.
fn chosen(cell: &OnceLock<CqpskRxFilter>) -> CqpskRxFilter {
    cell.get().copied().unwrap_or_default()
}

/// Design the spec receive filter: a raised cosine response, flat to
/// `passband_edge_hz` and zero from `stopband_edge_hz` (by default
/// [`RX_PASSBAND_EDGE_HZ`] and [`RX_STOPBAND_EDGE_HZ`]), truncated to
/// `taps` with a Blackman window, at unit energy.
///
/// A raised cosine of "symbol rate" R and roll-off α is flat to
/// (1 − α)·R/2 and zero from (1 + α)·R/2, so by default R = 6720 Hz and
/// α = 1/7.
fn design_spec_rx(passband_edge_hz: f32, stopband_edge_hz: f32, taps: usize) -> Vec<f32> {
    let rate = passband_edge_hz + stopband_edge_hz;
    let rolloff = (stopband_edge_hz - passband_edge_hz) / rate;
    let centre = (taps - 1) as f32 / 2.0;
    let mut coefficients: Vec<f32> = (0..taps)
        .map(|i| {
            let t = (i as f32 - centre) * rate / IF_SAMPLE_RATE_HZ;
            raised_cosine(t, rolloff) * blackman(i, taps)
        })
        .collect();
    normalize_energy(&mut coefficients);
    coefficients
}

/// Raised cosine impulse response at `t` symbol periods, roll-off
/// `rolloff`, with h(0) = 1.
pub(crate) fn raised_cosine(t: f32, rolloff: f32) -> f32 {
    let sinc = if t.abs() < SINGULARITY_TOLERANCE {
        1.0
    } else {
        (PI * t).sin() / (PI * t)
    };
    let denominator = 1.0 - (2.0 * rolloff * t).powi(2);
    if denominator.abs() < SINGULARITY_TOLERANCE {
        // Limit at |t| = 1/(2α): cos(πα·t) / (1 − (2α·t)²) → π/4.
        return sinc * FRAC_PI_4;
    }
    sinc * (PI * rolloff * t).cos() / denominator
}

/// Blackman window value for tap `i` of `taps`.
fn blackman(i: usize, taps: usize) -> f32 {
    let x = i as f32 / (taps - 1) as f32;
    0.42 - 0.5 * (2.0 * PI * x).cos() + 0.08 * (4.0 * PI * x).cos()
}

/// Scale coefficients to unit energy (no change if they are all zero).
pub(crate) fn normalize_energy(coefficients: &mut [f32]) {
    let norm = coefficients.iter().map(|c| c * c).sum::<f32>().sqrt();
    if norm > 0.0 {
        for c in coefficients {
            *c /= norm;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::cqpsk_mod::nyquist_raised_cosine;
    use crate::dsp::rrc_filter::RrcFilter;

    /// Roll-off of the transmit Nyquist raised cosine filter: flat to
    /// 1920 Hz and zero from 2880 Hz, at 4800 symbols/s (TIA-102.BAAA-B
    /// §8.3).
    const TX_ROLLOFF: f32 = 0.2;

    /// Magnitude response of real coefficients at `hz`, linear.
    fn magnitude(coefficients: &[f32], hz: f32) -> f32 {
        let w = 2.0 * PI * hz / IF_SAMPLE_RATE_HZ;
        let (re, im) = coefficients
            .iter()
            .enumerate()
            .fold((0.0, 0.0), |(re, im), (n, &c)| {
                (re + c * (w * n as f32).cos(), im - c * (w * n as f32).sin())
            });
        (re * re + im * im).sqrt()
    }

    /// Symbol signal-to-ISI ratio of the BAAA-B transmit filter followed
    /// by `rx`, in dB: the cascade's centre tap against its taps at every
    /// other symbol instant.
    fn cascade_sir_db(rx: &[f32]) -> f32 {
        let tx = nyquist_raised_cosine(SAMPLES_PER_SYMBOL, TX_ROLLOFF);
        let mut cascade = vec![0.0_f32; tx.len() + rx.len() - 1];
        for (i, a) in tx.iter().enumerate() {
            for (j, b) in rx.iter().enumerate() {
                cascade[i + j] += a * b;
            }
        }
        let centre = cascade.len() / 2;
        let isi: f32 = (centre % SAMPLES_PER_SYMBOL..cascade.len())
            .step_by(SAMPLES_PER_SYMBOL)
            .filter(|&n| n != centre)
            .map(|n| cascade[n] * cascade[n])
            .sum();
        10.0 * (cascade[centre] * cascade[centre] / isi).log10()
    }

    #[test]
    fn spec_cascade_is_nyquist() {
        let sir = cascade_sir_db(&CqpskRxFilter::Spec.coefficients());
        assert!(sir >= 40.0, "spec RX cascade SIR {sir:.1} dB");
    }

    /// Regression guard that documents the #155 bug: the RRC after the
    /// BAAA-B transmitter leaves about 22 dB of ISI.
    #[test]
    fn rrc_cascade_leaves_isi() {
        let sir = cascade_sir_db(&CqpskRxFilter::Rrc.coefficients());
        assert!(
            (20.0..24.0).contains(&sir),
            "RRC RX cascade SIR {sir:.1} dB"
        );
    }

    /// Equivalent noise bandwidth of `coefficients` relative to the symbol
    /// rate, in dB.
    fn noise_bandwidth_db(coefficients: &[f32]) -> f64 {
        let energy: f64 = coefficients.iter().map(|&c| f64::from(c * c)).sum();
        let dc_gain: f64 = coefficients.iter().map(|&c| f64::from(c)).sum();
        let hertz = f64::from(IF_SAMPLE_RATE_HZ) * energy / (dc_gain * dc_gain);
        10.0 * (hertz / 4800.0).log10()
    }

    #[test]
    fn noise_bandwidth_constant_matches_the_filters() {
        let spec = noise_bandwidth_db(&CqpskRxFilter::Spec.coefficients());
        assert!(
            (spec - SPEC_RX_NOISE_BANDWIDTH_DB).abs() < 0.01,
            "spec: {spec:.3} dB"
        );
        let rrc = noise_bandwidth_db(&CqpskRxFilter::Rrc.coefficients());
        assert!(
            rrc.abs() < 0.05,
            "an RRC's noise bandwidth is the symbol rate: {rrc:.3} dB"
        );
    }

    #[test]
    fn spec_filter_shape() {
        let coefficients = CqpskRxFilter::Spec.coefficients();
        assert_eq!(coefficients.len(), RX_TAPS);
        let energy: f32 = coefficients.iter().map(|c| c * c).sum();
        assert!((energy - 1.0).abs() < 1e-5, "energy {energy}");
        for i in 0..RX_TAPS / 2 {
            let mirror = coefficients[RX_TAPS - 1 - i];
            assert!((coefficients[i] - mirror).abs() < 1e-6, "tap {i}");
        }
        let dc = magnitude(&coefficients, 0.0);
        let db = |hz| 20.0 * (magnitude(&coefficients, hz) / dc).log10();
        // Flat where the transmitted spectrum is strong; the 51-tap window
        // softens the edge (-0.2 dB at 2400 Hz, -1.6 dB at 2880 Hz, where
        // the transmit filter is already at zero); over 60 dB of rejection
        // from one symbol rate up.
        assert!(db(1920.0).abs() < 0.05, "1920 Hz: {:.2} dB", db(1920.0));
        assert!(db(2400.0) > -0.3, "2400 Hz: {:.2} dB", db(2400.0));
        assert!(db(2880.0) > -2.0, "2880 Hz: {:.2} dB", db(2880.0));
        for hz in [4800.0, 6000.0, 9000.0, 12_000.0] {
            assert!(db(hz) < -60.0, "{hz} Hz: {:.2} dB", db(hz));
        }
    }

    /// The A/B option must rebuild exactly the filter used before #155:
    /// `RrcFilter::new(4800.0, 24_000.0, 0.2, 5)`, read as its impulse
    /// response.
    #[test]
    fn rrc_filter_matches_the_old_design() {
        let mut old = RrcFilter::new(4800.0, 24_000.0, 0.2, 5);
        let impulse_response: Vec<f32> = (0..RX_TAPS)
            .map(|n| old.process(if n == 0 { 1.0 } else { 0.0 }))
            .collect();
        assert_eq!(CqpskRxFilter::Rrc.coefficients(), impulse_response);
    }

    #[test]
    fn raised_cosine_is_nyquist_and_finite_at_its_singularity() {
        assert_eq!(raised_cosine(0.0, 0.2), 1.0);
        for t in 1..6 {
            assert!(raised_cosine(t as f32, 0.2).abs() < 1e-6, "t = {t}");
        }
        // 1/(2α) = 2.5 symbol periods: the formula's 0/0 point.
        let limit = raised_cosine(2.5, 0.2);
        let near = raised_cosine(2.5 + 1e-3, 0.2);
        assert!(
            limit.is_finite() && (limit - near).abs() < 1e-3,
            "{limit} vs {near}"
        );
    }

    #[test]
    fn normalize_energy_leaves_zeros_alone() {
        let mut zeros = [0.0_f32; 3];
        normalize_energy(&mut zeros);
        assert_eq!(zeros, [0.0; 3]);
        let mut taps = [3.0_f32, 4.0];
        normalize_energy(&mut taps);
        assert_eq!(taps, [0.6, 0.8]);
    }

    #[test]
    fn process_filter_defaults_to_spec() {
        // No test sets the process-wide filter: setting it would leak into
        // every other test in this binary. `set_once` is tested on its own
        // cell instead.
        assert_eq!(process_rx_filter(), CqpskRxFilter::Spec);
        assert_eq!(CqpskRxFilter::default(), CqpskRxFilter::Spec);
    }

    #[test]
    fn set_once_keeps_the_first_choice() {
        let cell = OnceLock::new();
        assert_eq!(chosen(&cell), CqpskRxFilter::Spec);
        assert_eq!(set_once(&cell, CqpskRxFilter::Rrc), Ok(()));
        assert_eq!(chosen(&cell), CqpskRxFilter::Rrc);
        assert_eq!(
            set_once(&cell, CqpskRxFilter::Spec),
            Err(RxFilterError::AlreadySet {
                current: CqpskRxFilter::Rrc,
                requested: CqpskRxFilter::Spec,
            })
        );
        assert_eq!(chosen(&cell), CqpskRxFilter::Rrc);
    }

    #[test]
    fn already_set_error_names_both_filters() {
        let error = RxFilterError::AlreadySet {
            current: CqpskRxFilter::Spec,
            requested: CqpskRxFilter::Rrc,
        };
        assert_eq!(
            error.to_string(),
            "CQPSK receive filter already set to Spec; cannot change it to Rrc"
        );
    }
}
