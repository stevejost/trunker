//! The shadow receiver (shadow receiver design §2): a reference twin and
//! a shadow, run inline beside the inspected channel's live receiver.
//!
//! Both chains start on the same sample with the same seed and get the
//! very samples the live receiver just ran; the twin has the live
//! profile's parameters, the shadow those with the session's knobs. They
//! only count: every event is dropped after it, so nothing they decode
//! (no link control, no audio) leaves them, and nothing of theirs reaches
//! the live receiver. Started with the live receiver (lockstep), the twin
//! is the same computation as the live receiver.

use std::sync::Arc;

use num_complex::Complex;
use trunker_wire::{CompareSide, FrameCounts, LoopProfile, ShadowCompare, SyncReadout};

use crate::decode::quality::{CallQuality, VoiceQualityTap};
use crate::dsp::afc::LoError;
use crate::p25::error::P25Error;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::Frequency;
use crate::params::ReceiverParams;
use crate::params::registry::ParamError;
use crate::pipeline::{CHANNEL_RATE, ChannelPipeline, DecimationError, Modulation, PipelineConfig};
use crate::signal::control::ShadowSpec;
use crate::signal::history::MIN_MER_SYMBOLS;
use crate::signal::knobs;
use crate::signal::probe::{ScopeData, SignalProbe, round};

/// Why a shadow pair could not be built. The tunes were checked when
/// accepted, so neither happens unless the registry changes under them.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ShadowError {
    /// An override did not apply.
    #[error("shadow override: {0}")]
    Param(#[from] ParamError),
    /// A pipeline could not be built.
    #[error("shadow pipeline: {0}")]
    Pipeline(#[from] DecimationError),
}

/// The live receiver a pair shadows, read only to build and seed it.
pub(crate) struct LiveReceiver<'a> {
    /// Its pipeline.
    pub pipeline: &'a ChannelPipeline,
    /// The configuration it was built with, at the wideband rate (the
    /// pipelines run at the IF whatever it says).
    pub config: PipelineConfig,
    /// Its loops.
    pub profile: LoopProfile,
    /// Its channel.
    pub frequency: Frequency,
    /// The LO error it was seeded with, if any.
    pub lo_seed: Option<LoError>,
    /// Hertz its tap adds to the nominal offset (the LO correction it
    /// started with).
    pub lo_correction_hz: f64,
}

impl LiveReceiver<'_> {
    /// The parameters of its profile.
    fn params(&self) -> ReceiverParams {
        match self.profile {
            LoopProfile::Voice => ReceiverParams::production_voice(),
            _ => ReceiverParams::production(),
        }
    }

    /// A pipeline with `params` seeded as a chain started now must be:
    /// with the live receiver's own seed if it has run nothing yet
    /// (lockstep), else with its carrier where the live AFC has it,
    /// once settled, keeping the clock seed the LO error implies.
    fn pipeline(&self, params: &ReceiverParams) -> Result<ChannelPipeline, DecimationError> {
        let config = PipelineConfig {
            sample_rate: CHANNEL_RATE,
            ..self.config
        };
        let mut pipeline = ChannelPipeline::with_params_at_if(config, params)?;
        if self.profile == LoopProfile::Voice {
            pipeline.set_voice_frequency(self.frequency);
        }
        let carrier = self.pipeline.carrier_offset_hz();
        match carrier.filter(|_| self.pipeline.sample_count() > 0) {
            Some(afc) => {
                let offset = self.lo_correction_hz + afc;
                if let Some(lo_error) = LoError::from_offset(offset, self.frequency) {
                    pipeline.seed_lo_error(lo_error);
                }
                pipeline.seed_carrier_offset(afc);
            }
            None => {
                if let Some(lo_error) = self.lo_seed {
                    pipeline.seed_lo_error(lo_error);
                }
            }
        }
        Ok(pipeline)
    }
}

/// One chain's totals since the epoch.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ChainTotals {
    /// Wideband sample of its first NID accepted.
    pub acquired_sample: Option<u64>,
    /// Voice frame classes, sync losses and symbols.
    pub quality: CallQuality,
    /// TSBKs decoded (CRC good).
    pub tsbks: u64,
    /// TSBK CRC failures.
    pub crc_failures: u64,
}

impl ChainTotals {
    /// The wire side of a `profile` chain of a `modulation` receiver
    /// whose epoch was wideband sample `epoch`, at `samples_per_ms`;
    /// without its MER if `no_mer`.
    fn side(
        &self,
        modulation: Modulation,
        profile: LoopProfile,
        epoch: u64,
        samples_per_ms: f64,
        no_mer: bool,
    ) -> CompareSide {
        let symbols = &self.quality.symbols;
        let metrics = (symbols.symbols() >= MIN_MER_SYMBOLS).then(|| symbols.metrics(modulation));
        let mer_db = metrics.and_then(|metrics| match modulation {
            Modulation::Cqpsk => metrics.snr_est_db,
            Modulation::C4fm => metrics.evm_db.map(|db| -db),
        });
        let voice = profile == LoopProfile::Voice;
        CompareSide {
            acquired_ms: self
                .acquired_sample
                .map(|sample| (sample.saturating_sub(epoch) as f64 / samples_per_ms) as u64),
            symbols: symbols.symbols(),
            mer_db: round(mer_db.filter(|_| !no_mer), 10.0),
            phase_error_deg: round(metrics.and_then(|m| m.phase_error_rms_deg), 10.0),
            frames: voice.then(|| frame_counts(&self.quality)),
            sync_losses: self.quality.sync_losses,
            tsbks: (!voice).then_some(self.tsbks),
            crc_failures: (!voice).then_some(self.crc_failures),
        }
    }
}

/// The frame counts of `quality`.
pub(crate) fn frame_counts(quality: &CallQuality) -> FrameCounts {
    FrameCounts {
        clean: quality.clean,
        corrected: quality.corrected,
        repeated: quality.repeated,
        muted: quality.muted,
        silence: quality.silence,
        fill: quality.fill,
        source_erasure: quality.source_erasure,
        lost: quality.lost,
        encrypted: quality.encrypted_frames,
    }
}

/// One receive chain of a pair.
struct Chain {
    pipeline: ChannelPipeline,
    probe: SignalProbe,
    /// The voice quality tap, on a voice channel.
    tap: Option<VoiceQualityTap>,
    totals: ChainTotals,
}

impl Chain {
    /// Run `samples`, the first at wideband sample `first`, `stride`
    /// apart; count what they decode and drop it.
    fn run(&mut self, samples: &[Complex<f32>], first: u64, stride: u64) {
        for (offset, &sample) in samples.iter().enumerate() {
            if let Some(event) = self.pipeline.process_sample_probed(sample, &mut self.probe) {
                self.count(&event, first + offset as u64 * stride);
            }
        }
        if self.tap.is_none() {
            // A control channel: symbols as they come, losses from the
            // lock detector (design §6).
            let symbols = self.pipeline.take_symbol_quality();
            self.totals.quality.symbols.merge(&symbols);
            self.totals.quality.sync_losses = self.probe.lock_state().losses;
        }
    }

    /// Count `event`, completed at wideband sample `sample`. A voice
    /// chain takes its symbols at its quality events, as the live voice
    /// thread does.
    fn count(&mut self, event: &ReceiverEvent, sample: u64) {
        let totals = &mut self.totals;
        match event {
            ReceiverEvent::Nid(nid) if nid.integrity_ok => {
                totals.acquired_sample.get_or_insert(sample);
            }
            ReceiverEvent::Tsbk(_) => totals.tsbks += 1,
            ReceiverEvent::Error(P25Error::CrcMismatch { .. }) => totals.crc_failures += 1,
            _ => {}
        }
        let Some(tap) = self.tap.as_mut() else {
            return;
        };
        if let Some(mut quality) = tap.observe(event, sample) {
            quality.symbols = self.pipeline.take_symbol_quality();
            totals.quality.add(&quality);
        }
    }
}

/// What a pair gathered: the shadow's probe data since the last report,
/// both chains' totals now.
#[derive(Debug, Clone)]
pub(crate) struct ShadowReport {
    /// The session generation the pair was built for.
    pub generation: u64,
    /// The pair's loops.
    pub profile: LoopProfile,
    /// Wideband sample the pair started at.
    pub epoch_sample: u64,
    /// Wideband sample just after the last it ran.
    pub through_sample: u64,
    /// The shadow's probe data.
    pub data: ScopeData,
    /// The shadow's lock detector.
    pub sync: SyncReadout,
    /// The twin's totals.
    pub reference: ChainTotals,
    /// The shadow's totals.
    pub shadow: ChainTotals,
    /// Whether the shadow's receive filter is not the live one's.
    pub filter_override: bool,
}

impl ShadowReport {
    /// Whether `newer` is a later report of the same pair.
    pub(crate) fn is_same_run(&self, newer: &Self) -> bool {
        self.generation == newer.generation && self.epoch_sample == newer.epoch_sample
    }

    /// Take `newer`'s totals, and add its probe data to what is held.
    pub(crate) fn update(&mut self, mut newer: Self) {
        let mut data = std::mem::take(&mut self.data);
        data.append(&mut newer.data);
        *self = Self { data, ..newer };
    }

    /// A copy with the probe data, which is taken from `self`.
    pub(crate) fn take(&mut self) -> Self {
        Self {
            data: std::mem::take(&mut self.data),
            ..self.clone()
        }
    }

    /// The comparison of the twin and the shadow, for a `modulation`
    /// decode at `samples_per_ms`.
    pub(crate) fn compare(&self, modulation: Modulation, samples_per_ms: f64) -> ShadowCompare {
        let side = |totals: &ChainTotals, no_mer| {
            totals.side(
                modulation,
                self.profile,
                self.epoch_sample,
                samples_per_ms,
                no_mer,
            )
        };
        let span = self.through_sample.saturating_sub(self.epoch_sample) as f64;
        ShadowCompare {
            span_s: round(Some(span / samples_per_ms / 1_000.0), 100.0).unwrap_or_default(),
            reference: side(&self.reference, false),
            shadow: side(
                &self.shadow,
                self.filter_override && modulation == Modulation::Cqpsk,
            ),
        }
    }
}

/// A reference twin and a shadow of one live receiver.
pub(crate) struct ShadowPair {
    generation: u64,
    profile: LoopProfile,
    epoch_sample: u64,
    through_sample: u64,
    reference: Chain,
    shadow: Chain,
    filter_override: bool,
}

impl ShadowPair {
    /// The pair of `spec` beside `live`, starting at wideband sample
    /// `epoch_sample`.
    pub(crate) fn new(
        spec: &ShadowSpec,
        live: &LiveReceiver<'_>,
        epoch_sample: u64,
    ) -> Result<Self, ShadowError> {
        let params = live.params();
        let shadow_params = knobs::apply(params, &spec.overrides)?;
        let voice = live.profile == LoopProfile::Voice;
        let chain = |params: &ReceiverParams| -> Result<Chain, ShadowError> {
            Ok(Chain {
                pipeline: live.pipeline(params)?,
                probe: SignalProbe::new(live.config.modulation),
                tap: voice.then(|| VoiceQualityTap::new(live.config.sample_rate)),
                totals: ChainTotals::default(),
            })
        };
        Ok(Self {
            generation: spec.generation,
            profile: live.profile,
            epoch_sample,
            through_sample: epoch_sample,
            reference: chain(&params)?,
            shadow: chain(&shadow_params)?,
            filter_override: knobs::touches_filter(&spec.overrides),
        })
    }

    /// `existing` if it was built for `spec`, else a new pair of `spec`
    /// beside `live` starting at `epoch_sample`; `None` without a session
    /// on `live`'s channel, or if the pair cannot be built (logged).
    pub(crate) fn keep_or_build(
        existing: Option<Self>,
        spec: Option<&Arc<ShadowSpec>>,
        live: &LiveReceiver<'_>,
        epoch_sample: u64,
    ) -> Option<Self> {
        let spec = spec.filter(|spec| spec.frequency == live.frequency)?;
        if let Some(pair) = existing.filter(|pair| pair.generation == spec.generation) {
            return Some(pair);
        }
        Self::new(spec, live, epoch_sample)
            .inspect_err(|error| {
                tracing::warn!(target: "trunker::signal", frequency = %live.frequency,
                    %error, "shadow receiver not started");
            })
            .ok()
    }

    /// Run both chains over `samples`, the first at wideband sample
    /// `first`, `stride` apart: the samples the live receiver just ran.
    pub(crate) fn run(&mut self, samples: &[Complex<f32>], first: u64, stride: u64) {
        self.reference.run(samples, first, stride);
        self.shadow.run(samples, first, stride);
        // The twin's points and traces are never shown.
        self.reference.probe.take();
        self.through_sample = first + samples.len() as u64 * stride;
    }

    /// What the pair gathered since the last report.
    pub(crate) fn report(&mut self) -> ShadowReport {
        ShadowReport {
            generation: self.generation,
            profile: self.profile,
            epoch_sample: self.epoch_sample,
            through_sample: self.through_sample,
            data: self.shadow.probe.take(),
            sync: SyncReadout {
                losses: self.shadow.totals.quality.sync_losses,
                ..self.shadow.probe.lock_state()
            },
            reference: self.reference.totals.clone(),
            shadow: self.shadow.totals.clone(),
            filter_override: self.filter_override,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::nid::NidIntegrityPolicy;
    use crate::pipeline::tests::{clean_c4fm_frames, synthetic_frames};
    use crate::signal::knobs::{Override, tune};

    fn config(modulation: Modulation) -> PipelineConfig {
        PipelineConfig {
            sample_rate: crate::pipeline::CHANNEL_RATE,
            modulation,
            nid_integrity: NidIntegrityPolicy::default(),
            sync_timeout_samples: None,
        }
    }

    fn spec(overrides: Vec<Override>) -> ShadowSpec {
        ShadowSpec {
            generation: 1,
            frequency: Frequency::from_hz(851_012_500),
            overrides,
        }
    }

    /// A pair beside a fresh live pipeline of `profile`, and the samples
    /// it runs: CQPSK frames at 24 kHz, or C4FM ones.
    fn pair(modulation: Modulation, profile: LoopProfile, overrides: Vec<Override>) -> ShadowPair {
        let live_pipeline =
            ChannelPipeline::with_params_at_if(config(modulation), &ReceiverParams::production())
                .unwrap();
        let live = LiveReceiver {
            pipeline: &live_pipeline,
            config: config(modulation),
            profile,
            frequency: Frequency::from_hz(851_012_500),
            lo_seed: None,
            lo_correction_hz: 0.0,
        };
        ShadowPair::new(&spec(overrides), &live, 0).unwrap()
    }

    /// Frames at the 24 kHz IF, as the channelizer would give them.
    fn samples(modulation: Modulation) -> Vec<Complex<f32>> {
        match modulation {
            // synthetic_frames are at 48 kHz: every other sample is the IF.
            Modulation::Cqpsk => synthetic_frames().into_iter().step_by(2).collect(),
            Modulation::C4fm => clean_c4fm_frames(false),
        }
    }

    /// With no knob changed, the shadow is the twin, total for total.
    #[test]
    fn without_a_change_the_shadow_is_the_twin() {
        let same = tune(Modulation::Cqpsk, &[], "costas.alpha", 0.008).unwrap();
        let mut pair = pair(Modulation::Cqpsk, LoopProfile::Control, same);
        pair.run(&samples(Modulation::Cqpsk), 0, 1);
        let report = pair.report();
        assert_eq!(report.reference, report.shadow);
        assert!(report.reference.quality.symbols.symbols() > 0);
        let compare = report.compare(Modulation::Cqpsk, 24.0);
        assert_eq!(compare.reference, compare.shadow);
        assert!(compare.reference.frames.is_none());
        assert_eq!(compare.reference.tsbks, Some(report.reference.tsbks));
    }

    /// A knob moves the shadow and leaves the twin; a filter knob drops
    /// the shadow's MER.
    #[test]
    fn a_knob_changes_only_the_shadow() {
        let taps = tune(Modulation::Cqpsk, &[], "rx_filter.taps", 21.0).unwrap();
        let mut pair = pair(Modulation::Cqpsk, LoopProfile::Control, taps);
        let mut plain = super::tests::pair(Modulation::Cqpsk, LoopProfile::Control, Vec::new());
        let samples = samples(Modulation::Cqpsk);
        for _ in 0..3 {
            pair.run(&samples, 0, 1);
            plain.run(&samples, 0, 1);
        }
        let report = pair.report();
        assert!(report.shadow.quality.symbols.symbols() >= MIN_MER_SYMBOLS);
        assert_eq!(report.reference, plain.report().reference);
        assert_ne!(
            report.reference.quality.symbols,
            report.shadow.quality.symbols
        );
        let compare = report.compare(Modulation::Cqpsk, 24.0);
        assert_eq!(
            compare.shadow.mer_db, None,
            "calibrated for the live filter"
        );
        assert!(compare.shadow.phase_error_deg.is_some());
    }

    /// The chains run inline on a live receiver's thread, so no knob at
    /// either end of its range may panic: every knob alone at its
    /// minimum and maximum builds and runs a voice and a control pair.
    #[test]
    fn every_knob_runs_at_both_ends_of_its_range() {
        for modulation in [Modulation::Cqpsk, Modulation::C4fm] {
            let set = knobs::knob_set(modulation);
            let samples = samples(modulation);
            for (knobs, profile) in [
                (set.control, LoopProfile::Control),
                (set.voice, LoopProfile::Voice),
            ] {
                for knob in knobs {
                    for value in [knob.min, knob.max] {
                        let overrides =
                            tune(modulation, &[], &knob.param, value).unwrap_or_else(|refusal| {
                                panic!("{} = {value}: {refusal:?}", knob.param)
                            });
                        let mut pair = pair(modulation, profile, overrides);
                        pair.run(&samples, 0, 1);
                        let report = pair.report();
                        assert!(
                            report.reference.quality.symbols.symbols() > 0,
                            "{} = {value}",
                            knob.param
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_report_takes_the_probe_data_and_keeps_the_totals() {
        let mut pair = pair(Modulation::Cqpsk, LoopProfile::Voice, Vec::new());
        let samples = samples(Modulation::Cqpsk);
        pair.run(&samples, 0, 1);
        let mut first = pair.report();
        assert!(!first.data.points.is_empty());
        assert_eq!(first.through_sample, samples.len() as u64);
        let mut later = pair.report();
        assert!(later.data.points.is_empty(), "taken");
        assert_eq!(later.shadow, first.shadow);
        assert!(first.is_same_run(&later));
        let points = first.data.points.len();
        later.data.points.push_back([1, 2]);
        first.update(later);
        assert_eq!(first.data.points.len(), points + 1);
        let taken = first.take();
        assert_eq!(taken.data.points.len(), points + 1);
        assert!(first.data.points.is_empty());
        let compare = taken.compare(Modulation::Cqpsk, 24.0);
        assert!(compare.shadow.frames.is_some());
        assert_eq!(compare.shadow.tsbks, None);
    }
}
