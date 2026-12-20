//! The inspected channel's probe (design §3.3): decision points, eye
//! traces and loop readouts, read at the receiver's test points.
//!
//! [`SignalProbe`] only reads: it is the same [`Probe`] the pipeline
//! calls with [`NoProbe`](crate::dsp::probe::NoProbe) in production, so
//! the pipeline does exactly the same work with it. A voice thread hands
//! what it gathered to its channel's [`ChannelScope`] once per batch; the
//! decode thread takes it four times a second.

use std::collections::VecDeque;
use std::f64::consts::{FRAC_PI_4, TAU};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use num_complex::Complex;
use trunker_wire::{
    C4FM_LEVEL_UNIT, CONSTELLATION_UNIT, EYE_SAMPLES_PER_TRACE, EYE_UNITS_PER_LEVEL, EyeTrace,
    LoopReadouts, SyncReadout, SyncState,
};

use crate::debug::probe::stats::Moments;
use crate::dsp::afc::rotation_offset_hz;
use crate::dsp::agc::Agc;
use crate::dsp::costas::CostasLoop;
use crate::dsp::cqpsk_rx_filter::default_nominal_symbol_power;
use crate::dsp::fm_demod::{HERTZ_PER_LEVEL, SAMPLES_PER_SYMBOL};
use crate::dsp::gardner::{DETECTOR_SLOPE, GardnerTed};
use crate::dsp::probe::{Probe, SyncTap};
use crate::p25::types::Dibit;
use crate::pipeline::Modulation;
use crate::signal::control::ShadowSpec;
use crate::signal::shadow::ShadowReport;

/// A constellation point is kept every this many data symbols: coprime
/// with the 36-symbol status cadence and the 864-symbol LDU.
const POINT_STRIDE: u64 = 19;

/// An eye trace is kept every this many data symbols (coprime as above).
const TRACE_STRIDE: u64 = 49;

/// Most points one inspect event carries (4800/19 a second, 4 events).
pub(crate) const MAX_POINTS: usize = 64;

/// Most traces one inspect event carries (4800/49 a second, 4 events).
pub(crate) const MAX_TRACES: usize = 25;

/// Samples either side of an eye trace's centre.
const TRACE_HALF: usize = (EYE_SAMPLES_PER_TRACE as usize - 1) / 2;

/// IF samples kept for the eye: a trace, its lag and room for the delay.
const EYE_HISTORY: usize = 24;

/// Weight of the newest amplitude in the running mean the CQPSK
/// constellation is scaled by (about 53 ms of data symbols).
const AMPLITUDE_SMOOTHING: f64 = 1.0 / 256.0;

/// Farthest a constellation point is drawn from the origin, in units: the
/// i8 range, so a clipped point keeps its angle.
const MAX_RADIUS: f64 = i8::MAX as f64;

/// The slicer's outer thresholds sit at ±2 levels while the outer
/// symbols are at ±3: the deviation is 3/4 of the threshold spread.
const C4FM_OUTER_PER_SPREAD: f64 = 0.75;

/// A receiver is locked while it decided a data symbol within this many
/// IF samples (100 ms): well over a control channel's 5 ms sync gaps and
/// a voice coast (about 7 ms), under a missed LDU (180 ms). #274.
pub(crate) const LOCK_HOLD_SAMPLES: u64 = 2_400;

/// Running sums of the loops over an interval.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct LoopSums {
    agc_gain_db: Moments,
    afc_offset_hz: Moments,
    residual_hz: Moments,
    timing_detector: Moments,
    timing_clipped: u64,
    magnitude: Moments,
    c4fm_offset_hz: Moments,
    c4fm_deviation_hz: Moments,
}

impl LoopSums {
    fn merge(&mut self, other: &Self) {
        self.agc_gain_db.merge(&other.agc_gain_db);
        self.afc_offset_hz.merge(&other.afc_offset_hz);
        self.residual_hz.merge(&other.residual_hz);
        self.timing_detector.merge(&other.timing_detector);
        self.timing_clipped += other.timing_clipped;
        self.magnitude.merge(&other.magnitude);
        self.c4fm_offset_hz.merge(&other.c4fm_offset_hz);
        self.c4fm_deviation_hz.merge(&other.c4fm_deviation_hz);
    }

    /// The readouts, rounded for the wire.
    pub(crate) fn readouts(&self) -> LoopReadouts {
        let afc = self.afc_offset_hz.mean();
        let residual = self.residual_hz.mean();
        let carrier = afc.zip(residual).map(|(afc, residual)| afc + residual);
        let timing = &self.timing_detector;
        let symbols = timing.count();
        let nominal = f64::from(default_nominal_symbol_power());
        LoopReadouts {
            agc_gain_db: round(self.agc_gain_db.mean(), 10.0),
            afc_offset_hz: round(afc, 10.0),
            carrier_residual_hz: round(residual, 10.0),
            carrier_hz: round(carrier, 10.0),
            timing_detector_rms_pct: round(
                timing
                    .rms()
                    .map(|rms| 100.0 * rms / DETECTOR_SLOPE / SAMPLES_PER_SYMBOL as f64),
                100.0,
            ),
            timing_clipped_pct: round(
                (symbols > 0).then(|| 100.0 * self.timing_clipped as f64 / symbols as f64),
                100.0,
            ),
            symbol_level_db: round(
                self.magnitude
                    .mean()
                    .filter(|mean| *mean > 0.0)
                    .map(|mean| 10.0 * (mean / nominal).log10()),
                10.0,
            ),
            c4fm_offset_hz: round(self.c4fm_offset_hz.mean(), 10.0),
            c4fm_deviation_hz: round(self.c4fm_deviation_hz.mean(), 10.0),
        }
    }
}

/// `value` rounded to 1/`per` (10: tenths).
pub(crate) fn round(value: Option<f64>, per: f64) -> Option<f64> {
    value.map(|value| (value * per).round() / per)
}

/// What a probe gathered: points, traces and loop sums.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ScopeData {
    /// Decision points, newest last.
    pub points: VecDeque<[i8; 2]>,
    /// Eye traces, newest last.
    pub traces: VecDeque<EyeTrace>,
    /// Loop sums.
    pub loops: LoopSums,
    /// The probe's lock detector when it last appended (a voice scope's;
    /// kept across takes).
    pub sync: Option<SyncReadout>,
}

impl ScopeData {
    /// Append `other`, keeping the newest [`MAX_POINTS`] and
    /// [`MAX_TRACES`].
    pub(crate) fn append(&mut self, other: &mut Self) {
        self.points.append(&mut other.points);
        self.traces.append(&mut other.traces);
        self.loops.merge(&other.loops);
        other.loops = LoopSums::default();
        let excess = self.points.len().saturating_sub(MAX_POINTS);
        self.points.drain(..excess);
        let excess = self.traces.len().saturating_sub(MAX_TRACES);
        self.traces.drain(..excess);
    }
}

/// A voice channel's inspection switch and what its probe gathered,
/// shared between its voice thread and the decode thread; and while a
/// shadow receiver session is on the channel, the session and what the
/// shadow gathered.
#[derive(Debug, Default)]
pub(crate) struct ChannelScope {
    inspected: AtomicBool,
    data: Mutex<ScopeData>,
    shadow_spec: Mutex<Option<Arc<ShadowSpec>>>,
    shadow: Mutex<Option<ShadowReport>>,
}

impl ChannelScope {
    /// Whether the channel is inspected now.
    pub(crate) fn is_inspected(&self) -> bool {
        self.inspected.load(Ordering::Relaxed)
    }

    /// Turn inspection on or off; off forgets what was gathered.
    pub(crate) fn set_inspected(&self, inspected: bool) {
        self.inspected.store(inspected, Ordering::Relaxed);
        if !inspected {
            *lock(&self.data) = ScopeData::default();
            *lock(&self.shadow) = None;
        }
    }

    /// Move what `probe` gathered into the scope, with its lock state.
    pub(crate) fn append(&self, probe: &mut SignalProbe) {
        let mut data = lock(&self.data);
        data.append(&mut probe.data);
        data.sync = Some(probe.lock_state());
    }

    /// Take what was gathered since the last take; the lock state stays.
    pub(crate) fn take(&self) -> ScopeData {
        let mut data = lock(&self.data);
        let sync = data.sync;
        let taken = std::mem::take(&mut *data);
        data.sync = sync;
        taken
    }

    /// The shadow receiver session on the channel, if any.
    pub(crate) fn shadow_spec(&self) -> Option<Arc<ShadowSpec>> {
        lock(&self.shadow_spec).clone()
    }

    /// Set the shadow receiver session on the channel.
    pub(crate) fn set_shadow_spec(&self, spec: Option<Arc<ShadowSpec>>) {
        let mut held = lock(&self.shadow_spec);
        if spec.is_none() {
            *lock(&self.shadow) = None;
        }
        *held = spec;
    }

    /// Add a voice thread's latest shadow report: what its shadow
    /// gathered since, and its totals now.
    pub(crate) fn report_shadow(&self, report: ShadowReport) {
        let mut held = lock(&self.shadow);
        match held.as_mut() {
            Some(old) if old.is_same_run(&report) => old.update(report),
            _ => *held = Some(report),
        }
    }

    /// The latest shadow report, with what its shadow gathered since the
    /// last take.
    pub(crate) fn take_shadow(&self) -> Option<ShadowReport> {
        lock(&self.shadow).as_mut().map(ShadowReport::take)
    }

    /// Forget the shadow report: its receiver is gone.
    pub(crate) fn clear_shadow(&self) {
        *lock(&self.shadow) = None;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The data is plain sums; a panicked holder leaves nothing half
    // written that matters.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An eye trace waiting for the samples after its centre.
#[derive(Debug, Clone, Copy)]
struct PendingTrace {
    /// Index of the centre sample.
    centre: u64,
    /// Decision instant less centre, in 1/100 sample.
    offset: i8,
}

/// The probe of an inspected receiver.
#[derive(Debug, Clone)]
pub(crate) struct SignalProbe {
    modulation: Modulation,
    data: ScopeData,
    /// Data symbols seen.
    data_symbols: u64,
    /// Running mean of the CQPSK symbol amplitude (see [`Self::point`]).
    mean_amplitude: Option<f64>,
    /// The latest symbol's product (TP6), soft level (TP7) and loops.
    product: Complex<f32>,
    level: f32,
    costas_phase: f32,
    afc_offset_hz: f64,
    agc_gain: f32,
    timing_error: f32,
    timing_clipped: bool,
    /// How far before the newest IF sample the latest decision lies, in
    /// IF samples (TP4 for CQPSK, the C4FM timing lock's instant).
    decision_delay: f32,
    /// The slicer mid (C4FM), in levels.
    mid: f32,
    /// Recent CQPSK receive filter outputs (TP3), for the lag.
    filtered: VecDeque<Complex<f32>>,
    /// Recent eye samples, in levels, and the index of the newest.
    eye: VecDeque<f32>,
    newest: u64,
    pending: Option<PendingTrace>,
    /// IF samples seen, and the count at the latest data symbol.
    if_samples: u64,
    last_data_symbol: Option<u64>,
    /// Whether a data symbol came within [`LOCK_HOLD_SAMPLES`], and how
    /// often that ended.
    locked: bool,
    lock_losses: u64,
}

impl SignalProbe {
    /// A probe of a `modulation` receiver.
    pub(crate) fn new(modulation: Modulation) -> Self {
        Self {
            modulation,
            data: ScopeData::default(),
            data_symbols: 0,
            mean_amplitude: None,
            product: Complex::default(),
            level: 0.0,
            costas_phase: 0.0,
            afc_offset_hz: 0.0,
            agc_gain: 1.0,
            timing_error: 0.0,
            timing_clipped: false,
            decision_delay: 0.0,
            mid: 0.0,
            filtered: VecDeque::with_capacity(SAMPLES_PER_SYMBOL + 1),
            eye: VecDeque::with_capacity(EYE_HISTORY + 1),
            newest: 0,
            pending: None,
            if_samples: 0,
            last_data_symbol: None,
            locked: false,
            lock_losses: 0,
        }
    }

    /// The lock detector: locked while the receiver decided a data symbol
    /// within the last [`LOCK_HOLD_SAMPLES`], and the falls from locked
    /// to searching since the probe started.
    pub(crate) fn lock_state(&self) -> SyncReadout {
        SyncReadout {
            state: if self.locked {
                SyncState::Locked
            } else {
                SyncState::Searching
            },
            losses: self.lock_losses,
        }
    }

    /// Take what the probe gathered.
    pub(crate) fn take(&mut self) -> ScopeData {
        std::mem::take(&mut self.data)
    }

    /// Add one eye sample, in levels, and complete a pending trace.
    fn push_eye(&mut self, value: f32) {
        self.eye.push_back(value);
        self.newest += 1;
        if self.eye.len() > EYE_HISTORY {
            self.eye.pop_front();
        }
        let Some(pending) = self.pending else {
            return;
        };
        if self.newest < pending.centre + TRACE_HALF as u64 {
            return;
        }
        self.pending = None;
        let oldest = self.newest + 1 - self.eye.len() as u64;
        let Some(first) = (pending.centre - TRACE_HALF as u64).checked_sub(oldest) else {
            return;
        };
        let samples = self
            .eye
            .iter()
            .skip(first as usize)
            .take(EYE_SAMPLES_PER_TRACE as usize)
            .map(|level| quantize(level * f32::from(EYE_UNITS_PER_LEVEL)))
            .collect();
        self.data.traces.push_back(EyeTrace {
            offset: pending.offset,
            samples,
        });
    }

    /// Schedule a trace around the latest decision.
    fn start_trace(&mut self) {
        let rounded = self.decision_delay.round();
        let Some(centre) = self.newest.checked_sub(rounded as u64) else {
            return;
        };
        self.pending = Some(PendingTrace {
            centre,
            offset: quantize(100.0 * (rounded - self.decision_delay)),
        });
    }

    /// The latest decision as a constellation point.
    ///
    /// CQPSK (#278): the angle is the soft level's, the Costas output's
    /// phase. The radius is the symbol amplitude `√|y·y*₋₁|`, the
    /// geometric mean of the two symbols' amplitudes: the differential
    /// product's own magnitude is amplitude squared, which doubles every
    /// fade or noise excursion in dB and drew a fading channel as a radial
    /// X. Scaled by its running mean, the ring sits at
    /// [`CONSTELLATION_UNIT`], and the radial spread is the relative
    /// amplitude error while the angular spread is the phase error the
    /// decisions see; a point beyond the i8 range is drawn at its edge on
    /// its own angle.
    fn point(&mut self) -> [i8; 2] {
        match self.modulation {
            Modulation::C4fm => [quantize(self.level * f32::from(C4FM_LEVEL_UNIT)), 0],
            Modulation::Cqpsk => {
                let amplitude = f64::from(self.product.norm()).sqrt();
                let mean = self.mean_amplitude.get_or_insert(amplitude);
                *mean += AMPLITUDE_SMOOTHING * (amplitude - *mean);
                let scale = if *mean > 0.0 { amplitude / *mean } else { 0.0 };
                let angle = f64::from(self.level) * FRAC_PI_4;
                let radius = (scale * f64::from(CONSTELLATION_UNIT)).min(MAX_RADIUS);
                [
                    quantize((radius * angle.cos()) as f32),
                    quantize((radius * angle.sin()) as f32),
                ]
            }
        }
    }

    /// Add the latest symbol's loops to the sums.
    fn add_loops(&mut self) {
        if self.modulation != Modulation::Cqpsk {
            return;
        }
        let loops = &mut self.data.loops;
        loops
            .agc_gain_db
            .add(20.0 * f64::from(self.agc_gain).log10());
        loops.afc_offset_hz.add(self.afc_offset_hz);
        loops
            .residual_hz
            .add(rotation_offset_hz(f64::from(self.costas_phase)));
        loops.timing_detector.add(f64::from(self.timing_error));
        loops.timing_clipped += u64::from(self.timing_clipped);
        loops.magnitude.add(f64::from(self.product.norm()));
    }
}

/// `value` rounded into an i8.
fn quantize(value: f32) -> i8 {
    // Clamped to the i8 range, so the cast is exact.
    value.round().clamp(f32::from(i8::MIN), f32::from(i8::MAX)) as i8
}

/// `radians` wrapped to (−π, π].
fn wrap(radians: f64) -> f64 {
    let wrapped = radians.rem_euclid(TAU);
    if wrapped > std::f64::consts::PI {
        wrapped - TAU
    } else {
        wrapped
    }
}

impl Probe for SignalProbe {
    fn if_sample(&mut self, _sample: Complex<f32>) {
        self.if_samples += 1;
        let quiet = self
            .last_data_symbol
            .is_none_or(|last| self.if_samples - last > LOCK_HOLD_SAMPLES);
        if self.locked && quiet {
            self.locked = false;
            self.lock_losses += 1;
        }
    }

    fn agc(&mut self, _output: Complex<f32>, agc: &Agc) {
        self.agc_gain = agc.gain();
    }

    fn rx_filter(&mut self, output: Complex<f32>) {
        self.filtered.push_back(output);
        if self.filtered.len() <= SAMPLES_PER_SYMBOL {
            return;
        }
        let lagged = self.filtered.pop_front().unwrap_or_default();
        let phase = f64::from((output * lagged.conj()).arg()) - f64::from(self.costas_phase);
        self.push_eye((wrap(phase) / FRAC_PI_4) as f32);
    }

    fn gardner(&mut self, gardner: &GardnerTed, _if_delay: f32) {
        // TP3 samples are the timing loop's input, so its own delay
        // places the decision among them.
        self.decision_delay = gardner.on_time_delay();
        self.timing_error = gardner.last_error();
        self.timing_clipped =
            gardner.error_clip() > 0.0 && gardner.last_error().abs() >= gardner.error_clip();
    }

    fn carrier(&mut self, product: Complex<f32>, costas: &CostasLoop, afc_offset_hz: f64) {
        self.product = product;
        self.costas_phase = costas.phase();
        self.afc_offset_hz = afc_offset_hz;
    }

    fn c4fm(&mut self, baseband: f32) {
        self.push_eye(baseband - self.mid);
    }

    fn c4fm_timing(&mut self, if_delay: f32) {
        self.decision_delay = if_delay;
    }

    fn slicer(&mut self, level: f32, _dibit: Dibit) {
        self.level = level;
    }

    fn sync(&mut self, sync: &SyncTap) {
        if self.modulation != Modulation::C4fm {
            return;
        }
        let (upper, mid, lower) = sync.thresholds;
        self.mid = mid;
        let loops = &mut self.data.loops;
        let hertz_per_level = f64::from(HERTZ_PER_LEVEL);
        loops.c4fm_offset_hz.add(f64::from(mid) * hertz_per_level);
        loops
            .c4fm_deviation_hz
            .add(C4FM_OUTER_PER_SPREAD * f64::from(upper - lower) * hertz_per_level);
    }

    fn data_symbol(&mut self) {
        self.last_data_symbol = Some(self.if_samples);
        self.locked = true;
        self.data_symbols += 1;
        self.add_loops();
        if self.data_symbols.is_multiple_of(POINT_STRIDE) {
            let point = self.point();
            self.data.points.push_back(point);
        } else if self.modulation == Modulation::Cqpsk {
            // Keep the running mean current between points.
            self.point();
        }
        if self.data_symbols.is_multiple_of(TRACE_STRIDE) && self.pending.is_none() {
            self.start_trace();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::tests::{
        c4fm_if_pipeline, clean_c4fm_frames, cqpsk_pipeline, synthetic_frames,
    };

    /// Ideal CQPSK points at the unit: (±45.25, ±45.25).
    fn ideal_distance(point: [i8; 2]) -> f64 {
        let unit = f64::from(CONSTELLATION_UNIT) * FRAC_PI_4.cos();
        let (i, q) = (f64::from(point[0]), f64::from(point[1]));
        (i.abs() - unit).hypot(q.abs() - unit)
    }

    #[test]
    fn noise_free_cqpsk_points_and_eye_sit_on_their_levels() {
        let mut pipeline = cqpsk_pipeline(None);
        let mut probe = SignalProbe::new(Modulation::Cqpsk);
        for sample in synthetic_frames() {
            pipeline.process_sample_probed(sample, &mut probe);
        }
        let data_symbols = pipeline.take_symbol_quality().symbols();
        let data = probe.take();
        assert!(data_symbols > 500, "{data_symbols}");
        assert_eq!(probe.data_symbols, data_symbols);
        assert_eq!(data.points.len() as u64, data_symbols / POINT_STRIDE);
        let traces = data_symbols / TRACE_STRIDE;
        assert!(
            data.traces.len() as u64 + 1 >= traces,
            "{} of {traces}",
            data.traces.len()
        );
        // Noise-free, the points still spread by the intersymbol
        // interference the receive filter leaves in the amplitude (about
        // 2 units rms of 64), and the first points by the amplitude mean
        // still settling.
        let distances: Vec<f64> = data.points.iter().map(|&p| ideal_distance(p)).collect();
        let rms = (distances.iter().map(|d| d * d).sum::<f64>() / distances.len() as f64).sqrt();
        assert!(rms < 3.0, "{rms}");
        let worst = distances.iter().copied().fold(0.0, f64::max);
        assert!(worst < 6.0, "{worst}");
        for trace in &data.traces {
            assert_eq!(trace.samples.len(), usize::from(EYE_SAMPLES_PER_TRACE));
            let centre = f32::from(trace.samples[TRACE_HALF]) / f32::from(EYE_UNITS_PER_LEVEL);
            let nearest = (2.0 * (centre / 2.0).floor() + 1.0).clamp(-3.0, 3.0);
            assert!((centre - nearest).abs() < 0.2, "{centre}");
        }
    }

    /// The CQPSK point of a product of `amplitude` squared at soft level
    /// `level`, from a probe settled on unit amplitude (#278).
    fn settled_point(probe: &mut SignalProbe, amplitude: f32, level: f32) -> [i8; 2] {
        probe.product = Complex::from_polar(amplitude * amplitude, level * FRAC_PI_4 as f32);
        probe.level = level;
        probe.point()
    }

    fn radius(point: [i8; 2]) -> f64 {
        f64::from(point[0]).hypot(f64::from(point[1]))
    }

    /// #278: the radius is linear in the symbols' amplitude, not in the
    /// product's magnitude (amplitude squared), and a point beyond the
    /// i8 range keeps its angle.
    #[test]
    fn cqpsk_points_scale_with_amplitude_and_clip_on_their_angle() {
        let mut probe = SignalProbe::new(Modulation::Cqpsk);
        for _ in 0..2_000 {
            settled_point(&mut probe, 1.0, 1.0);
        }
        assert_eq!(settled_point(&mut probe, 1.0, 1.0), [45, 45], "on the ring");
        // 1.5× the amplitude, 2.25× the product: 1.5× the unit (the
        // running mean moves by 1/256 of the step).
        let point = settled_point(&mut probe, 1.5, -3.0);
        assert!((radius(point) - 96.0).abs() < 1.0, "{point:?}");
        assert!(point[0] < 0 && point[1] < 0, "−135°: {point:?}");
        let point = settled_point(&mut probe, 0.5, 3.0);
        assert!((radius(point) - 32.0).abs() < 1.0, "{point:?}");
        // Far beyond the range, at a level between decisions: on the
        // edge, on its own angle (22.5°), not squared into a corner.
        let point = settled_point(&mut probe, 4.0, 0.5);
        assert!((radius(point) - MAX_RADIUS).abs() < 1.0, "{point:?}");
        let angle = f64::from(point[1]).atan2(f64::from(point[0])).to_degrees();
        assert!((angle - 22.5).abs() < 0.5, "{angle}");
    }

    /// #278: a channel fading faster than its AGC (amplitude 0.5 to 1.5
    /// at 40 Hz) still draws four clusters on the diagonals. The fade
    /// spreads the points along the radius as far as the symbols'
    /// amplitude moves, and the phase stays put; the product's magnitude
    /// moves twice as far (it spread the points to the i8 edge: the X).
    #[test]
    fn a_fading_cqpsk_channel_draws_four_clusters() {
        // 40 Hz at the pipeline tests' 48 kHz.
        const FADE_PERIOD_SAMPLES: f64 = 1_200.0;
        let mut pipeline = cqpsk_pipeline(None);
        let mut probe = SignalProbe::new(Modulation::Cqpsk);
        let (mut amplitudes, mut products) = (Moments::default(), Moments::default());
        for (index, sample) in synthetic_frames().into_iter().enumerate() {
            let fade = 1.0 + 0.5 * (TAU * index as f64 / FADE_PERIOD_SAMPLES).sin();
            let before = probe.data_symbols;
            pipeline.process_sample_probed(sample * fade as f32, &mut probe);
            if probe.data_symbols > before {
                let magnitude = f64::from(probe.product.norm());
                amplitudes.add(magnitude.sqrt());
                products.add(magnitude);
            }
        }
        let relative = |moments: &Moments| moments.std().unwrap() / moments.mean().unwrap();
        let points = probe.take().points;
        assert!(points.len() > 20, "{}", points.len());
        let mut radii = Moments::default();
        for &point in &points {
            let angle = f64::from(point[1]).atan2(f64::from(point[0])).to_degrees();
            let off_diagonal = (angle.rem_euclid(90.0) - 45.0).abs();
            assert!(off_diagonal < 10.0, "{point:?} at {angle}°");
            assert!(radius(point) < 0.9 * MAX_RADIUS, "{point:?} clipped");
            radii.add(radius(point));
        }
        let amplitude_spread = relative(&amplitudes);
        assert!(
            amplitude_spread > 0.15,
            "the fade reaches the symbols: {amplitude_spread}"
        );
        let point_spread = relative(&radii);
        assert!(
            (point_spread / amplitude_spread - 1.0).abs() < 0.25,
            "points {point_spread} vs amplitude {amplitude_spread}"
        );
        let mean = radii.mean().unwrap() / f64::from(CONSTELLATION_UNIT);
        assert!((mean - 1.0).abs() < 0.15, "on the ring: {mean}");
        let product_spread = relative(&products);
        assert!(product_spread > 1.7 * amplitude_spread, "{product_spread}");
    }

    #[test]
    fn afc_readout_is_the_pipelines_carrier_offset() {
        let mut pipeline = cqpsk_pipeline(None);
        pipeline.seed_carrier_offset(120.0);
        let mut probe = SignalProbe::new(Modulation::Cqpsk);
        // The readout is the mean, over the data symbols, of the offset
        // the pipeline reports as each is decided (the AFC is still
        // pulling the seeded offset in).
        let mut offsets = Vec::new();
        for sample in synthetic_frames() {
            let before = probe.data_symbols;
            pipeline.process_sample_probed(sample, &mut probe);
            if probe.data_symbols > before {
                offsets.push(pipeline.carrier_offset_hz().unwrap());
            }
        }
        let readouts = probe.take().loops.readouts();
        let mean = offsets.iter().sum::<f64>() / offsets.len() as f64;
        let afc = readouts.afc_offset_hz.unwrap();
        assert!((afc - mean).abs() < 0.1, "{afc} vs {mean}");
        let carrier = readouts.carrier_hz.unwrap();
        assert!(carrier.abs() < 15.0, "{carrier}");
        assert!(readouts.timing_detector_rms_pct.unwrap() < 10.0);
        assert!(readouts.symbol_level_db.unwrap().abs() < 3.0);
        assert_eq!(readouts.c4fm_deviation_hz, None);
    }

    #[test]
    fn c4fm_points_and_deviation() {
        let mut pipeline = c4fm_if_pipeline();
        let mut probe = SignalProbe::new(Modulation::C4fm);
        for sample in clean_c4fm_frames(false) {
            pipeline.process_sample_probed(sample, &mut probe);
        }
        let data = probe.take();
        assert!(!data.points.is_empty());
        for point in &data.points {
            let level = f32::from(point[0]) / f32::from(C4FM_LEVEL_UNIT);
            let nearest = (2.0 * (level / 2.0).floor() + 1.0).clamp(-3.0, 3.0);
            assert!((level - nearest).abs() < 0.2, "{level}");
            assert_eq!(point[1], 0);
        }
        let readouts = data.loops.readouts();
        let deviation = readouts.c4fm_deviation_hz.unwrap();
        assert!((deviation - 1_800.0).abs() < 90.0, "{deviation}");
        assert!(readouts.c4fm_offset_hz.unwrap().abs() < 60.0);
        assert_eq!(readouts.afc_offset_hz, None);
    }

    /// With the symbol instants halfway between IF samples, the C4FM eye
    /// traces carry the timing lock's half-sample offset, and the eye at
    /// the decision instant sits on its level.
    #[test]
    fn c4fm_eye_is_centred_on_the_decision_instant() {
        let mut pipeline = c4fm_if_pipeline();
        let mut probe = SignalProbe::new(Modulation::C4fm);
        for sample in clean_c4fm_frames(true) {
            pipeline.process_sample_probed(sample, &mut probe);
        }
        let traces = probe.take().traces;
        assert!(traces.len() > 5, "{}", traces.len());
        for trace in &traces {
            assert!(
                (40..=50).contains(&trace.offset.unsigned_abs()),
                "{}",
                trace.offset
            );
            let fraction = f32::from(trace.offset) / 100.0;
            let neighbour = if fraction > 0.0 {
                TRACE_HALF + 1
            } else {
                TRACE_HALF - 1
            };
            let at = |index: usize| f32::from(trace.samples[index]);
            let centre = at(TRACE_HALF) + fraction.abs() * (at(neighbour) - at(TRACE_HALF));
            let level = centre / f32::from(EYE_UNITS_PER_LEVEL);
            let nearest = (2.0 * (level / 2.0).floor() + 1.0).clamp(-3.0, 3.0);
            assert!((level - nearest).abs() < 0.3, "{level}");
        }
    }

    /// The lock detector: locked from the first data symbol, searching
    /// once none came for [`LOCK_HOLD_SAMPLES`], each fall one loss; the
    /// scope's data carries the readout.
    #[test]
    fn the_lock_detector_counts_falls() {
        let mut probe = SignalProbe::new(Modulation::Cqpsk);
        let searching = |losses| SyncReadout {
            state: SyncState::Searching,
            losses,
        };
        let idle = |probe: &mut SignalProbe, samples: u64| {
            for _ in 0..samples {
                probe.if_sample(Complex::default());
            }
        };
        idle(&mut probe, 10_000);
        assert_eq!(probe.lock_state(), searching(0), "never locked, never lost");
        for _ in 0..3 {
            probe.data_symbol();
            idle(&mut probe, LOCK_HOLD_SAMPLES);
            assert_eq!(
                probe.lock_state().state,
                SyncState::Locked,
                "within the hold"
            );
            idle(&mut probe, 1);
        }
        assert_eq!(probe.lock_state(), searching(3));
        let scope = ChannelScope::default();
        scope.append(&mut probe);
        assert_eq!(scope.take().sync, Some(searching(3)));
    }

    #[test]
    fn a_scope_keeps_the_newest() {
        let scope = ChannelScope::default();
        let mut probe = SignalProbe::new(Modulation::Cqpsk);
        for index in 0..100 {
            probe.data.points.push_back([index, 0]);
        }
        scope.append(&mut probe);
        let data = scope.take();
        assert_eq!(data.points.len(), MAX_POINTS);
        assert_eq!(data.points.back(), Some(&[99, 0]));
        assert!(probe.data.points.is_empty());
        scope.set_inspected(true);
        assert!(scope.is_inspected());
    }
}
