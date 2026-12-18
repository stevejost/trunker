//! CQPSK (pi/4 DQPSK) test signal modulator.
//!
//! Generates synthetic CQPSK baseband signals from a dibit sequence
//! using the TIA-102.BAAA-B Table 21 I/Q lookup table. Two transmit
//! pulses are available ([`TransmitPulse`]): the Nyquist raised cosine
//! of §8.3, as §8.5 specifies, and the pulse measured on the SRRCS air
//! (#164), which is much wider. Used for testing the CQPSK demodulation
//! chain end-to-end.
//!
//! Until #155 this transmitted a *root* raised cosine, which matched our
//! RRC receive filter but not the air interface, so no test could see
//! that the RRC receiver leaves intersymbol interference on real signals.

use std::f32::consts::FRAC_1_SQRT_2;
use std::f64::consts::PI;

use num_complex::Complex;

use super::cqpsk_rx_filter::{normalize_energy, raised_cosine};
use crate::p25::types::Dibit;

/// Span of the transmit filter on each side of its centre, in symbols.
/// A real transmitter's filter is long; truncating the raised cosine at
/// ±5 symbols would itself limit the symbol SIR after the spec receive
/// filter to about 39 dB, where ±8 gives the untruncated 44 dB.
const TX_SPAN_SYMBOLS: usize = 8;

/// P25 symbol rate, in symbols per second (TIA-102.BAAA-B §8.2).
const SYMBOL_RATE_HZ: f64 = 4800.0;

/// Standard deviation of the measured SRRCS pulse's Gaussian amplitude
/// response, in hertz (#164): |P(f)| = exp(−f²/2σ²), which is −3 dB at
/// 2030 Hz (B·T 0.423). It fits the median pulse of four recordings, two
/// receivers and the control and voice channels to 0.04 dB RMS from 0 to
/// 5.5 kHz, and is already −11.7 dB at 4 kHz and −26.3 dB at 6 kHz.
const MEASURED_PULSE_SIGMA_HZ: f64 = 2438.0;

/// Where the measured pulse's cliff starts, in hertz (#164). Above 6 kHz
/// the pulse falls faster than the Gaussian (−29.9 dB at 6.25 kHz,
/// −35.3 dB at 6.5 kHz), as if the transmitter had a ±6.25 kHz channel
/// filter.
const MEASURED_PULSE_CLIFF_START_HZ: f64 = 6000.0;

/// Where the cosine taper of the measured pulse's cliff reaches zero, in
/// hertz. With [`MEASURED_PULSE_CLIFF_START_HZ`] it gives −29.9 dB at
/// 6.25 kHz and −36.9 dB at 6.5 kHz; beyond that the measurement is at
/// its −44 dB floor.
const MEASURED_PULSE_CLIFF_END_HZ: f64 = 7000.0;

/// Frequency step of the numerical inverse Fourier transform that turns
/// the measured pulse's response into taps, in hertz.
const PULSE_INTEGRATION_STEP_HZ: f64 = 1.0;

/// Number of phase states in the pi/4 DQPSK constellation.
const NUM_PHASE_STATES: usize = 8;

/// Shorthand for 1/sqrt(2) used in the I/Q lookup table.
const S: f32 = FRAC_1_SQRT_2;

/// Next-state table from TIA-102.BAAA-B Table 21.
///
/// Indexed as `NEXT_STATE[current_state][dibit_bits]`.
/// Dibit ordering: 00=0, 01=1, 10=2, 11=3.
const NEXT_STATE: [[u8; 4]; NUM_PHASE_STATES] = [
    [1, 3, 7, 5], // state 0: 00->1, 01->3, 10->7, 11->5
    [2, 4, 0, 6], // state 1
    [3, 5, 1, 7], // state 2
    [4, 6, 2, 0], // state 3
    [5, 7, 3, 1], // state 4
    [6, 0, 4, 2], // state 5
    [7, 1, 5, 3], // state 6
    [0, 2, 6, 4], // state 7
];

/// I/Q levels from TIA-102.BAAA-B Table 21.
///
/// Indexed as `IQ_LEVELS[current_state][dibit_bits]` -> (I, Q).
/// Values are exact: 1/sqrt(2) for diagonal points, 0.0/1.0 for axis points.
const IQ_LEVELS: [[(f32, f32); 4]; NUM_PHASE_STATES] = [
    [(S, S), (-S, S), (S, -S), (-S, -S)],               // state 0
    [(0.0, 1.0), (-1.0, 0.0), (1.0, 0.0), (0.0, -1.0)], // state 1
    [(-S, S), (-S, -S), (S, S), (S, -S)],               // state 2
    [(-1.0, 0.0), (0.0, -1.0), (0.0, 1.0), (1.0, 0.0)], // state 3
    [(-S, -S), (S, -S), (-S, S), (S, S)],               // state 4
    [(0.0, -1.0), (1.0, 0.0), (-1.0, 0.0), (0.0, 1.0)], // state 5
    [(S, -S), (S, S), (-S, -S), (-S, S)],               // state 6
    [(1.0, 0.0), (0.0, 1.0), (0.0, -1.0), (-1.0, 0.0)], // state 7
];

/// Transmit pulse of a synthetic CQPSK signal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TransmitPulse {
    /// The TIA-102.BAAA-B §8.3 Nyquist raised cosine of this roll-off
    /// (0.2 in the spec): flat to 1920 Hz, zero from 2880 Hz, and free of
    /// intersymbol interference on its own.
    RaisedCosine(f32),
    /// The pulse measured on the SRRCS air (#164): see
    /// [`measured_pulse_response`]. Not Nyquist, but close: about −35 dB
    /// of symbol-spaced ISI on its own, as #164 found from the measured
    /// taps (−41 dB for the Gaussian alone; the cliff adds the rest).
    MeasuredSrrcs,
}

impl TransmitPulse {
    /// Unit-energy taps of the pulse at `samples_per_symbol`, spanning
    /// ±[`TX_SPAN_SYMBOLS`] symbols.
    pub fn taps(self, samples_per_symbol: usize) -> Vec<f32> {
        match self {
            Self::RaisedCosine(rolloff) => nyquist_raised_cosine(samples_per_symbol, rolloff),
            Self::MeasuredSrrcs => measured_pulse(samples_per_symbol),
        }
    }
}

/// Modulate a dibit sequence into CQPSK complex baseband samples with
/// the BAAA-B Nyquist raised cosine of roll-off `excess_bandwidth` (0.2
/// per BAAA-B §8.3). See [`cqpsk_modulate_with`].
pub fn cqpsk_modulate(
    dibits: &[Dibit],
    samples_per_symbol: usize,
    excess_bandwidth: f32,
) -> Vec<Complex<f32>> {
    cqpsk_modulate_with(
        dibits,
        samples_per_symbol,
        TransmitPulse::RaisedCosine(excess_bandwidth),
    )
}

/// Modulate a dibit sequence into CQPSK complex baseband samples.
///
/// Produces `dibits.len() * samples_per_symbol` output samples. Each
/// symbol is upsampled (zero-stuffed) and shaped with `pulse` (±8
/// symbols, unit energy). With the raised cosine the output at each
/// symbol instant is the Table 21 point, scaled.
///
/// * `dibits` - Input dibit sequence to modulate.
/// * `samples_per_symbol` - Number of output samples per symbol.
/// * `pulse` - Transmit pulse.
pub fn cqpsk_modulate_with(
    dibits: &[Dibit],
    samples_per_symbol: usize,
    pulse: TransmitPulse,
) -> Vec<Complex<f32>> {
    // Map dibits to constellation points via Table 21.
    let symbols = dibits_to_symbols(dibits);

    // Upsample: insert zeros between symbols.
    let upsampled_len = symbols.len() * samples_per_symbol;
    let mut upsampled = vec![Complex::new(0.0, 0.0); upsampled_len];
    for (i, &sym) in symbols.iter().enumerate() {
        upsampled[i * samples_per_symbol] = sym;
    }

    convolve_complex(&upsampled, &pulse.taps(samples_per_symbol))
}

/// Amplitude response of the pulse measured on the SRRCS air (#164) at
/// `hz`, relative to DC: a Gaussian of σ [`MEASURED_PULSE_SIGMA_HZ`]
/// times a cosine cliff from [`MEASURED_PULSE_CLIFF_START_HZ`] to zero
/// at [`MEASURED_PULSE_CLIFF_END_HZ`]. The measured pulse is linear phase
/// (its group delay is flat to ±5 µs to 4 kHz), so this response is real
/// and even.
pub fn measured_pulse_response(hz: f64) -> f64 {
    let f = hz.abs();
    let gaussian = (-0.5 * (f / MEASURED_PULSE_SIGMA_HZ).powi(2)).exp();
    let cliff = if f <= MEASURED_PULSE_CLIFF_START_HZ {
        1.0
    } else if f >= MEASURED_PULSE_CLIFF_END_HZ {
        0.0
    } else {
        let x = (f - MEASURED_PULSE_CLIFF_START_HZ)
            / (MEASURED_PULSE_CLIFF_END_HZ - MEASURED_PULSE_CLIFF_START_HZ);
        0.5 * (1.0 + (PI * x).cos())
    };
    gaussian * cliff
}

/// Taps of the measured SRRCS pulse at `samples_per_symbol`, spanning
/// ±[`TX_SPAN_SYMBOLS`], at unit energy: the inverse Fourier transform
/// of [`measured_pulse_response`], integrated numerically (the response
/// is zero beyond [`MEASURED_PULSE_CLIFF_END_HZ`]).
fn measured_pulse(samples_per_symbol: usize) -> Vec<f32> {
    let num_taps = 2 * TX_SPAN_SYMBOLS * samples_per_symbol + 1;
    let centre = (num_taps - 1) as f64 / 2.0;
    let sample_rate = SYMBOL_RATE_HZ * samples_per_symbol as f64;
    let steps = (MEASURED_PULSE_CLIFF_END_HZ / PULSE_INTEGRATION_STEP_HZ) as usize;
    let mut coefficients: Vec<f32> = (0..num_taps)
        .map(|i| {
            let t = (i as f64 - centre) / sample_rate;
            (0..steps)
                .map(|k| {
                    let f = (k as f64 + 0.5) * PULSE_INTEGRATION_STEP_HZ;
                    measured_pulse_response(f) * (2.0 * PI * f * t).cos()
                })
                .sum::<f64>() as f32
        })
        .collect();
    normalize_energy(&mut coefficients);
    coefficients
}

/// Map a dibit sequence to constellation points using Table 21.
///
/// Returns one complex sample per dibit, representing the ideal
/// (unfiltered) symbol value.
pub fn dibits_to_symbols(dibits: &[Dibit]) -> Vec<Complex<f32>> {
    let mut state: usize = 0;
    let mut symbols = Vec::with_capacity(dibits.len());

    for dibit in dibits {
        let idx = dibit.bits() as usize;
        let (i_level, q_level) = IQ_LEVELS[state][idx];
        symbols.push(Complex::new(i_level, q_level));
        state = NEXT_STATE[state][idx] as usize;
    }

    symbols
}

/// Taps of the TIA-102.BAAA-B §8.3 Nyquist raised cosine filter at
/// `samples_per_symbol`, roll-off `rolloff` (0.2 in the spec), spanning
/// ±[`TX_SPAN_SYMBOLS`], at unit energy.
pub(crate) fn nyquist_raised_cosine(samples_per_symbol: usize, rolloff: f32) -> Vec<f32> {
    let num_taps = 2 * TX_SPAN_SYMBOLS * samples_per_symbol + 1;
    let centre = (num_taps - 1) as f32 / 2.0;
    let mut coefficients: Vec<f32> = (0..num_taps)
        .map(|i| raised_cosine((i as f32 - centre) / samples_per_symbol as f32, rolloff))
        .collect();
    normalize_energy(&mut coefficients);
    coefficients
}

/// Convolve a complex signal with real-valued filter coefficients.
fn convolve_complex(signal: &[Complex<f32>], coefficients: &[f32]) -> Vec<Complex<f32>> {
    let half = coefficients.len() / 2;
    let mut output = Vec::with_capacity(signal.len());

    for i in 0..signal.len() {
        let mut sum = Complex::new(0.0, 0.0);
        for (j, &coeff) in coefficients.iter().enumerate() {
            let sig_idx = i as isize + j as isize - half as isize;
            if sig_idx >= 0 && (sig_idx as usize) < signal.len() {
                sum += signal[sig_idx as usize] * coeff;
            }
        }
        output.push(sum);
    }

    output
}

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;

    use super::*;

    /// Phase angle for each state (radians). State n = n * pi/4.
    const PHASE_STATES: [f32; NUM_PHASE_STATES] = [
        0.0,
        PI / 4.0,
        PI / 2.0,
        3.0 * PI / 4.0,
        PI,
        -3.0 * PI / 4.0, // 5*pi/4 = -3*pi/4
        -PI / 2.0,       // 6*pi/4 = -pi/2
        -PI / 4.0,       // 7*pi/4 = -pi/4
    ];

    #[test]
    fn next_state_table_matches_table_21() {
        // Verify a selection of transitions from Table 21.
        // State 0, dibit 00 -> state 1
        assert_eq!(NEXT_STATE[0][0b00], 1);
        // State 0, dibit 01 -> state 3
        assert_eq!(NEXT_STATE[0][0b01], 3);
        // State 0, dibit 11 -> state 5
        assert_eq!(NEXT_STATE[0][0b11], 5);
        // State 0, dibit 10 -> state 7
        assert_eq!(NEXT_STATE[0][0b10], 7);
        // State 3, dibit 00 -> state 4
        assert_eq!(NEXT_STATE[3][0b00], 4);
        // State 7, dibit 10 -> state 6
        assert_eq!(NEXT_STATE[7][0b10], 6);
    }

    #[test]
    fn iq_levels_match_table_21() {
        // State 0, dibit 00: I=1/sqrt(2), Q=1/sqrt(2)
        let (i, q) = IQ_LEVELS[0][0b00];
        assert!((i - S).abs() < 1e-6, "I={i}");
        assert!((q - S).abs() < 1e-6, "Q={q}");

        // State 1, dibit 00: I=0.0, Q=1.0
        let (i, q) = IQ_LEVELS[1][0b00];
        assert!(i.abs() < 1e-6, "I={i}");
        assert!((q - 1.0).abs() < 1e-6, "Q={q}");

        // State 4, dibit 01: I=1/sqrt(2), Q=-1/sqrt(2)
        let (i, q) = IQ_LEVELS[4][0b01];
        assert!((i - S).abs() < 1e-6, "I={i}");
        assert!((q - (-S)).abs() < 1e-6, "Q={q}");

        // State 5, dibit 11: I=0.0, Q=1.0
        let (i, q) = IQ_LEVELS[5][0b11];
        assert!(i.abs() < 1e-6, "I={i}");
        assert!((q - 1.0).abs() < 1e-6, "Q={q}");
    }

    #[test]
    fn iq_levels_consistent_with_phase_states() {
        // Each I/Q level should match the phase of the next state.
        for state in 0..NUM_PHASE_STATES {
            for dibit in 0..4_usize {
                let next = NEXT_STATE[state][dibit] as usize;
                let expected_phase = PHASE_STATES[next];
                let (i, q) = IQ_LEVELS[state][dibit];
                let actual_phase = q.atan2(i);

                let mut diff = (actual_phase - expected_phase).abs();
                if diff > PI {
                    diff = 2.0 * PI - diff;
                }

                assert!(
                    diff < 0.01,
                    "state {state} dibit {dibit:02b}: expected phase {expected_phase:.3}, \
                     got {actual_phase:.3} from I={i} Q={q}"
                );
            }
        }
    }

    #[test]
    fn phase_transitions_match_table_20() {
        // Table 20: dibit 01 -> +135 deg, 00 -> +45 deg,
        //           10 -> -45 deg, 11 -> -135 deg.
        let expected_deltas: [(u8, f32); 4] =
            [(0b01, 135.0), (0b00, 45.0), (0b10, -45.0), (0b11, -135.0)];

        // Check from every starting state.
        for state in 0..NUM_PHASE_STATES {
            for &(dibit, expected_deg) in &expected_deltas {
                let next = NEXT_STATE[state][dibit as usize] as usize;
                let current_phase = PHASE_STATES[state];
                let next_phase = PHASE_STATES[next];

                let mut delta = next_phase - current_phase;
                // Normalize to (-pi, pi].
                while delta > PI {
                    delta -= 2.0 * PI;
                }
                while delta <= -PI {
                    delta += 2.0 * PI;
                }

                let expected_rad = expected_deg.to_radians();
                let mut diff = (delta - expected_rad).abs();
                if diff > PI {
                    diff = 2.0 * PI - diff;
                }

                assert!(
                    diff < 0.01,
                    "state {state} dibit {dibit:02b}: expected delta {expected_deg} deg, \
                     got {:.1} deg",
                    delta.to_degrees()
                );
            }
        }
    }

    #[test]
    fn dibits_to_symbols_produces_unit_magnitude() {
        let dibits: Vec<Dibit> = (0..20).map(|i| Dibit::new(i % 4)).collect();
        let symbols = dibits_to_symbols(&dibits);

        for (i, sym) in symbols.iter().enumerate() {
            let mag = sym.norm();
            assert!(
                (mag - 1.0).abs() < 0.01,
                "symbol {i} magnitude should be ~1.0: got {mag}"
            );
        }
    }

    #[test]
    fn modulate_produces_correct_length() {
        let dibits: Vec<Dibit> = vec![Dibit::new(0b01); 10];
        let sps = 5;
        let output = cqpsk_modulate(&dibits, sps, 0.2);
        assert_eq!(output.len(), dibits.len() * sps);
    }

    #[test]
    fn modulate_round_trip_with_diff_decoder() {
        use crate::dsp::diff_decoder::DifferentialDecoder;

        let input_dibits: Vec<Dibit> = [0b01, 0b00, 0b10, 0b11, 0b00, 0b01, 0b11, 0b10]
            .iter()
            .map(|&b| Dibit::new(b))
            .collect();

        // Modulate without pulse shaping (1 sample per symbol) for
        // clean round-trip test.
        let symbols = dibits_to_symbols(&input_dibits);

        // Decode with differential decoder.
        let mut decoder = DifferentialDecoder::new();
        let mut output_dibits = Vec::new();
        for &sym in &symbols {
            output_dibits.push(decoder.process(sym));
        }

        for (i, (input, output)) in input_dibits.iter().zip(output_dibits.iter()).enumerate() {
            assert_eq!(
                input.bits(),
                output.bits(),
                "round-trip mismatch at symbol {i}: expected {:02b}, got {:02b}",
                input.bits(),
                output.bits()
            );
        }
    }

    #[test]
    fn transmit_pulse_is_nyquist() {
        let sps = 5;
        let taps = nyquist_raised_cosine(sps, 0.2);
        assert_eq!(taps.len(), 2 * TX_SPAN_SYMBOLS * sps + 1);
        let centre = taps.len() / 2;
        for k in (0..taps.len()).step_by(sps).filter(|&k| k != centre) {
            assert!(taps[k].abs() < 1e-6 * taps[centre], "tap {k}: {}", taps[k]);
        }
    }

    #[test]
    fn symbol_instants_carry_the_table_21_points() {
        let dibits: Vec<Dibit> = (0..40).map(|i| Dibit::new((i * 7 % 4) as u8)).collect();
        let sps = 5;
        let output = cqpsk_modulate(&dibits, sps, 0.2);
        let points = dibits_to_symbols(&dibits);
        let gain = nyquist_raised_cosine(sps, 0.2)[TX_SPAN_SYMBOLS * sps];
        for (k, point) in points.iter().enumerate() {
            let error = (output[k * sps] - point * gain).norm();
            assert!(error < 1e-5, "symbol {k}: error {error}");
        }
    }

    /// The measured pulse's response at `hz`, in dB.
    fn measured_db(hz: f64) -> f64 {
        20.0 * measured_pulse_response(hz).log10()
    }

    #[test]
    fn measured_pulse_response_matches_the_164_measurement() {
        // #164, the median pulse of the clean recordings (dB): the
        // Gaussian to 6 kHz, then the cliff.
        for (hz, measured) in [
            (1000.0, -0.72),
            (2000.0, -2.90),
            (3000.0, -6.56),
            (4000.0, -11.75),
            (5000.0, -18.32),
            (6000.0, -26.52),
            (6250.0, -29.9),
        ] {
            let model = measured_db(hz);
            assert!(
                (model - measured).abs() < 0.25,
                "{hz} Hz: model {model:.2} dB, measured {measured} dB"
            );
        }
        // -3 dB at 2030 Hz: B·T = 2030 / 4800 = 0.423.
        assert!((measured_db(2030.0) + 3.0).abs() < 0.02);
        assert!(measured_db(6500.0) < -35.0);
    }

    #[test]
    fn measured_pulse_response_is_even_and_zero_beyond_the_cliff() {
        assert_eq!(measured_pulse_response(0.0), 1.0);
        for hz in [500.0, 3000.0, 6400.0] {
            assert_eq!(measured_pulse_response(-hz), measured_pulse_response(hz));
        }
        for hz in [MEASURED_PULSE_CLIFF_END_HZ, 7500.0, 12_000.0, -9000.0] {
            assert_eq!(measured_pulse_response(hz), 0.0, "{hz} Hz");
        }
    }

    #[test]
    fn measured_pulse_taps_have_the_measured_response() {
        let sps = 5;
        let taps = TransmitPulse::MeasuredSrrcs.taps(sps);
        assert_eq!(taps.len(), 2 * TX_SPAN_SYMBOLS * sps + 1);
        let energy: f32 = taps.iter().map(|c| c * c).sum();
        assert!((energy - 1.0).abs() < 1e-5, "energy {energy}");
        let centre = taps.len() / 2;
        for i in 0..centre {
            assert!((taps[i] - taps[taps.len() - 1 - i]).abs() < 1e-6, "tap {i}");
        }
        // The taps' own response, relative to DC, is the model's.
        let response = |hz: f64| -> f64 {
            let w = 2.0 * std::f64::consts::PI * hz / (SYMBOL_RATE_HZ * sps as f64);
            taps.iter()
                .enumerate()
                .map(|(n, &c)| f64::from(c) * (w * (n as f64 - centre as f64)).cos())
                .sum()
        };
        let dc = response(0.0);
        for hz in [1000.0, 2000.0, 4000.0, 6000.0] {
            let taps_db = 20.0 * (response(hz) / dc).log10();
            assert!(
                (taps_db - measured_db(hz)).abs() < 0.05,
                "{hz} Hz: taps {taps_db:.2} dB, model {:.2} dB",
                measured_db(hz)
            );
        }
    }

    /// The measured pulse is not Nyquist, but nearly: about -35 dB of
    /// symbol-spaced ISI on its own (#164), against none for BAAA-B.
    #[test]
    fn measured_pulse_is_nearly_nyquist() {
        let sps = 5;
        let taps = TransmitPulse::MeasuredSrrcs.taps(sps);
        let centre = taps.len() / 2;
        let isi: f32 = (centre % sps..taps.len())
            .step_by(sps)
            .filter(|&k| k != centre)
            .map(|k| taps[k] * taps[k])
            .sum();
        let sir = 10.0 * (taps[centre] * taps[centre] / isi).log10();
        assert!((34.0..37.0).contains(&sir), "SIR {sir:.1} dB");
    }

    #[test]
    fn modulate_with_raised_cosine_is_cqpsk_modulate() {
        let dibits: Vec<Dibit> = (0..30).map(|i| Dibit::new((i * 5 % 4) as u8)).collect();
        assert_eq!(
            cqpsk_modulate_with(&dibits, 5, TransmitPulse::RaisedCosine(0.2)),
            cqpsk_modulate(&dibits, 5, 0.2)
        );
    }

    #[test]
    fn measured_pulse_round_trip_through_the_spec_filter() {
        use crate::dsp::cqpsk_rx_filter::CqpskRxFilter;
        use crate::dsp::diff_decoder::DifferentialDecoder;

        let sps = 5;
        let dibits: Vec<Dibit> = (0..200).map(|i| Dibit::new((i * 7 % 4) as u8)).collect();
        let signal = cqpsk_modulate_with(&dibits, sps, TransmitPulse::MeasuredSrrcs);
        assert_eq!(signal.len(), dibits.len() * sps);
        let received = convolve_complex(&signal, &CqpskRxFilter::Spec.coefficients());
        let mut decoder = DifferentialDecoder::new();
        let decoded: Vec<Dibit> = (0..dibits.len())
            .map(|k| decoder.process(received[k * sps]))
            .collect();
        // Past the filter transients every dibit comes back.
        assert_eq!(decoded[10..190], dibits[10..190]);
    }

    #[test]
    fn modulate_round_trip_with_pulse_shaping() {
        use crate::dsp::cqpsk_rx_filter::CqpskRxFilter;
        use crate::dsp::diff_decoder::DifferentialDecoder;

        // Longer sequence to let the filter settle.
        let input_dibits: Vec<Dibit> = [
            0b01, 0b00, 0b10, 0b11, 0b00, 0b01, 0b11, 0b10, 0b01, 0b00, 0b10, 0b11, 0b00, 0b01,
            0b11, 0b10, 0b01, 0b00, 0b10, 0b11, 0b00, 0b01, 0b11, 0b10, 0b01, 0b00, 0b10, 0b11,
            0b00, 0b01, 0b11, 0b10,
        ]
        .iter()
        .map(|&b| Dibit::new(b))
        .collect();

        let sps = 5;
        let excess_bw = 0.2;
        let tx_output = cqpsk_modulate(&input_dibits, sps, excess_bw);

        // Apply the spec receive filter. It is flat over the transmitted
        // spectrum, so the cascade stays Nyquist: no ISI at symbol centers.
        let rx_coefficients = CqpskRxFilter::Spec.coefficients();
        let rx_output = convolve_complex(&tx_output, &rx_coefficients);

        // The convolve_complex function is centered (subtracts half from
        // the index), so there is no net group delay — symbol k peaks at
        // sample index k * sps.
        let mut decoder = DifferentialDecoder::new();
        let mut decoded = Vec::new();
        for i in 0..input_dibits.len() {
            let sample_idx = i * sps;
            if sample_idx < rx_output.len() {
                decoded.push(decoder.process(rx_output[sample_idx]));
            }
        }

        // Skip the first few symbols (filter transient) and check the rest.
        let skip = 6;
        let mut correct = 0;
        let mut total = 0;
        for i in skip..decoded.len().min(input_dibits.len()) {
            total += 1;
            if decoded[i].bits() == input_dibits[i].bits() {
                correct += 1;
            }
        }

        assert!(total > 0, "should have symbols to check");
        let accuracy = correct as f32 / total as f32;
        assert!(
            accuracy > 0.9,
            "round-trip accuracy with the spec RX filter should be >90%: got {correct}/{total} ({:.0}%)",
            accuracy * 100.0
        );
    }
}
