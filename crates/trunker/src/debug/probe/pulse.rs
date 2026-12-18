//! TP5: the data-aided pulse tap (#164).
//!
//! For every TSDU whose NID and TSBKs all decode, the tap re-encodes what
//! was sent: the frame sync is the known pattern, the NID is re-encoded
//! from its decoded NAC and DUID, and each TSBK is trellis-encoded again
//! from its CRC-checked bytes and interleaved. The status symbols carry no
//! FEC, so they are the receiver's decisions. The tap writes that dibit
//! sequence with the raw 24 kHz IF samples it was received in (before the
//! AGC and the receive filter), the symbols' measured IF instants and the
//! carrier offset, which is enough for a least-squares fit of the pulse
//! from the π/4-DQPSK symbols to the IF ([`fit_pulse`]).
//!
//! The IF includes the decimator's response: to measure the transmitter
//! alone, divide it out, or probe an IF clip cut with a flat decimator.

use std::collections::VecDeque;
use std::f64::consts::{PI, TAU};
use std::io::{BufRead, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use num_complex::Complex;

use crate::dsp::cqpsk_mod::dibits_to_symbols;
use crate::dsp::sync::sync_pattern_to_dibits;
use crate::p25::consts::{
    CODING_DIBITS, DIBITS_PER_STATUS_UPDATE, NID_DIBITS, SYMBOL_RATE, SYNC_SYMBOLS,
};
use crate::p25::interleave::{deinterleave, interleave};
use crate::p25::nid::{DataUnit, NidWord, decode_nid};
use crate::p25::trellis::{self, TrellisEncoder};
use crate::p25::tsbk;
use crate::p25::types::Dibit;
use crate::pipeline::CHANNEL_RATE;

/// IF samples per symbol at the 24 kHz IF.
pub const SAMPLES_PER_SYMBOL: usize = (CHANNEL_RATE / SYMBOL_RATE) as usize;

/// IF sample rate, in hertz.
const IF_RATE_HZ: f64 = CHANNEL_RATE as f64;

/// Half-span of the fitted pulse: ±4 symbols, in IF samples.
pub const PULSE_HALF_SPAN_SAMPLES: usize = 4 * SAMPLES_PER_SYMBOL;

/// Extra IF samples kept on each side of a unit beyond the pulse span.
const SEGMENT_MARGIN_SAMPLES: usize = PULSE_HALF_SPAN_SAMPLES + SAMPLES_PER_SYMBOL;

/// IF samples the tap remembers: comfortably more than the longest TSDU
/// (three TSBKs, about 1,800 samples) with its margins.
const IF_HISTORY_SAMPLES: usize = 8_192;

/// Most TSBKs in one TSDU.
const MAX_TSDU_BLOCKS: usize = 3;

/// Symbols each side of a symbol whose modulation-removed IF is averaged
/// for the data-aided carrier track, by default (±2.5 ms).
pub const DEFAULT_TRACK_HALF_WINDOW: usize = 12;

/// Smallest tracked amplitude, relative to the unit's mean, that the
/// amplitude track divides by: a deep fade is not blown up without bound.
const MIN_RELATIVE_AMPLITUDE: f64 = 1e-3;

/// How the pulse fit removes the carrier from a unit's IF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CarrierTrack {
    /// Symbols each side of a symbol averaged for the track.
    pub half_window: usize,
    /// Also divide out the tracked amplitude, so simulcast fading within
    /// a unit is not counted as residual.
    pub amplitude: bool,
}

impl Default for CarrierTrack {
    fn default() -> Self {
        Self {
            half_window: DEFAULT_TRACK_HALF_WINDOW,
            amplitude: false,
        }
    }
}

/// Frequencies at which each unit's fitted |P(f)| is reported, in hertz.
pub const REPORT_FREQUENCIES_HZ: [f64; 9] = [
    0.0, 960.0, 1920.0, 2400.0, 2880.0, 3500.0, 4000.0, 5000.0, 6000.0,
];

/// One demodulated symbol as the pulse tap needs it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SymbolRecord {
    /// The dibit decided.
    pub dibit: Dibit,
    /// IF sample index of the symbol's on-time instant (fractional).
    pub if_time: f64,
    /// The carrier's rotation per symbol after the symbol, in radians:
    /// the AFC's offset plus the Costas phase.
    pub carrier_rotation: f32,
}

/// One re-encoded TSDU and the IF it was received in.
#[derive(Debug, Clone, PartialEq)]
pub struct PulseUnit {
    /// NAC of the unit.
    pub nac: u16,
    /// TSBKs in the unit.
    pub blocks: usize,
    /// Absolute IF sample index of `samples[0]`.
    pub if_start: u64,
    /// The raw 24 kHz IF around the unit.
    pub samples: Vec<Complex<f32>>,
    /// Where the first symbol's on-time instant lies in `samples`, in
    /// samples, from a fit of every symbol to a 5-sample grid.
    pub first_symbol_offset: f64,
    /// RMS distance of the measured symbol instants from that grid, in
    /// samples.
    pub timing_rms_samples: f64,
    /// Carrier offset in radians per IF sample (the Costas rotation per
    /// symbol over 5).
    pub cfo_rad_per_sample: f64,
    /// Decisions that differ from the re-encoded dibits.
    pub symbol_errors: usize,
    /// The sent dibits, frame sync first.
    pub dibits: Vec<Dibit>,
}

/// A least-squares pulse estimate.
#[derive(Debug, Clone, PartialEq)]
pub struct PulseFit {
    /// How the carrier was removed before the fit.
    pub track: CarrierTrack,
    /// Complex FIR from symbols to IF, taps -M..=M (M =
    /// [`PULSE_HALF_SPAN_SAMPLES`]), IF samples apart.
    pub taps: Vec<Complex<f64>>,
    /// Residual power over fitted signal power, in dB.
    pub evm_db: f64,
}

impl PulseFit {
    /// |P(f)| at `hz`, in dB relative to |P(0)|.
    pub fn magnitude_db(&self, hz: f64) -> f64 {
        let response = |hz: f64| -> f64 {
            let w = std::f64::consts::TAU * hz / IF_RATE_HZ;
            let half = (self.taps.len() / 2) as f64;
            self.taps
                .iter()
                .enumerate()
                .map(|(i, tap)| tap * Complex::from_polar(1.0, -w * (i as f64 - half)))
                .sum::<Complex<f64>>()
                .norm()
        };
        20.0 * (response(hz) / response(0.0)).log10()
    }
}

/// Builds [`PulseUnit`]s from the IF and the symbol stream.
#[derive(Debug, Default)]
pub struct PulseCollector {
    /// The last [`IF_HISTORY_SAMPLES`] IF samples.
    history: VecDeque<Complex<f32>>,
    /// Absolute index of the next IF sample.
    next_if_index: u64,
    /// The last [`SYNC_SYMBOLS`] symbols, for the start of a unit.
    recent: VecDeque<SymbolRecord>,
    /// The TSDU being received, if any.
    unit: Option<UnitInProgress>,
    /// Finished units waiting for the IF after their last symbol.
    waiting: VecDeque<FinishedUnit>,
}

impl PulseCollector {
    /// Take the next IF sample; return a unit whose IF is now complete.
    pub fn if_sample(&mut self, sample: Complex<f32>) -> Option<PulseUnit> {
        if self.history.len() == IF_HISTORY_SAMPLES {
            self.history.pop_front();
        }
        self.history.push_back(sample);
        self.next_if_index += 1;
        let ready = self
            .waiting
            .front()
            .is_some_and(|unit| unit.if_end <= self.next_if_index);
        if !ready {
            return None;
        }
        let unit = self.waiting.pop_front()?;
        self.extract(unit)
    }

    /// Take the next symbol.
    pub fn symbol(&mut self, record: SymbolRecord) {
        if self.recent.len() == SYNC_SYMBOLS {
            self.recent.pop_front();
        }
        self.recent.push_back(record);
        let Some(unit) = self.unit.as_mut() else {
            return;
        };
        match unit.push(record) {
            Progress::Continue => {}
            Progress::Abandon => self.unit = None,
            Progress::Done => {
                if let Some(unit) = self.unit.take() {
                    self.waiting.push_back(unit.finish());
                }
            }
        }
    }

    /// A frame sync ended at the latest symbol: start a unit there.
    pub fn sync(&mut self) {
        self.unit = (self.recent.len() == SYNC_SYMBOLS).then(|| UnitInProgress::new(&self.recent));
    }

    /// The IF segment of a finished unit, if it is still in the history.
    fn extract(&self, unit: FinishedUnit) -> Option<PulseUnit> {
        let history_start = self.next_if_index - self.history.len() as u64;
        if unit.if_start < history_start {
            return None;
        }
        let from = (unit.if_start - history_start) as usize;
        let to = (unit.if_end - history_start) as usize;
        let samples: Vec<Complex<f32>> = self.history.range(from..to).copied().collect();
        Some(PulseUnit {
            nac: unit.nac,
            blocks: unit.blocks,
            if_start: unit.if_start,
            samples,
            first_symbol_offset: unit.first_symbol_time - unit.if_start as f64,
            timing_rms_samples: unit.timing_rms_samples,
            cfo_rad_per_sample: unit.cfo_rad_per_sample,
            symbol_errors: unit.symbol_errors,
            dibits: unit.dibits,
        })
    }
}

/// What a new symbol did to the unit being received.
enum Progress {
    Continue,
    Abandon,
    Done,
}

/// A TSDU being received, from its frame sync.
#[derive(Debug)]
struct UnitInProgress {
    /// Every symbol from the first sync symbol.
    symbols: Vec<SymbolRecord>,
    /// The received data dibits (status symbols removed).
    data: Vec<Dibit>,
    /// The re-encoded data dibits so far.
    reencoded: Vec<Dibit>,
    nac: u16,
    blocks: usize,
}

impl UnitInProgress {
    fn new(sync: &VecDeque<SymbolRecord>) -> Self {
        Self {
            symbols: sync.iter().copied().collect(),
            data: Vec::new(),
            reencoded: Vec::new(),
            nac: 0,
            blocks: 0,
        }
    }

    /// Add one symbol; check the NID or a TSBK when it completes.
    fn push(&mut self, record: SymbolRecord) -> Progress {
        let position = self.symbols.len();
        self.symbols.push(record);
        if is_status_position(position) {
            return Progress::Continue;
        }
        self.data.push(record.dibit);
        let data = self.data.len();
        if data == NID_DIBITS {
            return self.check_nid();
        }
        if data > NID_DIBITS && (data - NID_DIBITS).is_multiple_of(CODING_DIBITS) {
            return self.check_block();
        }
        Progress::Continue
    }

    /// Accept a TSDU NID that decodes, and re-encode it.
    fn check_nid(&mut self) -> Progress {
        let Ok(nid) = decode_nid(&self.data) else {
            return Progress::Abandon;
        };
        if !nid.integrity_ok || nid.data_unit != DataUnit::TrunkingSignaling {
            return Progress::Abandon;
        }
        self.nac = nid.access_code.value();
        let word = NidWord::encode(nid.access_code, nid.data_unit).value();
        self.reencoded.extend(word_dibits(word, NID_DIBITS));
        Progress::Continue
    }

    /// Decode the TSBK just completed; re-encode it if its CRC checks.
    fn check_block(&mut self) -> Progress {
        let start = self.data.len() - CODING_DIBITS;
        let Some(bytes) = decode_tsbk(&self.data[start..]) else {
            return Progress::Abandon;
        };
        self.reencoded.extend(encode_tsbk(&bytes));
        self.blocks += 1;
        let last_block = bytes[0] & 0x80 != 0;
        match (last_block, self.blocks) {
            (true, _) => Progress::Done,
            (false, blocks) if blocks >= MAX_TSDU_BLOCKS => Progress::Abandon,
            _ => Progress::Continue,
        }
    }

    /// The sent dibits, the symbol grid and the IF window of the unit.
    fn finish(self) -> FinishedUnit {
        let mut data = self.reencoded.iter();
        let sync = sync_pattern_to_dibits();
        let dibits: Vec<Dibit> = self
            .symbols
            .iter()
            .enumerate()
            .map(|(position, record)| match position {
                p if p < SYNC_SYMBOLS => sync[p],
                p if is_status_position(p) => record.dibit,
                _ => data.next().copied().unwrap_or(record.dibit),
            })
            .collect();
        let symbol_errors = dibits
            .iter()
            .zip(&self.symbols)
            .filter(|(sent, record)| **sent != record.dibit)
            .count();
        let (first_symbol_time, timing_rms_samples) = grid_fit(&self.symbols);
        let last_time = first_symbol_time + ((dibits.len() - 1) * SAMPLES_PER_SYMBOL) as f64;
        let mean_phase = self
            .symbols
            .iter()
            .map(|r| f64::from(r.carrier_rotation))
            .sum::<f64>()
            / self.symbols.len() as f64;
        let margin = SEGMENT_MARGIN_SAMPLES as f64;
        FinishedUnit {
            nac: self.nac,
            blocks: self.blocks,
            if_start: (first_symbol_time - margin).floor().max(0.0) as u64,
            if_end: (last_time + margin).ceil().max(0.0) as u64,
            first_symbol_time,
            timing_rms_samples,
            cfo_rad_per_sample: mean_phase / SAMPLES_PER_SYMBOL as f64,
            symbol_errors,
            dibits,
        }
    }
}

/// A re-encoded unit waiting for its IF.
#[derive(Debug)]
struct FinishedUnit {
    nac: u16,
    blocks: usize,
    if_start: u64,
    if_end: u64,
    first_symbol_time: f64,
    timing_rms_samples: f64,
    cfo_rad_per_sample: f64,
    symbol_errors: usize,
    dibits: Vec<Dibit>,
}

/// Whether channel position `position` (0 = the first sync symbol) is a
/// status symbol: every 36th symbol (TIA-102.BAAA-B §7.4).
pub(super) fn is_status_position(position: usize) -> bool {
    (position + 1).is_multiple_of(DIBITS_PER_STATUS_UPDATE)
}

/// The low `count` dibits of `word`, most significant first.
pub(super) fn word_dibits(word: u64, count: usize) -> impl Iterator<Item = Dibit> {
    (0..count)
        .rev()
        .map(move |i| Dibit::new(((word >> (2 * i)) & 0x03) as u8))
}

/// The CRC-checked bytes of 98 received TSBK dibits, if they decode.
fn decode_tsbk(received: &[Dibit]) -> Option<[u8; 12]> {
    let coded: &[Dibit; CODING_DIBITS] = received.try_into().ok()?;
    let decoded = trellis::decode(&deinterleave(coded)).ok()?;
    let bytes = tsbk::dibits_to_bytes(&decoded).ok()?;
    crate::p25::crc::verify_tsbk_crc(&bytes).then_some(bytes)
}

/// The 98 transmitted dibits of a TSBK: its 48 data dibits
/// trellis-encoded (two dibits each, then two for the flush) and
/// interleaved.
pub fn encode_tsbk(bytes: &[u8; 12]) -> Vec<Dibit> {
    let data = bytes.iter().flat_map(|&byte| {
        (0..4)
            .rev()
            .map(move |i| Dibit::new((byte >> (2 * i)) & 0x03))
    });
    let mut encoder = TrellisEncoder::new();
    let mut coded = [Dibit::new(0); CODING_DIBITS];
    let mut pairs = coded.chunks_exact_mut(2);
    for (dibit, pair) in data.zip(pairs.by_ref()) {
        let (hi, lo) = encoder.encode(dibit);
        pair.copy_from_slice(&[hi, lo]);
    }
    if let Some(pair) = pairs.next() {
        let (hi, lo) = encoder.flush();
        pair.copy_from_slice(&[hi, lo]);
    }
    interleave(&coded).to_vec()
}

/// Fit `symbols`' IF instants to a grid 5 samples apart: the first
/// instant on the grid, and the RMS distance from it.
fn grid_fit(symbols: &[SymbolRecord]) -> (f64, f64) {
    let spacing = SAMPLES_PER_SYMBOL as f64;
    let offsets: Vec<f64> = symbols
        .iter()
        .enumerate()
        .map(|(k, r)| r.if_time - spacing * k as f64)
        .collect();
    let mean = offsets.iter().sum::<f64>() / offsets.len() as f64;
    let variance = offsets.iter().map(|o| (o - mean).powi(2)).sum::<f64>() / offsets.len() as f64;
    (mean, variance.sqrt())
}

/// Least-squares fit of a complex FIR, ±[`PULSE_HALF_SPAN_SAMPLES`] taps,
/// from the unit's π/4-DQPSK symbols (TIA-102.BAAA-B Table 21) to its IF
/// with the carrier removed by `track` (see [`carrier_removed`]).
pub fn fit_pulse(unit: &PulseUnit, track: CarrierTrack) -> Result<PulseFit> {
    let half = PULSE_HALF_SPAN_SAMPLES as i64;
    let symbols: Vec<Complex<f64>> = dibits_to_symbols(&unit.dibits)
        .iter()
        .map(|s| Complex::new(f64::from(s.re), f64::from(s.im)))
        .collect();
    let anchor = unit.first_symbol_offset.round() as i64;
    let last_symbol = anchor + (symbols.len() as i64 - 1) * SAMPLES_PER_SYMBOL as i64;
    let rows = (anchor + half)..=(last_symbol - half).min(unit.samples.len() as i64 - 1);
    if rows.is_empty() || anchor < 0 {
        bail!(
            "unit of {} symbols too short for a ±{half}-sample fit",
            symbols.len()
        );
    }
    let samples = carrier_removed(unit, &symbols, anchor as usize, track);
    let symbol_at = |n: i64| -> Complex<f64> {
        let k = n - anchor;
        let on_grid = k >= 0 && k % SAMPLES_PER_SYMBOL as i64 == 0;
        let symbol = on_grid.then(|| symbols.get((k / SAMPLES_PER_SYMBOL as i64) as usize));
        symbol.flatten().copied().unwrap_or_default()
    };
    let width = (2 * half + 1) as usize;
    let row_at = |n: i64| -> Vec<Complex<f64>> {
        (0..width).map(|m| symbol_at(n + half - m as i64)).collect()
    };
    let mut gram = vec![vec![Complex::default(); width]; width];
    let mut projection = vec![Complex::default(); width];
    for n in rows.clone() {
        accumulate(&mut gram, &mut projection, &row_at(n), samples[n as usize]);
    }
    let taps = solve(gram, projection).context("singular normal equations")?;
    let (mut residual, mut fitted) = (0.0, 0.0);
    for n in rows {
        let model: Complex<f64> = row_at(n).iter().zip(&taps).map(|(x, tap)| x * tap).sum();
        residual += (samples[n as usize] - model).norm_sqr();
        fitted += model.norm_sqr();
    }
    Ok(PulseFit {
        track,
        taps,
        evm_db: 10.0 * (residual / fitted).log10(),
    })
}

/// The unit's IF with the carrier removed: first the Costas offset, then
/// a track from the known symbols, because a simulcast carrier's phase
/// wanders by radians within one TSDU. The track is the mean of
/// s*ₖ·y(tₖ) over ±`track.half_window` symbols, linear between symbol
/// instants `anchor + 5k`: its phase always, and with `track.amplitude`
/// its magnitude relative to the unit's mean.
fn carrier_removed(
    unit: &PulseUnit,
    symbols: &[Complex<f64>],
    anchor: usize,
    track: CarrierTrack,
) -> Vec<Complex<f64>> {
    let mut samples: Vec<Complex<f64>> = unit
        .samples
        .iter()
        .enumerate()
        .map(|(n, s)| {
            let rotation = Complex::from_polar(1.0, -unit.cfo_rad_per_sample * n as f64);
            Complex::new(f64::from(s.re), f64::from(s.im)) * rotation
        })
        .collect();
    let instants: Vec<usize> = (0..symbols.len())
        .map(|k| anchor + k * SAMPLES_PER_SYMBOL)
        .take_while(|&n| n < samples.len())
        .collect();
    let modulation_removed: Vec<Complex<f64>> = instants
        .iter()
        .zip(symbols)
        .map(|(&n, symbol)| symbol.conj() * samples[n])
        .collect();
    let (phase, amplitude) = tracked(&modulation_removed, track.half_window);
    for (n, sample) in samples.iter_mut().enumerate() {
        *sample *= Complex::from_polar(1.0, -interpolate(&instants, &phase, n));
        if track.amplitude {
            *sample /= interpolate(&instants, &amplitude, n);
        }
    }
    samples
}

/// The moving mean of `values` over ±`half_window`: its unwrapped phase
/// in radians, and its magnitude relative to the mean magnitude (at
/// least [`MIN_RELATIVE_AMPLITUDE`]).
fn tracked(values: &[Complex<f64>], half_window: usize) -> (Vec<f64>, Vec<f64>) {
    let mut phase: Vec<f64> = Vec::with_capacity(values.len());
    let mut amplitude: Vec<f64> = Vec::with_capacity(values.len());
    for k in 0..values.len() {
        let from = k.saturating_sub(half_window);
        let to = (k + half_window + 1).min(values.len());
        let mean = values[from..to].iter().sum::<Complex<f64>>() / (to - from) as f64;
        let unwrapped = match phase.last() {
            Some(&last) => last + (mean.arg() - last + PI).rem_euclid(TAU) - PI,
            None => mean.arg(),
        };
        phase.push(unwrapped);
        amplitude.push(mean.norm());
    }
    let average = amplitude.iter().sum::<f64>() / amplitude.len().max(1) as f64;
    for value in &mut amplitude {
        *value = if average > 0.0 {
            (*value / average).max(MIN_RELATIVE_AMPLITUDE)
        } else {
            1.0
        };
    }
    (phase, amplitude)
}

/// `values` (one per symbol instant in `instants`) at IF sample `n`:
/// linear between instants, held beyond the first and last.
fn interpolate(instants: &[usize], values: &[f64], n: usize) -> f64 {
    let next = instants.partition_point(|&instant| instant <= n);
    if next == 0 || next == instants.len() {
        let held = if next == 0 {
            values.first()
        } else {
            values.last()
        };
        return held.copied().unwrap_or(0.0);
    }
    let (before, after) = (instants[next - 1], instants[next]);
    let fraction = (n - before) as f64 / (after - before) as f64;
    values[next - 1] + fraction * (values[next] - values[next - 1])
}

/// Add one row of the design matrix to the normal equations.
fn accumulate(
    gram: &mut [Vec<Complex<f64>>],
    projection: &mut [Complex<f64>],
    row: &[Complex<f64>],
    y: Complex<f64>,
) {
    for (i, a) in row.iter().enumerate() {
        if a.norm_sqr() == 0.0 {
            continue;
        }
        projection[i] += a.conj() * y;
        for (j, b) in row.iter().enumerate() {
            gram[i][j] += a.conj() * b;
        }
    }
}

/// Solve `matrix · x = vector` by Gaussian elimination with partial
/// pivoting; `None` if the matrix is singular.
fn solve(
    mut matrix: Vec<Vec<Complex<f64>>>,
    mut vector: Vec<Complex<f64>>,
) -> Option<Vec<Complex<f64>>> {
    let size = vector.len();
    for column in 0..size {
        let pivot = (column..size).max_by(|&a, &b| {
            matrix[a][column]
                .norm()
                .total_cmp(&matrix[b][column].norm())
        })?;
        if matrix[pivot][column].norm() < 1e-12 {
            return None;
        }
        matrix.swap(column, pivot);
        vector.swap(column, pivot);
        let (pivot_row, pivot_value) = (matrix[column].clone(), vector[column]);
        let below = matrix.iter_mut().zip(vector.iter_mut()).skip(column + 1);
        for (row, value) in below {
            let factor = row[column] / pivot_row[column];
            for (entry, pivot_entry) in row.iter_mut().zip(&pivot_row).skip(column) {
                *entry -= factor * pivot_entry;
            }
            *value -= factor * pivot_value;
        }
    }
    let mut solution = vec![Complex::new(0.0, 0.0); size];
    for row in (0..size).rev() {
        let known: Complex<f64> = (row + 1..size).map(|k| matrix[row][k] * solution[k]).sum();
        solution[row] = (vector[row] - known) / matrix[row][row];
    }
    Some(solution)
}

/// The JSONL record of a unit written to `tp5_pulse.jsonl`; its IF samples go
/// to `tp5_pulse.cf32` from `file_offset`.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct UnitRecord {
    unit: String,
    nac: u16,
    blocks: usize,
    if_start: u64,
    file_offset: u64,
    if_samples: usize,
    first_symbol_offset: f64,
    samples_per_symbol: usize,
    timing_rms_samples: f64,
    cfo_rad_per_sample: f64,
    symbol_errors: usize,
    dibits: String,
    #[serde(default, skip_deserializing)]
    fit: Option<FitRecord>,
}

/// A unit's fit, as written for a quick look.
#[derive(Debug, serde::Serialize)]
struct FitRecord {
    evm_db: f64,
    track_half_window_symbols: usize,
    amplitude_track: bool,
    frequencies_hz: [f64; REPORT_FREQUENCIES_HZ.len()],
    /// |P(+f)| re |P(0)|, dB.
    magnitude_db: Vec<f64>,
    /// |P(-f)| re |P(0)|, dB: the pulse is complex.
    magnitude_negative_db: Vec<f64>,
}

/// Writes units to `tp5_pulse.jsonl` and `tp5_pulse.cf32`.
pub struct PulseWriter {
    records: std::io::BufWriter<std::fs::File>,
    samples: std::io::BufWriter<std::fs::File>,
    samples_written: u64,
}

impl PulseWriter {
    /// Create `tp5_pulse.jsonl` and `tp5_pulse.cf32` in `dir`.
    pub fn create(dir: &Path) -> Result<Self> {
        let open = |name: &str| -> Result<std::io::BufWriter<std::fs::File>> {
            let path = dir.join(name);
            let file = std::fs::File::create(&path)
                .with_context(|| format!("cannot create {}", path.display()))?;
            Ok(std::io::BufWriter::new(file))
        };
        Ok(Self {
            records: open("tp5_pulse.jsonl")?,
            samples: open("tp5_pulse.cf32")?,
            samples_written: 0,
        })
    }

    /// Write one unit with its fit (if the fit succeeded).
    pub fn write(&mut self, unit: &PulseUnit, fit: Option<&PulseFit>) -> Result<()> {
        for sample in &unit.samples {
            self.samples.write_all(&sample.re.to_le_bytes())?;
            self.samples.write_all(&sample.im.to_le_bytes())?;
        }
        let record = UnitRecord {
            unit: "TSDU".to_string(),
            nac: unit.nac,
            blocks: unit.blocks,
            if_start: unit.if_start,
            file_offset: self.samples_written,
            if_samples: unit.samples.len(),
            first_symbol_offset: unit.first_symbol_offset,
            samples_per_symbol: SAMPLES_PER_SYMBOL,
            timing_rms_samples: unit.timing_rms_samples,
            cfo_rad_per_sample: unit.cfo_rad_per_sample,
            symbol_errors: unit.symbol_errors,
            dibits: unit
                .dibits
                .iter()
                .map(|d| char::from(b'0' + d.bits()))
                .collect(),
            fit: fit.map(|fit| FitRecord {
                evm_db: fit.evm_db,
                track_half_window_symbols: fit.track.half_window,
                amplitude_track: fit.track.amplitude,
                frequencies_hz: REPORT_FREQUENCIES_HZ,
                magnitude_db: REPORT_FREQUENCIES_HZ
                    .map(|hz| fit.magnitude_db(hz))
                    .to_vec(),
                magnitude_negative_db: REPORT_FREQUENCIES_HZ
                    .map(|hz| fit.magnitude_db(-hz))
                    .to_vec(),
            }),
        };
        serde_json::to_writer(&mut self.records, &record)?;
        self.records.write_all(b"\n")?;
        self.samples_written += unit.samples.len() as u64;
        Ok(())
    }

    /// Flush both files.
    pub fn finish(mut self) -> Result<()> {
        self.records.flush()?;
        self.samples.flush()?;
        Ok(())
    }
}

/// Read the units a pulse tap wrote to `dir`.
pub fn read_units(dir: &Path) -> Result<Vec<PulseUnit>> {
    let samples_path = dir.join("tp5_pulse.cf32");
    let raw = std::fs::read(&samples_path)
        .with_context(|| format!("cannot read {}", samples_path.display()))?;
    let samples: Vec<Complex<f32>> = raw
        .chunks_exact(8)
        .map(|c| {
            let re = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            let im = f32::from_le_bytes([c[4], c[5], c[6], c[7]]);
            Complex::new(re, im)
        })
        .collect();
    let records_path = dir.join("tp5_pulse.jsonl");
    let file = std::fs::File::open(&records_path)
        .with_context(|| format!("cannot read {}", records_path.display()))?;
    std::io::BufReader::new(file)
        .lines()
        .map(|line| unit_from_record(&serde_json::from_str(&line?)?, &samples))
        .collect()
}

/// A unit from its record and the tap's sample file.
fn unit_from_record(record: &UnitRecord, samples: &[Complex<f32>]) -> Result<PulseUnit> {
    let start = record.file_offset as usize;
    let segment = samples
        .get(start..start + record.if_samples)
        .with_context(|| format!("tp5_pulse.cf32 is too short for the unit at {start}"))?;
    let dibits = record
        .dibits
        .bytes()
        .map(|b| match b {
            b'0'..=b'3' => Ok(Dibit::new(b - b'0')),
            other => bail!("bad dibit {:?} in tp5_pulse.jsonl", char::from(other)),
        })
        .collect::<Result<Vec<Dibit>>>()?;
    Ok(PulseUnit {
        nac: record.nac,
        blocks: record.blocks,
        if_start: record.if_start,
        samples: segment.to_vec(),
        first_symbol_offset: record.first_symbol_offset,
        timing_rms_samples: record.timing_rms_samples,
        cfo_rad_per_sample: record.cfo_rad_per_sample,
        symbol_errors: record.symbol_errors,
        dibits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug::probe::tests::tsbk_bytes;

    #[test]
    fn status_positions_are_every_36th_symbol_from_the_sync() {
        let positions: Vec<usize> = (0..120).filter(|&p| is_status_position(p)).collect();
        assert_eq!(positions, vec![35, 71, 107]);
    }

    #[test]
    fn encoded_tsbk_decodes_to_its_bytes() {
        let bytes = tsbk_bytes(7, true);
        let sent = encode_tsbk(&bytes);
        assert_eq!(sent.len(), CODING_DIBITS);
        assert_eq!(decode_tsbk(&sent), Some(bytes));
    }

    #[test]
    fn a_tsbk_with_a_bad_crc_is_not_decoded() {
        let mut bytes = tsbk_bytes(7, true);
        bytes[11] ^= 1;
        assert_eq!(decode_tsbk(&encode_tsbk(&bytes)), None);
    }

    #[test]
    fn grid_fit_finds_the_offset_and_jitter() {
        let record = |k: usize, jitter: f64| SymbolRecord {
            dibit: Dibit::new(0),
            if_time: 12.25 + 5.0 * k as f64 + jitter,
            carrier_rotation: 0.0,
        };
        let symbols: Vec<SymbolRecord> = (0..100)
            .map(|k| record(k, if k % 2 == 0 { 0.1 } else { -0.1 }))
            .collect();
        let (offset, rms) = grid_fit(&symbols);
        assert!((offset - 12.25).abs() < 1e-9, "{offset}");
        assert!((rms - 0.1).abs() < 1e-9, "{rms}");
    }

    #[test]
    fn solve_inverts_a_small_system() {
        let c = |re: f64, im: f64| Complex::new(re, im);
        let matrix = vec![
            vec![c(2.0, 0.0), c(1.0, 1.0)],
            vec![c(1.0, -1.0), c(3.0, 0.0)],
        ];
        let x = vec![c(1.0, 2.0), c(-1.0, 0.5)];
        let b: Vec<Complex<f64>> = matrix
            .iter()
            .map(|row| row.iter().zip(&x).map(|(a, x)| a * x).sum())
            .collect();
        let solved = solve(matrix, b).unwrap();
        for (s, x) in solved.iter().zip(&x) {
            assert!((s - x).norm() < 1e-12, "{s} vs {x}");
        }
    }

    #[test]
    fn solve_reports_a_singular_matrix() {
        let zero = Complex::new(0.0, 0.0);
        assert!(solve(vec![vec![zero; 2]; 2], vec![zero; 2]).is_none());
    }

    #[test]
    fn tracked_phase_unwraps_a_steady_rotation() {
        // 0.05 rad per symbol: many turns over the unit, little within
        // one window.
        let values: Vec<Complex<f64>> = (0..200)
            .map(|k| Complex::from_polar(1.0, 0.05 * k as f64))
            .collect();
        let (phase, _) = tracked(&values, DEFAULT_TRACK_HALF_WINDOW);
        let inside = DEFAULT_TRACK_HALF_WINDOW..200 - DEFAULT_TRACK_HALF_WINDOW;
        for (k, phase) in phase.iter().enumerate().take(inside.end).skip(inside.start) {
            assert!((phase - 0.05 * k as f64).abs() < 1e-9, "{k}: {phase}");
        }
    }

    #[test]
    fn tracked_amplitude_follows_a_fade_relative_to_the_mean() {
        // Magnitude 1 for 100 symbols, then 3: mean 2.
        let values: Vec<Complex<f64>> = (0..200)
            .map(|k| Complex::new(if k < 100 { 1.0 } else { 3.0 }, 0.0))
            .collect();
        let (_, amplitude) = tracked(&values, 2);
        assert!((amplitude[10] - 0.5).abs() < 1e-9, "{}", amplitude[10]);
        assert!((amplitude[190] - 1.5).abs() < 1e-9, "{}", amplitude[190]);
        let (_, zeros) = tracked(&[Complex::new(0.0, 0.0); 3], 1);
        assert_eq!(zeros, [1.0; 3]);
    }

    #[test]
    fn values_between_instants_are_linear_and_held_outside() {
        let (instants, phase) = ([10, 15, 20], [1.0, 2.0, 4.0]);
        assert_eq!(interpolate(&instants, &phase, 0), 1.0);
        assert_eq!(interpolate(&instants, &phase, 12), 1.4);
        assert_eq!(interpolate(&instants, &phase, 15), 2.0);
        assert_eq!(interpolate(&instants, &phase, 99), 4.0);
        assert_eq!(interpolate(&[], &[], 5), 0.0);
    }

    #[test]
    fn a_unit_shorter_than_the_pulse_cannot_be_fitted() {
        let unit = PulseUnit {
            nac: 0,
            blocks: 1,
            if_start: 0,
            samples: vec![Complex::new(0.0, 0.0); 40],
            first_symbol_offset: 5.0,
            timing_rms_samples: 0.0,
            cfo_rad_per_sample: 0.0,
            symbol_errors: 0,
            dibits: vec![Dibit::new(0); 4],
        };
        assert!(fit_pulse(&unit, CarrierTrack::default()).is_err());
    }
}
