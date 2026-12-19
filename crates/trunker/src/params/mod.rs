//! Receiver parameters: every tunable of the receive chain, per stage (#172).
//!
//! [`ReceiverParams::default`] is built from the stages' own constants, so a
//! pipeline built from it decodes exactly as before. Production
//! ([`ChannelPipeline::for_channelizer`](crate::pipeline::ChannelPipeline::for_channelizer),
//! with [`ReceiverParams::production`]) always uses the defaults, except
//! that voice channels track with slower loops
//! ([`ReceiverParams::production_voice`], #201); only the developer bench
//! (`p25 debug probe`, see docs/TUNING.md) builds pipelines from changed
//! parameters. There are no user RF knobs: a sweep that finds a better
//! value changes the constant.
//!
//! [`registry`] names every field with a dotted key (`agc.alpha`) for
//! `--set key=value` and JSON parameter files.

pub mod registry;

use crate::dsp::cqpsk_rx_filter::{self, CqpskRxFilter};
use crate::dsp::{afc, agc, costas, cqpsk_demod, gardner, sync};
use crate::p25::consts;
use crate::p25::voice::frame::VoiceDecoding;
use crate::pipeline;

/// Every tunable of the receive chain, one struct per stage.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ReceiverParams {
    /// Channel decimation from the input rate to the 24 kHz IF.
    pub decimation: DecimationParams,
    /// CQPSK automatic gain control.
    pub agc: AgcParams,
    /// CQPSK receive filter.
    pub rx_filter: RxFilterParams,
    /// CQPSK Gardner symbol timing recovery.
    pub gardner: GardnerParams,
    /// CQPSK Costas carrier loop.
    pub costas: CostasParams,
    /// CQPSK automatic frequency control (#162).
    pub afc: AfcParams,
    /// Frame sync detection and slicer calibration.
    pub sync: SyncParams,
    /// Framing of data units after frame sync.
    pub framing: FramingParams,
    /// C4FM demodulation.
    pub c4fm: C4fmParams,
    /// Voice frame FEC decoding.
    pub voice: VoiceParams,
}

impl ReceiverParams {
    /// The parameters production pipelines use: the defaults, with the
    /// process-wide CQPSK receive filter (the hidden `--cqpsk-rx-filter`
    /// A/B switch, see [`cqpsk_rx_filter::process_rx_filter`]).
    pub fn production() -> Self {
        let mut params = Self::default();
        params.rx_filter.kind = cqpsk_rx_filter::process_rx_filter();
        params
    }

    /// The parameters production voice channel pipelines use:
    /// [`production`](Self::production) [`for_voice`](Self::for_voice).
    pub fn production_voice() -> Self {
        Self::production().for_voice()
    }

    /// `self` with a voice channel's tracking loops (#201): the CQPSK AGC
    /// at [`agc::VOICE_ALPHA`] and the Gardner tracking gain at
    /// [`gardner::VOICE_GAIN_MU`], slow enough to hold through simulcast
    /// fades. The control channel keeps the defaults: on it the slow loops
    /// cost TSBKs live.
    pub fn for_voice(mut self) -> Self {
        self.agc.alpha = agc::VOICE_ALPHA;
        self.gardner.gain_mu = gardner::VOICE_GAIN_MU;
        self
    }
}

/// Decimation from the input rate to the 24 kHz IF: a cascade of
/// Blackman-windowed sinc low-pass stages.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecimationParams {
    /// Cutoff (-6 dB point) of every stage, in hertz.
    pub cutoff_hz: f32,
    /// Largest decimation factor of one stage.
    pub max_stage_factor: usize,
    /// Taps of the first and final stages at a 2.4 MS/s input; other
    /// input rates scale it in proportion.
    pub primary_ref_taps: f32,
    /// Taps of intermediate stages at a 240 kS/s input; other input
    /// rates scale it in proportion.
    pub intermediate_ref_taps: f32,
    /// Fewest taps of any stage.
    pub min_taps: usize,
}

impl Default for DecimationParams {
    fn default() -> Self {
        Self {
            cutoff_hz: pipeline::CHANNEL_CUTOFF_HZ,
            max_stage_factor: pipeline::MAX_STAGE_FACTOR,
            primary_ref_taps: pipeline::PRIMARY_REF_TAPS,
            intermediate_ref_taps: pipeline::INTERMEDIATE_REF_TAPS,
            min_taps: pipeline::MIN_STAGE_TAPS,
        }
    }
}

/// CQPSK automatic gain control, at the 24 kHz IF before the receive
/// filter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgcParams {
    /// Smoothing factor of the power estimate, per IF sample.
    pub alpha: f32,
    /// Target RMS amplitude of the output (full scale 1.0).
    pub reference: f32,
}

impl Default for AgcParams {
    fn default() -> Self {
        Self {
            alpha: agc::DEFAULT_ALPHA,
            reference: agc::DEFAULT_REFERENCE,
        }
    }
}

/// CQPSK receive filter at the 24 kHz IF.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RxFilterParams {
    /// The filter design: the #155 spec filter or the old RRC.
    pub kind: CqpskRxFilter,
    /// Spec filter: upper edge of the flat passband, in hertz.
    pub passband_edge_hz: f32,
    /// Spec filter: frequency where the cosine taper reaches zero, in
    /// hertz.
    pub stopband_edge_hz: f32,
    /// Taps of either filter at the 24 kHz IF.
    pub taps: usize,
}

impl Default for RxFilterParams {
    fn default() -> Self {
        Self {
            kind: CqpskRxFilter::Spec,
            passband_edge_hz: cqpsk_rx_filter::RX_PASSBAND_EDGE_HZ,
            stopband_edge_hz: cqpsk_rx_filter::RX_STOPBAND_EDGE_HZ,
            taps: cqpsk_rx_filter::RX_TAPS,
        }
    }
}

/// CQPSK Gardner timing loop. Its error is divided by the mean symbol
/// power, so the gains are in units of a unit-power signal whatever the
/// level at the loop's input (#163).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GardnerParams {
    /// Proportional gain after the first frame sync: samples of timing
    /// correction per unit of normalised error.
    pub gain_mu: f32,
    /// Integral gain after the first frame sync: samples per symbol of
    /// rate correction per unit of normalised error.
    pub gain_omega: f32,
    /// Largest deviation of samples per symbol from its centre (5, or the
    /// clock-error seed), in samples.
    pub omega_limit: f32,
    /// The normalised timing error is clipped to ± this.
    pub error_clip: f32,
    /// Proportional gain until the first frame sync; omega is held at its
    /// centre until then.
    pub acquisition_gain_mu: f32,
    /// Smoothing factor, per symbol, of the symbol power that normalises
    /// the timing error.
    pub power_alpha: f32,
}

impl Default for GardnerParams {
    fn default() -> Self {
        Self {
            gain_mu: gardner::GAIN_MU,
            gain_omega: gardner::GAIN_OMEGA,
            omega_limit: gardner::OMEGA_LIMIT_SAMPLES,
            error_clip: gardner::ERROR_CLIP,
            acquisition_gain_mu: gardner::ACQUISITION_GAIN_MU,
            power_alpha: gardner::POWER_ALPHA,
        }
    }
}

/// CQPSK Costas loop on the differential products (one update per
/// symbol).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CostasParams {
    /// Proportional gain, radians per unit of detector output.
    pub alpha: f32,
    /// Integral gain, radians per symbol per unit of detector output.
    pub beta: f32,
    /// The phase is limited to ± this around its reference (the seed,
    /// or the phase at the last frame sync), in radians.
    pub max_phase: f32,
    /// The frequency is clamped to ± this, in radians per symbol.
    pub max_frequency: f32,
    /// Symbols at the frequency clamp before the loop resets itself.
    pub clamp_wall_symbols: u32,
    /// Normalise the detector: divide it by the product's magnitude and
    /// multiply it by the nominal product magnitude (the nominal symbol
    /// power, see
    /// [`nominal_symbol_power`](cqpsk_rx_filter::nominal_symbol_power)),
    /// so the loop gain stays as it is at the nominal level but no longer
    /// follows the level. Off by default.
    pub normalize_detector: bool,
    /// The detector output is clipped to ± this many nominal product
    /// magnitudes (0: no clip), so an AGC overshoot at a keyup cannot
    /// kick the phase across a quadrant (#116).
    pub error_clip: f32,
}

impl Default for CostasParams {
    fn default() -> Self {
        Self {
            alpha: cqpsk_demod::COSTAS_ALPHA,
            beta: cqpsk_demod::COSTAS_BETA,
            max_phase: costas::MAX_PHASE,
            max_frequency: costas::MAX_FREQUENCY,
            clamp_wall_symbols: costas::CLAMP_WALL_THRESHOLD,
            normalize_detector: false,
            error_clip: costas::ERROR_CLIP,
        }
    }
}

/// CQPSK automatic frequency control at the 24 kHz IF (#162): coarse
/// acquisition of a cold pipeline, tracking of the Costas phase, and when
/// the Costas loop is held.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AfcParams {
    /// IF samples per coarse acquisition block.
    pub coarse_block_samples: u32,
    /// Coarse acquisition blocks after a cold start finds no sync within
    /// its timeout (0: no acquisition).
    pub coarse_blocks: u32,
    /// Share of the Costas phase moved into the rotator per symbol inside
    /// a data unit (0: no tracking).
    pub tracking_gain: f32,
    /// Consecutive symbols outside any data unit after which a confirmed
    /// pipeline holds its Costas loop (0: never held).
    pub costas_hold_symbols: u32,
}

impl Default for AfcParams {
    fn default() -> Self {
        Self {
            coarse_block_samples: afc::COARSE_BLOCK_SAMPLES,
            coarse_blocks: afc::COARSE_BLOCKS,
            tracking_gain: afc::TRACKING_GAIN,
            costas_hold_symbols: afc::COSTAS_HOLD_SYMBOLS,
        }
    }
}

/// Frame sync detection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyncParams {
    /// Most bit errors (of 48) for a CQPSK frame sync.
    pub cqpsk_max_bit_errors: u32,
    /// Most bit errors (of 48) for a C4FM frame sync.
    pub c4fm_max_bit_errors: u32,
}

impl Default for SyncParams {
    fn default() -> Self {
        Self {
            cqpsk_max_bit_errors: sync::CQPSK_MAX_SYNC_BIT_ERRORS,
            c4fm_max_bit_errors: sync::C4FM_MAX_SYNC_BIT_ERRORS,
        }
    }
}

/// Framing after frame sync: the voice flywheel and the sync timeout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FramingParams {
    /// How late a voice frame sync may be, in symbols, before the
    /// flywheel coasts through it.
    pub sync_tolerance_symbols: u32,
    /// Most consecutive frame syncs the flywheel coasts through.
    pub max_coasted_syncs: u32,
    /// The bench's sync timeout on a control channel, in IF samples: the
    /// demodulator restarts after this long without a frame sync.
    /// Production uses [`pipeline::CC_SYNC_TIMEOUT_SAMPLES`].
    pub cc_sync_timeout_samples: u32,
    /// The bench's sync timeout on a voice channel, in IF samples.
    /// Production uses [`pipeline::VOICE_SYNC_TIMEOUT_SAMPLES`].
    pub voice_sync_timeout_samples: u32,
}

impl Default for FramingParams {
    fn default() -> Self {
        Self {
            sync_tolerance_symbols: sync::SYNC_TOLERANCE_SYMBOLS,
            max_coasted_syncs: sync::MAX_COASTED_SYNCS,
            cc_sync_timeout_samples: pipeline::CC_SYNC_TIMEOUT_SAMPLES,
            voice_sync_timeout_samples: pipeline::VOICE_SYNC_TIMEOUT_SAMPLES,
        }
    }
}

/// C4FM demodulation: frequency detector and integrate-and-dump filter
/// (BAAA-B §8.6), symbol timing from the frame sync.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct C4fmParams {
    /// Deviation of the outer symbols the slicer starts from, in hertz.
    pub initial_outer_deviation_hz: f32,
}

impl Default for C4fmParams {
    fn default() -> Self {
        Self {
            initial_outer_deviation_hz: consts::DEVIATION_OUTER_HZ,
        }
    }
}

/// Voice frame FEC decoding (#167).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct VoiceParams {
    /// Decode the IMBE Golay and Hamming chunks with Chase-2 on the soft
    /// levels; false (the default) decodes the hard decisions only. Hard
    /// by default: soft voice decoding has not yet shown, on the
    /// recordings, that the frames it changes are right (#167).
    pub soft_decision: bool,
}

impl VoiceParams {
    /// How voice frames are decoded.
    pub fn decoding(&self) -> VoiceDecoding {
        if self.soft_decision {
            VoiceDecoding::Soft
        } else {
            VoiceDecoding::Hard
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_production_constants() {
        let params = ReceiverParams::default();
        let decimation = params.decimation;
        assert_eq!(decimation.cutoff_hz, 6250.0);
        assert_eq!(decimation.max_stage_factor, 10);
        assert_eq!(
            (
                decimation.primary_ref_taps,
                decimation.intermediate_ref_taps
            ),
            (201.0, 61.0)
        );
        assert_eq!(decimation.min_taps, 51);
        assert_eq!((params.agc.alpha, params.agc.reference), (0.005, 0.85));
        assert_eq!(params.rx_filter.kind, CqpskRxFilter::Spec);
        let rx_filter = params.rx_filter;
        assert_eq!(
            (rx_filter.passband_edge_hz, rx_filter.stopband_edge_hz),
            (4000.0, 6000.0)
        );
        assert_eq!(rx_filter.taps, 51);
        let gardner = params.gardner;
        assert_eq!((gardner.gain_mu, gardner.gain_omega), (0.012, 2e-6));
        assert_eq!((gardner.omega_limit, gardner.error_clip), (5e-4, 1.0));
        assert_eq!(
            (gardner.acquisition_gain_mu, gardner.power_alpha),
            (0.1, 0.01)
        );
        assert_eq!(params.costas.alpha, 0.008);
        assert_eq!(params.costas.beta, 0.0);
        assert_eq!(params.costas.error_clip, 1.0);
        assert_eq!(params.costas.max_phase, std::f32::consts::FRAC_PI_4);
        let afc = params.afc;
        assert_eq!((afc.coarse_block_samples, afc.coarse_blocks), (360, 5));
        assert_eq!(afc.tracking_gain, 1.0 / 2400.0);
        assert_eq!(afc.costas_hold_symbols, 360);
        assert_eq!(params.sync.cqpsk_max_bit_errors, 6);
        assert_eq!(params.sync.c4fm_max_bit_errors, 3);
        assert_eq!(params.framing.cc_sync_timeout_samples, 24_000);
        assert_eq!(params.framing.voice_sync_timeout_samples, 12_000);
        assert_eq!(params.voice.decoding(), VoiceDecoding::Hard);
        // The receiver's standalone constructor agrees with the params.
        assert_eq!(params.voice.decoding(), VoiceDecoding::default());
    }

    #[test]
    fn the_experiments_are_off_by_default() {
        let params = ReceiverParams::default();
        assert!(!params.costas.normalize_detector);
    }

    #[test]
    fn voice_differs_only_in_the_tracking_loops() {
        let voice = ReceiverParams::default().for_voice();
        assert_eq!((voice.agc.alpha, voice.gardner.gain_mu), (0.001, 0.003));
        let mut control = voice;
        control.agc.alpha = ReceiverParams::default().agc.alpha;
        control.gardner.gain_mu = ReceiverParams::default().gardner.gain_mu;
        assert_eq!(control, ReceiverParams::default());
        let mut production_voice = ReceiverParams::production_voice();
        production_voice.rx_filter.kind = CqpskRxFilter::Spec;
        assert_eq!(production_voice, voice);
    }

    #[test]
    fn production_differs_from_the_defaults_only_in_the_filter_switch() {
        let mut production = ReceiverParams::production();
        production.rx_filter.kind = CqpskRxFilter::Spec;
        assert_eq!(production, ReceiverParams::default());
    }
}
