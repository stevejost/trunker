//! C4FM test signal modulator, as TIA-102.BAAA-B §8.4 specifies it.
//!
//! Each symbol's level (±1, ±3 per §8.2 Table 20) is an impulse, shaped
//! by the §8.3 Nyquist raised cosine and the §8.4 shaping filter
//! |P(f)| = (πf/4800) / sin(πf/4800), and the result drives a frequency
//! modulator at 600 Hz per level. Used to test the C4FM receive chain
//! end to end: the §8.6 integrate-and-dump undoes P(f), so a receiver
//! sampled at the right instant sees no inter-symbol interference.

use std::f64::consts::{PI, TAU};

use num_complex::Complex;

use crate::p25::types::Dibit;

/// Phase change of one level over one symbol period, in radians: 600 Hz
/// for 1/4800 s is an eighth of a turn (BAAA-B §8.2 Table 20).
const RADIANS_PER_LEVEL: f64 = PI / 4.0;

/// Span of the frequency pulse on each side of its centre, in symbols.
const PULSE_SPAN_SYMBOLS: f64 = 8.0;

/// Points per symbol of the tabulated phase pulse.
const PULSE_TABLE_POINTS_PER_SYMBOL: f64 = 200.0;

/// Steps of the numerical inverse Fourier transform over the pulse's
/// band, 0 to [`RC_STOP`] cycles per symbol.
const PULSE_INTEGRATION_STEPS: usize = 2000;

/// End of the raised cosine's flat passband, in cycles per symbol:
/// 1920 Hz at 4800 symbols/s (BAAA-B §8.3).
const RC_PASS: f64 = 0.4;

/// Where the raised cosine reaches zero, in cycles per symbol: 2880 Hz.
const RC_STOP: f64 = 0.6;

/// Modulate `dibits` into unit-amplitude C4FM baseband,
/// `samples_per_symbol` samples per symbol period (5 at the 24 kHz IF; a
/// little more or less models a transmitter clock error).
///
/// Symbol k is centred at time k, in symbol periods, and sample n is
/// taken at `first_sample_symbols + n / samples_per_symbol`. The phase is
/// the exact integral of the frequency, so the phase change over the
/// symbol period ending at time t is the raised cosine train centred at
/// t − ½: a receiver that integrates and dumps over 5 samples at 5
/// samples per symbol reads the levels free of interference when
/// `first_sample_symbols` is 0.1 (modulo 0.2), and half a sample off
/// when it is 0.
pub fn c4fm_modulate(
    dibits: &[Dibit],
    samples_per_symbol: f64,
    first_sample_symbols: f64,
) -> Vec<Complex<f32>> {
    let pulse = PhasePulse::new();
    let levels: Vec<f64> = dibits.iter().map(|&dibit| symbol_level(dibit)).collect();
    let samples = (dibits.len() as f64 * samples_per_symbol).round() as usize;
    // Levels of the symbols whose pulse has wholly passed, summed.
    let mut passed = 0.0;
    let mut next_unpassed = 0;
    (0..samples)
        .map(|n| {
            let time = first_sample_symbols + n as f64 / samples_per_symbol;
            while next_unpassed < levels.len() && (next_unpassed as f64) < time - PULSE_SPAN_SYMBOLS
            {
                passed += levels[next_unpassed] * pulse.full_rise();
                next_unpassed += 1;
            }
            let last = ((time + PULSE_SPAN_SYMBOLS).floor().max(0.0) as usize).min(levels.len());
            let passing: f64 = (next_unpassed..last)
                .map(|k| levels[k] * pulse.at(time - k as f64))
                .sum();
            Complex::from_polar(1.0, (RADIANS_PER_LEVEL * (passed + passing)) as f32)
        })
        .collect()
}

/// The level of `dibit`: 01 → +3, 00 → +1, 10 → −1, 11 → −3 (BAAA-B
/// §8.2 Table 20).
fn symbol_level(dibit: Dibit) -> f64 {
    [1.0, 3.0, -1.0, -3.0][usize::from(dibit.bits())]
}

/// The phase pulse of one unit impulse, tabulated: the running integral
/// of the frequency pulse, the inverse Fourier transform of the raised
/// cosine times the shaping filter. It rises from 0 to 1 across the
/// symbol's span, and its rise over any one symbol period is the raised
/// cosine (1 over the period centred on the symbol, 0 over the others).
struct PhasePulse {
    table: Vec<f64>,
}

impl PhasePulse {
    fn new() -> Self {
        let points = (2.0 * PULSE_SPAN_SYMBOLS * PULSE_TABLE_POINTS_PER_SYMBOL) as usize + 1;
        let step = 1.0 / PULSE_TABLE_POINTS_PER_SYMBOL;
        let frequency: Vec<f64> = (0..points)
            .map(|i| inverse_transform(i as f64 * step - PULSE_SPAN_SYMBOLS))
            .collect();
        // Trapezoidal running integral.
        let mut table = Vec::with_capacity(points);
        let mut integral = 0.0;
        table.push(integral);
        for pair in frequency.windows(2) {
            integral += 0.5 * (pair[0] + pair[1]) * step;
            table.push(integral);
        }
        Self { table }
    }

    /// The pulse `symbols` symbol periods from its centre, linearly
    /// interpolated: 0 before the span, [`full_rise`](Self::full_rise)
    /// after it.
    fn at(&self, symbols: f64) -> f64 {
        let position = (symbols + PULSE_SPAN_SYMBOLS) * PULSE_TABLE_POINTS_PER_SYMBOL;
        let last = self.table.len() - 1;
        if position <= 0.0 {
            return 0.0;
        }
        let index = position.floor() as usize;
        if index >= last {
            return self.table[last];
        }
        let fraction = position - index as f64;
        self.table[index] + fraction * (self.table[index + 1] - self.table[index])
    }

    /// The pulse's whole rise: 1, less the numerical error of its
    /// tabulation (about 0.2%). Symbols that have passed the span add
    /// this, not 1, so the phase does not step when they leave it.
    fn full_rise(&self) -> f64 {
        self.table.last().copied().unwrap_or(0.0)
    }
}

/// The pulse at `symbols` from its centre: 2∫ RC(ν)·P(ν)·cos(2πνt) dν
/// over 0 to [`RC_STOP`] cycles per symbol (midpoint rule).
fn inverse_transform(symbols: f64) -> f64 {
    let step = RC_STOP / PULSE_INTEGRATION_STEPS as f64;
    (0..PULSE_INTEGRATION_STEPS)
        .map(|i| {
            let nu = (i as f64 + 0.5) * step;
            2.0 * raised_cosine(nu) * shaping(nu) * (TAU * nu * symbols).cos() * step
        })
        .sum()
}

/// The §8.3 raised cosine at `nu` cycles per symbol.
fn raised_cosine(nu: f64) -> f64 {
    let nu = nu.abs();
    if nu <= RC_PASS {
        1.0
    } else if nu < RC_STOP {
        0.5 + 0.5 * (PI * (nu - RC_PASS) / (RC_STOP - RC_PASS)).cos()
    } else {
        0.0
    }
}

/// The §8.4 shaping filter at `nu` cycles per symbol: πν / sin(πν).
fn shaping(nu: f64) -> f64 {
    let x = PI * nu;
    if x.abs() < 1e-9 { 1.0 } else { x / x.sin() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::fm_demod::{FmDemodulator, SAMPLES_PER_SYMBOL};

    /// A pseudo-random dibit sequence.
    fn random_dibits(count: usize) -> Vec<Dibit> {
        let mut state = 0x1234_5678u32;
        (0..count)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                Dibit::new((state >> 30) as u8)
            })
            .collect()
    }

    #[test]
    fn the_phase_pulse_rises_by_the_raised_cosine_each_symbol() {
        let pulse = PhasePulse::new();
        let rise = |centre: f64| pulse.at(centre + 0.5) - pulse.at(centre - 0.5);
        assert!((rise(0.0) - 1.0).abs() < 1e-4, "{}", rise(0.0));
        for k in 1..6 {
            for symbol in [k as f64, -k as f64] {
                assert!(
                    rise(symbol).abs() < 1e-4,
                    "symbol {symbol}: {}",
                    rise(symbol)
                );
            }
        }
        assert_eq!(pulse.at(PULSE_SPAN_SYMBOLS + 1.0), pulse.full_rise());
        assert!(
            (pulse.full_rise() - 1.0).abs() < 3e-3,
            "{}",
            pulse.full_rise()
        );
        assert_eq!(pulse.at(-PULSE_SPAN_SYMBOLS - 1.0), 0.0);
    }

    /// The §8.6 integrate-and-dump sees the symbols' levels at the symbol
    /// instants: the spec transmitter and receiver are free of
    /// inter-symbol interference. Half a sample off, the raised cosine's
    /// narrow eye lets in about 0.3 levels.
    #[test]
    fn the_integrate_and_dump_reads_the_levels_without_interference() {
        let dibits = random_dibits(400);
        for (first_sample, min_sir_db, max_sir_db) in [(0.1, 50.0, f64::MAX), (0.0, 15.0, 25.0)] {
            let signal = c4fm_modulate(&dibits, SAMPLES_PER_SYMBOL as f64, first_sample);
            let mut demod = FmDemodulator::new();
            let outputs: Vec<f32> = signal.iter().map(|&s| demod.process(s)).collect();
            // Symbol k is read at the sample nearest time k + ½.
            let (mut signal_power, mut error_power) = (0.0f64, 0.0f64);
            for (k, &dibit) in dibits.iter().enumerate().take(380).skip(20) {
                let level = symbol_level(dibit);
                let n = ((k as f64 + 0.5 - first_sample) * SAMPLES_PER_SYMBOL as f64).round();
                let read = f64::from(outputs[n as usize]);
                signal_power += level * level;
                error_power += (read - level).powi(2);
            }
            let sir_db = 10.0 * (signal_power / error_power).log10();
            assert!(
                (min_sir_db..max_sir_db).contains(&sir_db),
                "first sample at {first_sample}: symbol SIR {sir_db:.1} dB"
            );
        }
    }

    #[test]
    fn the_envelope_is_constant() {
        let signal = c4fm_modulate(&random_dibits(50), SAMPLES_PER_SYMBOL as f64, 0.0);
        assert_eq!(signal.len(), 250);
        assert!(signal.iter().all(|s| (s.norm() - 1.0).abs() < 1e-5));
    }
}
