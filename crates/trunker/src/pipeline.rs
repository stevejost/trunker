//! Reusable per-channel DSP and protocol decode pipeline.
//!
//! Encapsulates the full chain from IQ samples to protocol events:
//! decimation -> demodulation -> status deinterleaving -> data unit decoding.
//!
//! Each `ChannelPipeline` is independent and can be instantiated per-channel
//! in a wideband trunking decoder.

use num_complex::Complex;

use crate::dsp::afc::LoError;
use crate::dsp::cqpsk_demod::CqpskDemodulator;
use crate::dsp::filter::{self, DecimatingFilter};
use crate::dsp::fm_demod::{FmDemodulator, HERTZ_PER_LEVEL};
use crate::dsp::probe::{NoProbe, Probe, SyncTap};
use crate::dsp::quality::{PowerMeter, SymbolQuality, level_error};
use crate::dsp::sync::{HDU_SYMBOLS, LDU_SYMBOLS, SyncFlywheel};
use crate::dsp::timing::{SymbolEvent, SymbolTiming};
use crate::p25::error::P25Error;
use crate::p25::nid::{DataUnit, NetworkId, NidIntegrityPolicy};
use crate::p25::receiver::{DataUnitReceiver, ReceiverEvent};
use crate::p25::soft::SoftDibit;
use crate::p25::status::{StatusDeinterleaver, StreamSymbol};
use crate::p25::types::{Frequency, Nac};
use crate::params::{DecimationParams, ReceiverParams};

/// Target IF rate after all decimation: 24 kHz (5 samples/symbol at 4800 baud).
pub const CHANNEL_RATE: u32 = 24_000;

/// IF samples (24 kHz) after a voice terminator before the channel's idle
/// power is measured: 2,400 (100 ms), so the end of the transmitter's
/// ramp-down is not counted.
const IDLE_SETTLE_IF_SAMPLES: u64 = 2_400;

/// Sync timeout of control channel pipelines: 24,000 post-decimation
/// samples (1 s at the 24 kHz IF, 4,800 symbol periods), long enough for
/// normal gaps between data units, short enough to recover from a stuck
/// carrier loop.
///
/// The timeout counts post-decimation samples (not symbols) so that it fires
/// even when the demodulator is unlocked and stops producing symbol events.
pub const CC_SYNC_TIMEOUT_SAMPLES: u32 = 24_000;

/// Sync timeout of voice channel pipelines: 12,000 post-decimation
/// samples (0.5 s at the 24 kHz IF).
///
/// Without a reset, a CQPSK demodulator that misses initial acquisition
/// stays unlocked for the whole call, so a sub-symbol change in the start
/// sample can cost the entire call.
pub const VOICE_SYNC_TIMEOUT_SAMPLES: u32 = 12_000;

/// Reference filter parameters for first and final decimation stages: a
/// stage gets [`PRIMARY_REF_TAPS`] taps at 2.4 MS/s, scaled with its input
/// rate (see `compute_taps`), so its transition band is as wide at every
/// rate, unless [`MIN_STAGE_TAPS`] raises the count. It does for the final
/// stage at 240 kHz (51 taps, not 20), whose transition band is then
/// narrower than the first stage's.
///
/// The stages are windowed-sinc FIRs with symmetric taps, so their phase
/// is linear: they delay every frequency alike and do not distort the
/// CQPSK phase. What the tap count sets is the transition band, and with
/// it the passband droop and the rejection of adjacent channels.
const PRIMARY_REF_RATE: f32 = 2_400_000.0;
/// Taps of a first or final stage at [`PRIMARY_REF_RATE`].
pub const PRIMARY_REF_TAPS: f32 = 201.0;

/// Reference filter parameters for intermediate decimation stages.
///
/// Intermediate stages use a reference that produces more taps (relative
/// to rate) for stronger stopband attenuation. This is necessary for
/// C4FM alias rejection at rates between the first and final stages.
const INTERMEDIATE_REF_RATE: f32 = 240_000.0;
/// Taps of an intermediate stage at [`INTERMEDIATE_REF_RATE`].
pub const INTERMEDIATE_REF_TAPS: f32 = 61.0;

/// Fewest taps of any decimation stage.
pub const MIN_STAGE_TAPS: usize = 51;

/// Low-pass filter cutoff frequency for all decimation stages (hertz).
///
/// Set to half the 12.5 kHz P25 channel bandwidth. The TIA-102.BAAA-B
/// CQPSK signal reaches ±2880 Hz (4800 baud × 1.2 raised-cosine rolloff /
/// 2; SRRCS's measured pulse is somewhat wider, #164), so 6250 Hz leaves
/// margin. C4FM's FM spectrum is wider (Carson about ±5.7 kHz), so its
/// margin is small. Using the same cutoff for all stages
/// is critical for CQPSK: wider intermediate cutoffs let adjacent-channel
/// energy through that disrupts the Costas PLL phase tracking.
pub const CHANNEL_CUTOFF_HZ: f32 = 6_250.0;

/// Maximum decimation factor per stage: 10, a historical limit kept
/// because it works; no measurement has shown a larger factor to be
/// better or worse. The stages are linear-phase FIRs, so phase distortion
/// is not a reason for it.
pub const MAX_STAGE_FACTOR: usize = 10;

/// Error type for decimation configuration.
#[derive(Debug, thiserror::Error)]
pub enum DecimationError {
    /// Sample rate is not an integer multiple of the target rate.
    #[error(
        "sample rate {sample_rate} Hz is not a multiple of {target_rate}; try {nearest_lower} or {nearest_higher}"
    )]
    NotDivisible {
        /// The invalid sample rate.
        sample_rate: u32,
        /// The target rate that must divide evenly.
        target_rate: u32,
        /// Nearest valid rate below.
        nearest_lower: u32,
        /// Nearest valid rate above.
        nearest_higher: u32,
    },
    /// Total decimation factor cannot be split into stages small enough.
    #[error("cannot factor total decimation {total}x into stages of {max_stage}x or less")]
    NoValidFactoring {
        /// The unfactorable total decimation.
        total: usize,
        /// The largest stage factor allowed.
        max_stage: usize,
    },
    /// An IF pipeline was asked for at a rate other than the IF rate.
    #[error("an IF clip must be at {CHANNEL_RATE} Hz, not {sample_rate} Hz")]
    NotIfRate {
        /// The rate given.
        sample_rate: u32,
    },
}

/// Configuration for one decimation filter stage.
#[derive(Debug, Clone)]
pub struct DecimationStage {
    /// Decimation factor for this stage.
    pub decimation_factor: usize,
    /// Low-pass filter cutoff frequency in hertz.
    pub cutoff_hz: f32,
    /// Number of FIR filter taps.
    pub num_taps: usize,
    /// Input sample rate for this stage in hertz.
    pub input_rate: f32,
}

/// Computed decimation configuration for a given input sample rate.
#[derive(Debug, Clone)]
pub struct DecimationConfig {
    /// Ordered list of decimation stages (first applied first).
    pub stages: Vec<DecimationStage>,
}

impl DecimationConfig {
    /// The decimating filters of the stages, first stage first.
    pub fn filters(&self) -> Vec<DecimatingFilter> {
        self.stages
            .iter()
            .map(|stage| {
                DecimatingFilter::new(
                    stage.cutoff_hz,
                    stage.input_rate,
                    stage.num_taps,
                    stage.decimation_factor,
                )
            })
            .collect()
    }

    /// Compute the decimation stages required to reduce `sample_rate` to 24 kHz.
    ///
    /// Returns an error if the sample rate is not a multiple of 24000 or
    /// cannot be factored into stages of [`MAX_STAGE_FACTOR`] (10x) or
    /// less.
    pub fn compute(sample_rate: u32) -> Result<Self, DecimationError> {
        Self::compute_to(sample_rate, CHANNEL_RATE)
    }

    /// Compute decimation stages to reduce `sample_rate` to `target_rate`.
    ///
    /// Returns an error if `target_rate` does not evenly divide `sample_rate`
    /// or the total decimation cannot be factored into stages of
    /// [`MAX_STAGE_FACTOR`] (10x) or less.
    ///
    /// When rates are equal (total decimation = 1), creates a single stage
    /// with decimation factor 1 that still applies the channel LPF. This
    /// filter is required for demodulators like the CQPSK Costas loop that
    /// expect band-limited input.
    pub fn compute_to(sample_rate: u32, target_rate: u32) -> Result<Self, DecimationError> {
        Self::compute_with(sample_rate, target_rate, &DecimationParams::default())
    }

    /// [`compute_to`](Self::compute_to) with the decimation parameters
    /// `params` instead of the defaults.
    pub fn compute_with(
        sample_rate: u32,
        target_rate: u32,
        params: &DecimationParams,
    ) -> Result<Self, DecimationError> {
        if sample_rate == 0 || target_rate == 0 {
            return Err(DecimationError::NotDivisible {
                sample_rate,
                target_rate: target_rate.max(1),
                nearest_lower: target_rate.max(1),
                nearest_higher: target_rate.max(1),
            });
        }

        if !sample_rate.is_multiple_of(target_rate) {
            let nearest_lower = (sample_rate / target_rate) * target_rate;
            let nearest_higher = nearest_lower + target_rate;
            return Err(DecimationError::NotDivisible {
                sample_rate,
                target_rate,
                nearest_lower,
                nearest_higher,
            });
        }

        let total = (sample_rate / target_rate) as usize;

        let factors = factor_into_stages(total, params.max_stage_factor)?;
        let stage_count = factors.len();

        let mut stages = Vec::with_capacity(stage_count);
        let mut current_rate = sample_rate as f32;

        for (i, &factor) in factors.iter().enumerate() {
            let is_intermediate = i > 0 && i < stage_count - 1;
            let (ref_rate, ref_taps) = if is_intermediate {
                (INTERMEDIATE_REF_RATE, params.intermediate_ref_taps)
            } else {
                (PRIMARY_REF_RATE, params.primary_ref_taps)
            };
            let num_taps = compute_taps(current_rate, ref_rate, ref_taps, params.min_taps);

            stages.push(DecimationStage {
                decimation_factor: factor,
                cutoff_hz: params.cutoff_hz,
                num_taps,
                input_rate: current_rate,
            });

            current_rate /= factor as f32;
        }

        Ok(Self { stages })
    }

    /// Total decimation factor across all stages.
    pub fn total_decimation(&self) -> usize {
        self.stages.iter().map(|s| s.decimation_factor).product()
    }
}

/// Compute the number of FIR taps scaled proportionally from a reference.
///
/// Maintains the same transition bandwidth as the reference configuration
/// at different sample rates. Returns an odd number >= `min_taps` (by
/// default [`MIN_STAGE_TAPS`]).
fn compute_taps(input_rate: f32, ref_rate: f32, ref_taps: f32, min_taps: usize) -> usize {
    let scaled = ref_taps * input_rate / ref_rate;
    let rounded = scaled.round() as usize;
    let at_least_min = rounded.max(min_taps);
    if at_least_min.is_multiple_of(2) {
        at_least_min + 1
    } else {
        at_least_min
    }
}

/// Preferred factors, ordered by preference (largest first).
const PREFERRED_FACTORS: &[usize] = &[10, 8, 5, 4, 3, 2];

/// Factor a total decimation into stages where each factor is at most
/// `max_stage` (by default [`MAX_STAGE_FACTOR`], 10).
///
/// Places the largest factors first (earliest stages) where the sample
/// rate is highest. This minimizes total computation: a large first-stage
/// factor means the expensive convolution fires less often per input
/// sample. For example, at 3.6 MS/s with 150x total decimation:
///
/// - [3, 5, 10] (old): 303 taps / 3 = 101 MACs/sample → 438M MACs/sec
/// - [10, 5, 3] (new): 303 taps / 10 = 30 MACs/sample → 117M MACs/sec
fn factor_into_stages(total: usize, max_stage: usize) -> Result<Vec<usize>, DecimationError> {
    if total <= max_stage {
        return Ok(vec![total]);
    }

    for &f in PREFERRED_FACTORS {
        if f <= max_stage && total.is_multiple_of(f) {
            let remaining = total / f;
            if let Ok(mut later) = factor_into_stages(remaining, max_stage) {
                later.insert(0, f);
                return Ok(later);
            }
        }
    }

    Err(DecimationError::NoValidFactoring { total, max_stage })
}

/// Modulation type for demodulation path selection. Serialized as
/// `c4fm` or `cqpsk` (investigation manifests).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Modulation {
    /// C4FM (continuous 4-level FM) -- standard P25 modulation.
    C4fm,
    /// CQPSK (compatible quadrature phase shift keying) -- P25 simulcast.
    Cqpsk,
}

/// Demodulation path -- holds the DSP blocks specific to each modulation type.
#[allow(
    clippy::large_enum_variant,
    reason = "one per pipeline, built once and never moved while decoding; \
              boxing the CQPSK variant would add a pointer chase per sample"
)]
enum DemodPath {
    /// C4FM: frequency detector and integrate-and-dump -> symbol timing.
    C4fm {
        demod: FmDemodulator,
        timing: SymbolTiming,
    },
    /// CQPSK: coherent demodulation (AGC, receive filter, Gardner, diff decoder).
    Cqpsk { demod: CqpskDemodulator },
}

impl DemodPath {
    /// The demodulator for `modulation`, built from `params`, after
    /// decimation to the 24 kHz IF.
    fn new(modulation: Modulation, params: &ReceiverParams) -> Self {
        match modulation {
            Modulation::C4fm => {
                let mut timing = SymbolTiming::with_params(params);
                let outer = params.c4fm.initial_outer_deviation_hz / HERTZ_PER_LEVEL;
                timing.set_initial_thresholds(outer, -outer);
                Self::C4fm {
                    demod: FmDemodulator::new(),
                    timing,
                }
            }
            Modulation::Cqpsk => Self::Cqpsk {
                demod: CqpskDemodulator::with_params(params),
            },
        }
    }
}

/// Where the pipeline is in framing a data unit (#156).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    /// Between data units: symbols are dropped until a frame sync.
    Idle,
    /// After a detected frame sync, before the NID is accepted.
    Synced,
    /// After a frame sync the flywheel coasted through, before the NID
    /// is accepted. The NID decides whether the unit is there at all.
    Coasted,
    /// The NID is accepted, so the unit's length is known. Lasts until
    /// the receiver is done with the unit.
    NidAccepted,
}

/// Configuration for constructing a channel pipeline.
#[derive(Debug, Clone, Copy)]
pub struct PipelineConfig {
    /// Input sample rate in hertz.
    pub sample_rate: u32,
    /// Modulation type.
    pub modulation: Modulation,
    /// NID integrity policy for accepting/rejecting data units.
    pub nid_integrity: NidIntegrityPolicy,
    /// Post-decimation samples without frame sync before resetting the
    /// demod for re-acquisition. `None` disables the timeout entirely.
    ///
    /// CC pipelines use [`CC_SYNC_TIMEOUT_SAMPLES`] (24000, ~1 s) to
    /// allow cold-start re-acquisition after PLL divergence. Voice channel
    /// pipelines use [`VOICE_SYNC_TIMEOUT_SAMPLES`] (12000, 0.5 s), so a
    /// failed initial acquisition can retry; channels that never acquire
    /// are torn down by the channel manager's acquisition timeout.
    pub sync_timeout_samples: Option<u32>,
}

/// Per-channel DSP and protocol decode pipeline.
///
/// Processes complex IQ samples at the input sample rate and produces
/// `ReceiverEvent`s when protocol data units are decoded.
///
/// Does **not** contain the identifier table or NAC state -- those are
/// managed by the orchestrator that owns this pipeline.
pub struct ChannelPipeline {
    /// The parameters the stages were built from, kept for resets.
    params: ReceiverParams,
    filters: Vec<DecimatingFilter>,
    total_decimation: usize,
    demod_path: DemodPath,
    status_deinterleaver: StatusDeinterleaver,
    receiver: DataUnitReceiver,
    /// Whether a data unit is open, how it began, and whether its NID is
    /// accepted.
    framing: Framing,
    /// Where the next frame sync of a voice transmission is due (#156).
    flywheel: SyncFlywheel,
    /// NAC of the voice transmission being received, from its last voice
    /// NID; `None` outside one. A coasted data unit must carry it.
    voice_nac: Option<Nac>,
    /// Most recently decoded NAC from NID.
    current_nac: Nac,
    /// Total input samples processed.
    sample_count: u64,
    /// Post-decimation samples received while not synced. When this
    /// exceeds the configured timeout, the Costas loop and Gardner TED
    /// are reset to allow re-acquisition.
    unsynced_samples: u32,
    /// Sync timeout threshold in post-decimation samples (`None` = disabled).
    sync_timeout_samples: Option<u32>,
    /// Number of times the sync timeout has reset the demodulator.
    sync_timeout_resets: u64,
    /// Frame syncs the flywheel coasted through.
    coasted_syncs: u64,
    /// Coasted data units dropped because their NID did not continue the
    /// voice transmission.
    coasts_rejected: u64,
    /// Voice channel this pipeline decodes; `None` for a control channel.
    /// Only used to label diagnostics.
    voice_frequency: Option<Frequency>,
    /// Whether the caller seeded the carrier offset
    /// ([`seed_carrier_offset`](Self::seed_carrier_offset)): such a CQPSK
    /// pipeline keeps its AGC on a sync-timeout reset.
    carrier_seeded: bool,
    /// Decision error and power of the symbols decoded since the last
    /// [`take_symbol_quality`](Self::take_symbol_quality): only symbols
    /// inside a data unit (between frame sync and its end) are counted.
    symbol_quality: SymbolQuality,
    /// Input sample from which the channel counts as idle: 100 ms after
    /// the last voice terminator, until the next voice data unit. `None`
    /// while a transmission is on (or before the first terminator).
    idle_from_sample: Option<u64>,
    /// IF power while idle (see `idle_from_sample`) and unsynced.
    idle_power: PowerMeter,
    /// IF power since the previous symbol, so each symbol's power is the
    /// mean over its whole symbol period, whatever the sampling phase.
    symbol_span_power: PowerMeter,
}

impl ChannelPipeline {
    /// Build a new pipeline with the given configuration and the
    /// production parameters ([`ReceiverParams::production`]).
    ///
    /// Returns an error if the sample rate cannot be decimated to 24 kHz.
    pub fn new(config: PipelineConfig) -> Result<Self, DecimationError> {
        Self::with_params(config, &ReceiverParams::production())
    }

    /// Build a pipeline whose stages take `params` instead of the
    /// production parameters. For the developer bench only (#172).
    pub fn with_params(
        config: PipelineConfig,
        params: &ReceiverParams,
    ) -> Result<Self, DecimationError> {
        let decimation =
            DecimationConfig::compute_with(config.sample_rate, CHANNEL_RATE, &params.decimation)?;
        Ok(Self::build(
            config,
            params,
            decimation.filters(),
            decimation.total_decimation(),
        ))
    }

    /// Build a pipeline with the production parameters for a control
    /// channel that the channelizer (#145) feeds at the 24 kHz IF, so with
    /// no decimation filter. `config.sample_rate` is ignored: the pipeline
    /// always runs at the IF.
    pub fn for_channelizer(config: PipelineConfig) -> Result<Self, DecimationError> {
        Self::channelized(config, &ReceiverParams::production())
    }

    /// [`for_channelizer`](Self::for_channelizer) for a voice channel: the
    /// production voice parameters, with slower tracking loops
    /// ([`ReceiverParams::production_voice`], #201).
    pub fn for_voice_channelizer(config: PipelineConfig) -> Result<Self, DecimationError> {
        Self::channelized(config, &ReceiverParams::production_voice())
    }

    /// A pipeline with `params` at the 24 kHz IF, whatever
    /// `config.sample_rate` says.
    fn channelized(
        config: PipelineConfig,
        params: &ReceiverParams,
    ) -> Result<Self, DecimationError> {
        Self::with_params_at_if(
            PipelineConfig {
                sample_rate: CHANNEL_RATE,
                ..config
            },
            params,
        )
    }

    /// Build a pipeline for samples already at the 24 kHz IF (an IF clip
    /// cut by the channelizer): no decimation filter at all, so a clip
    /// decodes exactly as the channel did inside the wideband decode.
    pub fn with_params_at_if(
        config: PipelineConfig,
        params: &ReceiverParams,
    ) -> Result<Self, DecimationError> {
        if config.sample_rate != CHANNEL_RATE {
            return Err(DecimationError::NotIfRate {
                sample_rate: config.sample_rate,
            });
        }
        Ok(Self::build(config, params, Vec::new(), 1))
    }

    /// A pipeline with the given decimation filters.
    fn build(
        config: PipelineConfig,
        params: &ReceiverParams,
        filters: Vec<DecimatingFilter>,
        total_decimation: usize,
    ) -> Self {
        Self {
            params: *params,
            filters,
            total_decimation,
            demod_path: DemodPath::new(config.modulation, params),
            status_deinterleaver: StatusDeinterleaver::new(),
            receiver: DataUnitReceiver::new(config.nid_integrity)
                .with_voice_decoding(params.voice.decoding()),
            framing: Framing::Idle,
            flywheel: SyncFlywheel::new(
                params.framing.sync_tolerance_symbols,
                params.framing.max_coasted_syncs,
            ),
            voice_nac: None,
            current_nac: Nac::new(0),
            sample_count: 0,
            unsynced_samples: 0,
            sync_timeout_samples: config.sync_timeout_samples,
            sync_timeout_resets: 0,
            coasted_syncs: 0,
            coasts_rejected: 0,
            voice_frequency: None,
            carrier_seeded: false,
            symbol_quality: SymbolQuality::default(),
            idle_from_sample: None,
            idle_power: PowerMeter::default(),
            symbol_span_power: PowerMeter::default(),
        }
    }

    /// Process one IQ sample through the full pipeline.
    ///
    /// Returns decoded protocol events, if any. Most samples produce
    /// no events (decimation, inter-symbol samples, buffering).
    pub fn process_sample(&mut self, sample: Complex<f32>) -> Option<ReceiverEvent> {
        self.process_sample_probed(sample, &mut NoProbe)
    }

    /// [`process_sample`](Self::process_sample), reporting every test
    /// point to `probe` (see [`Probe`]).
    #[inline]
    pub fn process_sample_probed<P: Probe>(
        &mut self,
        sample: Complex<f32>,
        probe: &mut P,
    ) -> Option<ReceiverEvent> {
        self.sample_count += 1;

        let filtered = filter::decimate(&mut self.filters, sample)?;
        probe.if_sample(filtered);
        self.measure_idle_power(filtered);
        self.symbol_span_power.add(filtered.norm_sqr());

        // Check sync timeout on every post-decimation sample so it fires
        // even when the demodulator is unlocked and stops producing symbols.
        if self.framing == Framing::Idle
            && let Some(timeout) = self.sync_timeout_samples
        {
            self.unsynced_samples += 1;
            if self.unsynced_samples >= timeout {
                self.reset_tracking();
            }
        }

        // Demodulate through the selected path.
        let event = match &mut self.demod_path {
            DemodPath::C4fm { demod, timing } => {
                let baseband = demod.process(filtered);
                probe.c4fm(baseband);
                timing.process_probed(baseband, probe)
            }
            DemodPath::Cqpsk { demod } => {
                demod.set_in_data_unit(self.framing != Framing::Idle);
                demod.process_probed(filtered, probe)
            }
        };
        self.handle_symbol_event(event?, probe)
    }

    /// Frame and decode one demodulated symbol.
    fn handle_symbol_event<P: Probe>(
        &mut self,
        event: SymbolEvent,
        probe: &mut P,
    ) -> Option<ReceiverEvent> {
        match event {
            // A frame sync inside an open data unit is data: the unit's
            // length is known, so it cannot be a real sync (#156).
            SymbolEvent::SyncDetected(symbol) if self.data_unit_open() => {
                probe.sync(&self.sync_tap(true));
                tracing::debug!(
                    frequency = ?self.voice_frequency,
                    sample = self.sample_count,
                    sync_spacing_symbols = self.flywheel.symbols_since_sync().saturating_add(1),
                    "frame sync inside an open data unit: ignored"
                );
                self.receive_symbol(symbol, probe)
            }
            SymbolEvent::SyncDetected(_) => {
                probe.sync(&self.sync_tap(false));
                self.unsynced_samples = 0;
                self.symbol_span_power.take();
                self.handle_sync();
                None
            }
            SymbolEvent::Symbol(symbol) => self.receive_symbol(symbol, probe),
        }
    }

    /// What the probe records of a frame sync just detected; `ignored`
    /// if it fell inside an open data unit.
    fn sync_tap(&self, ignored: bool) -> SyncTap {
        let (bit_errors, thresholds) = match &self.demod_path {
            DemodPath::Cqpsk { demod } => (demod.sync_bit_errors(), demod.slicer_thresholds()),
            DemodPath::C4fm { timing, .. } => {
                (timing.sync_bit_errors(), timing.slicer_thresholds())
            }
        };
        SyncTap {
            bit_errors,
            thresholds,
            spacing_symbols: self.flywheel.symbols_since_sync().saturating_add(1),
            ignored,
        }
    }

    /// Whether a data unit is open and its NID accepted, so its length
    /// is known.
    ///
    /// Until the NID is accepted a new frame sync still replaces the
    /// unit: the detector sometimes fires again one symbol later, and on
    /// RUSH1M keeping the first of such pairs lost two link control words
    /// (#156).
    fn data_unit_open(&self) -> bool {
        self.framing == Framing::NidAccepted
    }

    /// Take one symbol (not a frame sync's last): coast if the flywheel
    /// says the expected frame sync was missed, then decode it.
    fn receive_symbol<P: Probe>(
        &mut self,
        symbol: SoftDibit,
        probe: &mut P,
    ) -> Option<ReceiverEvent> {
        if self.flywheel.on_symbol() {
            self.coast();
        }
        if self.measure_symbol() {
            probe.data_symbol();
        }
        self.handle_symbol(symbol)
    }

    /// Add the latest symbol's decision error and power to the symbol
    /// quality sums, if it is inside a data unit, and not in the unchecked
    /// NID of a coasted one.
    ///
    /// The power is the mean IF power over the symbol period, before any
    /// AGC. Not the AGC's running estimate, which lags the true power for
    /// tens of ms after a fresh pipeline starts; and not the power at the
    /// decision sample alone, which for CQPSK (not a constant envelope)
    /// depends on the sampling phase.
    ///
    /// Returns whether the symbol was counted.
    fn measure_symbol(&mut self) -> bool {
        let span_power = self.symbol_span_power.take();
        if matches!(self.framing, Framing::Idle | Framing::Coasted) {
            return false;
        }
        let error = match &self.demod_path {
            DemodPath::Cqpsk { demod } => demod.last_level_error(),
            DemodPath::C4fm { timing, .. } => level_error(timing.last_soft_level()),
        };
        self.symbol_quality.add(error, span_power.mean() as f32);
        true
    }

    /// Count an IF sample's power as idle power while the channel is
    /// between transmissions and unsynced.
    fn measure_idle_power(&mut self, filtered: Complex<f32>) {
        if self.framing == Framing::Idle
            && self
                .idle_from_sample
                .is_some_and(|from| self.sample_count >= from)
        {
            self.idle_power.add(filtered.norm_sqr());
        }
    }

    /// Open the idle power window 100 ms after a voice terminator, and
    /// close it at the next voice header or LDU.
    fn update_idle_window(&mut self, nid: &NetworkId) {
        if !nid.integrity_ok {
            return;
        }
        match nid.data_unit {
            DataUnit::VoiceSimpleTerminator | DataUnit::VoiceLcTerminator => {
                let settle = IDLE_SETTLE_IF_SAMPLES * self.total_decimation as u64;
                self.idle_from_sample = Some(self.sample_count + settle);
            }
            DataUnit::VoiceHeader | DataUnit::VoiceLcFrameGroup | DataUnit::VoiceCcFrameGroup => {
                self.idle_from_sample = None
            }
            _ => {}
        }
    }

    /// Return the symbol quality sums since the last call and start
    /// again from zero.
    pub fn take_symbol_quality(&mut self) -> SymbolQuality {
        self.symbol_quality.take()
    }

    /// The symbol quality sums since the last
    /// [`take_symbol_quality`](Self::take_symbol_quality), without taking
    /// them: for an observer that must not disturb the owner's sums.
    pub fn symbol_quality(&self) -> &SymbolQuality {
        &self.symbol_quality
    }

    /// IF power measured while the channel was idle: unsynced, from
    /// 100 ms after a voice terminator until the next transmission.
    ///
    /// High idle power on a voice channel means another carrier is on
    /// the frequency (such as another site's co-channel transmitter).
    pub fn idle_power(&self) -> PowerMeter {
        self.idle_power
    }

    /// Return the most recently decoded NAC.
    pub fn current_nac(&self) -> Nac {
        self.current_nac
    }

    /// Return the total number of input samples processed.
    pub fn sample_count(&self) -> u64 {
        self.sample_count
    }

    /// Number of times the sync timeout has reset the demodulator for
    /// re-acquisition. Always 0 when the timeout is disabled.
    pub fn sync_timeout_resets(&self) -> u64 {
        self.sync_timeout_resets
    }

    /// Frame syncs the voice flywheel coasted through.
    pub fn coasted_syncs(&self) -> u64 {
        self.coasted_syncs
    }

    /// Coasted data units dropped because their NID did not continue the
    /// voice transmission (or did not decode).
    pub fn coasts_rejected(&self) -> u64 {
        self.coasts_rejected
    }

    /// Input samples per 24 kHz IF sample.
    pub fn total_decimation(&self) -> usize {
        self.total_decimation
    }

    /// The parameters the stages were built from: which role's tracking
    /// loops a pipeline got (#201), and what a shadow receiver's twin
    /// copies (#203).
    pub(crate) fn params(&self) -> &ReceiverParams {
        &self.params
    }

    /// Mark this pipeline as decoding the voice channel at `frequency`.
    ///
    /// Voice channels reset routinely while idle, so their sync-timeout
    /// resets are logged at debug level with the frequency; control
    /// channel resets are logged at info.
    pub fn set_voice_frequency(&mut self, frequency: Frequency) {
        self.voice_frequency = Some(frequency);
    }

    /// Return the Costas loop state from a CQPSK pipeline.
    ///
    /// Returns `Some((phase, frequency))` for CQPSK pipelines, `None`
    /// for C4FM (which has no Costas loop).
    pub fn costas_state(&self) -> Option<(f32, f32)> {
        match &self.demod_path {
            DemodPath::Cqpsk { demod } => Some(demod.costas_state()),
            DemodPath::C4fm { .. } => None,
        }
    }

    /// The carrier is known to lie `offset_hz` hertz from the channel
    /// centre, usually 0 because the caller's NCO already corrects the
    /// receiver's LO error (see [`LoError`](crate::dsp::afc::LoError)):
    /// the AFC starts there with no coarse acquisition, and the pipeline
    /// keeps its AGC gain on a sync-timeout reset.
    ///
    /// No-op for C4FM pipelines.
    pub fn seed_carrier_offset(&mut self, offset_hz: f64) {
        if let DemodPath::Cqpsk { demod } = &mut self.demod_path {
            demod.seed_carrier_offset(offset_hz);
            self.carrier_seeded = true;
        }
    }

    /// The receiver's LO error is known and the caller's NCO corrects it:
    /// the carrier starts at 0 Hz ([`seed_carrier_offset`](Self::seed_carrier_offset))
    /// and the timing loop is centred on the sample clock error the same
    /// reference implies ([`LoError::clock_error_ppm`]). No-op for C4FM
    /// pipelines.
    pub fn seed_lo_error(&mut self, lo_error: LoError) {
        self.seed_carrier_offset(0.0);
        self.seed_clock_error_ppm(lo_error.clock_error_ppm());
    }

    /// The carrier offset a CQPSK pipeline's AFC removes, in hertz,
    /// once it is settled (seeded, or confirmed by a frame sync and then
    /// tracked for 1.5 s). `None` before, and for C4FM.
    pub fn carrier_offset_hz(&self) -> Option<f64> {
        match &self.demod_path {
            DemodPath::Cqpsk { demod } if demod.carrier_settled() => {
                Some(demod.carrier_offset_hz())
            }
            _ => None,
        }
    }

    /// Seed the CQPSK timing loop with the receiver's sample clock error,
    /// in parts per million (positive: the clock runs fast). The seed
    /// survives sync-timeout resets. No-op for C4FM pipelines.
    fn seed_clock_error_ppm(&mut self, ppm: f32) {
        if let DemodPath::Cqpsk { demod } = &mut self.demod_path {
            demod.seed_clock_error_ppm(ppm);
        }
    }

    /// The sample clock error a CQPSK pipeline's timing loop was seeded
    /// with, in ppm; `None` if unseeded, and for C4FM.
    pub fn clock_error_ppm(&self) -> Option<f32> {
        match &self.demod_path {
            DemodPath::Cqpsk { demod } => demod.clock_error_ppm(),
            DemodPath::C4fm { .. } => None,
        }
    }

    /// Reset the entire signal path for re-acquisition.
    ///
    /// Clears decimation filter delay lines and all demodulator state
    /// so stale samples don't prevent the Costas loop from converging.
    /// A CQPSK pipeline keeps its AFC, and a seeded one its AGC too.
    fn reset_tracking(&mut self) {
        // Log diagnostics BEFORE reset so we can see what state the demod was in.
        self.log_sync_timeout();
        self.sync_timeout_resets += 1;
        for filter in &mut self.filters {
            filter.reset();
        }
        match &mut self.demod_path {
            DemodPath::Cqpsk { demod } if self.carrier_seeded => demod.reset_tracking_keep_agc(),
            DemodPath::Cqpsk { demod } => demod.reset_tracking(),
            DemodPath::C4fm { .. } => {
                self.demod_path = DemodPath::new(Modulation::C4fm, &self.params);
            }
        }
        self.unsynced_samples = 0;
        self.flywheel.disarm();
        self.voice_nac = None;
    }

    /// Log a sync-timeout reset: debug for a voice channel, info (with
    /// demodulator diagnostics) for a control channel.
    fn log_sync_timeout(&self) {
        if let Some(frequency) = self.voice_frequency {
            let (costas_phase, carrier_offset_hz) = match &self.demod_path {
                DemodPath::Cqpsk { demod } => (demod.costas_state().0, demod.carrier_offset_hz()),
                DemodPath::C4fm { .. } => (0.0, 0.0),
            };
            tracing::debug!(
                frequency = %frequency,
                sample = self.sample_count,
                costas_phase = format_args!("{costas_phase:.4}"),
                carrier_offset_hz = format_args!("{carrier_offset_hz:.1}"),
                "voice channel sync timeout: resetting demodulator"
            );
            return;
        }
        match &self.demod_path {
            DemodPath::Cqpsk { demod } => {
                let diagnostics = demod.diagnostics();
                let carrier_offset_hz = demod.carrier_offset_hz();
                tracing::info!(
                    sample = self.sample_count,
                    unsynced_samples = self.unsynced_samples,
                    agc_gain = format_args!("{:.2}", diagnostics.agc_gain),
                    costas_phase = format_args!("{:.4}", diagnostics.costas_phase),
                    costas_freq = format_args!("{:.6}", diagnostics.costas_frequency),
                    carrier_offset_hz = format_args!("{carrier_offset_hz:.1}"),
                    locked = diagnostics.locked,
                    "control channel sync timeout: resetting demodulator"
                );
            }
            DemodPath::C4fm { .. } => {
                tracing::info!(
                    sample = self.sample_count,
                    unsynced_samples = self.unsynced_samples,
                    "control channel sync timeout: resetting demodulator"
                );
            }
        }
    }

    /// Reset protocol state when a new frame sync is detected.
    fn handle_sync(&mut self) {
        self.open_data_unit(Framing::Synced);

        let (upper, mid, lower) = match &self.demod_path {
            DemodPath::C4fm { timing, .. } => timing.slicer_thresholds(),
            DemodPath::Cqpsk { demod } => demod.slicer_thresholds(),
        };
        tracing::debug!(
            frequency = ?self.voice_frequency,
            sample = self.sample_count,
            baseband_sample = self.sample_count / self.total_decimation as u64,
            sync_spacing_symbols = self.flywheel.symbols_since_sync().saturating_add(1),
            upper,
            mid,
            lower,
            "frame sync detected"
        );
        self.flywheel.on_sync();
    }

    /// Process a single decoded symbol through the protocol stack.
    fn handle_symbol(&mut self, symbol: SoftDibit) -> Option<ReceiverEvent> {
        if self.framing == Framing::Idle {
            return None;
        }

        // Strip status symbols.
        let data_symbol = match self.status_deinterleaver.feed(symbol) {
            StreamSymbol::Data(data) => data,
            StreamSymbol::Status(_) => return None,
        };

        // Feed to protocol receiver. Its NID is checked while the unit's
        // framing (coasted or not) is still known.
        let event = self.receiver.feed(data_symbol);
        let event = self.track_voice_framing(event);

        // If receiver finished this data unit, wait for next sync.
        if self.receiver.is_done() {
            self.framing = Framing::Idle;
        }

        // Update NAC from NID events.
        if let Some(ReceiverEvent::Nid(ref nid)) = event {
            self.current_nac = nid.access_code;
            self.update_idle_window(nid);
        }

        event
    }

    /// Start a data unit at a frame sync the flywheel coasted through:
    /// its NID decides, in [`track_voice_framing`](Self::track_voice_framing),
    /// whether the unit is there.
    fn coast(&mut self) {
        self.coasted_syncs += 1;
        tracing::debug!(
            frequency = ?self.voice_frequency,
            sample = self.sample_count,
            "frame sync missed: coasting"
        );
        self.open_data_unit(Framing::Coasted);
    }

    /// Start a data unit at a frame sync, detected ([`Framing::Synced`])
    /// or coasted ([`Framing::Coasted`]).
    fn open_data_unit(&mut self, framing: Framing) {
        self.status_deinterleaver = StatusDeinterleaver::new();
        self.receiver.reset();
        self.framing = framing;
    }

    /// Follow the NIDs of a voice transmission for the flywheel, and check
    /// the NID of a coasted data unit: drop the unit (and its NID event)
    /// unless the NID decodes, carries the transmission's NAC, and is a
    /// voice or terminator data unit.
    fn track_voice_framing(&mut self, event: Option<ReceiverEvent>) -> Option<ReceiverEvent> {
        let nid = match &event {
            Some(ReceiverEvent::Nid(nid)) if nid.integrity_ok => *nid,
            Some(ReceiverEvent::Nid(_) | ReceiverEvent::Error(P25Error::NidRejected { .. })) => {
                return self.on_nid_failure(event);
            }
            _ => return event,
        };
        if self.framing == Framing::Coasted && !self.continues_transmission(&nid) {
            tracing::debug!(
                frequency = ?self.voice_frequency,
                nac = %nid.access_code,
                duid = ?nid.data_unit,
                "coasted data unit rejected"
            );
            self.coasts_rejected += 1;
            self.framing = Framing::Idle;
            self.flywheel.disarm();
            self.voice_nac = None;
            return None;
        }
        self.framing = Framing::NidAccepted;
        match nid.data_unit {
            DataUnit::VoiceHeader => self.expect_voice(nid, HDU_SYMBOLS),
            DataUnit::VoiceLcFrameGroup | DataUnit::VoiceCcFrameGroup => {
                self.expect_voice(nid, LDU_SYMBOLS)
            }
            _ => {
                self.flywheel.disarm();
                self.voice_nac = None;
            }
        }
        event
    }

    /// Whether `nid` can be the next data unit of the voice transmission
    /// being received.
    fn continues_transmission(&self, nid: &NetworkId) -> bool {
        self.voice_nac == Some(nid.access_code) && nid.data_unit.continues_call()
    }

    /// A voice data unit `length` symbols long began with `nid`: another
    /// follows it.
    fn expect_voice(&mut self, nid: NetworkId, length: u32) {
        self.voice_nac = Some(nid.access_code);
        self.flywheel.expect_next_after(length);
    }

    /// A NID failed to decode. Inside a voice transmission the unit is
    /// most likely an LDU, so the next frame sync is due an LDU later. A
    /// coasted unit is dropped, with its event.
    fn on_nid_failure(&mut self, event: Option<ReceiverEvent>) -> Option<ReceiverEvent> {
        if self.voice_nac.is_some() {
            self.flywheel.expect_next_after(LDU_SYMBOLS);
        }
        if self.framing == Framing::Coasted {
            tracing::debug!(
                frequency = ?self.voice_frequency,
                "coasted data unit rejected: NID failed"
            );
            self.coasts_rejected += 1;
            self.framing = Framing::Idle;
            return None;
        }
        event
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::p25::consts::SYMBOL_RATE;
    use crate::p25::nid::NidWord;
    use crate::p25::types::Dibit;

    #[test]
    fn pipeline_constructs_c4fm() {
        let config = PipelineConfig {
            sample_rate: 2_400_000,
            modulation: Modulation::C4fm,
            nid_integrity: NidIntegrityPolicy::default(),
            sync_timeout_samples: None,
        };
        let pipeline = ChannelPipeline::new(config).expect("2.4M should be valid");
        assert_eq!(pipeline.sample_count(), 0);
        assert_eq!(pipeline.current_nac(), Nac::new(0));
    }

    #[test]
    fn pipeline_constructs_cqpsk() {
        let config = PipelineConfig {
            sample_rate: 2_400_000,
            modulation: Modulation::Cqpsk,
            nid_integrity: NidIntegrityPolicy::default(),
            sync_timeout_samples: None,
        };
        let pipeline = ChannelPipeline::new(config).expect("2.4M should be valid");
        assert_eq!(pipeline.sample_count(), 0);
    }

    #[test]
    fn pipeline_processes_silence_without_events() {
        let config = PipelineConfig {
            sample_rate: 2_400_000,
            modulation: Modulation::Cqpsk,
            nid_integrity: NidIntegrityPolicy::default(),
            sync_timeout_samples: None,
        };
        let mut pipeline = ChannelPipeline::new(config).expect("2.4M should be valid");

        let silence = Complex::new(0.0, 0.0);
        let mut event_count = 0;
        for _ in 0..10_000 {
            if pipeline.process_sample(silence).is_some() {
                event_count += 1;
            }
        }

        assert_eq!(event_count, 0, "silence should not produce events");
        assert_eq!(pipeline.sample_count(), 10_000);
    }

    #[test]
    fn pipeline_processes_noise_without_panic() {
        let config = PipelineConfig {
            sample_rate: 2_400_000,
            modulation: Modulation::C4fm,
            nid_integrity: NidIntegrityPolicy::default(),
            sync_timeout_samples: None,
        };
        let mut pipeline = ChannelPipeline::new(config).expect("2.4M should be valid");

        // Feed pseudo-random noise to exercise the full path.
        for i in 0..50_000u32 {
            let phase = i as f32 * 0.73;
            let sample = Complex::new(phase.cos() * 0.1, phase.sin() * 0.1);
            let _ = pipeline.process_sample(sample);
        }

        assert_eq!(pipeline.sample_count(), 50_000);
    }

    // -- Sync timeout --

    /// Input rate for sync-timeout tests: 2x decimation to the 24 kHz IF.
    const TEST_RATE: u32 = 48_000;
    /// Input samples per post-decimation sample at `TEST_RATE`.
    const TEST_DECIMATION: usize = 2;
    /// A short sync timeout, in post-decimation samples.
    const SHORT_TIMEOUT: u32 = 1_000;

    pub(crate) fn cqpsk_pipeline(sync_timeout_samples: Option<u32>) -> ChannelPipeline {
        ChannelPipeline::new(PipelineConfig {
            sample_rate: TEST_RATE,
            modulation: Modulation::Cqpsk,
            nid_integrity: NidIntegrityPolicy::default(),
            sync_timeout_samples,
        })
        .expect("48 kHz is a valid rate")
    }

    /// Feed `post_decimation_samples` worth of silence.
    fn feed_silence(pipeline: &mut ChannelPipeline, post_decimation_samples: u32) {
        for _ in 0..post_decimation_samples as usize * TEST_DECIMATION {
            assert!(pipeline.process_sample(Complex::new(0.0, 0.0)).is_none());
        }
    }

    #[test]
    fn sync_timeout_resets_after_exactly_timeout_unsynced_samples() {
        let mut pipeline = cqpsk_pipeline(Some(SHORT_TIMEOUT));
        feed_silence(&mut pipeline, SHORT_TIMEOUT - 1);
        assert_eq!(pipeline.sync_timeout_resets(), 0);
        feed_silence(&mut pipeline, 1);
        assert_eq!(pipeline.sync_timeout_resets(), 1);
        feed_silence(&mut pipeline, SHORT_TIMEOUT - 1);
        assert_eq!(pipeline.sync_timeout_resets(), 1, "count restarts at reset");
        feed_silence(&mut pipeline, 1);
        assert_eq!(pipeline.sync_timeout_resets(), 2);
    }

    #[test]
    fn disabled_sync_timeout_never_resets() {
        let mut pipeline = cqpsk_pipeline(None);
        feed_silence(&mut pipeline, 20 * SHORT_TIMEOUT);
        assert_eq!(pipeline.sync_timeout_resets(), 0);
    }

    #[test]
    fn voice_label_does_not_change_reset_behavior() {
        let mut pipeline = cqpsk_pipeline(Some(SHORT_TIMEOUT));
        pipeline.set_voice_frequency(Frequency::from_hz(851_062_500));
        feed_silence(&mut pipeline, SHORT_TIMEOUT);
        assert_eq!(pipeline.sync_timeout_resets(), 1);
    }

    /// Samples per symbol at `TEST_RATE` (4800 baud).
    const SAMPLES_PER_SYMBOL: usize = 10;
    /// Idle symbols before the first frame, for demodulator lock.
    const WARMUP_SYMBOLS: usize = 2000;
    /// Symbols per synthetic frame: sync, TDU NID, status, idle padding.
    const FRAME_SYMBOLS: usize = 180;
    /// Synthetic frames after the reset.
    const FRAMES: usize = 20;
    /// Every 36th symbol from the start of frame sync is a status symbol.
    const STATUS_PERIOD: usize = 36;
    /// Frame sync pattern (48 bits).
    const FRAME_SYNC: u64 = 0x5575_F5FF_77FF;
    /// DUID of a voice simple terminator (TDU).
    const TDU_DUID: u16 = 0x3;
    /// NAC of the synthetic frames.
    const TEST_NAC: u16 = 0x293;

    /// The low `count` dibits of `word`, most significant first.
    fn word_dibits(word: u64, count: usize) -> impl Iterator<Item = Dibit> {
        (0..count)
            .rev()
            .map(move |i| Dibit::new(((word >> (2 * i)) & 0x03) as u8))
    }

    /// Alternating outer constellation points used for idle symbols.
    fn idle(index: usize) -> Dibit {
        Dibit::new(if index.is_multiple_of(2) { 0b01 } else { 0b11 })
    }

    /// CQPSK baseband: warmup idle, then frames of sync plus a TDU NID.
    pub(crate) fn synthetic_frames() -> Vec<Complex<f32>> {
        synthetic_frames_after(WARMUP_SYMBOLS)
    }

    /// CQPSK baseband: `warmup_symbols` idle, then frames of sync plus a
    /// TDU NID.
    fn synthetic_frames_after(warmup_symbols: usize) -> Vec<Complex<f32>> {
        let dibits = synthetic_dibits(warmup_symbols);
        crate::dsp::cqpsk_mod::cqpsk_modulate(&dibits, SAMPLES_PER_SYMBOL, 0.2)
    }

    /// `warmup_symbols` idle dibits, then frames of sync plus a TDU NID.
    fn synthetic_dibits(warmup_symbols: usize) -> Vec<Dibit> {
        let nid = NidWord::encode(Nac::new(TEST_NAC), DataUnit::from_bits(TDU_DUID as u8)).value();
        let mut dibits: Vec<Dibit> = (0..warmup_symbols).map(idle).collect();
        for _ in 0..FRAMES {
            let mut data = word_dibits(FRAME_SYNC, 24).chain(word_dibits(nid, 32));
            dibits.extend((0..FRAME_SYMBOLS).map(|position| {
                if (position + 1).is_multiple_of(STATUS_PERIOD) {
                    Dibit::new(0b11)
                } else {
                    data.next().unwrap_or_else(|| idle(position))
                }
            }));
        }
        dibits
    }

    #[test]
    fn pipeline_acquires_after_sync_timeout_reset() {
        // Longer than the warmup, so only the silence triggers a reset.
        let timeout = 12_000;
        let mut pipeline = cqpsk_pipeline(Some(timeout));
        feed_silence(&mut pipeline, timeout);
        assert_eq!(pipeline.sync_timeout_resets(), 1);

        let nids = synthetic_frames()
            .into_iter()
            .filter_map(|sample| pipeline.process_sample(sample))
            .filter(|event| matches!(event, ReceiverEvent::Nid(nid) if nid.access_code == Nac::new(TEST_NAC)))
            .count();

        assert!(
            nids >= FRAMES - 2,
            "decoded {nids} of {FRAMES} NIDs after reset"
        );
        assert_eq!(
            pipeline.sync_timeout_resets(),
            1,
            "frame sync restarts the unsynced count"
        );
    }

    // -- Quality measurement (#135) --

    /// NIDs decoded with the test NAC from `signal`.
    fn count_nids(pipeline: &mut ChannelPipeline, signal: Vec<Complex<f32>>) -> usize {
        signal
            .into_iter()
            .filter_map(|sample| pipeline.process_sample(sample))
            .filter(|event| matches!(event, ReceiverEvent::Nid(nid) if nid.access_code == Nac::new(TEST_NAC)))
            .count()
    }

    #[test]
    fn symbols_are_measured_only_inside_data_units() {
        let mut pipeline = cqpsk_pipeline(None);
        feed_silence(&mut pipeline, 5_000);
        assert_eq!(pipeline.take_symbol_quality().symbols(), 0);

        let nids = count_nids(&mut pipeline, synthetic_frames());
        let quality = pipeline.take_symbol_quality();
        // Each TDU is 32 NID dibits plus one status symbol after its sync;
        // the warmup and the idle padding between frames are not counted.
        let symbols = quality.symbols() as usize;
        assert!(nids >= FRAMES - 2, "decoded {nids} NIDs");
        assert!(
            (32 * nids..=34 * nids).contains(&symbols),
            "{symbols} symbols measured for {nids} NIDs"
        );
        let metrics = quality.metrics(Modulation::Cqpsk);
        let phase_error = metrics.phase_error_rms_deg.unwrap();
        assert!(phase_error < 10.0, "clean signal phase error {phase_error}");
        assert_eq!(pipeline.take_symbol_quality().symbols(), 0, "taken");
    }

    /// `signal` scaled to a mean power of `dbfs` (`|x|²`, 0 dBFS = 1.0).
    fn scaled_to_dbfs(signal: Vec<Complex<f32>>, dbfs: f64) -> Vec<Complex<f32>> {
        let power =
            signal.iter().map(|s| f64::from(s.norm_sqr())).sum::<f64>() / signal.len() as f64;
        let scale = (10f64.powf(dbfs / 10.0) / power).sqrt() as f32;
        signal.into_iter().map(|sample| sample * scale).collect()
    }

    /// Mean power of `signal` over the symbols the pipeline measures in
    /// each frame (the NID and its status symbol, after the frame sync), in
    /// dBFS.
    fn nid_power_dbfs(signal: &[Complex<f32>], warmup_symbols: usize) -> f64 {
        const SYNC_SYMBOLS: usize = 24;
        const NID_SYMBOLS: usize = 33;
        let spans = (0..FRAMES).flat_map(|frame| {
            let start =
                (warmup_symbols + frame * FRAME_SYMBOLS + SYNC_SYMBOLS) * SAMPLES_PER_SYMBOL;
            start..start + NID_SYMBOLS * SAMPLES_PER_SYMBOL
        });
        let (sum, count) = spans.fold((0.0, 0), |(sum, count), n| {
            (sum + f64::from(signal[n].norm_sqr()), count + 1)
        });
        10.0 * (sum / f64::from(count)).log10()
    }

    #[test]
    fn cqpsk_power_is_unbiased_when_a_new_pipeline_syncs_early() {
        // A fresh voice pipeline whose first sync comes 12.5 ms (60
        // symbols) after it starts: the AGC has not settled by then.
        const LEVEL_DBFS: f64 = -40.0;
        const WARMUP: usize = 60;
        let signal = scaled_to_dbfs(synthetic_frames_after(WARMUP), LEVEL_DBFS);
        // The reference is the power of the measured symbols, not of the
        // whole signal: through the BAAA-B raised cosine the idle padding
        // (alternating outer points, energy at DC and 2400 Hz) is about
        // 2 dB weaker than data, so the NIDs sit about 1 dB above the
        // signal's mean (#155; with the old RRC test transmitter the two
        // were within 0.1 dB).
        let expected = nid_power_dbfs(&signal, WARMUP);
        assert!(
            (expected - LEVEL_DBFS).abs() < 2.0,
            "NIDs at {expected:.2} dBFS"
        );
        let mut pipeline = cqpsk_pipeline(None);

        let nids = count_nids(&mut pipeline, signal);

        assert!(nids >= FRAMES - 2, "decoded {nids} NIDs");
        let metrics = pipeline.take_symbol_quality().metrics(Modulation::Cqpsk);
        let power = metrics.power_dbfs.unwrap();
        assert!(
            (power - expected).abs() < 0.5,
            "NIDs at {expected:.2} dBFS measured at {power:.2} dBFS"
        );
    }

    #[test]
    fn idle_power_is_measured_from_100_ms_after_a_terminator() {
        let mut pipeline = cqpsk_pipeline(None);
        // DC at amplitude 0.01 passes the channel filter: -40 dBFS.
        let carrier = |seconds: f64| {
            let samples = (seconds * f64::from(TEST_RATE)) as usize;
            vec![Complex::new(0.01, 0.0); samples]
        };
        // Keep the carrier before the call short. On an unmodulated
        // carrier the differential products sit at 0°, midway between two
        // π/4-DQPSK points, and given 0.5 s the Costas loop drifts to its
        // limit, ±π/4 around its reference, and false-locks there (#108);
        // which way it drifts depends on rounding (the #165 filter tipped
        // it). Since the AGC has its gain from the first sample (#116),
        // 50 ms of carrier is already enough for the drift, so keep it to
        // 10 ms.
        for sample in carrier(0.01) {
            pipeline.process_sample(sample);
        }
        assert_eq!(pipeline.idle_power().samples(), 0, "no terminator yet");

        assert!(count_nids(&mut pipeline, synthetic_frames()) > 0);
        for sample in carrier(0.5) {
            pipeline.process_sample(sample);
        }
        let idle = pipeline.idle_power();
        // The window opens 100 ms after the last TDU's NID, which ends 57
        // symbols (sync, NID, one status symbol) into its frame; the frame's
        // padding and the 0.5 s of carrier follow. At the 24 kHz IF:
        let after_last_nid = (FRAME_SYMBOLS - 57) * 5 + 12_000;
        let expected_samples = (after_last_nid as u64).saturating_sub(IDLE_SETTLE_IF_SAMPLES);
        assert!(
            idle.samples().abs_diff(expected_samples) < 100,
            "{} idle samples",
            idle.samples()
        );
        let dbfs = idle.dbfs().unwrap();
        assert!((dbfs - (-40.0)).abs() < 0.5, "idle power {dbfs} dBFS");
    }

    fn c4fm_pipeline() -> ChannelPipeline {
        ChannelPipeline::new(PipelineConfig {
            sample_rate: TEST_RATE,
            modulation: Modulation::C4fm,
            nid_integrity: NidIntegrityPolicy::default(),
            sync_timeout_samples: None,
        })
        .expect("48 kHz is a valid rate")
    }

    /// A C4FM pipeline that takes the 24 kHz IF directly, with no
    /// decimation filter to distort the FM spectrum's outer sidebands.
    pub(crate) fn c4fm_if_pipeline() -> ChannelPipeline {
        c4fm_if_pipeline_with_timeout(None)
    }

    /// [`c4fm_if_pipeline`] with a sync timeout, in IF samples.
    fn c4fm_if_pipeline_with_timeout(sync_timeout_samples: Option<u32>) -> ChannelPipeline {
        ChannelPipeline::with_params_at_if(
            PipelineConfig {
                sample_rate: CHANNEL_RATE,
                modulation: Modulation::C4fm,
                nid_integrity: NidIntegrityPolicy::default(),
                sync_timeout_samples,
            },
            &ReceiverParams::production(),
        )
        .expect("the IF rate is the IF rate")
    }

    /// BAAA-B §8.4 C4FM of `dibits` at the 24 kHz IF, from a transmitter
    /// whose symbol clock is `clock_error_ppm` fast, received `offset_hz`
    /// off frequency. The symbol instants fall where a 5-sample
    /// integrate-and-dump reads them exactly, or (`half_sample`) halfway
    /// between two such samples.
    fn spec_c4fm_if(
        dibits: &[Dibit],
        clock_error_ppm: f64,
        offset_hz: f64,
        half_sample: bool,
    ) -> Vec<Complex<f32>> {
        let samples_per_symbol =
            f64::from(CHANNEL_RATE) / f64::from(SYMBOL_RATE) / (1.0 + clock_error_ppm * 1e-6);
        // 0.1 symbols is half a sample: the integrate-and-dump centres each
        // output half a sample back, so this puts its instants on samples.
        let first_sample_symbols = if half_sample { 0.0 } else { 0.1 };
        let rotation = std::f64::consts::TAU * offset_hz / f64::from(CHANNEL_RATE);
        crate::dsp::c4fm_mod::c4fm_modulate(dibits, samples_per_symbol, first_sample_symbols)
            .into_iter()
            .enumerate()
            .map(|(n, sample)| sample * Complex::from_polar(1.0, (rotation * n as f64) as f32))
            .collect()
    }

    /// Largest RMS deviation error on clean spec C4FM frames, in hertz.
    /// The integrate-and-dump leaves no inter-symbol interference at the
    /// symbol instants, and the timing interpolates to them wherever they
    /// fall between IF samples. What is left, a few hertz, is the
    /// modulator's numerical pulse. Before #158 the RRC receive filter
    /// left about 135 Hz on a signal shaped to suit it.
    const C4FM_CLEAN_MAX_DEVIATION_ERROR_HZ: f64 = 20.0;

    /// Largest RMS deviation error on clean spec C4FM frames from a
    /// transmitter whose symbol clock is 100 ppm off, in hertz: the timing
    /// loop lags the moving instants a little (about 65 Hz).
    const C4FM_CLOCK_ERROR_MAX_DEVIATION_ERROR_HZ: f64 = 80.0;

    /// The IF C4FM pipeline's NID count and RMS deviation error (Hz) on
    /// `signal` plus white Gaussian noise of RMS `noise_rms`.
    fn c4fm_decode(signal: Vec<Complex<f32>>, noise_rms: f32) -> (usize, f64) {
        use rand::SeedableRng;
        use rand::rngs::SmallRng;
        use rand_distr::{Distribution, Normal};
        let mut rng = SmallRng::seed_from_u64(135);
        let noise = Normal::new(0.0, noise_rms / std::f32::consts::SQRT_2).unwrap();
        let signal = signal
            .into_iter()
            .map(|sample| sample + Complex::new(noise.sample(&mut rng), noise.sample(&mut rng)))
            .collect();
        let mut pipeline = c4fm_if_pipeline();
        let nids = count_nids(&mut pipeline, signal);
        let metrics = pipeline.take_symbol_quality().metrics(Modulation::C4fm);
        (nids, metrics.deviation_error_rms_hz.unwrap_or(f64::NAN))
    }

    /// The synthetic frames as clean spec C4FM, symbol instants on IF
    /// samples or (`half_sample`) halfway between them.
    pub(crate) fn clean_c4fm_frames(half_sample: bool) -> Vec<Complex<f32>> {
        spec_c4fm_if(&synthetic_dibits(WARMUP_SYMBOLS), 0.0, 0.0, half_sample)
    }

    #[test]
    fn c4fm_deviation_error_is_small_when_clean_and_grows_with_noise() {
        let errors: Vec<f64> = [0.0, 0.1, 0.2]
            .into_iter()
            .map(|noise_rms| {
                let (nids, error) = c4fm_decode(clean_c4fm_frames(false), noise_rms);
                assert!(nids >= FRAMES - 1, "noise {noise_rms}: decoded {nids} NIDs");
                error
            })
            .collect();
        assert!(
            errors[0] < C4FM_CLEAN_MAX_DEVIATION_ERROR_HZ,
            "clean deviation error {:.1} Hz",
            errors[0]
        );
        assert!(
            errors[0] < errors[1] && errors[1] < errors[2],
            "deviation error must grow with noise: {errors:.1?} Hz"
        );
    }

    /// Where the capture starts does not matter (#158): every start over
    /// two symbols decodes the frames cleanly, both with the symbol
    /// instants on IF samples and halfway between them.
    #[test]
    fn c4fm_decodes_alike_from_any_start_sample() {
        for half_sample in [false, true] {
            let signal = clean_c4fm_frames(half_sample);
            for skip in 0..2 * crate::dsp::fm_demod::SAMPLES_PER_SYMBOL {
                let (nids, error) = c4fm_decode(signal[skip..].to_vec(), 0.0);
                assert!(nids >= FRAMES - 1, "start {skip}: decoded {nids} NIDs");
                assert!(
                    error < C4FM_CLEAN_MAX_DEVIATION_ERROR_HZ,
                    "start {skip}, half sample {half_sample}: deviation error {error:.1} Hz"
                );
            }
        }
    }

    /// A carrier offset moves every level alike; the slicer follows it
    /// before the first sync, and the outer symbols, pushed towards ±180°
    /// of phase change, are unwrapped around it.
    #[test]
    fn c4fm_decodes_carrier_offsets() {
        for offset_hz in [-700.0, -350.0, 350.0, 700.0] {
            let signal = spec_c4fm_if(&synthetic_dibits(WARMUP_SYMBOLS), 0.0, offset_hz, false);
            let (nids, error) = c4fm_decode(signal, 0.0);
            assert!(nids >= FRAMES - 1, "{offset_hz} Hz: decoded {nids} NIDs");
            assert!(
                error < C4FM_CLEAN_MAX_DEVIATION_ERROR_HZ,
                "{offset_hz} Hz: deviation error {error:.1} Hz"
            );
        }
    }

    /// The decision instant follows a transmitter clock that is off: at
    /// 100 ppm the symbol instants move by about 3 IF samples over the run.
    #[test]
    fn c4fm_follows_a_symbol_clock_error() {
        for clock_error_ppm in [-100.0, 100.0] {
            let signal = spec_c4fm_if(
                &synthetic_dibits(WARMUP_SYMBOLS),
                clock_error_ppm,
                0.0,
                false,
            );
            let (nids, error) = c4fm_decode(signal, 0.0);
            assert!(
                nids >= FRAMES - 1,
                "{clock_error_ppm} ppm: decoded {nids} NIDs"
            );
            assert!(
                error < C4FM_CLOCK_ERROR_MAX_DEVIATION_ERROR_HZ,
                "{clock_error_ppm} ppm: deviation error {error:.1} Hz"
            );
        }
    }

    /// The C4FM path's slicer thresholds, `(upper, mid, lower)`.
    fn c4fm_thresholds(pipeline: &ChannelPipeline) -> (f32, f32, f32) {
        match &pipeline.demod_path {
            DemodPath::C4fm { timing, .. } => timing.slicer_thresholds(),
            DemodPath::Cqpsk { .. } => panic!("not a C4FM pipeline"),
        }
    }

    /// A sync-timeout reset rebuilds the C4FM path as new (#171 item 5:
    /// it used to leave the slicer thresholds at 0), and the pipeline
    /// reacquires the frames that follow. The thresholds are what pin the
    /// fix: a zero-spread slicer reads every symbol as ±3, so it still
    /// finds the sync, whose symbols are all ±3.
    #[test]
    fn c4fm_pipeline_acquires_after_sync_timeout_reset() {
        // Longer than the warmup, so only the silence triggers a reset.
        let timeout = 12_000;
        let fresh = c4fm_thresholds(&c4fm_if_pipeline());
        let mut pipeline = c4fm_if_pipeline_with_timeout(Some(timeout));
        let nids = count_nids(&mut pipeline, clean_c4fm_frames(false));
        assert!(nids >= FRAMES - 1, "decoded {nids} NIDs before the reset");
        assert_ne!(c4fm_thresholds(&pipeline), fresh, "the syncs calibrated it");

        for _ in 0..timeout {
            assert!(pipeline.process_sample(Complex::new(0.0, 0.0)).is_none());
        }
        assert_eq!(pipeline.sync_timeout_resets(), 1);
        assert_eq!(c4fm_thresholds(&pipeline), fresh);

        let nids = count_nids(&mut pipeline, clean_c4fm_frames(false));
        assert!(nids >= FRAMES - 1, "decoded {nids} NIDs after the reset");
        assert_eq!(pipeline.sync_timeout_resets(), 1);
    }

    /// The receiver BAAA-B §8.6 describes takes either transmitter (§8.1):
    /// the C4FM path decodes CQPSK too.
    #[test]
    fn c4fm_decodes_cqpsk() {
        let mut pipeline = c4fm_pipeline();
        let nids = count_nids(&mut pipeline, synthetic_frames());
        assert!(nids >= FRAMES - 1, "decoded {nids} NIDs");
    }

    #[test]
    fn c4fm_pipeline_measures_no_symbols_on_silence() {
        let mut pipeline = c4fm_pipeline();
        feed_silence(&mut pipeline, 5_000);
        assert_eq!(pipeline.take_symbol_quality().symbols(), 0);
        assert_eq!(pipeline.idle_power().samples(), 0);
    }

    // -- Carrier offset: AFC, Costas safeguards (#162, #108) --

    /// Differential-symbol rotation, in radians per symbol, from a
    /// receiver LO error of about 760 Hz at 4800 baud. It is above
    /// pi/4, so without the AFC a cold loop at phase 0 lies in the basin
    /// of the wrong quadrant's stable point (1.0 - pi/2).
    const LO_ROTATION: f32 = 1.0;
    /// [`LO_ROTATION`] as a carrier offset, in hertz.
    const LO_OFFSET_HZ: f64 = LO_ROTATION as f64 * SYMBOL_RATE as f64 / std::f64::consts::TAU;
    /// Idle symbols before the first frame in the LO-offset tests.
    const SHORT_WARMUP_SYMBOLS: usize = 100;
    /// Latest symbol at which a seeded pipeline must decode its first
    /// NID: the end of the first synthetic frame.
    const MAX_SEEDED_NID_SYMBOL: usize = SHORT_WARMUP_SYMBOLS + FRAME_SYMBOLS;
    /// Latest symbol at which a cold pipeline must decode its first NID:
    /// 100 ms of coarse acquisition (480 symbols), then the next frame.
    const MAX_COLD_NID_SYMBOL: usize = 480 + 2 * FRAME_SYMBOLS;
    /// Peak amplitude of the pseudo-random noise, against a unit signal.
    const NOISE_AMPLITUDE: f32 = 0.2;
    /// Carrier offset a pipeline is seeded with in the reset tests, Hz.
    const SEED_OFFSET_HZ: f64 = 300.0;

    /// `signal` shifted by a carrier offset that rotates each symbol's
    /// differential phase by `rotation_per_symbol` radians.
    fn with_lo_offset(signal: Vec<Complex<f32>>, rotation_per_symbol: f32) -> Vec<Complex<f32>> {
        let step = rotation_per_symbol / SAMPLES_PER_SYMBOL as f32;
        signal
            .into_iter()
            .enumerate()
            .map(|(n, sample)| sample * Complex::from_polar(1.0, step * n as f32))
            .collect()
    }

    /// The test signal (a short warmup, then synthetic frames) on a
    /// carrier `offset_hz` off.
    fn frames_off_by(offset_hz: f64) -> Vec<Complex<f32>> {
        let rotation = std::f64::consts::TAU * offset_hz / SYMBOL_RATE as f64;
        with_lo_offset(
            synthetic_frames_after(SHORT_WARMUP_SYMBOLS),
            rotation as f32,
        )
    }

    /// The rotated test signal: a short warmup, then synthetic frames.
    fn rotated_frames() -> Vec<Complex<f32>> {
        with_lo_offset(synthetic_frames_after(SHORT_WARMUP_SYMBOLS), LO_ROTATION)
    }

    /// Deterministic uniform noise, `post_decimation_samples` long.
    fn noise(post_decimation_samples: u32) -> Vec<Complex<f32>> {
        let mut state: u32 = 0x1234_5678;
        let mut next = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((state >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * NOISE_AMPLITUDE
        };
        (0..post_decimation_samples as usize * TEST_DECIMATION)
            .map(|_| Complex::new(next(), next()))
            .collect()
    }

    /// Symbol index of the first NID decoded with the test NAC, if any.
    fn first_nid_symbol(pipeline: &mut ChannelPipeline, signal: &[Complex<f32>]) -> Option<usize> {
        signal
            .iter()
            .position(|&sample| {
                matches!(pipeline.process_sample(sample),
                    Some(ReceiverEvent::Nid(nid)) if nid.access_code == Nac::new(TEST_NAC))
            })
            .map(|index| index / SAMPLES_PER_SYMBOL)
    }

    /// AGC gain of a CQPSK pipeline.
    fn agc_gain(pipeline: &ChannelPipeline) -> f32 {
        match &pipeline.demod_path {
            DemodPath::Cqpsk { demod } => demod.diagnostics().agc_gain,
            DemodPath::C4fm { .. } => panic!("C4FM pipeline has no AGC"),
        }
    }

    #[test]
    fn seeded_pipeline_acquires_lo_rotated_signal() {
        let mut pipeline = cqpsk_pipeline(None);
        pipeline.seed_carrier_offset(LO_OFFSET_HZ);
        let first = first_nid_symbol(&mut pipeline, &rotated_frames());
        assert!(
            first.is_some_and(|symbol| symbol <= MAX_SEEDED_NID_SYMBOL),
            "first NID at symbol {first:?}, want <= {MAX_SEEDED_NID_SYMBOL}"
        );
    }

    /// Without the AFC (#162) a cold pipeline locked a quadrant off at
    /// these offsets and never matched a sync. The first sync can come
    /// after a single coarse block (the timing loop acquires within the
    /// preamble, #163), so the carrier estimate is checked at the end of
    /// the signal, once the Costas loop and the AFC have tracked out the
    /// rest.
    #[test]
    fn cold_pipeline_acquires_beyond_the_costas_quadrant() {
        for offset_hz in [-1_150.0, -LO_OFFSET_HZ, LO_OFFSET_HZ, 1_150.0] {
            let mut pipeline = cqpsk_pipeline(None);
            let signal = frames_off_by(offset_hz);
            let mut samples = signal.iter();
            let first = samples
                .position(|&sample| {
                    matches!(pipeline.process_sample(sample),
                        Some(ReceiverEvent::Nid(nid)) if nid.access_code == Nac::new(TEST_NAC))
                })
                .map(|index| index / SAMPLES_PER_SYMBOL);
            assert!(
                first.is_some_and(|symbol| symbol <= MAX_COLD_NID_SYMBOL),
                "{offset_hz:.0} Hz: first NID at symbol {first:?}, want <= {MAX_COLD_NID_SYMBOL}"
            );
            for &sample in samples {
                pipeline.process_sample(sample);
            }
            let estimate = carrier_estimate_hz(&pipeline);
            assert!(
                (estimate - offset_hz).abs() < 20.0,
                "{offset_hz:.0} Hz estimated as {estimate:.1} Hz"
            );
        }
    }

    /// A cold pipeline 2.6 kHz off, beyond what the Costas loop and the
    /// rotated syncs reach, whose start sees the carrier: the first
    /// lag-one window moves the rotator to 4.8 kHz (#162), the Costas loop
    /// and the rotated syncs find the rest, and the frames decode with no
    /// sync timeout. Before, it found no sync until the timeout.
    #[test]
    fn cold_pipeline_far_off_acquires_in_its_first_window() {
        const OFFSET_HZ: f64 = 2_600.0;
        const TIMEOUT_SAMPLES: u32 = 12_000;
        let warmup_symbols = TIMEOUT_SAMPLES as usize / 10;
        let signal = with_lo_offset(
            synthetic_frames_after(warmup_symbols),
            (std::f64::consts::TAU * OFFSET_HZ / SYMBOL_RATE as f64) as f32,
        );
        let mut pipeline = cqpsk_pipeline(Some(TIMEOUT_SAMPLES));
        let mut samples = signal.iter();
        let first = first_nid_from(&mut pipeline, &mut samples);
        let latest = warmup_symbols + FRAME_SYMBOLS;
        assert!(
            first.is_some_and(|symbol| symbol <= latest),
            "first NID at symbol {first:?}, want by {latest}"
        );
        for &sample in samples {
            pipeline.process_sample(sample);
        }
        assert_eq!(pipeline.sync_timeout_resets(), 0);
        let estimate = carrier_estimate_hz(&pipeline);
        assert!(
            (estimate - OFFSET_HZ).abs() < 20.0,
            "estimated as {estimate:.1} Hz"
        );
    }

    /// A cold pipeline 4.5 kHz off whose first lag-one window saw only
    /// noise, so its rotator stays at 0: with the signal 4.5 kHz off the
    /// receive filter it syncs on the alias (-300 Hz), and the lag-one
    /// estimate at that sync must still bring it to the carrier (#162);
    /// the frames after that decode.
    #[test]
    fn cold_pipeline_far_off_after_noise_still_finds_the_carrier() {
        const OFFSET_HZ: f64 = 4_500.0;
        const TIMEOUT_SAMPLES: u32 = 12_000;
        let timeout_symbols = TIMEOUT_SAMPLES as usize / 5;
        let mut signal = noise(TIMEOUT_SAMPLES / 4);
        signal.extend(with_lo_offset(
            synthetic_frames_after(timeout_symbols / 4),
            (std::f64::consts::TAU * OFFSET_HZ / SYMBOL_RATE as f64) as f32,
        ));
        let mut pipeline = cqpsk_pipeline(Some(TIMEOUT_SAMPLES));
        let mut samples = signal.iter();
        let first = first_nid_from(&mut pipeline, &mut samples);
        let decoded = count_nids(&mut pipeline, samples.copied().collect());
        assert!(
            first.is_some() && decoded > 0,
            "first NID {first:?}, {decoded} more"
        );
        let estimate = carrier_estimate_hz(&pipeline);
        assert!(
            (estimate - OFFSET_HZ).abs() < 20.0,
            "estimated as {estimate:.1} Hz"
        );
    }

    /// Symbol index (counted from where `samples` started) of the first
    /// NID with the test NAC that `pipeline` decodes from `samples`.
    fn first_nid_from<'a>(
        pipeline: &mut ChannelPipeline,
        samples: &mut impl Iterator<Item = &'a Complex<f32>>,
    ) -> Option<usize> {
        samples
            .position(|&sample| {
                matches!(pipeline.process_sample(sample),
                    Some(ReceiverEvent::Nid(nid)) if nid.access_code == Nac::new(TEST_NAC))
            })
            .map(|index| index / SAMPLES_PER_SYMBOL)
    }

    /// A cold pipeline whose carrier lies beyond ±2.4 kHz, where the
    /// symbol-rate detector (differential products, Costas loop, rotated
    /// syncs) aliases by 4800 Hz, with no sync timeout to rescue it: the
    /// lag-one estimate must pick the right branch, at the first window or
    /// at the sync, and the pipeline must go on decoding (#162). Before
    /// that, 2.6 kHz synced on the alias (estimate -2.6 kHz, 7 of 20 NIDs)
    /// and the others, 3 to 4 kHz off the receive filter, never synced.
    #[test]
    fn cold_pipeline_resolves_the_symbol_rate_alias() {
        for offset_hz in [2_600.0, 3_000.0, 4_000.0, -3_000.0] {
            let mut pipeline = cqpsk_pipeline(None);
            let decoded = count_nids(&mut pipeline, frames_off_by(offset_hz));
            let estimate = carrier_estimate_hz(&pipeline);
            assert!(
                (estimate - offset_hz).abs() < 20.0,
                "{offset_hz:.0} Hz estimated as {estimate:.1} Hz"
            );
            assert!(decoded >= FRAMES - 2, "{offset_hz:.0} Hz: {decoded} NIDs");
        }
    }

    /// `signal` (at the 48 kHz test rate) through the channelizer, at the
    /// 24 kHz IF, as production feeds a pipeline since #145.
    fn channelized(signal: &[Complex<f32>]) -> Vec<Complex<f32>> {
        let params = ReceiverParams::production().decimation;
        let mut channel =
            crate::dsp::channelizer::SingleChannel::new(TEST_RATE, 0.0, &params).unwrap();
        signal
            .iter()
            .flat_map(|&sample| channel.push(sample).to_vec())
            .collect()
    }

    /// A CQPSK pipeline at the IF, as the channelizer feeds it.
    fn cqpsk_pipeline_at_if(sync_timeout_samples: Option<u32>) -> ChannelPipeline {
        let config = PipelineConfig {
            sample_rate: TEST_RATE,
            modulation: Modulation::Cqpsk,
            nid_integrity: NidIntegrityPolicy::default(),
            sync_timeout_samples,
        };
        ChannelPipeline::for_channelizer(config).unwrap()
    }

    /// The carrier acquisition tests above, behind the channelizer (#145):
    /// within the Costas loop's reach, beyond a quadrant, and across the
    /// 4800 Hz symbol-rate alias, a cold pipeline finds the carrier and
    /// decodes the frames.
    #[test]
    fn behind_the_channelizer_a_cold_pipeline_acquires_across_the_alias_range() {
        for offset_hz in [-1_150.0, LO_OFFSET_HZ, 2_600.0, 3_000.0, 4_000.0, -3_000.0] {
            let mut pipeline = cqpsk_pipeline_at_if(None);
            let decoded = count_nids(&mut pipeline, channelized(&frames_off_by(offset_hz)));
            let estimate = carrier_estimate_hz(&pipeline);
            assert!(
                (estimate - offset_hz).abs() < 20.0,
                "{offset_hz:.0} Hz estimated as {estimate:.1} Hz"
            );
            assert!(decoded >= FRAMES - 2, "{offset_hz:.0} Hz: {decoded} NIDs");
        }
    }

    /// [`cold_pipeline_far_off_acquires_in_its_first_window`] behind the
    /// channelizer: the first lag-one window still moves the rotator, so
    /// the frames decode with no sync timeout.
    #[test]
    fn behind_the_channelizer_a_far_off_pipeline_acquires_in_its_first_window() {
        const OFFSET_HZ: f64 = 2_600.0;
        const TIMEOUT_SAMPLES: u32 = 12_000;
        let warmup_symbols = TIMEOUT_SAMPLES as usize / 10;
        let signal = channelized(&with_lo_offset(
            synthetic_frames_after(warmup_symbols),
            (std::f64::consts::TAU * OFFSET_HZ / SYMBOL_RATE as f64) as f32,
        ));
        let mut pipeline = cqpsk_pipeline_at_if(Some(TIMEOUT_SAMPLES));
        let decoded = count_nids(&mut pipeline, signal);
        assert_eq!(pipeline.sync_timeout_resets(), 0);
        assert!(decoded >= FRAMES - 2, "{decoded} NIDs");
        let estimate = carrier_estimate_hz(&pipeline);
        assert!(
            (estimate - OFFSET_HZ).abs() < 20.0,
            "estimated as {estimate:.1} Hz"
        );
    }

    /// The whole carrier estimate of a CQPSK pipeline, in hertz.
    fn carrier_estimate_hz(pipeline: &ChannelPipeline) -> f64 {
        match &pipeline.demod_path {
            DemodPath::Cqpsk { demod } => demod.carrier_estimate_hz(),
            DemodPath::C4fm { .. } => panic!("C4FM pipeline has no carrier estimate"),
        }
    }

    #[test]
    fn carrier_offset_is_unknown_until_settled_or_seeded() {
        let mut pipeline = cqpsk_pipeline(None);
        assert_eq!(pipeline.carrier_offset_hz(), None);
        assert!(first_nid_symbol(&mut pipeline, &rotated_frames()).is_some());
        assert_eq!(
            pipeline.carrier_offset_hz(),
            None,
            "synced, not yet settled"
        );
        let mut pipeline = cqpsk_pipeline(None);
        pipeline.seed_carrier_offset(-12.5);
        assert_eq!(pipeline.carrier_offset_hz(), Some(-12.5));
        assert_eq!(c4fm_pipeline().carrier_offset_hz(), None);
    }

    /// A rotated frame sync among a pipeline's first symbols, while its
    /// receive filter and timing loop still settle, is not acted on: on
    /// RUSH such a match 27 symbols after a seeded voice pipeline spawned
    /// stepped its Costas loop by π, and the clean call's TDULCs, HDU and
    /// first LDU were lost.
    #[test]
    fn a_rotated_sync_as_a_pipeline_starts_does_not_step_the_carrier_loop() {
        use crate::dsp::sync::{QuadrantRotation, rotated_frame_sync};
        let mut dibits: Vec<Dibit> =
            word_dibits(rotated_frame_sync(QuadrantRotation::Half), 24).collect();
        dibits.extend(synthetic_dibits(SHORT_WARMUP_SYMBOLS));
        let signal = with_lo_offset(
            crate::dsp::cqpsk_mod::cqpsk_modulate(&dibits, SAMPLES_PER_SYMBOL, 0.2),
            LO_ROTATION,
        );
        let mut pipeline = cqpsk_pipeline(None);
        pipeline.seed_carrier_offset(LO_OFFSET_HZ);
        let first = first_nid_symbol(&mut pipeline, &signal);
        let latest = 24 + MAX_SEEDED_NID_SYMBOL;
        assert!(
            first.is_some_and(|symbol| symbol <= latest),
            "first NID at symbol {first:?}, want <= {latest}"
        );
    }

    /// A seed a quadrant off (1200 Hz, π/2 per symbol) is undone by the
    /// first frame sync, which arrives rotated by 90° (#108).
    #[test]
    fn rotated_sync_steps_the_carrier_loop_into_the_right_quadrant() {
        let quadrant_hz = SYMBOL_RATE as f64 / 4.0;
        let mut pipeline = cqpsk_pipeline(None);
        pipeline.seed_carrier_offset(LO_OFFSET_HZ - quadrant_hz);
        let signal = rotated_frames();
        let first = first_nid_symbol(&mut pipeline, &signal);
        assert!(
            first.is_some_and(|symbol| symbol <= MAX_SEEDED_NID_SYMBOL),
            "first NID at symbol {first:?}, want <= {MAX_SEEDED_NID_SYMBOL}"
        );
        let decoded = count_nids(
            &mut pipeline,
            signal[(first.unwrap() + 1) * SAMPLES_PER_SYMBOL..].to_vec(),
        );
        assert!(decoded >= FRAMES - 2, "{decoded} more NIDs");
    }

    #[test]
    fn seeded_reset_keeps_the_carrier_offset_and_agc() {
        let mut pipeline = cqpsk_pipeline(Some(SHORT_TIMEOUT));
        pipeline.seed_carrier_offset(SEED_OFFSET_HZ);
        for sample in noise(SHORT_TIMEOUT - 1) {
            assert!(pipeline.process_sample(sample).is_none());
        }
        let gain = agc_gain(&pipeline);
        assert!(gain > 2.0, "AGC has tracked the weak noise: {gain}");

        pipeline.reset_tracking();

        assert_eq!(pipeline.costas_state(), Some((0.0, 0.0)));
        assert_eq!(pipeline.carrier_offset_hz(), Some(SEED_OFFSET_HZ));
        assert_eq!(agc_gain(&pipeline), gain);
    }

    #[test]
    fn unseeded_reset_restarts_cold() {
        let mut pipeline = cqpsk_pipeline(Some(SHORT_TIMEOUT));
        for sample in noise(SHORT_TIMEOUT - 1) {
            assert!(pipeline.process_sample(sample).is_none());
        }

        pipeline.reset_tracking();

        assert_eq!(pipeline.costas_state(), Some((0.0, 0.0)));
        assert_eq!(pipeline.carrier_offset_hz(), None);
        assert!((agc_gain(&pipeline) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn seeded_pipeline_acquires_after_sync_timeout_on_noise() {
        // The channel is spawned before its carrier: noise until the
        // sync timeout fires, then the LO-rotated signal.
        let timeout = 12_000;
        let mut pipeline = cqpsk_pipeline(Some(timeout));
        pipeline.seed_carrier_offset(LO_OFFSET_HZ);
        for sample in noise(timeout) {
            assert!(pipeline.process_sample(sample).is_none());
        }
        assert_eq!(pipeline.sync_timeout_resets(), 1);

        let first = first_nid_symbol(&mut pipeline, &rotated_frames());
        assert!(
            first.is_some_and(|symbol| symbol <= MAX_SEEDED_NID_SYMBOL),
            "first NID at symbol {first:?}, want <= {MAX_SEEDED_NID_SYMBOL}"
        );
    }

    // -- Acquisition of a keyed-up channel (#116, #163) --

    /// RMS amplitude of a real SRRCS voice channel at the IF: -44 dBFS.
    const CHANNEL_AMPLITUDE: f32 = 0.0063;
    /// Noise below the channel: the +30 dB of a keyup.
    const KEYUP_STEP_DB: f32 = 30.0;

    /// A transmission at -44 dBFS sent with the measured SRRCS pulse:
    /// `lead_symbols` idle symbols, then the synthetic frames.
    fn burst(lead_symbols: usize) -> Vec<Complex<f32>> {
        use crate::dsp::cqpsk_mod::{TransmitPulse, cqpsk_modulate_with};
        let signal = cqpsk_modulate_with(
            &synthetic_dibits(lead_symbols),
            SAMPLES_PER_SYMBOL,
            TransmitPulse::MeasuredSrrcs,
        );
        let rms = (signal.iter().map(|s| s.norm_sqr()).sum::<f32>() / signal.len() as f32).sqrt();
        signal
            .into_iter()
            .map(|s| s * (CHANNEL_AMPLITUDE / rms))
            .collect()
    }

    /// `signal` plus white Gaussian noise `KEYUP_STEP_DB` below the
    /// channel, preceded by `noise_seconds` of the noise alone.
    fn after_noise(signal: Vec<Complex<f32>>, noise_seconds: f64) -> Vec<Complex<f32>> {
        use rand::SeedableRng;
        use rand::rngs::SmallRng;
        use rand_distr::{Distribution, Normal};
        let mut rng = SmallRng::seed_from_u64(116);
        let noise_rms = CHANNEL_AMPLITUDE * 10f32.powf(-KEYUP_STEP_DB / 20.0);
        let normal = Normal::new(0.0, noise_rms / 2f32.sqrt()).unwrap();
        let lead = (noise_seconds * f64::from(TEST_RATE)) as usize;
        std::iter::repeat_n(Complex::new(0.0, 0.0), lead)
            .chain(signal)
            .map(|s| s + Complex::new(normal.sample(&mut rng), normal.sample(&mut rng)))
            .collect()
    }

    /// Symbol, counted from the start of the burst, of the first NID a
    /// pipeline with the voice sync timeout decodes from a burst that
    /// starts `delay` input samples late, after `noise_seconds` of noise.
    fn first_burst_nid(delay: usize, noise_seconds: f64) -> Option<usize> {
        let mut pipeline = cqpsk_pipeline(Some(12_000));
        let mut late = vec![Complex::new(0.0, 0.0); delay];
        late.extend(burst(0));
        let signal = after_noise(late, noise_seconds);
        let noise_symbols = (noise_seconds * f64::from(TEST_RATE)) as usize / SAMPLES_PER_SYMBOL;
        first_nid_symbol(&mut pipeline, &signal).map(|symbol| symbol - noise_symbols)
    }

    /// Whether the first NID of a burst is decoded inside its first
    /// frame at every timing phase: delays of 0 to 9 input samples (half
    /// an IF sample apart, 0 to 4.5 IF samples), so the timing loop starts
    /// anywhere from on time to nearly a symbol off. Before #163 the
    /// phase half a symbol off missed the first frame (and the next).
    fn first_nid_in_first_frame_at_every_phase(noise_seconds: f64) {
        for delay in 0..SAMPLES_PER_SYMBOL {
            let first = first_burst_nid(delay, noise_seconds);
            assert!(
                first.is_some_and(|symbol| symbol <= FRAME_SYMBOLS),
                "delay {delay}: first NID at symbol {first:?}, want <= {FRAME_SYMBOLS}"
            );
        }
    }

    #[test]
    fn a_weak_burst_decodes_its_first_nid_cold() {
        // The AGC takes its gain from the first samples; the timing loop
        // acquires within the frame sync.
        first_nid_in_first_frame_at_every_phase(0.0);
    }

    #[test]
    fn a_weak_burst_decodes_its_first_nid_after_noise() {
        // 0.1 s of noise (12 times the AGC's running-mean window) then a
        // keyup 30 dB above it. Longer noise lets the cold Costas loop
        // drift to its phase clamp (#108), which this does not test.
        first_nid_in_first_frame_at_every_phase(0.1);
    }

    /// On noise between transmissions the Costas loop of a confirmed
    /// pipeline is held, so it keeps the state the last sync left (#108).
    #[test]
    fn idle_noise_does_not_move_a_held_carrier_loop() {
        let mut pipeline = cqpsk_pipeline(None);
        pipeline.seed_carrier_offset(LO_OFFSET_HZ);
        assert!(first_nid_symbol(&mut pipeline, &rotated_frames()).is_some());
        // 400 symbols of noise: past the hold threshold (360).
        for sample in noise(2_000) {
            pipeline.process_sample(sample);
        }
        let held = (pipeline.costas_state(), pipeline.carrier_offset_hz());
        for sample in noise(24_000) {
            pipeline.process_sample(sample);
        }
        assert_eq!(
            (pipeline.costas_state(), pipeline.carrier_offset_hz()),
            held
        );
    }

    // -- Frame sync flywheel (#156) --

    /// DUIDs of the synthetic data units.
    const HDU_DUID: u16 = 0x0;
    const LDU1_DUID: u16 = 0x5;
    const LDU2_DUID: u16 = 0xA;
    const TSDU_DUID: u16 = 0x7;
    /// A NAC other than the test NAC.
    const OTHER_NAC: u16 = 0x5FC;
    /// Symbols per synthetic TSDU (a control channel's spacing).
    const TSDU_SYMBOLS: usize = 360;

    /// One synthetic data unit as sent on air.
    struct UnitSpec {
        duid: u16,
        nac: u16,
        symbols: usize,
        /// Send the frame sync with every bit inverted (24 bit errors).
        sync_lost: bool,
        /// Send the NID with 12 bit errors (beyond BCH correction).
        nid_lost: bool,
    }

    impl UnitSpec {
        fn ldu(index: usize) -> Self {
            let duid = if index.is_multiple_of(2) {
                LDU1_DUID
            } else {
                LDU2_DUID
            };
            Self {
                duid,
                nac: TEST_NAC,
                symbols: LDU_SYMBOLS as usize,
                sync_lost: false,
                nid_lost: false,
            }
        }

        fn tsdu() -> Self {
            Self {
                duid: TSDU_DUID,
                symbols: TSDU_SYMBOLS,
                ..Self::ldu(0)
            }
        }

        fn hdu() -> Self {
            Self {
                duid: HDU_DUID,
                symbols: HDU_SYMBOLS as usize,
                ..Self::ldu(0)
            }
        }

        /// Sync, NID and seeded random payload, with a status symbol
        /// every 36th symbol.
        fn dibits(&self, seed: u64) -> Vec<Dibit> {
            use rand::rngs::SmallRng;
            use rand::{Rng, SeedableRng};
            let mut rng = SmallRng::seed_from_u64(seed);
            let sync_mask = if self.sync_lost { 0xFFFF_FFFF_FFFF } else { 0 };
            let mut nid =
                NidWord::encode(Nac::new(self.nac), DataUnit::from_bits(self.duid as u8)).value();
            if self.nid_lost {
                // Both bits of dibits 12-23, in the parity part of the
                // code: 24 errors, beyond both BCH (11) and the voice
                // channel's NID candidates (16).
                nid ^= 0xFF_FFFF << 16;
            }
            let mut data = word_dibits(FRAME_SYNC ^ sync_mask, 24).chain(word_dibits(nid, 32));
            (0..self.symbols)
                .map(|position| {
                    if (position + 1).is_multiple_of(STATUS_PERIOD) {
                        Dibit::new(0b11)
                    } else {
                        data.next()
                            .unwrap_or_else(|| Dibit::new(rng.random_range(0..4)))
                    }
                })
                .collect()
        }
    }

    /// The dibits sent for `units`, after 100 idle symbols.
    fn units_dibits(units: &[UnitSpec]) -> Vec<Dibit> {
        (0..100)
            .map(idle)
            .chain(
                units
                    .iter()
                    .enumerate()
                    .flat_map(|(i, unit)| unit.dibits(i as u64)),
            )
            .collect()
    }

    /// Frame and decode `dibits` as a demodulator with a CQPSK sync
    /// detector would hand them over. Returns the events and the number
    /// of frame syncs the detector found.
    fn frame_dibits(dibits: &[Dibit]) -> (Vec<ReceiverEvent>, usize) {
        use crate::dsp::sync::{CQPSK_MAX_SYNC_BIT_ERRORS, SyncDetector};
        let mut pipeline = cqpsk_pipeline(None);
        let mut detector = SyncDetector::new(CQPSK_MAX_SYNC_BIT_ERRORS);
        let mut syncs = 0;
        let events = dibits
            .iter()
            .filter_map(|&dibit| {
                let symbol = SoftDibit::hard(dibit);
                let event = if detector.feed(dibit) {
                    syncs += 1;
                    SymbolEvent::SyncDetected(symbol)
                } else {
                    SymbolEvent::Symbol(symbol)
                };
                pipeline.handle_symbol_event(event, &mut NoProbe)
            })
            .collect();
        (events, syncs)
    }

    /// Frame and decode `units`; return the events.
    fn frame_units(units: &[UnitSpec]) -> Vec<ReceiverEvent> {
        frame_dibits(&units_dibits(units)).0
    }

    /// The (NAC, DUID) of every NID event.
    fn nids(events: &[ReceiverEvent]) -> Vec<(u16, u8)> {
        events
            .iter()
            .filter_map(|event| match event {
                ReceiverEvent::Nid(nid) => Some((nid.access_code.value(), nid.data_unit.to_bits())),
                _ => None,
            })
            .collect()
    }

    /// Number of voice frame events.
    fn voice_frames(events: &[ReceiverEvent]) -> usize {
        events
            .iter()
            .filter(|event| matches!(event, ReceiverEvent::VoiceFrame(_)))
            .count()
    }

    /// The (NAC, DUID) of the NIDs of `units` that should be decoded.
    fn expected_nids(units: &[UnitSpec]) -> Vec<(u16, u8)> {
        units.iter().map(|u| (u.nac, u.duid as u8)).collect()
    }

    fn voice_transmission(count: usize) -> Vec<UnitSpec> {
        (0..count).map(UnitSpec::ldu).collect()
    }

    #[test]
    fn every_ldu_of_a_clean_transmission_is_decoded() {
        let units = voice_transmission(6);
        let events = frame_units(&units);
        assert_eq!(nids(&events), expected_nids(&units));
    }

    #[test]
    fn ldu_after_a_missed_sync_is_coasted_and_decoded() {
        let mut units = voice_transmission(6);
        units[3].sync_lost = true;
        let events = frame_units(&units);
        assert_eq!(nids(&events), expected_nids(&units));
        assert_eq!(voice_frames(&events), 6 * 9, "every LDU's nine frames");
    }

    #[test]
    fn ldu1_after_a_header_and_a_missed_sync_is_coasted_and_decoded() {
        // The LDU1's sync is due one HDU (not one LDU) after the HDU's.
        let units = [
            UnitSpec::hdu(),
            UnitSpec {
                sync_lost: true,
                ..UnitSpec::ldu(0)
            },
            UnitSpec::ldu(1),
        ];
        let events = frame_units(&units);
        assert_eq!(nids(&events), expected_nids(&units));
        assert_eq!(voice_frames(&events), 2 * 9, "both LDUs' nine frames");
    }

    #[test]
    fn terminator_after_a_header_and_a_missed_sync_is_kept() {
        let units = [
            UnitSpec::hdu(),
            UnitSpec {
                duid: TDU_DUID,
                sync_lost: true,
                ..UnitSpec::ldu(0)
            },
        ];
        let events = frame_units(&units);
        assert_eq!(nids(&events), expected_nids(&units));
    }

    #[test]
    fn coasted_unit_with_another_nac_is_dropped() {
        let mut units = voice_transmission(6);
        units[3].sync_lost = true;
        units[3].nac = OTHER_NAC;
        let events = frame_units(&units);
        let mut expected = expected_nids(&units);
        expected.remove(3);
        assert_eq!(nids(&events), expected);
    }

    #[test]
    fn coasted_unit_that_is_not_voice_is_dropped() {
        let mut units = voice_transmission(6);
        units[3].sync_lost = true;
        units[3].duid = TSDU_DUID;
        let events = frame_units(&units);
        let mut expected = expected_nids(&units);
        expected.remove(3);
        assert_eq!(nids(&events), expected);
    }

    #[test]
    fn coasted_unit_with_a_failed_nid_is_dropped_without_an_error() {
        let corrupted = UnitSpec {
            nid_lost: true,
            ..UnitSpec::ldu(0)
        };
        let nid_dibits = &corrupted.dibits(0)[24..57];
        let nid_dibits: Vec<Dibit> = nid_dibits
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 11) // The status symbol after the sync.
            .map(|(_, &d)| d)
            .collect();
        let decoded = crate::p25::nid::decode_nid(&nid_dibits).unwrap();
        assert!(!decoded.integrity_ok, "the corrupted NID must fail BCH");

        let mut units = voice_transmission(6);
        units[3].sync_lost = true;
        units[3].nid_lost = true;
        let events = frame_units(&units);
        let mut expected = expected_nids(&units);
        expected.remove(3);
        assert_eq!(nids(&events), expected);
        let nid_errors = events
            .iter()
            .filter(|event| matches!(event, ReceiverEvent::Error(P25Error::NidRejected { .. })))
            .count();
        assert_eq!(nid_errors, 0, "a coasted NID failure is not reported");
    }

    #[test]
    fn coasting_stops_after_two_missed_syncs() {
        let mut units = voice_transmission(8);
        for unit in &mut units[2..5] {
            unit.sync_lost = true;
        }
        let events = frame_units(&units);
        let mut expected = expected_nids(&units);
        expected.remove(4);
        assert_eq!(nids(&events), expected);
    }

    #[test]
    fn coasting_continues_after_a_failed_nid() {
        // Unit 3's NID fails at its detected sync: it is presumably an
        // LDU, so unit 4's missed sync is still coasted.
        let mut units = voice_transmission(6);
        units[3].nid_lost = true;
        units[4].sync_lost = true;
        let events = frame_units(&units);
        let mut expected = expected_nids(&units);
        expected.remove(3);
        assert_eq!(nids(&events), expected);
    }

    #[test]
    fn no_coasting_after_a_terminator() {
        let mut units = voice_transmission(4);
        units.push(UnitSpec {
            duid: TDU_DUID,
            symbols: LDU_SYMBOLS as usize,
            ..UnitSpec::ldu(0)
        });
        units.push(UnitSpec {
            sync_lost: true,
            ..UnitSpec::ldu(0)
        });
        let events = frame_units(&units);
        let mut expected = expected_nids(&units);
        expected.pop();
        assert_eq!(nids(&events), expected);
    }

    #[test]
    fn control_channel_never_coasts() {
        let mut units: Vec<UnitSpec> = (0..8).map(|_| UnitSpec::tsdu()).collect();
        units[3].sync_lost = true;
        let events = frame_units(&units);
        let mut expected = expected_nids(&units);
        expected.remove(3);
        assert_eq!(nids(&events), expected);
    }

    #[test]
    fn sync_pattern_inside_an_open_data_unit_is_data() {
        // A frame sync in the payload of LDU 2 (after its NID) neither
        // ends the LDU nor starts a data unit.
        let units = voice_transmission(4);
        let mut dibits = units_dibits(&units);
        let ldu2_start = 100 + 2 * LDU_SYMBOLS as usize;
        let inner = ldu2_start + 100..ldu2_start + 124;
        dibits[inner].copy_from_slice(&crate::dsp::sync::sync_pattern_to_dibits());

        let (events, syncs) = frame_dibits(&dibits);

        assert_eq!(syncs, 5, "the detector sees the inner sync");
        assert_eq!(nids(&events), expected_nids(&units));
        assert_eq!(voice_frames(&events), 4 * 9, "LDU 2 is decoded whole");
    }

    #[test]
    fn frame_sync_before_the_nid_restarts_the_data_unit() {
        // LDU 1 is sent twice over: its sync, then its whole self. The
        // second sync arrives before the first one's NID is complete.
        let units = voice_transmission(3);
        let mut dibits = units_dibits(&units);
        let ldu1_start = 100 + LDU_SYMBOLS as usize;
        let repeat: Vec<Dibit> = dibits[ldu1_start..ldu1_start + 24].to_vec();
        dibits.splice(ldu1_start..ldu1_start, repeat);

        let (events, syncs) = frame_dibits(&dibits);

        assert_eq!(syncs, 4);
        assert_eq!(nids(&events), expected_nids(&units));
    }

    #[test]
    fn decimation_config_2400k_regression() {
        let config = DecimationConfig::compute(2_400_000).expect("2.4M should be valid");
        assert_eq!(config.stages.len(), 2);
        assert_eq!(config.total_decimation(), 100);
        assert_eq!(config.stages[0].decimation_factor, 10);
        assert_eq!(config.stages[1].decimation_factor, 10);
        assert_eq!(config.stages[0].num_taps, 201);
        assert_eq!(config.stages[1].num_taps, 51);
        assert!((config.stages[0].cutoff_hz - 6_250.0).abs() < 0.01);
        assert!((config.stages[1].cutoff_hz - 6_250.0).abs() < 0.01);
        assert!((config.stages[0].input_rate - 2_400_000.0).abs() < 1.0);
        assert!((config.stages[1].input_rate - 240_000.0).abs() < 1.0);
    }

    #[test]
    fn decimation_config_rejects_invalid_rate() {
        assert!(DecimationConfig::compute(2_000_000).is_err());
        assert!(DecimationConfig::compute(0).is_err());
    }

    #[test]
    fn decimation_config_single_stage() {
        // 48000 / 24000 = 2, single stage.
        let config = DecimationConfig::compute(48_000).expect("48k should be valid");
        assert_eq!(config.stages.len(), 1);
        assert_eq!(config.total_decimation(), 2);
    }

    // -- compute_to tests --

    #[test]
    fn compute_to_2400k_to_48k() {
        let config =
            DecimationConfig::compute_to(2_400_000, 48_000).expect("2.4M->48k should be valid");
        assert_eq!(config.total_decimation(), 50);
    }

    #[test]
    fn compute_to_matches_compute_for_24k_target() {
        let via_compute = DecimationConfig::compute(2_400_000).unwrap();
        let via_compute_to = DecimationConfig::compute_to(2_400_000, 24_000).unwrap();

        assert_eq!(via_compute.stages.len(), via_compute_to.stages.len());
        assert_eq!(
            via_compute.total_decimation(),
            via_compute_to.total_decimation()
        );
        for (a, b) in via_compute.stages.iter().zip(via_compute_to.stages.iter()) {
            assert_eq!(a.decimation_factor, b.decimation_factor);
            assert_eq!(a.num_taps, b.num_taps);
            assert!((a.cutoff_hz - b.cutoff_hz).abs() < 0.01);
            assert!((a.input_rate - b.input_rate).abs() < 1.0);
        }
    }

    #[test]
    fn compute_to_rejects_indivisible_target() {
        let result = DecimationConfig::compute_to(2_400_000, 44_100);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("not a multiple of 44100"),
            "error should mention target rate, got: {err_msg}"
        );
    }

    #[test]
    fn compute_to_identity_applies_lpf() {
        // When sample_rate == target_rate, we still get a filter stage
        // (factor 1) so the channel LPF is applied. This is essential
        // for CQPSK demod which requires band-limited input.
        let config = DecimationConfig::compute_to(24_000, 24_000).expect("identity should work");
        assert_eq!(config.stages.len(), 1);
        assert_eq!(config.total_decimation(), 1);
        assert_eq!(config.stages[0].decimation_factor, 1);
        assert!((config.stages[0].cutoff_hz - CHANNEL_CUTOFF_HZ).abs() < 0.01);
    }

    #[test]
    fn decimation_config_6000k_three_stages() {
        // 6 MSPS = 250x total: 10x -> 5x -> 5x.
        // Largest factor first minimizes computation at the highest rate.
        let config = DecimationConfig::compute(6_000_000).expect("6M should be valid");
        assert_eq!(config.stages.len(), 3);
        assert_eq!(config.total_decimation(), 250);
        assert_eq!(config.stages[0].decimation_factor, 10);
        assert_eq!(config.stages[1].decimation_factor, 5);
        assert_eq!(config.stages[2].decimation_factor, 5);
        // All stages use the same channel cutoff.
        for stage in &config.stages {
            assert!((stage.cutoff_hz - CHANNEL_CUTOFF_HZ).abs() < 0.01);
        }
        assert!((config.stages[0].input_rate - 6_000_000.0).abs() < 1.0);
        assert!((config.stages[1].input_rate - 600_000.0).abs() < 1.0);
        assert!((config.stages[2].input_rate - 120_000.0).abs() < 1.0);
    }

    #[test]
    fn decimation_config_3000k_three_stages() {
        // 3 MSPS = 125x total: 5x -> 5x -> 5x.
        let config = DecimationConfig::compute(3_000_000).expect("3M should be valid");
        assert_eq!(config.stages.len(), 3);
        assert_eq!(config.total_decimation(), 125);
        assert_eq!(config.stages[0].decimation_factor, 5);
        assert_eq!(config.stages[1].decimation_factor, 5);
        assert_eq!(config.stages[2].decimation_factor, 5);
    }

    #[test]
    fn decimation_config_9000k_four_stages() {
        // 9 MSPS = 375x total: 5x -> 5x -> 5x -> 3x.
        let config = DecimationConfig::compute(9_000_000).expect("9M should be valid");
        assert_eq!(config.stages.len(), 4);
        assert_eq!(config.total_decimation(), 375);
        assert_eq!(config.stages[0].decimation_factor, 5);
        assert_eq!(config.stages[1].decimation_factor, 5);
        assert_eq!(config.stages[2].decimation_factor, 5);
        assert_eq!(config.stages[3].decimation_factor, 3);
    }

    #[test]
    fn decimation_config_3600k_largest_factor_first() {
        // 3.6 MSPS = 150x total: 10x -> 5x -> 3x.
        // Putting 10x first at 3.6 MS/s gives 303 taps / 10 = 30 MACs/sample.
        // The old order [3, 5, 10] gave 303 taps / 3 = 101 MACs/sample (3.3x worse).
        let config = DecimationConfig::compute(3_600_000).expect("3.6M should be valid");
        assert_eq!(config.stages.len(), 3);
        assert_eq!(config.total_decimation(), 150);
        assert_eq!(config.stages[0].decimation_factor, 10);
        assert_eq!(config.stages[1].decimation_factor, 5);
        assert_eq!(config.stages[2].decimation_factor, 3);
    }

    #[test]
    fn factor_into_stages_no_factor_exceeds_10() {
        // Verify all standard P25-compatible sample rates factor cleanly.
        let rates = [
            48_000, 240_000, 480_000, 1_200_000, 2_400_000, 3_000_000, 6_000_000, 9_000_000,
        ];
        for rate in rates {
            let total = (rate / CHANNEL_RATE) as usize;
            let factors = factor_into_stages(total, MAX_STAGE_FACTOR).unwrap_or_else(|e| {
                panic!("rate {rate} (total {total}) should factor: {e}");
            });
            for &f in &factors {
                assert!(f <= 10, "rate {rate}: factor {f} exceeds 10");
            }
            let product: usize = factors.iter().product();
            assert_eq!(product, total, "rate {rate}: product mismatch");
        }
    }

    fn config(sample_rate: u32) -> PipelineConfig {
        PipelineConfig {
            sample_rate,
            modulation: Modulation::Cqpsk,
            nid_integrity: NidIntegrityPolicy::default(),
            sync_timeout_samples: None,
        }
    }

    #[test]
    fn a_pipeline_at_the_if_has_no_decimator() {
        let params = ReceiverParams::default();
        let pipeline = ChannelPipeline::with_params_at_if(config(CHANNEL_RATE), &params).unwrap();
        assert_eq!(pipeline.total_decimation(), 1);
        let production = ChannelPipeline::for_channelizer(config(2_400_000)).unwrap();
        assert_eq!(production.total_decimation(), 1);
        let error = ChannelPipeline::with_params_at_if(config(48_000), &params).err();
        assert!(
            matches!(
                error,
                Some(DecimationError::NotIfRate {
                    sample_rate: 48_000
                })
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_stage_limit_that_cannot_factor_the_rate_is_an_error() {
        let mut params = ReceiverParams::default();
        params.decimation.max_stage_factor = 4;
        // 2.4 MS/s is 100x: 5 is a factor, and no stage may exceed 4.
        let error = ChannelPipeline::with_params(config(2_400_000), &params).err();
        assert!(
            matches!(
                error,
                Some(DecimationError::NoValidFactoring {
                    total: 100,
                    max_stage: 4
                })
            ),
            "{error:?}"
        );
        let message = error.map(|e| e.to_string()).unwrap_or_default();
        assert!(
            message.contains("100") && message.contains('4'),
            "{message}"
        );
    }

    #[test]
    fn default_params_build_the_production_decimator() {
        let defaults =
            ChannelPipeline::with_params(config(2_400_000), &ReceiverParams::default()).unwrap();
        let production = ChannelPipeline::new(config(2_400_000)).unwrap();
        assert_eq!(defaults.total_decimation(), production.total_decimation());
        assert_eq!(defaults.filters.len(), production.filters.len());
    }
}
