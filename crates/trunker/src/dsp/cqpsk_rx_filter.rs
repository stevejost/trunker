//! CQPSK receive filter (#155, #165).
//!
//! TIA-102.BAAA-B §8.5 filters the CQPSK I and Q signals with the Nyquist
//! raised cosine filter of §8.3: |H(f)| = 1 to 1920 Hz, a cosine taper to
//! zero at 2880 Hz (α = 0.2 at 4800 symbols/s). That *full* raised cosine
//! is free of intersymbol interference (ISI) on its own, so the receiver
//! must not shape the pulse again. BAAA-B does not specify a CQPSK receive
//! filter (§8.6 covers only the discriminator receiver).
//!
//! The SRRCS transmitters do not send that pulse. Measured on the air
//! (#164), their pulse is a Gaussian of B·T 0.423 (−3 dB at 2030 Hz,
//! −11.7 dB at 4 kHz, −26 dB at 6 kHz, then a cliff), linear and the same
//! on every recording, receiver and channel to 0.2 dB. A Gaussian that
//! wide is nearly Nyquist on its own (about −35 dB of ISI behind a flat
//! receiver, −41 dB without the cliff); a receive filter narrower than
//! the pulse cuts its skirts and *creates* ISI. So the receive filter must be flat over the pulse,
//! not over the BAAA-B band.
//!
//! [`CqpskRxFilter::Spec`] keeps the spec's raised cosine *shape* with
//! edges taken from the measurement: flat to 4000 Hz, then a cosine taper
//! to zero at 6000 Hz. Behind today's decimators its symbol
//! signal-to-ISI ratio (SIR) against the measured pulse is 37.5 dB or
//! more at every supported rate and at carrier offsets up to 600 Hz; the
//! #155 edges (flat to 2880 Hz, zero at 3840 Hz, flat over the BAAA-B
//! band) gave 23 to 29 dB. Against the BAAA-B pulse it gives 25 to 31 dB,
//! because the decimators' droop inside the BAAA-B band (−1.2 dB at
//! 2880 Hz at 2.4 MS/s) is no longer an edge of a flat response; that
//! pulse is not on the air.
//!
//! [`CqpskRxFilter::Rrc`] is the root raised cosine we used before #155.
//! It is the matched filter for a *root* raised cosine transmitter, which
//! P25 does not use. It is kept only for live A/B comparison.

use std::f32::consts::{FRAC_PI_4, PI};
use std::sync::OnceLock;

use super::agc::DEFAULT_REFERENCE;
use super::cqpsk_mod::nyquist_raised_cosine;
use super::fir_filter::design_rrc;
use crate::params::RxFilterParams;

/// IF sample rate of the CQPSK demodulator, in hertz.
const IF_SAMPLE_RATE_HZ: f32 = 24_000.0;

/// IF samples per symbol: 24 kHz over the P25 symbol rate of 4800
/// symbols/s (TIA-102.BAAA-B §8.2).
const SAMPLES_PER_SYMBOL: usize = 5;

/// Upper edge of the receive filter's flat passband, in hertz. From the
/// #164 measurement of the on-air pulse, not from BAAA-B: the pulse is
/// still −11.7 dB at 4 kHz, and with this edge and
/// [`RX_STOPBAND_EDGE_HZ`] the decimator and receive filter leave
/// 37.5 dB or more of symbol SIR on it at every supported rate and at
/// carrier offsets up to 600 Hz. On air, decoding is about equally good
/// for passband edges from 4000 to 5500 Hz (#165).
pub const RX_PASSBAND_EDGE_HZ: f32 = 4000.0;

/// Frequency where the receive filter's cosine taper reaches zero, in
/// hertz. From the #164 measurement: the on-air pulse is −26 dB here and
/// falls off a cliff above it (−30 dB at 6.25 kHz).
pub const RX_STOPBAND_EDGE_HZ: f32 = 6000.0;

/// Taps of the receive filter at the 24 kHz IF: ±5 symbols, the same
/// span and cost as the RRC it replaced.
pub const RX_TAPS: usize = 51;

/// Effective noise bandwidth of the spec receive filter on the measured
/// on-air pulse, relative to the symbol rate, in dB: 1/g₀², where g₀ is
/// the peak of the unit-energy pulse convolved with the unit-energy
/// filter (the loss against a matched filter). White noise reaches the
/// differential phase decisions with a variance of this over Es/N0, so
/// the SNR estimate adds it back.
///
/// The filter's own equivalent noise bandwidth is 9302 Hz, 2.87 dB over
/// the symbol rate, and on the BAAA-B raised cosine it would lose
/// 2.65 dB. The Gaussian on-air pulse (#164) is much closer to the
/// filter's shape, so it loses only 0.73 dB. Before #165 the constant was
/// 1.09 dB: the own noise bandwidth of the 2880/3840 Hz filter. This is
/// the filter alone, as on an IF clip: in a wideband decode the
/// decimators' droop brings it to 0.41 dB at 2.4 MS/s and 0.24 dB at
/// 6 MS/s, so there the estimate reads 0.3 to 0.5 dB high.
pub const RX_EFFECTIVE_NOISE_BANDWIDTH_DB: f64 = 0.73;

/// Roll-off of the RRC receive filter used before #155 (as OP25).
const RRC_ROLLOFF: f32 = 0.2;

/// Roll-off of the transmit Nyquist raised cosine filter: flat to
/// 1920 Hz and zero from 2880 Hz, at 4800 symbols/s (TIA-102.BAAA-B
/// §8.3).
pub const TX_ROLLOFF: f32 = 0.2;

/// Below this, a denominator of the raised cosine formula counts as zero
/// and its limit is used instead.
const SINGULARITY_TOLERANCE: f32 = 1e-4;

/// Receive filter of the CQPSK demodulator. Serialized as `spec` or
/// `rrc` (investigation manifests).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CqpskRxFilter {
    /// Raised cosine shape, flat to [`RX_PASSBAND_EDGE_HZ`] and zero from
    /// [`RX_STOPBAND_EDGE_HZ`]: flat over the measured on-air pulse
    /// (#165). The default since #155 (with narrower edges until #165).
    #[default]
    Spec,
    /// Root raised cosine, α = 0.2: the filter used before #155. Its
    /// cascade with the BAAA-B transmitter leaves about 22 dB of ISI, and
    /// behind the decimators the measured pulse is left with 16 to 19 dB.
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

/// Power of the on-time symbols after the receive filter `rx_coefficients`
/// (|symbol|², the AGC's full scale 1.0 squared), at the nominal level:
/// the AGC holds the IF at `agc_reference` RMS and the IF carries only
/// the BAAA-B transmitted signal.
///
/// A unit-energy transmit pulse at 5 samples per symbol has mean power
/// 1/5 per sample, so the AGC scales it by √5 · `agc_reference`; the
/// symbol is then that times the peak of the transmit-receive cascade.
/// About 1.96 with the defaults (`agc_reference` 0.85, spec filter): the
/// spec filter passes the BAAA-B signal band with 4.3 dB of gain (6.1 dB
/// with the narrower #155 edges, when the CC-sample clip measured 3.26
/// against 2.94, as noise inside the band adds to it).
///
/// This stays the BAAA-B pulse, although the SRRCS transmitters send a
/// wider one (#164, about 3.05 here): it is the scale the Costas
/// detector's clip and optional normalisation were measured against
/// (`costas.error_clip` 0, 1 and 2 were neutral on the clips, RUSH1M and
/// OLD), and a nominal from the measured pulse would move that clip
/// without a measurement behind the move. Changing it is an RF decision
/// with a gold re-measurement.
pub fn nominal_symbol_power(agc_reference: f32, rx_coefficients: &[f32]) -> f32 {
    let transmit = nyquist_raised_cosine(SAMPLES_PER_SYMBOL, TX_ROLLOFF);
    let peak = (0..transmit.len() + rx_coefficients.len() - 1)
        .map(|n| {
            transmit
                .iter()
                .enumerate()
                .filter_map(|(i, t)| Some(t * rx_coefficients.get(n.checked_sub(i)?)?))
                .sum::<f32>()
                .abs()
        })
        .fold(0.0, f32::max);
    SAMPLES_PER_SYMBOL as f32 * (agc_reference * peak).powi(2)
}

/// [`nominal_symbol_power`] of the default AGC reference and the spec
/// receive filter.
pub fn default_nominal_symbol_power() -> f32 {
    nominal_symbol_power(DEFAULT_REFERENCE, &CqpskRxFilter::Spec.coefficients())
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
    use crate::dsp::cqpsk_mod::{TransmitPulse, cqpsk_modulate, measured_pulse_response};
    use crate::dsp::fir_filter::FirFilter;
    use crate::p25::types::Dibit;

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

    /// The #155 edges, flat over the BAAA-B spectrum (§8.3: zero from
    /// 2880 Hz), the default until #165.
    const BAAA_B_PASSBAND_EDGE_HZ: f32 = 2880.0;
    const BAAA_B_STOPBAND_EDGE_HZ: f32 = 3840.0;

    /// Frequency step of the full-chain response, in hertz.
    const GRID_STEP_HZ: f64 = 10.0;

    /// The full-chain response is computed to ± this, in hertz: neither
    /// transmit pulse has energy above 7 kHz.
    const GRID_EDGE_HZ: f64 = 8000.0;

    /// Symbols each side of the centre counted as ISI.
    const ISI_SPAN_SYMBOLS: i32 = 12;

    /// Timing phases tried per symbol period.
    const TIMING_PHASES: i32 = 50;

    /// Amplitude response of the BAAA-B §8.3 raised cosine at `hz`.
    fn baaa_b_response(hz: f64) -> f64 {
        let f = hz.abs();
        if f <= 1920.0 {
            1.0
        } else if f >= 2880.0 {
            0.0
        } else {
            0.5 * (1.0 + (std::f64::consts::PI * (f - 1920.0) / 960.0).cos())
        }
    }

    /// Zero-phase amplitude response at `hz` of symmetric FIR taps at
    /// `sample_rate` (the filters' constant delay is left out).
    fn zero_phase_response(taps: &[f32], sample_rate: f64, hz: f64) -> f64 {
        let centre = (taps.len() - 1) as f64 / 2.0;
        let w = 2.0 * std::f64::consts::PI * hz / sample_rate;
        taps.iter()
            .enumerate()
            .map(|(n, &c)| f64::from(c) * (w * (n as f64 - centre)).cos())
            .sum()
    }

    /// Symbol SIR, in dB, of the transmit pulse `pulse` (amplitude
    /// response in hertz) through the production front end for
    /// `sample_rate` and the receive filter `rx`, with the carrier
    /// `offset_hz` off the channel centre, at the best timing phase.
    ///
    /// The front end is the channelizer's channel filter (#145), the
    /// decimation cascade as one filter at the input rate. It and the
    /// receive filter run before the Costas loop removes the offset, so
    /// in the signal's own frame they act at f + offset. Every filter is
    /// linear phase, so the cascade is computed from zero-phase responses
    /// on a 10 Hz grid; no aliasing enters, since the pulse is zero
    /// beyond 7 kHz.
    fn full_chain_sir_db(
        pulse: fn(f64) -> f64,
        sample_rate: u32,
        rx: &[f32],
        offset_hz: f64,
    ) -> f64 {
        let params = crate::params::ReceiverParams::production().decimation;
        let channelizer = crate::dsp::channelizer::Channelizer::new(sample_rate, &params).unwrap();
        let front_end = channelizer.prototype();
        let cascade = |hz: f64| -> f64 {
            let at = hz + offset_hz;
            pulse(hz)
                * zero_phase_response(front_end, f64::from(sample_rate), at)
                * zero_phase_response(rx, f64::from(IF_SAMPLE_RATE_HZ), at)
        };
        let points = (2.0 * GRID_EDGE_HZ / GRID_STEP_HZ) as usize + 1;
        let spectrum: Vec<(f64, f64)> = (0..points)
            .map(|k| {
                let hz = -GRID_EDGE_HZ + k as f64 * GRID_STEP_HZ;
                (hz, cascade(hz))
            })
            .collect();
        let impulse = |seconds: f64| -> num_complex::Complex<f64> {
            spectrum
                .iter()
                .map(|&(hz, h)| {
                    num_complex::Complex::from_polar(h, 2.0 * std::f64::consts::PI * hz * seconds)
                })
                .sum()
        };
        let symbol = 1.0 / 4800.0;
        (-TIMING_PHASES / 2..=TIMING_PHASES / 2)
            .map(|phase| {
                let t0 = f64::from(phase) * symbol / f64::from(TIMING_PHASES);
                let isi: f64 = (-ISI_SPAN_SYMBOLS..=ISI_SPAN_SYMBOLS)
                    .filter(|&k| k != 0)
                    .map(|k| impulse(t0 + f64::from(k) * symbol).norm_sqr())
                    .sum();
                10.0 * (impulse(t0).norm_sqr() / isi).log10()
            })
            .fold(f64::NEG_INFINITY, f64::max)
    }

    /// The #165 guard: against the pulse measured on the air (#164), the
    /// decimator and the default receive filter leave at least 35 dB of
    /// symbol SIR at 2.4 and 6 MS/s, with the carrier on the channel
    /// centre and 600 Hz off it (the SRRCS recordings measure 450 to
    /// 600 Hz). The #155 filter left 23 to 29 dB.
    #[test]
    fn full_chain_is_isi_free_on_the_measured_pulse() {
        let rx = CqpskRxFilter::Spec.coefficients();
        for sample_rate in [2_400_000, 6_000_000] {
            for offset_hz in [0.0, 600.0] {
                let sir = full_chain_sir_db(measured_pulse_response, sample_rate, &rx, offset_hz);
                assert!(
                    sir >= 35.0,
                    "{sample_rate} S/s, {offset_hz} Hz off: SIR {sir:.1} dB"
                );
            }
        }
    }

    /// Documents why #165 moved the edges: the #155 filter, flat only
    /// over the BAAA-B band, cuts the measured pulse's skirts.
    #[test]
    fn baaa_b_edges_leave_isi_on_the_measured_pulse() {
        let rx = design_spec_rx(BAAA_B_PASSBAND_EDGE_HZ, BAAA_B_STOPBAND_EDGE_HZ, RX_TAPS);
        for sample_rate in [2_400_000, 6_000_000] {
            for offset_hz in [0.0, 600.0] {
                let sir = full_chain_sir_db(measured_pulse_response, sample_rate, &rx, offset_hz);
                assert!(
                    (20.0..30.0).contains(&sir),
                    "{sample_rate} S/s, {offset_hz} Hz off: SIR {sir:.1} dB"
                );
            }
        }
    }

    /// The spec case, documented: against the BAAA-B raised cosine (which
    /// is not what SRRCS sends) the default filter leaves 25 to 31 dB.
    /// The filter itself is flat over the BAAA-B band; what is left is the
    /// decimators' droop inside it (-1.2 dB at 2880 Hz at 2.4 MS/s), which
    /// the wider pulse hides.
    #[test]
    fn full_chain_on_the_baaa_b_pulse() {
        let rx = CqpskRxFilter::Spec.coefficients();
        for sample_rate in [2_400_000, 6_000_000] {
            for offset_hz in [0.0, 600.0] {
                let sir = full_chain_sir_db(baaa_b_response, sample_rate, &rx, offset_hz);
                assert!(
                    (24.0..33.0).contains(&sir),
                    "{sample_rate} S/s, {offset_hz} Hz off: SIR {sir:.1} dB"
                );
            }
        }
    }

    /// Equivalent noise bandwidth of `coefficients` relative to the symbol
    /// rate, in dB.
    fn noise_bandwidth_db(coefficients: &[f32]) -> f64 {
        let energy: f64 = coefficients.iter().map(|&c| f64::from(c * c)).sum();
        let dc_gain: f64 = coefficients.iter().map(|&c| f64::from(c)).sum();
        let hertz = f64::from(IF_SAMPLE_RATE_HZ) * energy / (dc_gain * dc_gain);
        10.0 * (hertz / 4800.0).log10()
    }

    /// Effective noise bandwidth, in dB, of the receive filter `rx` on
    /// the transmit pulse `pulse`: 1/g₀², g₀ the peak of their unit-energy
    /// convolution.
    fn effective_noise_bandwidth_db(pulse: TransmitPulse, rx: &[f32]) -> f64 {
        let transmit = pulse.taps(SAMPLES_PER_SYMBOL);
        let peak = (0..transmit.len() + rx.len() - 1)
            .map(|n| {
                transmit
                    .iter()
                    .enumerate()
                    .filter_map(|(i, t)| Some(f64::from(t * rx.get(n.checked_sub(i)?)?)))
                    .sum::<f64>()
                    .abs()
            })
            .fold(0.0, f64::max);
        -20.0 * peak.log10()
    }

    #[test]
    fn effective_noise_bandwidth_constant_matches_the_filter_on_the_measured_pulse() {
        let spec = CqpskRxFilter::Spec.coefficients();
        let measured = effective_noise_bandwidth_db(TransmitPulse::MeasuredSrrcs, &spec);
        assert!(
            (measured - RX_EFFECTIVE_NOISE_BANDWIDTH_DB).abs() < 0.01,
            "measured pulse: {measured:.3} dB"
        );
    }

    /// The BAAA-B case, documented: the filter is flat over the raised
    /// cosine, so the effective figure is the filter's own noise
    /// bandwidth (2.87 dB) less the raised cosine's 1 - α/4 (0.22 dB).
    /// A matched filter (the pulse itself) loses nothing.
    #[test]
    fn effective_noise_bandwidth_of_the_baaa_b_pulse_is_the_filters() {
        let spec = CqpskRxFilter::Spec.coefficients();
        let filter = noise_bandwidth_db(&spec);
        assert!((filter - 2.87).abs() < 0.01, "filter: {filter:.3} dB");
        let baaa_b = effective_noise_bandwidth_db(TransmitPulse::RaisedCosine(TX_ROLLOFF), &spec);
        let expected = filter + 10.0 * (1.0 - f64::from(TX_ROLLOFF) / 4.0).log10();
        assert!(
            (baaa_b - expected).abs() < 0.02,
            "{baaa_b:.3} vs {expected:.3} dB"
        );
        let measured = TransmitPulse::MeasuredSrrcs.taps(SAMPLES_PER_SYMBOL);
        let matched = effective_noise_bandwidth_db(TransmitPulse::MeasuredSrrcs, &measured);
        assert!(matched.abs() < 0.01, "matched: {matched:.3} dB");
    }

    #[test]
    fn nominal_symbol_power_is_what_the_filter_hands_on() {
        // A long modulated signal at 0.85 RMS through the spec filter:
        // the mean |on-time symbol|² is the nominal symbol power.
        let coefficients = CqpskRxFilter::Spec.coefficients();
        let mut state: u32 = 0x1234_5678;
        let dibits: Vec<Dibit> = (0..4000)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                Dibit::new((state >> 30) as u8)
            })
            .collect();
        let signal = cqpsk_modulate(&dibits, SAMPLES_PER_SYMBOL, TX_ROLLOFF);
        let rms = (signal.iter().map(|s| s.norm_sqr()).sum::<f32>() / signal.len() as f32).sqrt();
        let half = coefficients.len() / 2;
        let symbols: Vec<f32> = (100..dibits.len() - 100)
            .map(|k| {
                let at = k * SAMPLES_PER_SYMBOL;
                let filtered: num_complex::Complex<f32> = coefficients
                    .iter()
                    .enumerate()
                    .map(|(i, &c)| signal[at + half - i] * c)
                    .sum();
                (filtered * (0.85 / rms)).norm_sqr()
            })
            .collect();
        let measured = symbols.iter().sum::<f32>() / symbols.len() as f32;
        let nominal = nominal_symbol_power(0.85, &coefficients);
        assert!((nominal - 1.96).abs() < 0.02, "nominal {nominal}");
        assert!(
            (measured / nominal - 1.0).abs() < 0.01,
            "{measured} vs {nominal}"
        );
    }

    #[test]
    fn nominal_symbol_power_scales_with_the_agc_reference() {
        let coefficients = CqpskRxFilter::Spec.coefficients();
        let ratio =
            nominal_symbol_power(1.7, &coefficients) / nominal_symbol_power(0.85, &coefficients);
        assert!((ratio - 4.0).abs() < 1e-4, "{ratio}");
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
        // Flat over the measured pulse to 3.5 kHz; the 51-tap window
        // softens the edges (-0.5 dB at 4000 Hz, -25.6 dB at 6000 Hz,
        // where the pulse itself is at -26 dB); over 80 dB of rejection
        // from 7 kHz up.
        assert!(db(2880.0).abs() < 0.05, "2880 Hz: {:.2} dB", db(2880.0));
        assert!(db(3500.0) > -0.1, "3500 Hz: {:.2} dB", db(3500.0));
        assert!(db(4000.0) > -1.0, "4000 Hz: {:.2} dB", db(4000.0));
        assert!(db(6000.0) < -20.0, "6000 Hz: {:.2} dB", db(6000.0));
        for hz in [7000.0, 9000.0, 12_000.0] {
            assert!(db(hz) < -80.0, "{hz} Hz: {:.2} dB", db(hz));
        }
    }

    /// The A/B option must rebuild exactly the filter used before #155:
    /// `FirFilter::rrc(4800.0, 24_000.0, 0.2, 5)`, read as its impulse
    /// response.
    #[test]
    fn rrc_filter_matches_the_old_design() {
        let mut old = FirFilter::rrc(4800.0, 24_000.0, 0.2, 5);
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
