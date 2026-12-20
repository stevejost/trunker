//! Wideband trunked decoder loop (CC + voice channels).
//!
//! Lives in the library so every frontend (`p25 trunk`, `p25-server`)
//! runs the same decoder.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use num_complex::Complex;

use crate::call_processor::{CallProcessor, ClearTheAirDetector, ProcessorEvent};
use crate::call_stream::{CallEvent, CallInput, CallStream, voice_grants};
use crate::channel_manager::{ChannelManager, ChannelManagerConfig, IqDelivery, VoiceChannelEvent};
use crate::decode::cc_follow::{CcFollower, FollowEvent, FollowTimings};
use crate::decode::control_channel::{self, emit_heartbeat_event};
use crate::decode::event::{DecoderEvent, EventSink};
use crate::decode::heartbeat::HeartbeatState;
use crate::decode::quality::QualityTally;
use crate::dsp::afc::LoError;
use crate::dsp::channelizer::{ChannelTap, Channelizer};
use crate::investigate::{ChannelRecorder, InvestigateHandle};
use crate::output::call_recorder::{CallRecorder, CompletedRecording};
use crate::output::call_writer::AudioFormat;
use crate::output::json;
use crate::p25::error::P25Error;
use crate::p25::ident::IdentTable;
use crate::p25::nid::NidIntegrityPolicy;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::tsbk::{Tsbk, TsbkPayload};
use crate::p25::types::{Frequency, Nac};
use crate::patch::{PatchEvent, PatchTable};
use crate::pipeline::{self, ChannelPipeline, PipelineConfig};
use crate::sdr::pacer::Pacer;
use crate::sdr::passband::Passband;
use crate::sdr::sample_source::{SampleSource, SdrStatsHandles};
use crate::signal::{LiveReceiver, ReceiverView, SignalControl, SignalFeed};
use crate::study::MotorolaBroadcastStudy;

/// Configuration for the wideband trunked decoder.
pub struct TrunkedDecoderConfig {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Center frequency of the capture in Hz.
    pub center_frequency: u64,
    /// Offset of the control channel from `center_frequency` in hertz,
    /// used only when `control_channels` is empty.
    pub cc_offset_hz: f64,
    /// Modulation type (C4FM or CQPSK).
    pub modulation: pipeline::Modulation,
    /// NID integrity policy.
    pub nid_integrity: NidIntegrityPolicy,
    /// Seconds before tearing down an idle voice channel.
    pub call_timeout: f64,
    /// Whether to decode IMBE voice frames into audio.
    pub decode_audio: bool,
    /// Output directory for per-call audio recordings.
    pub output_dir: Option<PathBuf>,
    /// Audio file format for call recordings.
    pub audio_format: AudioFormat,
    /// Maximum simultaneous voice channel pipelines (None = unlimited).
    pub max_voices: Option<usize>,
    /// Emit full JSON lines instead of periodic stats.
    pub json_output: bool,
    /// Heartbeat interval in seconds (0 = disabled).
    pub heartbeat_seconds: u64,
    /// Control channel frequencies to follow, in probe order (Hz).
    ///
    /// The decoder probes them in turn, locks the first that sends TSBKs,
    /// and moves on when it goes quiet; see [`CcFollower`]. Channels the
    /// site announces are added as it runs. If empty, the only candidate is
    /// `center_frequency + cc_offset_hz`.
    pub control_channels: Vec<u64>,
    /// Pace sample processing at the sample rate (wall-clock real time).
    ///
    /// For streaming a recorded file to live listeners. Live SDR input is
    /// already real time and should leave this off.
    pub realtime: bool,
    /// The investigate buffer to keep every channel's recent IF, frames,
    /// TSBKs and calls in (#236); `None` keeps nothing. It never changes
    /// what the decoder outputs.
    pub investigate: Option<InvestigateHandle>,
    /// The signal feed (#203, the hidden `--signal-debug`); `None` builds
    /// nothing of it. It never changes what the decoder outputs.
    pub signal: Option<Arc<SignalControl>>,
}

/// Seconds of signal between stats lines in stats mode.
const STATS_INTERVAL_SECONDS: u64 = 10;

/// Run the wideband trunked decoder (CC + voice channels).
///
/// If `event_sink` is provided, decoded events (TSBKs, heartbeats,
/// CC sync, voice events) are forwarded to it in addition to the
/// normal JSON/stats output.
///
/// The control channel follows the site between the configured and
/// announced candidates (see [`CcFollower`]); losing it is not an error.
///
/// However decoding stops (samples exhausted, `running` cleared or the
/// sink asking to stop), every announced call is ended with
/// [`CallEvent::Ended`] and its recording finalized before this returns.
pub fn decode_trunked(
    source: &mut SampleSource,
    config: &TrunkedDecoderConfig,
    running: &Arc<AtomicBool>,
    event_sink: Option<&mut dyn EventSink>,
) -> anyhow::Result<()> {
    let mut stdout = std::io::LineWriter::new(std::io::stdout().lock());
    decode_trunked_to(source, config, false, running, event_sink, &mut stdout)
}

/// [`decode_trunked`], writing JSON lines to `out` instead of stdout, and
/// with `quality` (`--quality`) reporting voice quality (#135).
///
/// With `quality`, `--json-output` adds a `call_quality` line as each
/// call ends and a `channel_quality` line per channel at the end of the
/// run; stats mode appends a `quality:` part to each stats line and
/// prints a per-channel table on stderr at the end. Without it, the
/// output is exactly that of [`decode_trunked`].
///
/// `out` is a trait object, not a generic, so the decoder (and the DSP
/// it inlines) is compiled in this crate: a generic instantiated in the
/// binary crate cannot inline this crate's sample loop, which made the
/// whole decode about 35% slower.
pub fn decode_trunked_to(
    source: &mut SampleSource,
    config: &TrunkedDecoderConfig,
    quality: bool,
    running: &Arc<AtomicBool>,
    event_sink: Option<&mut dyn EventSink>,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    let mut decoder = TrunkedDecoder::new(
        config,
        iq_delivery_for(source),
        source.passband(),
        source.sdr_stats_handles(),
        out,
    )?;
    decoder.quality = quality.then(|| QualityTally::new(config.modulation));
    decoder.run(source, running, event_sink)
}

/// The control channel candidates of a decode, in hertz order of probing:
/// `control_channels`, or the one channel `cc_offset_hz` from the center.
fn control_channel_candidates(config: &TrunkedDecoderConfig) -> Vec<Frequency> {
    if config.control_channels.is_empty() {
        let hz = config.center_frequency as f64 + config.cc_offset_hz;
        return vec![Frequency::from_hz(hz.round() as u64)];
    }
    config
        .control_channels
        .iter()
        .map(|&hz| Frequency::from_hz(hz))
        .collect()
}

/// A control channel receiver: its pipeline, the frequency it is tuned
/// to, and its tap of the channel manager's channelizer (#145).
struct ControlReceiver {
    pipeline: ChannelPipeline,
    /// Frequency `pipeline` is tuned to.
    frequency: Frequency,
    tap: ChannelTap,
    /// Hertz the tap adds to the nominal offset to correct the LO error
    /// known when it was tuned; the pipeline's AFC removes the rest.
    lo_correction_hz: f64,
    /// The configuration and LO error seed `pipeline` was built with, for
    /// a shadow receiver to start as it did.
    pipeline_config: PipelineConfig,
    lo_seed: Option<LoError>,
    /// Keeps the channel's IF for the investigate buffer, if on.
    recorder: Option<ChannelRecorder>,
}

impl ControlReceiver {
    /// A fresh control channel receiver for `frequency`, tapping
    /// `channelizer`. With the LO error known (`lo_error`, measured on an
    /// earlier control channel), the tap corrects it and the pipeline
    /// starts on frequency (#162); otherwise the pipeline acquires the
    /// carrier on its own.
    fn new(
        config: &TrunkedDecoderConfig,
        frequency: Frequency,
        lo_error: Option<LoError>,
        channelizer: &Channelizer,
    ) -> anyhow::Result<Self> {
        let pipeline_config = PipelineConfig {
            sample_rate: config.sample_rate,
            modulation: config.modulation,
            nid_integrity: config.nid_integrity,
            sync_timeout_samples: Some(pipeline::CC_SYNC_TIMEOUT_SAMPLES),
        };
        let mut pipeline = ChannelPipeline::for_channelizer(pipeline_config)?;
        let lo_correction_hz = lo_error.map_or(0.0, |lo| lo.offset_hz(frequency));
        if let Some(lo_error) = lo_error {
            pipeline.seed_lo_error(lo_error);
        }
        let offset_hz = frequency.hz() as f64 - config.center_frequency as f64 + lo_correction_hz;
        let recorder = config.investigate.as_ref().map(|investigate| {
            investigate.control_recorder(
                frequency,
                channelizer.block_start() + 1,
                lo_error.map(LoError::ppm),
            )
        });
        Ok(Self {
            pipeline,
            frequency,
            tap: channelizer.tap(offset_hz),
            lo_correction_hz,
            pipeline_config,
            lo_seed: lo_error,
            recorder,
        })
    }

    /// The receiver as a shadow receiver beside it reads it.
    fn live(&self) -> LiveReceiver<'_> {
        LiveReceiver {
            pipeline: &self.pipeline,
            config: self.pipeline_config,
            profile: trunker_wire::LoopProfile::Control,
            frequency: self.frequency,
            lo_seed: self.lo_seed,
            lo_correction_hz: self.lo_correction_hz,
        }
    }

    /// The offset from the centre the channelizer tap is tuned to, in
    /// hertz.
    #[cfg(test)]
    fn tap_offset_hz(&self) -> f64 {
        self.tap.offset_hz()
    }

    /// Append the channel's IF of the block `channelizer` just completed
    /// to `out`.
    fn extract(&mut self, channelizer: &Channelizer, out: &mut Vec<Complex<f32>>) {
        self.tap.extract(channelizer, out);
    }

    /// The carrier's offset from its nominal frequency in hertz (tap
    /// correction plus AFC estimate), once the pipeline knows it.
    fn offset_hz(&self) -> Option<f64> {
        let estimate = self.pipeline.carrier_offset_hz()?;
        Some(self.lo_correction_hz + estimate)
    }

    /// The LO error the carrier's offset implies, once known.
    fn lo_error(&self) -> Option<LoError> {
        LoError::from_offset(self.offset_hz()?, self.frequency)
    }
}

/// State of one trunked decode, from start-up to shutdown.
struct TrunkedDecoder<'a, W: Write> {
    config: &'a TrunkedDecoderConfig,
    /// Control channel receiver, on the follower's frequency.
    cc: ControlReceiver,
    /// Control channel retunes so far: a retune in the middle of a
    /// channelizer block ends that block for the old channel.
    cc_tunes: u64,
    /// The control channel's IF of the current channelizer block (reused
    /// buffer).
    cc_if: Vec<Complex<f32>>,
    /// Chooses and watches the control channel frequency.
    cc_follower: CcFollower,
    /// Follower events of the current step (reused buffer).
    follow_events: Vec<FollowEvent>,
    /// Channel identifiers learned from the control channel, kept across
    /// control channel switches.
    ident_table: IdentTable,
    /// TSBKs decoded so far.
    tsbk_count: u64,
    /// Voice channels, calls, patches and their consumers.
    voice: VoiceCalls,
    /// Patch table changes not yet reported (reused buffer).
    patch_events: Vec<PatchEvent>,
    /// Logs changes of the Motorola 0x0B broadcast for study (#176).
    study: MotorolaBroadcastStudy,
    /// Call stream inputs of the current step: voice events, channel
    /// expiries and held grants, in sample order (reused buffer).
    voice_events: Vec<CallInput>,
    /// Paces decoding at the sample rate (`--realtime`).
    pacer: Option<Pacer>,
    /// JSON lines and heartbeats.
    out: W,
    /// SDR reader statistics, when live.
    sdr_handles: Option<SdrStatsHandles>,
    /// Samples between heartbeats (0 = disabled).
    heartbeat_samples: u64,
    heartbeat: HeartbeatState,
    /// Counters for stats mode.
    stats: TrunkStats,
    /// Samples between stats lines.
    stats_interval_samples: u64,
    samples_since_report: u64,
    /// Seconds of signal reported in stats mode so far.
    total_elapsed_seconds: u64,
    /// Voice quality figures, with `--quality`.
    quality: Option<QualityTally>,
    /// The signal feed, with `--signal-debug`.
    signal: Option<SignalFeed>,
}

impl<'a, W: Write> TrunkedDecoder<'a, W> {
    /// Set up a decode probing the first control channel candidate.
    /// Control and voice channels are followed only inside the usable
    /// band of a source with `passband` (#168).
    fn new(
        config: &'a TrunkedDecoderConfig,
        iq_delivery: IqDelivery,
        passband: Passband,
        sdr_handles: Option<SdrStatsHandles>,
        out: W,
    ) -> anyhow::Result<Self> {
        let cc_follower = CcFollower::new(
            Frequency::from_hz(config.center_frequency),
            config.sample_rate,
            passband,
            &control_channel_candidates(config),
            FollowTimings::at_sample_rate(config.sample_rate),
        )?;
        let mut voice = VoiceCalls::new(config, iq_delivery, passband)?;
        if let Some(signal) = &config.signal {
            voice.channel_manager.set_signal(Arc::clone(signal));
        }
        let cc = ControlReceiver::new(
            config,
            cc_follower.frequency(),
            None,
            voice.channel_manager.channelizer(),
        )?;
        let sample_rate = u64::from(config.sample_rate);
        Ok(Self {
            config,
            cc,
            cc_tunes: 0,
            cc_if: Vec::new(),
            cc_follower,
            follow_events: Vec::new(),
            ident_table: IdentTable::new(),
            tsbk_count: 0,
            voice,
            patch_events: Vec::new(),
            study: MotorolaBroadcastStudy::new(),
            voice_events: Vec::new(),
            pacer: config
                .realtime
                .then(|| Pacer::new(config.sample_rate))
                .transpose()?,
            out,
            sdr_handles,
            heartbeat_samples: sample_rate * config.heartbeat_seconds,
            heartbeat: HeartbeatState::new(),
            stats: TrunkStats::new(),
            stats_interval_samples: sample_rate * STATS_INTERVAL_SECONDS,
            samples_since_report: 0,
            total_elapsed_seconds: 0,
            quality: None,
            signal: config
                .signal
                .as_ref()
                .map(|signal| SignalFeed::new(Arc::clone(signal), config.modulation)),
        })
    }

    /// Decode samples until they run out, `running` is cleared or the sink
    /// asks to stop.
    ///
    /// Every exit takes the same cleanup path, [`finish`](Self::finish),
    /// so every announced call ends before this returns, error or not.
    fn run<S: EventSink + ?Sized>(
        mut self,
        samples: impl Iterator<Item = Complex<f32>>,
        running: &AtomicBool,
        mut sink: Option<&mut S>,
    ) -> anyhow::Result<()> {
        let result = self.decode_samples(samples, running, sink.as_deref_mut());
        self.finish(sink);
        result
    }

    /// The decode loop of [`run`](Self::run), without the cleanup.
    fn decode_samples<S: EventSink + ?Sized>(
        &mut self,
        samples: impl Iterator<Item = Complex<f32>>,
        running: &AtomicBool,
        mut sink: Option<&mut S>,
    ) -> anyhow::Result<()> {
        for iq_sample in samples {
            if !running.load(Ordering::Relaxed) {
                tracing::info!("interrupted by signal");
                break;
            }
            if !self.process_sample(iq_sample, sink.as_deref_mut())? {
                tracing::info!("event sink requested shutdown");
                break;
            }
        }
        Ok(())
    }

    /// Decode one wideband sample on the control channel and every voice
    /// channel, emit any heartbeat or stats line that is due, then let the
    /// control channel follower act on its timeouts.
    ///
    /// The channel manager runs the channelizer: the voice channels get
    /// their IF of each block as it completes, then the control channel.
    ///
    /// Returns `Ok(false)` if the sink requested shutdown, and an error if
    /// a control channel pipeline could not be built.
    fn process_sample<S: EventSink + ?Sized>(
        &mut self,
        iq_sample: Complex<f32>,
        mut sink: Option<&mut S>,
    ) -> anyhow::Result<bool> {
        if let Some(pacer) = &mut self.pacer {
            pacer.tick();
        }
        // Accumulate raw IQ power for the stats line, which JSON output
        // does not print.
        if !self.config.json_output {
            self.stats.iq_power_sum += f64::from(iq_sample.norm_sqr());
            self.stats.iq_power_count += 1;
        }

        self.voice_events.clear();
        self.voice
            .channel_manager
            .process_sample(iq_sample, &mut self.voice_events);
        if !self.dispatch_voice_events(sink.as_deref_mut())
            || !self.process_cc_block(sink.as_deref_mut())?
            || !self.emit_heartbeat(sink.as_deref_mut())
        {
            return Ok(false);
        }
        self.report_stats_if_due();
        self.cc_follower.tick(&mut self.follow_events);
        self.handle_follow_events(sink)
    }

    /// When the sample just fed completed a channelizer block, tick the
    /// call processors, then run the control channel's IF of the block
    /// through its pipeline and handle each event. A retune in mid block,
    /// asked for or done, ends the block for the old channel; the new one
    /// starts with the next. Returns `Ok(false)` if the sink requested
    /// shutdown.
    ///
    /// Ticking the processors once a block keeps the per-sample path free
    /// of the work.
    fn process_cc_block<S: EventSink + ?Sized>(
        &mut self,
        mut sink: Option<&mut S>,
    ) -> anyhow::Result<bool> {
        let Some(channelizer) = self.voice.channel_manager.completed_block() else {
            return Ok(true);
        };
        let mut if_samples = std::mem::take(&mut self.cc_if);
        if_samples.clear();
        self.cc.extract(channelizer, &mut if_samples);
        // IF sample m of the block is at sample count block_start + m·D + 1.
        let first_sample = channelizer.block_start() + 1;
        let stride = channelizer.decimation() as u64;
        if let Some(investigate) = &self.config.investigate {
            if let Some(recorder) = self.cc.recorder.as_mut() {
                recorder.record_block(first_sample, &if_samples);
            }
            investigate.set_now(self.voice.channel_manager.sample_count());
        }
        if !self.tick_processors(sink.as_deref_mut()) {
            self.cc_if = if_samples;
            return Ok(false);
        }
        let tunes = self.cc_tunes;
        let mut probe = self
            .signal
            .as_mut()
            .and_then(|feed| feed.take_cc_probe(&self.cc.live(), tunes, first_sample));
        let mut accepting = true;
        let mut consumed = 0;
        for &sample in &if_samples {
            // The rest of the block is the old channel's once the
            // follower has moved on: a TSBK that rejects the channel asks
            // for a retune, which happens after the block, or at the next
            // used TSBK.
            let retuning = self.cc_follower.frequency() != self.cc.frequency;
            if retuning || self.cc_tunes != tunes {
                break;
            }
            consumed += 1;
            let event = match probe.as_mut() {
                Some(inspected) => self
                    .cc
                    .pipeline
                    .process_sample_probed(sample, &mut inspected.probe),
                None => self.cc.pipeline.process_sample(sample),
            };
            if let Some(event) = event
                && !self.process_cc_event(event, sink.as_deref_mut())?
            {
                accepting = false;
                break;
            }
        }
        if let (Some(feed), Some(probe)) = (self.signal.as_mut(), probe) {
            feed.return_cc_probe(probe, &if_samples[..consumed], first_sample, stride);
        }
        self.cc_if = if_samples;
        Ok(accepting && self.run_signal_feed(sink))
    }

    /// Run the signal feed for the block just completed and send its
    /// messages. Returns `false` if the sink requested shutdown.
    fn run_signal_feed<S: EventSink + ?Sized>(&mut self, mut sink: Option<&mut S>) -> bool {
        let Some(feed) = self.signal.as_mut() else {
            return true;
        };
        let manager = &self.voice.channel_manager;
        let Some(channelizer) = manager.completed_block() else {
            return true;
        };
        let view = ReceiverView {
            sample_count: manager.sample_count(),
            cc_frequency: self.cc.frequency,
            cc_tune: self.cc_tunes,
            cc_locked: self.cc_follower.is_locked(),
            cc_nac: self.cc_follower.nac(),
            cc_pipeline: &self.cc.pipeline,
            cc_offset_hz: self.cc.offset_hz(),
            candidates: self.cc_follower.candidates(),
            manager,
            sdr: self.sdr_handles.as_ref(),
            investigate: self.config.investigate.as_ref(),
        };
        feed.on_block(channelizer, &view);
        feed.drain()
            .all(|output| send(sink.as_deref_mut(), DecoderEvent::Signal(Box::new(output))))
    }

    /// Handle an event of the control channel pipeline. Returns
    /// `Ok(false)` if the sink requested shutdown.
    fn process_cc_event<S: EventSink + ?Sized>(
        &mut self,
        event: ReceiverEvent,
        mut sink: Option<&mut S>,
    ) -> anyhow::Result<bool> {
        let nac = self.cc.pipeline.current_nac();
        if let ReceiverEvent::Tsbk(ref tsbk) = event {
            if let Some(feed) = self.signal.as_mut() {
                feed.note_tsbk(self.cc.frequency);
            }
            if !self.follow_tsbk(nac, tsbk) {
                return Ok(true);
            }
            if !self.prepare_for_tsbk(sink.as_deref_mut())? {
                return Ok(false);
            }
        }
        // Keep the LO error new voice channels correct up to date; a
        // probing pipeline may be on another site's carrier.
        if self.cc_follower.is_locked() {
            self.update_lo_error();
        }
        self.heartbeat
            .record_carrier(control_channel::carrier_estimate(
                self.cc.offset_hz(),
                self.cc.frequency,
            ));
        if matches!(event, ReceiverEvent::Nid(_)) && !self.record_cc_sync(sink.as_deref_mut()) {
            return Ok(false);
        }
        if let ReceiverEvent::Tsbk(ref tsbk) = event
            && !send(sink.as_deref_mut(), DecoderEvent::Tsbk(tsbk.clone()))
        {
            return Ok(false);
        }
        self.handle_cc_event(nac, event);
        Ok(self.report_patch_events(sink))
    }

    /// Time since the decode began, on the stream's sample clock: the one
    /// clock of patches, call processors and study logs.
    fn stream_time(&self) -> Duration {
        let samples = self.cc_follower.samples_seen();
        Duration::from_secs_f64(samples as f64 / f64::from(self.config.sample_rate))
    }

    /// Let the call processors act on the time passed and report what
    /// they found. Returns `false` if the sink requested shutdown.
    fn tick_processors<S: EventSink + ?Sized>(&mut self, sink: Option<&mut S>) -> bool {
        self.voice.tick_processors(self.stream_time());
        self.voice
            .report_processor_events(self.config.json_output, &mut self.out, sink)
    }

    /// Print a JSON line (in JSON mode) and send the sink an event for
    /// each patch table change since the last report. Returns `false` if
    /// the sink requested shutdown.
    fn report_patch_events<S: EventSink + ?Sized>(&mut self, mut sink: Option<&mut S>) -> bool {
        let mut accepting = true;
        for event in self.patch_events.drain(..) {
            if self.config.json_output {
                let _ = writeln!(self.out, "{}", json::patch_line(&event));
            }
            accepting = accepting && send(sink.as_deref_mut(), DecoderEvent::Patch(event));
        }
        accepting
    }

    /// Before a used TSBK, which may carry a grant: handle every voice
    /// event from earlier samples, so calls see inputs in sample order,
    /// then report an acquisition the TSBK completed. Returns `Ok(false)`
    /// if the sink requested shutdown.
    fn prepare_for_tsbk<S: EventSink + ?Sized>(
        &mut self,
        mut sink: Option<&mut S>,
    ) -> anyhow::Result<bool> {
        self.voice_events.clear();
        self.voice.channel_manager.sync(&mut self.voice_events);
        if !self.dispatch_voice_events(sink.as_deref_mut()) {
            return Ok(false);
        }
        self.handle_follow_events(sink)
    }

    /// Measure the LO error on the locked control channel (#162): the
    /// GPS-disciplined carrier is a frequency reference, so the offset of
    /// it (NCO correction plus AFC estimate) over its frequency is the
    /// receiver's error in ppm, which voice channels then correct.
    fn update_lo_error(&mut self) {
        if let Some(lo_error) = self.cc.lo_error() {
            self.voice.channel_manager.set_lo_error(lo_error);
        }
    }

    /// Count a control channel frame sync and report it to the sink.
    /// Returns `false` if the sink requested shutdown.
    fn record_cc_sync<S: EventSink + ?Sized>(&mut self, sink: Option<&mut S>) -> bool {
        self.stats.cc_syncs += 1;
        self.heartbeat.record_cc_sync();
        send(sink, DecoderEvent::CcSync)
    }

    /// Show a control channel TSBK to the follower. Returns whether the
    /// decoder should use it: only TSBKs of a locked channel are used.
    fn follow_tsbk(&mut self, nac: Nac, tsbk: &Tsbk) -> bool {
        let used = self
            .cc_follower
            .on_tsbk(nac, tsbk, &self.ident_table, &mut self.follow_events);
        if !used {
            tracing::debug!(
                frequency = %self.cc_follower.frequency(),
                nac = %nac,
                message = tsbk.header.message_name(),
                "TSBK held back: control channel not locked"
            );
        }
        used
    }

    /// Act on the follower's events: report acquisitions and losses (JSON
    /// line, sink) and move the control channel pipeline to a new
    /// frequency. Returns `Ok(false)` if the sink requested shutdown.
    fn handle_follow_events<S: EventSink + ?Sized>(
        &mut self,
        mut sink: Option<&mut S>,
    ) -> anyhow::Result<bool> {
        // Called on every wideband sample: return before taking the
        // buffer when there is nothing to do.
        if self.follow_events.is_empty() {
            return Ok(true);
        }
        let mut accepting = true;
        let mut events = std::mem::take(&mut self.follow_events);
        for event in events.drain(..) {
            match event {
                FollowEvent::Tune(frequency) => {
                    self.note_control_quality();
                    let manager = &self.voice.channel_manager;
                    self.cc = ControlReceiver::new(
                        self.config,
                        frequency,
                        manager.lo_error(),
                        manager.channelizer(),
                    )?;
                    self.cc_tunes += 1;
                }
                FollowEvent::Acquired(acquired) => {
                    if let Some(feed) = self.signal.as_mut() {
                        let sample = self.voice.channel_manager.sample_count();
                        feed.note_control_channel(acquired.frequency, false, sample);
                    }
                    // No patch could be re-announced while no control
                    // channel was heard.
                    let now = self.stream_time();
                    self.voice.patches.renew(now);
                    if self.config.json_output {
                        let _ = writeln!(self.out, "{}", json::cc_acquired_line(&acquired));
                    }
                    accepting =
                        accepting && send(sink.as_deref_mut(), DecoderEvent::CcAcquired(acquired));
                }
                FollowEvent::Lost(lost) => {
                    if let Some(feed) = self.signal.as_mut() {
                        let sample = self.voice.channel_manager.sample_count();
                        feed.note_control_channel(lost.frequency, true, sample);
                    }
                    if self.config.json_output {
                        let _ = writeln!(self.out, "{}", json::cc_lost_line(&lost));
                    }
                    accepting = accepting && send(sink.as_deref_mut(), DecoderEvent::CcLost(lost));
                }
            }
        }
        self.follow_events = events;
        Ok(accepting)
    }

    /// Handle a CC pipeline event: update the ident table, hand grants to
    /// the voice channels, print the TSBK in JSON mode and update the
    /// patch table, whose changes wait in `patch_events`.
    fn handle_cc_event(&mut self, nac: Nac, event: ReceiverEvent) {
        match event {
            ReceiverEvent::Nid(nid) => {
                tracing::debug!(
                    nac = %nid.access_code,
                    duid = ?nid.data_unit,
                    integrity_ok = nid.integrity_ok,
                    "CC NID decoded"
                );
            }
            ReceiverEvent::Tsbk(tsbk) => {
                process_tsbk(
                    &mut self.ident_table,
                    &mut self.tsbk_count,
                    &mut self.voice,
                    &tsbk,
                );
                let keep = self.config.investigate.as_ref();
                if self.config.json_output || keep.is_some() {
                    let line = json::to_json_line(nac, &tsbk, &self.ident_table);
                    if self.config.json_output {
                        let _ = writeln!(self.out, "{line}");
                    }
                    if let Some(investigate) = keep {
                        let sample = self.voice.channel_manager.sample_count();
                        investigate.note_cc_line(sample, &line);
                    }
                }
                let now = self.stream_time();
                self.voice
                    .patches
                    .on_tsbk(&tsbk, now, &mut self.patch_events);
                self.study.on_tsbk(&tsbk, now);
                self.report_dropped_calls();
            }
            ReceiverEvent::Error(err) => {
                tracing::debug!(error = %err, "CC decode error");
                if let (Some(feed), P25Error::CrcMismatch { .. }) = (self.signal.as_mut(), &err) {
                    feed.note_crc_failure(self.cc.frequency);
                }
            }
            // CC shouldn't produce voice events, but handle gracefully.
            _ => {}
        }
    }

    /// Print a `voice_dropped` line in JSON mode for each call the voice
    /// channel cap refused since the last TSBK.
    fn report_dropped_calls(&mut self) {
        for dropped in self.voice.channel_manager.drain_dropped_calls() {
            if self.config.json_output {
                let _ = writeln!(self.out, "{}", json::voice_dropped_line(&dropped));
            }
        }
    }

    /// Hand this step's voice events to every consumer. Returns `false` if
    /// the sink requested shutdown.
    ///
    /// This runs on every wideband sample, and almost every one has
    /// nothing to hand on, so that case returns at once.
    fn dispatch_voice_events<S: EventSink + ?Sized>(&mut self, mut sink: Option<&mut S>) -> bool {
        if self.voice_events.is_empty() && self.voice.is_idle() {
            return true;
        }
        if let Some(feed) = self.signal.as_mut() {
            let sample = self.voice.channel_manager.sample_count();
            feed.observe_voice(&self.voice_events, sample);
        }
        let json_output = self.config.json_output;
        take_voice_events(
            &mut self.voice,
            &self.voice_events,
            &mut self.stats,
            json_output,
            &mut self.out,
            self.quality.as_mut(),
        );
        // Forward voice frames, decoded audio and call events to the sink,
        // then what the call processors made of the call events.
        let now = self.stream_time();
        let accepting = forward_voice_events(&self.voice_events, sink.as_deref_mut())
            && self.voice.deliver_call_events(now, sink.as_deref_mut());
        let sink = if accepting { sink } else { None };
        self.voice
            .report_processor_events(json_output, &mut self.out, sink)
            && accepting
    }

    /// Emit a heartbeat if one is due. Returns `false` if the sink
    /// requested shutdown.
    fn emit_heartbeat<S: EventSink + ?Sized>(&mut self, sink: Option<&mut S>) -> bool {
        let Some(event) = self.heartbeat.maybe_produce(
            self.heartbeat_samples,
            self.config.heartbeat_seconds,
            self.tsbk_count,
            self.voice.channel_manager.active_channel_count() as u32,
        ) else {
            return true;
        };
        emit_heartbeat_event(&event, &mut self.out);
        send(sink, event)
    }

    /// In stats mode, print a stats line every [`STATS_INTERVAL_SECONDS`]
    /// of signal.
    fn report_stats_if_due(&mut self) {
        if self.config.json_output {
            return;
        }
        self.samples_since_report += 1;
        if self.samples_since_report < self.stats_interval_samples {
            return;
        }
        self.total_elapsed_seconds += STATS_INTERVAL_SECONDS;
        let quality = self.quality.as_mut().map(QualityTally::stats_suffix);
        report_stats(
            &mut self.stats,
            self.total_elapsed_seconds,
            self.tsbk_count,
            &self.voice.channel_manager,
            self.cc.offset_hz(),
            self.sdr_handles.as_ref(),
            quality,
        );
        self.samples_since_report = 0;
    }

    /// Handle the voice events of samples already fed, then end every open
    /// call, which finalizes its recording, and deliver the end events.
    /// Then end every call processor's states and every active patch, as
    /// every call was.
    fn finish<S: EventSink + ?Sized>(&mut self, mut sink: Option<&mut S>) {
        let active_voice_channels = self.voice.channel_manager.active_channel_count();
        self.voice_events.clear();
        self.voice.channel_manager.finish(&mut self.voice_events);
        self.dispatch_voice_events(sink.as_deref_mut());
        self.voice.finish();
        report_call_quality(
            &mut self.voice.call_stream,
            &self.voice.patches,
            self.quality.as_mut(),
            self.config.json_output,
            &mut self.out,
        );
        let now = self.stream_time();
        self.voice.deliver_call_events(now, sink.as_deref_mut());
        self.voice.finish_processors(now);
        self.voice.report_processor_events(
            self.config.json_output,
            &mut self.out,
            sink.as_deref_mut(),
        );
        self.voice.patches.finish(now, &mut self.patch_events);
        self.report_patch_events(sink);
        self.report_channel_quality();

        tracing::info!(
            samples = self.cc.pipeline.sample_count(),
            tsbks = self.tsbk_count,
            active_voice_channels,
            dropped_iq_batches = self.voice.channel_manager.dropped_iq_batches(),
            late_voice_events = self.voice.channel_manager.late_voice_events(),
            unattributed_voice_frames = self.voice.call_stream.unattributed_frames(),
            dropped_calls = self.voice.channel_manager.dropped_calls(),
            dropped_grants = self.voice.channel_manager.dropped_grants(),
            peak_demand = self.voice.channel_manager.peak_demand(),
            out_of_band_grants = self.voice.channel_manager.out_of_band_grants(),
            "trunked decode complete"
        );
        if let Some(warning) = dropped_calls_summary(
            &self.voice.channel_manager,
            self.config.max_voices.unwrap_or_default(),
        ) {
            tracing::warn!("{warning}");
        }
    }

    /// With `--quality`, report every channel's quality at the end of the
    /// run: `channel_quality` lines with `--json-output`, else a table on
    /// stderr.
    fn report_channel_quality(&mut self) {
        self.note_control_quality();
        let Some(tally) = self.quality.as_ref() else {
            return;
        };
        let idle_power = self.voice.channel_manager.idle_power();
        if !self.config.json_output {
            eprint!("{}", tally.summary_table(idle_power));
            return;
        }
        for channel in tally.channels(idle_power) {
            let line = json::channel_quality_line(&channel, tally.modulation());
            let _ = writeln!(self.out, "{line}");
        }
    }

    /// Take the control channel pipeline's symbol quality and, with
    /// `--quality`, add it to the tally for its frequency, with its
    /// carrier offset.
    fn note_control_quality(&mut self) {
        let symbols = self.cc.pipeline.take_symbol_quality();
        let offset_hz = self.cc.offset_hz();
        if let Some(tally) = self.quality.as_mut() {
            tally.note_control_symbols(self.cc.frequency, &symbols, offset_hz);
        }
    }
}

/// The end-of-run warning about calls dropped at the voice channel cap,
/// or `None` if none were.
fn dropped_calls_summary(channel_manager: &ChannelManager, max_voices: usize) -> Option<String> {
    let dropped_calls = channel_manager.dropped_calls();
    (dropped_calls > 0).then(|| {
        format!(
            "{dropped_calls} calls ({} grants) not decoded: --max-voices {max_voices} reached; \
             peak demand {} channels; raise it or use 0",
            channel_manager.dropped_grants(),
            channel_manager.peak_demand(),
        )
    })
}

/// Send an event to the sink, if there is one. Returns `false` if the sink
/// requested shutdown.
fn send<S: EventSink + ?Sized>(sink: Option<&mut S>, event: DecoderEvent) -> bool {
    sink.is_none_or(|sink| sink.handle(event))
}

// ---------------------------------------------------------------------------
// Voice event processing
// ---------------------------------------------------------------------------

/// Choose how IQ reaches voice threads for a sample source.
///
/// Regular files are decoded losslessly, so the output is deterministic.
/// A live SDR, or a FIFO or pipe fed in real time (#131), drops IQ for a
/// lagging voice thread rather than stall the writer.
fn iq_delivery_for(source: &SampleSource) -> IqDelivery {
    if source.reads_regular_file() {
        IqDelivery::Lossless
    } else {
        IqDelivery::DropWhenLagging
    }
}

/// Take released call stream inputs: voice events to stats and JSON
/// output, every input to the call stream, and ended calls' quality to
/// its report. The caller then hands the voice events and the call
/// events they made to the sink.
fn take_voice_events(
    voice: &mut VoiceCalls,
    voice_events: &[CallInput],
    stats: &mut TrunkStats,
    json_output: bool,
    out: &mut impl Write,
    mut quality: Option<&mut QualityTally>,
) {
    process_voice_events(voice_events, &voice.patches, stats, json_output, out);
    if !json_output && let Some(tally) = quality.as_deref_mut() {
        note_interval_quality(voice_events, tally);
    }
    voice.handle_call_inputs(voice_events);
    if voice.call_stream.has_ended_call_quality() {
        report_call_quality(
            &mut voice.call_stream,
            &voice.patches,
            quality,
            json_output,
            out,
        );
    }
}

/// Process voice channel events: count frames and emit JSON, labelled
/// with `patches`.
fn process_voice_events(
    voice_events: &[CallInput],
    patches: &PatchTable,
    stats: &mut TrunkStats,
    json_output: bool,
    out: &mut impl Write,
) {
    for voice_event in voice_events.iter().filter_map(CallInput::voice_event) {
        if matches!(voice_event.event, ReceiverEvent::VoiceFrame(_)) {
            stats.voice_frames += 1;
        }
        if json_output {
            emit_voice_event(voice_event, patches, out);
        }
    }
}

/// Count the quality of voice events in the stats interval.
fn note_interval_quality(voice_events: &[CallInput], tally: &mut QualityTally) {
    for voice_event in voice_events.iter().filter_map(CallInput::voice_event) {
        if let Some(quality) = &voice_event.quality {
            tally.note_voice_event(voice_event.frequency, quality);
        }
    }
}

/// Take the quality of the calls ended so far from the call stream and,
/// with `--quality`, add it to the tally and print a `call_quality` line
/// per call in JSON mode, labelled with `patches`.
fn report_call_quality(
    call_stream: &mut CallStream,
    patches: &PatchTable,
    mut quality: Option<&mut QualityTally>,
    json_output: bool,
    out: &mut impl Write,
) {
    for ended in call_stream.drain_call_quality() {
        let Some(tally) = quality.as_deref_mut() else {
            continue;
        };
        tally.note_ended_call(&ended);
        if json_output {
            let members = patches.members(ended.talkgroup);
            let line = json::call_quality_line(&ended, &members, tally.modulation());
            let _ = writeln!(out, "{line}");
        }
    }
}

/// Forward voice frames and their decoded audio to the event sink.
///
/// A frame of a transmission its voice thread counts as encrypted
/// ([`FrameQuality::encrypted`](crate::decode::quality::FrameQuality))
/// forwards no audio (#161). That vote has no grant to go on, so on late
/// entry the first frames before any vote still forward theirs; the call
/// stream's [`CallEvent::Audio`], which every server and recorder uses, is
/// the stream that is silent for every encrypted call.
///
/// Returns `false` if the sink requested shutdown.
fn forward_voice_events<S: EventSink + ?Sized>(
    voice_events: &[CallInput],
    sink: Option<&mut S>,
) -> bool {
    let Some(sink) = sink else {
        return true;
    };
    for voice_event in voice_events.iter().filter_map(CallInput::voice_event) {
        let ReceiverEvent::VoiceFrame(ref vf) = voice_event.event else {
            continue;
        };
        if !sink.handle(DecoderEvent::VoiceFrame(vf.clone())) {
            return false;
        }
        let encrypted = voice_event
            .quality
            .and_then(|quality| quality.frame)
            .is_some_and(|frame| frame.encrypted);
        if let Some(ref samples) = voice_event.audio
            && !encrypted
            && !sink.handle(DecoderEvent::AudioFrame {
                frequency: voice_event.frequency.hz(),
                talkgroup: voice_event.talkgroup.value(),
                source: voice_event.source.value(),
                samples: samples.clone(),
            })
        {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Voice calls
// ---------------------------------------------------------------------------

/// Voice channel pipelines and the consumers of their call lifecycle.
///
/// Grants, voice channel events and channel expiry all pass through here,
/// in sample order, to the call stream. The call stream alone decides call
/// boundaries; the recorder and the event sink consume its events.
struct VoiceCalls {
    /// Per-frequency voice channel pipelines.
    channel_manager: ChannelManager,
    /// Per-call audio recorder (present with `--output-dir`).
    recorder: Option<CallRecorder>,
    /// Call lifecycle tracking: the one source of call events.
    call_stream: CallStream,
    /// Call events not yet delivered (reused to avoid allocation).
    call_events: Vec<CallEvent>,
    /// Active supergroup patches, which label the calls on a supergroup
    /// (#174).
    patches: PatchTable,
    /// The investigate buffer, told of every call event, if on.
    investigate: Option<InvestigateHandle>,
    /// Plug-ins shown every call event (#176).
    processors: Vec<Box<dyn CallProcessor>>,
    /// What the call processors reported, not yet output (reused buffer).
    processor_events: Vec<ProcessorEvent>,
}

impl VoiceCalls {
    /// Build the channel manager and the recorder from the decoder config,
    /// and, when audio is decoded, the call processors that listen to it.
    /// Fails when the sample rate is not a multiple of the IF.
    fn new(
        config: &TrunkedDecoderConfig,
        iq_delivery: IqDelivery,
        passband: Passband,
    ) -> anyhow::Result<Self> {
        let manager_config = ChannelManagerConfig {
            center_frequency: Frequency::from_hz(config.center_frequency),
            sample_rate: config.sample_rate,
            call_timeout_seconds: config.call_timeout,
            nid_integrity: config.nid_integrity,
            modulation: config.modulation,
            decode_audio: config.decode_audio,
            max_channels: config.max_voices,
            iq_delivery,
            passband,
        };
        let mut channel_manager = ChannelManager::new(manager_config)?;
        if let Some(investigate) = &config.investigate {
            channel_manager.set_investigate(investigate.clone());
        }
        let recorder = config
            .output_dir
            .as_deref()
            .map(|dir| CallRecorder::new(dir, config.audio_format));
        let mut voice = Self::with_parts(channel_manager, recorder);
        voice.investigate = config.investigate.clone();
        if config.decode_audio {
            voice.processors.push(Box::new(ClearTheAirDetector::new()));
        }
        Ok(voice)
    }

    /// Assemble from an existing channel manager and recorder, with no
    /// call processors.
    fn with_parts(channel_manager: ChannelManager, recorder: Option<CallRecorder>) -> Self {
        Self {
            channel_manager,
            recorder,
            call_stream: CallStream::new(),
            call_events: Vec::new(),
            patches: PatchTable::new(),
            investigate: None,
            processors: Vec::new(),
            processor_events: Vec::new(),
        }
    }

    /// Spawn or refresh voice channels for a TSBK's grants, then start
    /// the matching calls, now or once the channel manager releases them
    /// after earlier voice (see [`ChannelManager::handle_grants`]).
    /// Non-grant TSBKs are ignored.
    fn handle_grants(&mut self, tsbk: &Tsbk, ident_table: &IdentTable) {
        let grants = voice_grants(tsbk, ident_table);
        for grant in self.channel_manager.handle_grants(&grants) {
            self.call_stream.handle_grant(grant, &mut self.call_events);
        }
    }

    /// Feed call stream inputs released by the channel manager to the call
    /// stream.
    fn handle_call_inputs(&mut self, inputs: &[CallInput]) {
        for input in inputs {
            self.call_stream.handle_input(input, &mut self.call_events);
        }
    }

    /// Whether there is nothing to hand on: no call events pending and no
    /// ended call's quality to report.
    fn is_idle(&self) -> bool {
        self.call_events.is_empty() && !self.call_stream.has_ended_call_quality()
    }

    /// End every open call (for shutdown).
    fn finish(&mut self) {
        self.call_stream.finish(&mut self.call_events);
    }

    /// Hand pending call events to the recorder and the call processors,
    /// then to the event sink, emptying the buffer. A call starting on a
    /// patched supergroup gets its patch's members.
    ///
    /// The recorder and the processors see every event, so each announced
    /// call is recorded with the boundaries it is served with. What the
    /// processors report waits in `processor_events`. The sink gets events
    /// until it asks to stop; the rest are dropped for it. `now` is the
    /// stream time the processors see. Returns `false` if the sink
    /// requested shutdown.
    fn deliver_call_events<S: EventSink + ?Sized>(
        &mut self,
        now: Duration,
        mut sink: Option<&mut S>,
    ) -> bool {
        let mut accepting = true;
        for mut event in self.call_events.drain(..) {
            if let CallEvent::Started(start) = &mut event {
                start.patched_talkgroups = self.patches.members(start.talkgroup);
            }
            if let Some(recorder) = self.recorder.as_mut()
                && let Some(completed) = recorder.handle_event(&event)
            {
                log_completed_recording(&completed);
            }
            if let Some(investigate) = &self.investigate {
                investigate.note_call(&event, self.channel_manager.sample_count());
            }
            for processor in &mut self.processors {
                processor.on_call_event(&event, now, &mut self.processor_events);
            }
            if accepting && let Some(sink) = sink.as_deref_mut() {
                accepting = sink.handle(DecoderEvent::Call(event));
            }
        }
        accepting
    }

    /// Let the call processors act on the time passed, up to `now`.
    fn tick_processors(&mut self, now: Duration) {
        for processor in &mut self.processors {
            processor.tick(now, &mut self.processor_events);
        }
    }

    /// End every call processor's states at `now` (for shutdown).
    fn finish_processors(&mut self, now: Duration) {
        for processor in &mut self.processors {
            processor.finish(now, &mut self.processor_events);
        }
    }

    /// Print a JSON line (in JSON mode) and send the sink an event for
    /// each call processor report since the last, emptying the buffer.
    /// Returns `false` if the sink requested shutdown.
    fn report_processor_events<S: EventSink + ?Sized>(
        &mut self,
        json_output: bool,
        out: &mut impl Write,
        mut sink: Option<&mut S>,
    ) -> bool {
        let mut accepting = true;
        for event in self.processor_events.drain(..) {
            let ProcessorEvent::ClearTheAir(event) = event;
            if json_output {
                let _ = writeln!(out, "{}", json::clear_the_air_line(&event));
            }
            accepting = accepting && send(sink.as_deref_mut(), DecoderEvent::ClearTheAir(event));
        }
        accepting
    }
}

// ---------------------------------------------------------------------------
// Stats reporting
// ---------------------------------------------------------------------------

/// Compute IQ power, build a stats snapshot, and print a report line.
fn report_stats(
    stats: &mut TrunkStats,
    elapsed_seconds: u64,
    tsbk_count: u64,
    channel_manager: &ChannelManager,
    cc_offset_hz: Option<f64>,
    sdr_handles: Option<&SdrStatsHandles>,
    quality: Option<String>,
) {
    let avg_power = if stats.iq_power_count > 0 {
        (stats.iq_power_sum / stats.iq_power_count as f64) as f32
    } else {
        0.0
    };
    let iq_power_db = if avg_power > 0.0 {
        10.0 * avg_power.log10()
    } else {
        -100.0
    };
    let snap = StatsSnapshot {
        elapsed_seconds,
        tsbk_count,
        active_voices: channel_manager.active_channel_count(),
        cc_offset_hz,
        expired_timeout: channel_manager.expired_timeout(),
        expired_no_carrier: channel_manager.expired_no_carrier(),
        dropped_calls: channel_manager.dropped_calls(),
        dropped_iq_batches: channel_manager.dropped_iq_batches(),
        late_voice_events: channel_manager.late_voice_events(),
        sdr_stats: sdr_handles.map(|h| h.snapshot()),
        iq_power_db,
        quality,
    };
    stats.iq_power_sum = 0.0;
    stats.iq_power_count = 0;
    stats.report(&snap, &mut std::io::stderr());
}

// ---------------------------------------------------------------------------
// CC event handling (trunked mode)
// ---------------------------------------------------------------------------

/// Process a TSBK: update the ident table, then hand any voice grants
/// to the voice channels, call stream and recorder.
fn process_tsbk(
    ident_table: &mut IdentTable,
    tsbk_count: &mut u64,
    voice: &mut VoiceCalls,
    tsbk: &Tsbk,
) {
    if matches!(tsbk.payload, TsbkPayload::IdentifierUpdate { .. }) {
        ident_table.update(tsbk);
    }
    voice.handle_grants(tsbk, ident_table);
    *tsbk_count += 1;
}

/// Log metadata for a completed call recording.
fn log_completed_recording(recording: &CompletedRecording) {
    tracing::info!(
        call_id = recording.id.value(),
        talkgroup = %recording.talkgroup,
        source = ?recording.source.map(|source| source.value()),
        frequency = %recording.frequency,
        frame_count = recording.frame_count,
        end_reason = ?recording.end_reason,
        audio_file = ?recording.audio_file,
        encrypted = recording.encrypted,
        "call recording completed"
    );
}

/// Emit a voice channel event as a JSON line with call context, which
/// lists the members of the channel's patch if its talkgroup is a patched
/// supergroup.
fn emit_voice_event(voice_event: &VoiceChannelEvent, patches: &PatchTable, out: &mut impl Write) {
    let nac = voice_event.nac;
    let tg = voice_event.talkgroup;
    let context = || {
        json::CallContext::new(
            voice_event.frequency,
            tg,
            voice_event.source,
            &patches.members(tg),
        )
    };

    match &voice_event.event {
        ReceiverEvent::VoiceFrame(vf) => {
            let line = json::voice_frame_with_context(nac, vf, context());
            let _ = writeln!(out, "{line}");
        }
        ReceiverEvent::LinkControl(lc) => {
            let line = json::link_control_with_context(nac, lc, context());
            let _ = writeln!(out, "{line}");
        }
        ReceiverEvent::CryptoControl(cc) => {
            let line = json::crypto_control_with_context(nac, cc, context());
            let _ = writeln!(out, "{line}");
        }
        ReceiverEvent::VoiceHeader(hdr) => {
            let line = json::voice_header_with_context(nac, hdr, context());
            let _ = writeln!(out, "{line}");
        }
        ReceiverEvent::DataFragment(frag) => {
            let line = json::data_fragment_with_context(nac, *frag, context());
            let _ = writeln!(out, "{line}");
        }
        ReceiverEvent::Nid(nid) => {
            tracing::debug!(
                frequency = %voice_event.frequency,
                talkgroup = %voice_event.talkgroup,
                nac = %nid.access_code,
                duid = ?nid.data_unit,
                "voice channel NID"
            );
        }
        ReceiverEvent::Tsbk(_) => {
            // Voice channels shouldn't produce TSBKs; ignore.
        }
        ReceiverEvent::Error(err) => {
            tracing::debug!(
                frequency = %voice_event.frequency,
                error = %err,
                "voice channel decode error"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Stats reporting
// ---------------------------------------------------------------------------

/// Periodic stats counters for the trunked decoder.
///
/// Accumulates event counts between stats report intervals. The `prev_*`
/// fields track totals at the last report so deltas can be computed.
struct TrunkStats {
    /// CC sync detections since last report.
    cc_syncs: u64,
    /// Voice frames decoded since last report.
    voice_frames: u64,
    /// Total TSBKs at last report (for computing delta).
    prev_tsbk_count: u64,
    /// Total expired-timeout at last report.
    prev_expired_timeout: u64,
    /// Total expired-no-carrier at last report.
    prev_expired_no_carrier: u64,
    /// Total calls dropped at the voice channel cap at last report.
    prev_dropped_calls: u64,
    /// Total IQ blocks dropped for lagging voice threads at last report.
    prev_dropped_iq_batches: u64,
    /// Total voice events released too late to order at last report.
    prev_late_voice_events: u64,
    /// Total SDR chunks at last report (for computing delta).
    prev_sdr_chunks: u64,
    /// Accumulated raw IQ power (|sample|^2) over interval.
    iq_power_sum: f64,
    /// Number of samples accumulated for power measurement.
    iq_power_count: u64,
}

/// Snapshot of current decoder state for stats reporting.
struct StatsSnapshot {
    elapsed_seconds: u64,
    tsbk_count: u64,
    active_voices: usize,
    /// The control channel's carrier offset in hertz, once known.
    cc_offset_hz: Option<f64>,
    expired_timeout: u64,
    expired_no_carrier: u64,
    /// Calls dropped at the voice channel cap so far.
    dropped_calls: u64,
    /// IQ blocks dropped for lagging voice threads so far (live only).
    dropped_iq_batches: u64,
    /// Voice events that arrived after their sample was released (live
    /// only).
    late_voice_events: u64,
    /// `(chunk_count, overflow_count)` from the SDR reader thread, if live.
    sdr_stats: Option<(u64, u64)>,
    /// Average raw IQ power (|sample|^2) over this interval.
    iq_power_db: f32,
    /// The interval's voice quality suffix, with `--quality`.
    quality: Option<String>,
}

impl TrunkStats {
    fn new() -> Self {
        Self {
            cc_syncs: 0,
            voice_frames: 0,
            prev_tsbk_count: 0,
            prev_expired_timeout: 0,
            prev_expired_no_carrier: 0,
            prev_dropped_calls: 0,
            prev_dropped_iq_batches: 0,
            prev_late_voice_events: 0,
            prev_sdr_chunks: 0,
            iq_power_sum: 0.0,
            iq_power_count: 0,
        }
    }

    /// Print a stats line and reset interval counters.
    fn report(&mut self, snap: &StatsSnapshot, out: &mut impl Write) {
        let tsbk_delta = snap.tsbk_count - self.prev_tsbk_count;
        let expired_delta = (snap.expired_timeout - self.prev_expired_timeout)
            + (snap.expired_no_carrier - self.prev_expired_no_carrier);
        let no_carrier_delta = snap.expired_no_carrier - self.prev_expired_no_carrier;

        // Base stats line.
        let _ = write!(
            out,
            "[{:>4}s] tsbks={} (+{}) voices={} frames={} cc_syncs={} \
             cc_offset={} iq_power={:.1}dB expired={} (no_carrier={})",
            snap.elapsed_seconds,
            snap.tsbk_count,
            tsbk_delta,
            snap.active_voices,
            self.voice_frames,
            self.cc_syncs,
            snap.cc_offset_hz
                .map_or_else(|| "-".to_string(), |hz| format!("{hz:.1}Hz")),
            snap.iq_power_db,
            expired_delta,
            no_carrier_delta,
        );

        // Append SDR reader thread stats when running live.
        if let Some((chunks, overflows)) = snap.sdr_stats {
            let chunk_delta = chunks - self.prev_sdr_chunks;
            let _ = write!(
                out,
                " sdr_chunks={chunks} (+{chunk_delta}) overflows={overflows}"
            );
            self.prev_sdr_chunks = chunks;
        }

        // Losses, each only once there are any, so a run without them
        // prints the same line as before (#141).
        write_count_if_any(
            out,
            "dropped_calls",
            snap.dropped_calls,
            &mut self.prev_dropped_calls,
        );
        write_count_if_any(
            out,
            "dropped_iq_batches",
            snap.dropped_iq_batches,
            &mut self.prev_dropped_iq_batches,
        );
        write_count_if_any(
            out,
            "late_voice_events",
            snap.late_voice_events,
            &mut self.prev_late_voice_events,
        );
        let _ = writeln!(out, "{}", snap.quality.as_deref().unwrap_or_default());

        // Reset interval counters.
        self.cc_syncs = 0;
        self.voice_frames = 0;
        self.prev_tsbk_count = snap.tsbk_count;
        self.prev_expired_timeout = snap.expired_timeout;
        self.prev_expired_no_carrier = snap.expired_no_carrier;
    }
}

/// Append ` name=total (+delta)` once `total` is above zero, the delta
/// since `previous`, which becomes `total`.
fn write_count_if_any(out: &mut impl Write, name: &str, total: u64, previous: &mut u64) {
    if total > 0 {
        let _ = write!(out, " {name}={total} (+{})", total - *previous);
    }
    *previous = total;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_processor::{ClearTheAirChange, ClearTheAirEvent};
    use crate::call_stream::CallStart;
    use crate::call_tracker::EndReason;
    use crate::decode::cc_follow::CcAcquired;
    use crate::decode::quality::{EventQuality, FrameQuality};
    use crate::p25::nid::{DataUnit, NetworkId};
    use crate::p25::service_options::ServiceOptions;
    use crate::p25::tsbk::{TsbkHeader, TsbkOpcode};
    use crate::p25::types::{ChannelNumber, Nac, SourceId, TalkgroupId};
    use crate::p25::voice::control::LinkControlFields;
    use crate::p25::voice::frame::VoiceFrame;
    use crate::p25::voice::header::VoiceHeaderFields;
    use crate::params::ReceiverParams;
    use crate::vocoder::FrameClass;
    use num_complex::Complex;

    /// Channel 0x6009 resolves to this in-band frequency.
    const IN_BAND_HZ: u64 = 851_062_500;
    /// Channel 0x600A resolves to this in-band frequency.
    const SECOND_IN_BAND_HZ: u64 = 851_068_750;
    /// Channel 0x6300 (855.806 MHz) is outside the 2.4 MS/s capture.
    const OUT_OF_BAND_CHANNEL: u16 = 0x6300;
    /// Identifier 5 is not in the test ident table.
    const UNRESOLVABLE_CHANNEL: u16 = 0x5009;

    fn manager_config() -> ChannelManagerConfig {
        ChannelManagerConfig {
            center_frequency: Frequency::from_hz(852_000_000),
            sample_rate: 2_400_000,
            call_timeout_seconds: 3.0,
            modulation: pipeline::Modulation::Cqpsk,
            nid_integrity: NidIntegrityPolicy::default(),
            decode_audio: false,
            max_channels: None,
            iq_delivery: IqDelivery::Lossless,
            passband: Passband::Flat,
        }
    }

    fn ident_table() -> IdentTable {
        let mut table = IdentTable::new();
        table.update(&tsbk(
            TsbkOpcode::IdentifierUpdate,
            TsbkPayload::IdentifierUpdate {
                identifier: 6,
                bandwidth: Some(12_500),
                transmit_offset: Some(-45_000_000),
                channel_spacing: 6_250,
                base_frequency: 851_006_250,
                channel_type: None,
            },
        ));
        table
    }

    fn tsbk(opcode: TsbkOpcode, payload: TsbkPayload) -> Tsbk {
        Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                opcode,
                manufacturer_id: 0,
            },
            payload,
        }
    }

    fn grant(channel: u16, talkgroup: u16, source: u32) -> Tsbk {
        tsbk(
            TsbkOpcode::GroupVoiceChannelGrant,
            TsbkPayload::GroupVoiceChannelGrant {
                service_options: ServiceOptions::new(0x04),
                channel: ChannelNumber::new(channel),
                talkgroup: TalkgroupId::new(talkgroup),
                source: SourceId::new(source),
            },
        )
    }

    fn grant_update(channel_a: u16, talkgroup_a: u16, channel_b: u16, talkgroup_b: u16) -> Tsbk {
        tsbk(
            TsbkOpcode::GroupVoiceChannelGrantUpdate,
            TsbkPayload::GroupVoiceChannelGrantUpdate {
                channel_a: ChannelNumber::new(channel_a),
                talkgroup_a: TalkgroupId::new(talkgroup_a),
                channel_b: ChannelNumber::new(channel_b),
                talkgroup_b: TalkgroupId::new(talkgroup_b),
            },
        )
    }

    /// An explicit grant update on `channel` with implicit Channel (R).
    fn grant_update_explicit(channel: u16, talkgroup: u16) -> Tsbk {
        tsbk(
            TsbkOpcode::GroupVoiceChannelGrantUpdateExplicit,
            TsbkPayload::GroupVoiceChannelGrantUpdateExplicit {
                service_options: ServiceOptions::new(0x04),
                transmit_channel: ChannelNumber::new(channel),
                receive_channel: ChannelNumber::IMPLICIT,
                talkgroup: TalkgroupId::new(talkgroup),
            },
        )
    }

    fn voice_event(event: ReceiverEvent, audio: Option<Vec<f32>>) -> CallInput {
        CallInput::Voice(VoiceChannelEvent {
            frequency: Frequency::from_hz(IN_BAND_HZ),
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(0),
            nac: Nac::new(0x5FC),
            event,
            audio,
            quality: None,
        })
    }

    fn frame_with_audio() -> CallInput {
        let frame = VoiceFrame {
            chunks: [0; 8],
            errors: [0; 7],
        };
        voice_event(ReceiverEvent::VoiceFrame(frame), Some(vec![0.5; 160]))
    }

    fn terminator() -> CallInput {
        let nid = NetworkId {
            access_code: Nac::new(0x5FC),
            data_unit: DataUnit::VoiceSimpleTerminator,
            integrity_ok: true,
        };
        voice_event(ReceiverEvent::Nid(nid), None)
    }

    /// A voice header (HDU) naming `algorithm`.
    fn header(algorithm: u8) -> CallInput {
        let mut bytes = [0u8; 15];
        bytes[10] = algorithm;
        voice_event(
            ReceiverEvent::VoiceHeader(VoiceHeaderFields::new(bytes)),
            None,
        )
    }

    /// The header of a clear transmission (ALGID 0x80, TIA-102.AABF).
    fn clear_header() -> CallInput {
        header(0x80)
    }

    /// A standard Group Voice Channel User link control.
    fn link_control(talkgroup: u16, source: u32) -> CallInput {
        let [_, s2, s1, s0] = source.to_be_bytes();
        let [t1, t0] = talkgroup.to_be_bytes();
        let lc = LinkControlFields::new([0x00, 0x00, 0, 0, t1, t0, s2, s1, s0]);
        voice_event(ReceiverEvent::LinkControl(lc), None)
    }

    /// A sink that keeps call events and can refuse after a limit.
    struct CollectingSink {
        calls: Vec<CallEvent>,
        /// Clear-the-air events, by name.
        clear_the_air: Vec<&'static str>,
        accept_limit: usize,
        /// Control channel events, as "acquired <Hz>" or "lost <Hz>".
        control_channel: Vec<String>,
    }

    impl CollectingSink {
        fn new() -> Self {
            Self {
                calls: Vec::new(),
                clear_the_air: Vec::new(),
                accept_limit: usize::MAX,
                control_channel: Vec::new(),
            }
        }
    }

    impl EventSink for CollectingSink {
        fn handle(&mut self, event: DecoderEvent) -> bool {
            match event {
                DecoderEvent::Call(call) => self.calls.push(call),
                DecoderEvent::ClearTheAir(event) => self.clear_the_air.push(event.name()),
                DecoderEvent::CcAcquired(acquired) => self
                    .control_channel
                    .push(format!("acquired {}", acquired.frequency.hz())),
                DecoderEvent::CcLost(lost) => self
                    .control_channel
                    .push(format!("lost {}", lost.frequency.hz())),
                _ => {}
            }
            self.calls.len() < self.accept_limit
        }
    }

    #[test]
    fn grant_not_spawned_does_not_create_call() {
        let table = ident_table();
        let mut config = manager_config();
        config.max_channels = Some(0);
        let mut capped = VoiceCalls::with_parts(ChannelManager::new(config).unwrap(), None);
        capped.handle_grants(&grant(0x6009, 100, 1), &table);
        assert_eq!(capped.call_stream.active_call_count(), 0, "over the cap");

        let mut voice =
            VoiceCalls::with_parts(ChannelManager::new(manager_config()).unwrap(), None);
        voice.handle_grants(&grant(OUT_OF_BAND_CHANNEL, 100, 1), &table);
        assert_eq!(voice.call_stream.active_call_count(), 0, "out of band");

        voice.handle_grants(&grant(0x6009, 100, 1), &table);
        assert_eq!(voice.call_stream.active_call_count(), 1, "spawned channel");
    }

    #[test]
    fn grants_start_calls_on_every_resolvable_channel() {
        let table = ident_table();
        let mut voice =
            VoiceCalls::with_parts(ChannelManager::new(manager_config()).unwrap(), None);
        voice.handle_grants(&grant(UNRESOLVABLE_CHANNEL, 100, 1), &table);
        assert_eq!(voice.call_stream.active_call_count(), 0, "unresolvable");

        voice.handle_grants(&grant_update(0x6009, 100, 0x600A, 200), &table);

        assert_eq!(voice.call_stream.active_call_count(), 2);
        for hz in [IN_BAND_HZ, SECOND_IN_BAND_HZ] {
            assert!(
                voice
                    .channel_manager
                    .is_channel_active(Frequency::from_hz(hz))
            );
        }
    }

    #[test]
    fn call_events_order_start_audio_end() {
        let table = ident_table();
        let mut voice =
            VoiceCalls::with_parts(ChannelManager::new(manager_config()).unwrap(), None);
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.handle_call_inputs(&[frame_with_audio(), frame_with_audio(), terminator()]);

        let mut sink = CollectingSink::new();
        assert!(voice.deliver_call_events(Duration::ZERO, Some(&mut sink)));

        assert!(voice.call_events.is_empty(), "forwarded events are drained");
        let [
            CallEvent::Started(start),
            CallEvent::Audio(first),
            CallEvent::Audio(second),
            CallEvent::Ended(end),
        ] = sink.calls.as_slice()
        else {
            panic!("expected Started, Audio, Audio, Ended: {:?}", sink.calls);
        };
        assert_eq!([first.id, second.id, end.id], [start.id; 3]);
        assert_eq!((first.sequence, second.sequence), (0, 1));
        assert_eq!(end.reason, EndReason::SimpleTerminator);
    }

    #[test]
    fn link_control_source_reaches_sink_as_update() {
        let table = ident_table();
        let mut voice =
            VoiceCalls::with_parts(ChannelManager::new(manager_config()).unwrap(), None);
        voice.handle_grants(&grant_update_explicit(0x6009, 100), &table);
        voice.handle_call_inputs(&[frame_with_audio(), link_control(100, 55)]);

        let mut sink = CollectingSink::new();
        assert!(voice.deliver_call_events(Duration::ZERO, Some(&mut sink)));

        let [
            CallEvent::Started(start),
            CallEvent::Audio(_),
            CallEvent::Updated(update),
        ] = sink.calls.as_slice()
        else {
            panic!("expected Started, Audio, Updated: {:?}", sink.calls);
        };
        assert_eq!(start.source, None, "grant updates carry no source");
        assert_eq!(update.id, start.id);
        assert_eq!(update.source, Some(SourceId::new(55)));
    }

    #[test]
    fn deliver_call_events_stops_when_sink_shuts_down() {
        let table = ident_table();
        let mut voice =
            VoiceCalls::with_parts(ChannelManager::new(manager_config()).unwrap(), None);
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.handle_call_inputs(&[frame_with_audio(), frame_with_audio()]);

        let mut sink = CollectingSink::new();
        sink.accept_limit = 1;
        assert!(!voice.deliver_call_events(Duration::ZERO, Some(&mut sink)));
        assert_eq!(sink.calls.len(), 1);
        assert!(voice.call_events.is_empty(), "the rest are dropped");
    }

    #[test]
    fn deliver_call_events_without_sink_discards() {
        let table = ident_table();
        let mut voice =
            VoiceCalls::with_parts(ChannelManager::new(manager_config()).unwrap(), None);
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.handle_call_inputs(&[frame_with_audio()]);

        assert!(voice.deliver_call_events::<CollectingSink>(Duration::ZERO, None));
        assert!(voice.call_events.is_empty());
    }

    /// A call processor that reports each call's end as an alert start,
    /// and each tick and the finish as an alert end.
    struct EndsAsAlerts;

    impl EndsAsAlerts {
        fn alert(started: bool, now: Duration) -> ProcessorEvent {
            let change = ClearTheAirChange {
                talkgroup: TalkgroupId::new(100),
                beeps: 1,
                stream_time: now,
            };
            ProcessorEvent::ClearTheAir(if started {
                ClearTheAirEvent::Started(change)
            } else {
                ClearTheAirEvent::Ended(change)
            })
        }
    }

    impl CallProcessor for EndsAsAlerts {
        fn on_call_event(
            &mut self,
            event: &CallEvent,
            now: Duration,
            out: &mut Vec<ProcessorEvent>,
        ) {
            if matches!(event, CallEvent::Ended(_)) {
                out.push(Self::alert(true, now));
            }
        }

        fn tick(&mut self, now: Duration, out: &mut Vec<ProcessorEvent>) {
            out.push(Self::alert(false, now));
        }

        fn finish(&mut self, now: Duration, out: &mut Vec<ProcessorEvent>) {
            out.push(Self::alert(false, now));
        }
    }

    /// Voice calls with the [`EndsAsAlerts`] processor and one call on
    /// talkgroup 100 delivered up to its end.
    fn voice_with_processor() -> VoiceCalls {
        let table = ident_table();
        let mut voice =
            VoiceCalls::with_parts(ChannelManager::new(manager_config()).unwrap(), None);
        voice.processors.push(Box::new(EndsAsAlerts));
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.handle_call_inputs(&[frame_with_audio(), terminator()]);
        voice
    }

    #[test]
    fn processors_see_call_events_and_their_reports_are_output() {
        let mut voice = voice_with_processor();
        let mut sink = CollectingSink::new();
        assert!(voice.deliver_call_events(Duration::ZERO, Some(&mut sink)));
        assert_eq!(sink.calls.len(), 3, "the call is delivered unchanged");

        let mut out = Vec::new();
        assert!(voice.report_processor_events(true, &mut out, Some(&mut sink)));
        assert_eq!(sink.clear_the_air, ["clear_the_air_started"]);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "{\"type\":\"clear_the_air_started\",\"talkgroup\":100,\"beeps\":1,\
             \"stream_seconds\":0.0}\n"
        );
        assert!(voice.processor_events.is_empty(), "reported once");

        voice.tick_processors(Duration::ZERO);
        voice.finish_processors(Duration::ZERO);
        let mut out = Vec::new();
        assert!(voice.report_processor_events(false, &mut out, Some(&mut sink)));
        assert!(out.is_empty(), "no JSON lines outside JSON mode");
        assert_eq!(
            sink.clear_the_air,
            [
                "clear_the_air_started",
                "clear_the_air_ended",
                "clear_the_air_ended"
            ]
        );
    }

    #[test]
    fn processors_see_events_the_sink_refused_and_still_print() {
        let mut voice = voice_with_processor();
        let mut sink = CollectingSink::new();
        sink.accept_limit = 1;
        assert!(!voice.deliver_call_events(Duration::ZERO, Some(&mut sink)));
        let mut out = Vec::new();
        assert!(voice.report_processor_events::<CollectingSink>(true, &mut out, None));
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("clear_the_air_started")
        );
    }

    #[test]
    fn the_detector_hears_a_beep_through_voice_calls() {
        let table = ident_table();
        let mut voice =
            VoiceCalls::with_parts(ChannelManager::new(manager_config()).unwrap(), None);
        voice.processors.push(Box::new(ClearTheAirDetector::new()));
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        let frame = VoiceFrame {
            chunks: [0; 8],
            errors: [0; 7],
        };
        let mut inputs: Vec<CallInput> =
            crate::call_processor::clear_the_air::fixture::beep_audio()
                .into_iter()
                .map(|block| voice_event(ReceiverEvent::VoiceFrame(frame.clone()), Some(block)))
                .collect();
        inputs.push(terminator());
        voice.handle_call_inputs(&inputs);

        let mut sink = CollectingSink::new();
        let now = Duration::from_secs(7);
        assert!(voice.deliver_call_events(now, Some(&mut sink)));
        let mut out = Vec::new();
        assert!(voice.report_processor_events(true, &mut out, Some(&mut sink)));
        assert_eq!(sink.clear_the_air, ["clear_the_air_started"]);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "{\"type\":\"clear_the_air_started\",\"talkgroup\":100,\"beeps\":1,\
             \"stream_seconds\":7.0}\n"
        );
    }

    /// A call processor that notes the time of each tick.
    struct TickTimes(std::rc::Rc<std::cell::RefCell<Vec<Duration>>>);

    impl CallProcessor for TickTimes {
        fn on_call_event(&mut self, _: &CallEvent, _: Duration, _: &mut Vec<ProcessorEvent>) {}

        fn tick(&mut self, now: Duration, _: &mut Vec<ProcessorEvent>) {
            self.0.borrow_mut().push(now);
        }

        fn finish(&mut self, _: Duration, _: &mut Vec<ProcessorEvent>) {}
    }

    #[test]
    fn the_decoder_ticks_processors_each_block_on_the_stream_clock() {
        let config = decoder_config(None);
        let mut decoder = capped_decoder(&config);
        let ticks = std::rc::Rc::default();
        decoder
            .voice
            .processors
            .push(Box::new(TickTimes(std::rc::Rc::clone(&ticks))));
        // 20 ms of signal: several channelizer blocks.
        for _ in 0..config.sample_rate / 50 {
            let fed = decoder.process_sample(Complex::new(0.0, 0.0), None::<&mut CollectingSink>);
            assert!(fed.unwrap());
        }
        let ticks = ticks.borrow();
        assert!(ticks.len() >= 2, "ticked {} times", ticks.len());
        assert!(ticks.windows(2).all(|pair| pair[0] < pair[1]), "{ticks:?}");
        let last = *ticks.last().unwrap();
        assert!(last > Duration::ZERO && last <= decoder.stream_time());
    }

    #[test]
    fn processors_listen_only_when_audio_is_decoded() {
        let config = |decode_audio| TrunkedDecoderConfig {
            decode_audio,
            ..decoder_config(None)
        };
        let processors = |decode_audio| {
            VoiceCalls::new(&config(decode_audio), IqDelivery::Lossless, Passband::Flat)
                .unwrap()
                .processors
                .len()
        };
        assert_eq!((processors(true), processors(false)), (1, 0));
    }

    #[test]
    fn shutdown_ends_open_calls_through_voice_calls() {
        let table = ident_table();
        let mut voice =
            VoiceCalls::with_parts(ChannelManager::new(manager_config()).unwrap(), None);
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.handle_call_inputs(&[frame_with_audio()]);
        voice.finish();

        let ended = voice
            .call_events
            .iter()
            .filter(|e| matches!(e, CallEvent::Ended(end) if end.reason == EndReason::Timeout))
            .count();
        assert_eq!(ended, 1);
    }

    /// Voice calls with a WAV recorder writing into `dir`.
    fn recording_voice(dir: &std::path::Path, config: ChannelManagerConfig) -> VoiceCalls {
        let recorder = CallRecorder::new(dir, AudioFormat::Wav);
        VoiceCalls::with_parts(ChannelManager::new(config).unwrap(), Some(recorder))
    }

    /// Recording file names in `dir`, sorted.
    fn recording_names(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn recordings_follow_served_calls() {
        let dir = tempfile::tempdir().unwrap();
        let table = ident_table();
        let mut voice = recording_voice(dir.path(), manager_config());
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.handle_call_inputs(&[frame_with_audio(), frame_with_audio(), terminator()]);
        // Hang-time voice on the same talkgroup is a second call.
        voice.handle_call_inputs(&[clear_header(), frame_with_audio(), terminator()]);

        let mut sink = CollectingSink::new();
        assert!(voice.deliver_call_events(Duration::ZERO, Some(&mut sink)));

        let served: Vec<(u64, u32)> = sink
            .calls
            .iter()
            .filter_map(|event| match event {
                CallEvent::Ended(end) => Some((end.id.value(), end.frame_count)),
                _ => None,
            })
            .collect();
        assert_eq!(served, [(1, 2), (2, 1)]);
        assert_eq!(recording_names(dir.path()), ["100_1.wav", "100_2.wav"]);
        assert_eq!(recorder_of(&voice).active_recording_count(), 0);
    }

    #[test]
    fn encrypted_call_is_served_and_recorded_without_audio() {
        let dir = tempfile::tempdir().unwrap();
        let table = ident_table();
        let mut voice = recording_voice(dir.path(), manager_config());
        let encrypted_grant = tsbk(
            TsbkOpcode::GroupVoiceChannelGrant,
            TsbkPayload::GroupVoiceChannelGrant {
                service_options: ServiceOptions::new(0x44),
                channel: ChannelNumber::new(0x6009),
                talkgroup: TalkgroupId::new(100),
                source: SourceId::new(1001),
            },
        );
        voice.handle_grants(&encrypted_grant, &table);
        voice.handle_call_inputs(&[
            header(0x84),
            frame_with_audio(),
            frame_with_audio(),
            terminator(),
        ]);

        let mut sink = CollectingSink::new();
        assert!(voice.deliver_call_events(Duration::ZERO, Some(&mut sink)));

        let [CallEvent::Started(start), CallEvent::Ended(end)] = sink.calls.as_slice() else {
            panic!("expected Started, Ended and no audio: {:?}", sink.calls);
        };
        assert!(start.encrypted && end.encrypted);
        assert_eq!(end.frame_count, 2, "the frames still count");
        assert!(recording_names(dir.path()).is_empty(), "no audio file");
    }

    #[test]
    fn displaced_call_recording_ends_with_the_call() {
        let dir = tempfile::tempdir().unwrap();
        let table = ident_table();
        let mut voice = recording_voice(dir.path(), manager_config());
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.handle_call_inputs(&[frame_with_audio()]);
        voice.handle_grants(&grant(0x6009, 200, 7), &table);
        voice.handle_call_inputs(&[frame_with_audio()]);

        assert!(voice.deliver_call_events::<CollectingSink>(Duration::ZERO, None));

        assert_eq!(recording_names(dir.path()), ["100_1.wav", "200_2.wav"]);
        assert_eq!(recorder_of(&voice).active_recording_count(), 1, "200 open");
    }

    #[test]
    fn recording_ends_when_channel_expires() {
        let dir = tempfile::tempdir().unwrap();
        let table = ident_table();
        let mut config = manager_config();
        config.call_timeout_seconds = 0.02; // 48000 samples, under one sync interval
        let mut voice = recording_voice(dir.path(), config);
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.handle_call_inputs(&[frame_with_audio()]);
        assert!(voice.deliver_call_events::<CollectingSink>(Duration::ZERO, None));
        assert_eq!(recorder_of(&voice).active_recording_count(), 1);

        let mut sink = CollectingSink::new();
        let mut inputs = Vec::new();
        for _ in 0..crate::channel_manager::SYNC_INTERVAL_SAMPLES {
            inputs.clear();
            voice
                .channel_manager
                .process_sample(Complex::new(0.0, 0.0), &mut inputs);
            voice.handle_call_inputs(&inputs);
            assert!(voice.deliver_call_events(Duration::ZERO, Some(&mut sink)));
        }

        assert_eq!(recorder_of(&voice).active_recording_count(), 0);
        let ends: Vec<EndReason> = sink
            .calls
            .iter()
            .filter_map(|e| match e {
                CallEvent::Ended(end) => Some(end.reason),
                _ => None,
            })
            .collect();
        assert_eq!(ends, [EndReason::Timeout]);
        assert_eq!(recording_names(dir.path()), ["100_1.wav"]);
    }

    #[test]
    fn recorder_sees_events_the_sink_refused() {
        let dir = tempfile::tempdir().unwrap();
        let table = ident_table();
        let mut voice = recording_voice(dir.path(), manager_config());
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.handle_call_inputs(&[frame_with_audio(), terminator()]);

        let mut sink = CollectingSink::new();
        sink.accept_limit = 1;
        assert!(!voice.deliver_call_events(Duration::ZERO, Some(&mut sink)));

        assert_eq!(sink.calls.len(), 1, "only the start was accepted");
        assert_eq!(recorder_of(&voice).active_recording_count(), 0, "ended");
        assert_eq!(recording_names(dir.path()), ["100_1.wav"]);
    }

    fn recorder_of(voice: &VoiceCalls) -> &CallRecorder {
        voice.recorder.as_ref().unwrap()
    }

    /// Decoder config matching `manager_config`, recording into
    /// `output_dir` when given.
    fn decoder_config(output_dir: Option<&std::path::Path>) -> TrunkedDecoderConfig {
        let channels = manager_config();
        TrunkedDecoderConfig {
            sample_rate: channels.sample_rate,
            center_frequency: channels.center_frequency.hz(),
            cc_offset_hz: 0.0,
            modulation: channels.modulation,
            nid_integrity: channels.nid_integrity,
            call_timeout: channels.call_timeout_seconds,
            decode_audio: false,
            output_dir: output_dir.map(std::path::Path::to_path_buf),
            audio_format: AudioFormat::Wav,
            max_voices: None,
            json_output: false,
            heartbeat_seconds: 0,
            control_channels: Vec::new(),
            realtime: false,
            investigate: None,
            signal: None,
        }
    }

    /// A decoder writing to a buffer, with one call announced on the
    /// in-band channel and its first audio pending delivery.
    fn decoder_with_call(config: &TrunkedDecoderConfig) -> TrunkedDecoder<'_, Vec<u8>> {
        let mut decoder = TrunkedDecoder::new(
            config,
            IqDelivery::Lossless,
            Passband::Flat,
            None,
            Vec::new(),
        )
        .unwrap();
        decoder
            .voice
            .handle_grants(&grant(0x6009, 100, 4242), &ident_table());
        decoder.voice.handle_call_inputs(&[frame_with_audio()]);
        decoder
    }

    fn silence(samples: usize) -> impl Iterator<Item = Complex<f32>> {
        std::iter::repeat_n(Complex::new(0.0, 0.0), samples)
    }

    /// The call events a sink received, one compact string each.
    fn call_kinds(sink: &CollectingSink) -> Vec<String> {
        sink.calls
            .iter()
            .map(|event| match event {
                CallEvent::Started(start) => format!("start {}", start.id.value()),
                CallEvent::Audio(audio) => format!("audio {}", audio.id.value()),
                CallEvent::Updated(update) => format!("update {}", update.id.value()),
                CallEvent::Ended(end) => format!("end {} {:?}", end.id.value(), end.reason),
            })
            .collect()
    }

    /// A second control channel candidate, 100 kHz above the center.
    const ALTERNATE_CC_HZ: u64 = 852_100_000;

    /// Follower timings short enough for a unit test, in samples.
    const SHORT_TIMINGS: FollowTimings = FollowTimings {
        probe_samples: 50,
        loss_samples: 100,
        confirm_samples: 100,
    };

    /// A control channel TSBK of `nac`'s site: any CRC-valid TSBK locks.
    fn lock_control_channel(decoder: &mut TrunkedDecoder<'_, Vec<u8>>, nac: Nac) {
        let tsbk = grant(0x6009, 100, 4242);
        assert!(decoder.follow_tsbk(nac, &tsbk), "first TSBK locks");
        assert!(decoder.cc_follower.is_locked());
    }

    #[test]
    fn control_channel_loss_is_reported_and_decoding_continues() {
        let mut config = decoder_config(None);
        config.json_output = true;
        config.control_channels = vec![config.center_frequency, ALTERNATE_CC_HZ];
        let mut decoder = decoder_with_call(&config);
        decoder.cc_follower = CcFollower::new(
            Frequency::from_hz(config.center_frequency),
            config.sample_rate,
            Passband::Flat,
            &control_channel_candidates(&config),
            SHORT_TIMINGS,
        )
        .unwrap();
        lock_control_channel(&mut decoder, Nac::new(0x5FC));
        let mut sink = CollectingSink::new();

        let result =
            decoder.decode_samples(silence(1_000), &AtomicBool::new(true), Some(&mut sink));
        decoder.finish(Some(&mut sink));

        assert!(result.is_ok(), "losing the control channel is not an error");
        assert_eq!(
            sink.control_channel,
            ["acquired 852000000", "lost 852000000"]
        );
        assert_eq!(decoder.cc_follower.frequency().hz(), ALTERNATE_CC_HZ);
        assert_eq!(decoder.cc.tap_offset_hz(), 100_000.0, "retuned");
        let out = String::from_utf8(decoder.out.clone()).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert!(lines[0].starts_with(r#"{"type":"cc_acquired","frequency":852.0,"#));
        let lost: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(lost["type"], "cc_lost");
        assert_eq!(lost["frequency"], 852.0);
        let seconds = SHORT_TIMINGS.loss_samples as f64 / f64::from(config.sample_rate);
        assert_eq!(lost["seconds_since_tsbk"], seconds);
        assert_eq!(call_kinds(&sink), ["start 1", "audio 1", "end 1 Timeout"]);
    }

    #[test]
    fn tsbks_of_another_nac_are_held_back() {
        let config = decoder_config(None);
        let mut decoder = decoder_with_call(&config);
        lock_control_channel(&mut decoder, Nac::new(0x5FC));

        assert!(!decoder.follow_tsbk(Nac::new(0x293), &grant(0x6009, 100, 1)));
        assert!(decoder.follow_tsbk(Nac::new(0x5FC), &grant(0x6009, 100, 1)));
    }

    /// Retune `decoder`'s control channel to `frequency`.
    fn retune(decoder: &mut TrunkedDecoder<'_, Vec<u8>>, frequency: u64) {
        decoder
            .follow_events
            .push(FollowEvent::Tune(Frequency::from_hz(frequency)));
        assert!(
            decoder
                .handle_follow_events::<CollectingSink>(None)
                .unwrap()
        );
        assert!(decoder.follow_events.is_empty());
    }

    #[test]
    fn tune_event_moves_the_control_channel_tap() {
        let config = decoder_config(None);
        let mut decoder = decoder_with_call(&config);
        assert_eq!(decoder.cc.tap_offset_hz(), 0.0);
        assert_eq!(decoder.cc.pipeline.total_decimation(), 1, "fed at the IF");

        retune(&mut decoder, ALTERNATE_CC_HZ);
        assert_eq!(decoder.cc.tap_offset_hz(), 100_000.0);
        assert_eq!(decoder.cc_tunes, 1);

        retune(&mut decoder, config.center_frequency);
        assert_eq!(decoder.cc.tap_offset_hz(), 0.0);
        assert_eq!(decoder.cc_tunes, 2);
    }

    #[test]
    fn the_control_channel_takes_its_if_a_block_at_a_time() {
        let config = decoder_config(None);
        let mut decoder = decoder_with_call(&config);
        let block = decoder
            .voice
            .channel_manager
            .channelizer()
            .samples_per_block();
        let mut sink = CollectingSink::new();
        let running = AtomicBool::new(true);
        decoder
            .decode_samples(silence(block - 1), &running, Some(&mut sink))
            .unwrap();
        assert_eq!(decoder.cc.pipeline.sample_count(), 0);

        decoder
            .decode_samples(silence(1), &running, Some(&mut sink))
            .unwrap();
        let per_block = block as u64 / 100;
        assert_eq!(decoder.cc.pipeline.sample_count(), per_block);
    }

    /// Once the follower has asked for another control channel, the old
    /// channel's pipeline gets no more of the block; the new channel's
    /// starts with the next block, whole.
    #[test]
    fn a_retune_asked_for_ends_the_block_for_the_old_channel() {
        let config = decoder_config(None);
        let mut decoder = decoder_with_call(&config);
        let block = decoder
            .voice
            .channel_manager
            .channelizer()
            .samples_per_block();
        // The follower has moved to the alternate; the Tune is pending.
        decoder.cc_follower = CcFollower::new(
            Frequency::from_hz(config.center_frequency),
            config.sample_rate,
            Passband::Flat,
            &[Frequency::from_hz(ALTERNATE_CC_HZ)],
            FollowTimings::at_sample_rate(config.sample_rate),
        )
        .unwrap();
        let mut sink = CollectingSink::new();
        let running = AtomicBool::new(true);
        decoder
            .decode_samples(silence(block), &running, Some(&mut sink))
            .unwrap();
        assert_eq!(decoder.cc.pipeline.sample_count(), 0, "old channel");

        retune(&mut decoder, ALTERNATE_CC_HZ);
        decoder
            .decode_samples(silence(block), &running, Some(&mut sink))
            .unwrap();
        assert_eq!(decoder.cc.frequency.hz(), ALTERNATE_CC_HZ);
        assert_eq!(decoder.cc.pipeline.sample_count(), block as u64 / 100);
    }

    #[test]
    fn a_control_channel_tuned_with_the_lo_error_reports_its_whole_offset() {
        // #162: with the LO error known, the tap carries the correction and
        // the pipeline starts at 0 Hz. The heartbeat, the quality line and
        // the voice channels' LO error must all see the sum.
        let config = decoder_config(None);
        let frequency = Frequency::from_hz(ALTERNATE_CC_HZ);
        let lo_error = LoError::from_offset(446.0, Frequency::from_hz(853_450_000)).unwrap();
        let channelizer =
            Channelizer::new(config.sample_rate, &ReceiverParams::production().decimation).unwrap();
        let receiver =
            ControlReceiver::new(&config, frequency, Some(lo_error), &channelizer).unwrap();

        let offset_hz = lo_error.offset_hz(frequency);
        assert_eq!(
            receiver.tap_offset_hz(),
            100_000.0 + offset_hz,
            "the tap corrects it"
        );
        assert_eq!(receiver.offset_hz(), Some(offset_hz));
        let heartbeat = control_channel::carrier_estimate(receiver.offset_hz(), frequency).unwrap();
        assert_eq!(heartbeat.offset_hz, offset_hz);
        assert!((heartbeat.lo_ppm.unwrap() - lo_error.ppm()).abs() < 1e-12);
        assert!((receiver.lo_error().unwrap().ppm() - lo_error.ppm()).abs() < 1e-12);
    }

    #[test]
    fn the_control_channel_keeps_the_default_tracking_loops() {
        let config = decoder_config(None);
        let channelizer =
            Channelizer::new(config.sample_rate, &ReceiverParams::production().decimation).unwrap();
        let frequency = Frequency::from_hz(ALTERNATE_CC_HZ);
        let receiver = ControlReceiver::new(&config, frequency, None, &channelizer).unwrap();

        assert_eq!(*receiver.pipeline.params(), ReceiverParams::production());
    }

    #[test]
    fn an_unknown_lo_error_leaves_the_offset_to_the_pipeline() {
        let config = decoder_config(None);
        let channelizer =
            Channelizer::new(config.sample_rate, &ReceiverParams::production().decimation).unwrap();
        let frequency = Frequency::from_hz(ALTERNATE_CC_HZ);
        let receiver = ControlReceiver::new(&config, frequency, None, &channelizer).unwrap();

        assert_eq!(receiver.lo_correction_hz, 0.0);
        assert_eq!(
            receiver.offset_hz(),
            None,
            "a cold pipeline knows no offset"
        );
        assert_eq!(receiver.lo_error(), None);
    }

    #[test]
    fn a_retune_carries_the_lo_error_to_the_new_control_channel() {
        let config = decoder_config(None);
        let mut decoder = decoder_with_call(&config);
        let lo_error = LoError::from_offset(446.0, Frequency::from_hz(853_450_000)).unwrap();
        decoder.voice.channel_manager.set_lo_error(lo_error);

        decoder
            .follow_events
            .push(FollowEvent::Tune(Frequency::from_hz(ALTERNATE_CC_HZ)));
        assert!(
            decoder
                .handle_follow_events::<CollectingSink>(None)
                .unwrap()
        );

        let frequency = Frequency::from_hz(ALTERNATE_CC_HZ);
        assert_eq!(decoder.cc.frequency, frequency);
        assert_eq!(decoder.cc.offset_hz(), Some(lo_error.offset_hz(frequency)));
    }

    #[test]
    fn follow_events_stop_when_sink_shuts_down() {
        let config = decoder_config(None);
        let mut decoder = decoder_with_call(&config);
        struct RefusingSink;
        impl EventSink for RefusingSink {
            fn handle(&mut self, _event: DecoderEvent) -> bool {
                false
            }
        }
        lock_control_channel(&mut decoder, Nac::new(0x5FC));

        assert!(
            !decoder
                .handle_follow_events(Some(&mut RefusingSink))
                .unwrap()
        );
    }

    #[test]
    fn candidates_default_to_the_offset_control_channel() {
        let mut config = decoder_config(None);
        config.cc_offset_hz = -250_000.0;
        assert_eq!(
            control_channel_candidates(&config),
            [Frequency::from_hz(851_750_000)]
        );

        config.control_channels = vec![ALTERNATE_CC_HZ, config.center_frequency];
        assert_eq!(
            control_channel_candidates(&config),
            [
                Frequency::from_hz(ALTERNATE_CC_HZ),
                Frequency::from_hz(config.center_frequency)
            ],
            "configured channels win, in order"
        );
    }

    #[test]
    fn decoder_needs_a_control_channel_in_the_band() {
        let mut config = decoder_config(None);
        config.control_channels = vec![860_000_000];

        let error = TrunkedDecoder::new(
            &config,
            IqDelivery::Lossless,
            Passband::Flat,
            None,
            Vec::new(),
        )
        .err()
        .expect("an out-of-band control channel is an error");

        assert!(error.to_string().contains("usable band"), "{error}");
        assert!(error.to_string().contains("860000000"), "{error}");
    }

    #[test]
    fn exhausted_samples_end_announced_calls() {
        let config = decoder_config(None);
        let decoder = decoder_with_call(&config);
        let mut sink = CollectingSink::new();

        let result = decoder.run(silence(100), &AtomicBool::new(true), Some(&mut sink));

        assert!(result.is_ok());
        assert_eq!(call_kinds(&sink), ["start 1", "audio 1", "end 1 Timeout"]);
    }

    #[test]
    fn interrupted_decode_ends_announced_calls() {
        let config = decoder_config(None);
        let decoder = decoder_with_call(&config);
        let mut sink = CollectingSink::new();

        let result = decoder.run(silence(100), &AtomicBool::new(false), Some(&mut sink));

        assert!(result.is_ok());
        assert_eq!(call_kinds(&sink), ["start 1", "audio 1", "end 1 Timeout"]);
    }

    #[test]
    fn sink_shutdown_still_finalizes_recordings() {
        let dir = tempfile::tempdir().unwrap();
        let config = decoder_config(Some(dir.path()));
        let decoder = decoder_with_call(&config);
        let mut sink = CollectingSink::new();
        sink.accept_limit = 1;

        let result = decoder.run(silence(100), &AtomicBool::new(true), Some(&mut sink));

        assert!(result.is_ok());
        assert_eq!(call_kinds(&sink)[0], "start 1");
        let bytes = std::fs::metadata(dir.path().join("100_1.wav"))
            .unwrap()
            .len();
        assert_eq!(bytes, 44 + 320, "recorder saw the end the sink refused");
    }

    #[test]
    fn config_defaults_are_sensible() {
        let config = TrunkedDecoderConfig {
            sample_rate: 2_400_000,
            center_frequency: 852_350_000,
            cc_offset_hz: 0.0,
            modulation: pipeline::Modulation::Cqpsk,
            nid_integrity: NidIntegrityPolicy::Strict,
            call_timeout: 3.0,
            decode_audio: false,
            output_dir: None,
            audio_format: AudioFormat::Wav,
            max_voices: Some(10),
            json_output: false,
            heartbeat_seconds: 10,
            control_channels: vec![],
            realtime: false,
            investigate: None,
            signal: None,
        };
        assert_eq!(config.sample_rate, 2_400_000);
        assert_eq!(config.center_frequency, 852_350_000);
        assert!(!config.json_output);
        assert!(config.control_channels.is_empty());
    }

    /// A stats snapshot with nothing to report.
    fn quiet_snapshot() -> StatsSnapshot {
        StatsSnapshot {
            elapsed_seconds: 10,
            tsbk_count: 0,
            active_voices: 0,
            cc_offset_hz: None,
            expired_timeout: 0,
            expired_no_carrier: 0,
            dropped_calls: 0,
            dropped_iq_batches: 0,
            late_voice_events: 0,
            sdr_stats: None,
            iq_power_db: -30.0,
            quality: None,
        }
    }

    fn stats_line(stats: &mut TrunkStats, snap: &StatsSnapshot) -> String {
        let mut buf = Vec::new();
        stats.report(snap, &mut buf);
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn trunk_stats_report_writes_output() {
        let mut stats = TrunkStats::new();
        let snap = StatsSnapshot {
            tsbk_count: 42,
            active_voices: 2,
            cc_offset_hz: Some(446.04),
            expired_timeout: 1,
            ..quiet_snapshot()
        };
        let line = stats_line(&mut stats, &snap);
        assert!(line.contains("tsbks=42"));
        assert!(line.contains("voices=2"));
        assert!(line.contains("cc_offset=446.0Hz"), "{line}");
        assert!(line.ends_with('\n'));
    }

    #[test]
    fn trunk_stats_report_resets_interval_counters() {
        let mut stats = TrunkStats::new();
        stats.cc_syncs = 5;
        stats.voice_frames = 10;
        let snap = StatsSnapshot {
            tsbk_count: 42,
            iq_power_db: -100.0,
            ..quiet_snapshot()
        };
        stats_line(&mut stats, &snap);
        assert_eq!(stats.cc_syncs, 0);
        assert_eq!(stats.voice_frames, 0);
        assert_eq!(stats.prev_tsbk_count, 42);
    }

    #[test]
    fn trunk_stats_report_includes_sdr_stats() {
        let mut stats = TrunkStats::new();
        let snap = StatsSnapshot {
            sdr_stats: Some((100, 2)),
            ..quiet_snapshot()
        };
        let line = stats_line(&mut stats, &snap);
        assert!(line.contains("sdr_chunks=100"));
        assert!(line.contains("overflows=2"));
    }

    fn stats_line_with_dropped_calls(stats: &mut TrunkStats, dropped_calls: u64) -> String {
        let snap = StatsSnapshot {
            dropped_calls,
            ..quiet_snapshot()
        };
        stats_line(stats, &snap)
    }

    #[test]
    fn trunk_stats_report_appends_the_quality_suffix_last() {
        let mut stats = TrunkStats::new();
        let snap = StatsSnapshot {
            dropped_calls: 2,
            quality: Some(" quality: vf=0 impaired=- snr=- worst=-".to_string()),
            ..quiet_snapshot()
        };
        let line = stats_line(&mut stats, &snap);
        assert!(
            line.ends_with(" dropped_calls=2 (+2) quality: vf=0 impaired=- snr=- worst=-\n"),
            "{line}"
        );
    }

    #[test]
    fn trunk_stats_report_shows_dropped_calls_only_once_there_are_any() {
        let mut stats = TrunkStats::new();
        let line = stats_line_with_dropped_calls(&mut stats, 0);
        assert!(!line.contains("dropped_calls"), "{line}");
        assert!(line.contains("cc_offset=-"), "an unknown offset: {line}");
        assert!(line.ends_with("(no_carrier=0)\n"), "{line}");

        let line = stats_line_with_dropped_calls(&mut stats, 3);
        assert!(line.ends_with(" dropped_calls=3 (+3)\n"), "{line}");
        let line = stats_line_with_dropped_calls(&mut stats, 5);
        assert!(line.ends_with(" dropped_calls=5 (+2)\n"), "{line}");
        let line = stats_line_with_dropped_calls(&mut stats, 5);
        assert!(line.ends_with(" dropped_calls=5 (+0)\n"), "{line}");
    }

    /// Dropped IQ blocks and late voice events are live losses: the line
    /// shows each, with its interval's delta, once there are any (#141).
    #[test]
    fn trunk_stats_report_shows_live_losses_once_there_are_any() {
        let mut stats = TrunkStats::new();
        let line = stats_line(&mut stats, &quiet_snapshot());
        assert!(!line.contains("dropped_iq_batches"), "{line}");
        assert!(!line.contains("late_voice_events"), "{line}");

        let snap = StatsSnapshot {
            dropped_iq_batches: 4,
            ..quiet_snapshot()
        };
        let line = stats_line(&mut stats, &snap);
        assert!(line.ends_with(" dropped_iq_batches=4 (+4)\n"), "{line}");
        assert!(!line.contains("late_voice_events"), "{line}");

        let snap = StatsSnapshot {
            dropped_calls: 1,
            dropped_iq_batches: 6,
            late_voice_events: 1,
            ..quiet_snapshot()
        };
        let line = stats_line(&mut stats, &snap);
        assert!(
            line.ends_with(
                " dropped_calls=1 (+1) dropped_iq_batches=6 (+2) late_voice_events=1 (+1)\n"
            ),
            "{line}"
        );
    }

    /// A JSON-mode decoder capped at one voice channel, which knows the
    /// test channels.
    fn capped_decoder(config: &TrunkedDecoderConfig) -> TrunkedDecoder<'_, Vec<u8>> {
        let mut decoder = TrunkedDecoder::new(
            config,
            IqDelivery::Lossless,
            Passband::Flat,
            None,
            Vec::new(),
        )
        .unwrap();
        decoder.ident_table = ident_table();
        decoder
    }

    #[test]
    fn calls_over_the_cap_are_reported_once_each_in_json() {
        let mut config = decoder_config(None);
        config.json_output = true;
        config.max_voices = Some(1);
        let mut decoder = capped_decoder(&config);
        let nac = Nac::new(0x5FC);

        decoder.handle_cc_event(nac, ReceiverEvent::Tsbk(grant(0x6009, 100, 4242)));
        // The second call is refused, and its repeated grant is no new call.
        decoder.handle_cc_event(nac, ReceiverEvent::Tsbk(grant(0x600A, 200, 4343)));
        decoder.handle_cc_event(nac, ReceiverEvent::Tsbk(grant(0x600A, 200, 4343)));

        let out = String::from_utf8(decoder.out.clone()).unwrap();
        let lines: Vec<serde_json::Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let types: Vec<&str> = lines
            .iter()
            .map(|line| line["type"].as_str().unwrap_or("tsbk"))
            .collect();
        // The dropped call follows its grant; its refresh adds no line.
        assert_eq!(types, ["tsbk", "tsbk", "voice_dropped", "tsbk"], "{out}");
        assert_eq!(lines[2]["frequency"], 851.06875);
        assert_eq!(lines[2]["talkgroup"], 200);
        assert_eq!(lines[2]["active_channels"], 1);
        let manager = &decoder.voice.channel_manager;
        assert_eq!((manager.dropped_calls(), manager.dropped_grants()), (1, 2));
    }

    /// A clean voice frame on the in-band channel, carrying its quality.
    fn frame_with_quality() -> CallInput {
        let CallInput::Voice(mut event) = frame_with_audio() else {
            unreachable!("frame_with_audio is a voice input")
        };
        event.quality = Some(EventQuality {
            frame: Some(FrameQuality {
                class: FrameClass::Clean,
                corrected_bits: 0,
                encrypted: false,
            }),
            ..EventQuality::default()
        });
        CallInput::Voice(event)
    }

    /// The `type` of each JSON line `decoder` printed that reports quality.
    fn quality_lines(decoder: &TrunkedDecoder<'_, Vec<u8>>) -> Vec<serde_json::Value> {
        String::from_utf8(decoder.out.clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|line| {
                line["type"]
                    .as_str()
                    .is_some_and(|t| t.ends_with("_quality"))
            })
            .collect()
    }

    /// Run one call (a grant, two clean frames, a terminator) through a
    /// JSON-mode decoder, with or without `--quality`, then shut down.
    fn decode_one_call(
        config: &TrunkedDecoderConfig,
        quality: bool,
    ) -> TrunkedDecoder<'_, Vec<u8>> {
        let mut decoder = capped_decoder(config);
        decoder.quality = quality.then(|| QualityTally::new(config.modulation));
        decoder
            .voice
            .handle_grants(&grant(0x6009, 100, 4242), &ident_table());
        decoder.voice_events = vec![frame_with_quality(), frame_with_quality(), terminator()];
        decoder.dispatch_voice_events(None::<&mut CollectingSink>);
        decoder.finish(None::<&mut CollectingSink>);
        decoder
    }

    #[test]
    fn quality_lines_report_each_call_and_each_channel_in_json() {
        let mut config = decoder_config(None);
        config.json_output = true;
        let decoder = decode_one_call(&config, true);

        let lines = quality_lines(&decoder);
        let types: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
        assert_eq!(
            types,
            ["call_quality", "channel_quality", "channel_quality"]
        );
        let call = &lines[0];
        assert_eq!(call["frequency"], 851.0625);
        assert_eq!(call["talkgroup"], 100);
        assert_eq!(call["source"], 4242);
        assert_eq!(call["clean"], 2);
        assert_eq!(call["frames_expected"], 2);
        assert_eq!(call["impaired_pct"], 0.0);
        // Voice channel first (851.0625 MHz), then the control channel at
        // the center (852 MHz).
        assert_eq!(
            (lines[1]["role"].as_str(), lines[1]["calls"].as_u64()),
            (Some("voice"), Some(1))
        );
        assert_eq!(lines[2]["role"], "control");
        assert_eq!(lines[2]["frequency"], 852.0);
    }

    #[test]
    fn without_quality_nothing_new_is_printed() {
        let mut config = decoder_config(None);
        config.json_output = true;
        let with = decode_one_call(&config, true);
        let without = decode_one_call(&config, false);

        assert!(quality_lines(&without).is_empty());
        let with_out = String::from_utf8(with.out.clone()).unwrap();
        let decode_lines: Vec<&str> = with_out
            .lines()
            .filter(|line| !line.contains("_quality\""))
            .collect();
        let without_out = String::from_utf8(without.out.clone()).unwrap();
        assert_eq!(decode_lines, without_out.lines().collect::<Vec<_>>());
        assert!(!without_out.is_empty());
    }

    /// A MOT_GRG_ADD_CMD patching `slots` into `supergroup`.
    fn patch_announcement(supergroup: u16, slots: [u16; 3]) -> Tsbk {
        Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                // Raw opcode 0x00; under MFID $90 it is MOT_GRG_ADD_CMD.
                opcode: TsbkOpcode::GroupVoiceChannelGrant,
                manufacturer_id: crate::p25::consts::MFID_MOTOROLA,
            },
            payload: TsbkPayload::MotorolaGroupRegroupAdd {
                supergroup: TalkgroupId::new(supergroup),
                talkgroups: slots.map(TalkgroupId::new),
            },
        }
    }

    /// A MOT_GRG_CN_GRANT of `channel` to `supergroup`.
    fn supergroup_grant(channel: u16, supergroup: u16, source: u32) -> Tsbk {
        Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                // Raw opcode 0x02; under MFID $90 it is MOT_GRG_CN_GRANT.
                opcode: TsbkOpcode::GroupVoiceChannelGrantUpdate,
                manufacturer_id: crate::p25::consts::MFID_MOTOROLA,
            },
            payload: TsbkPayload::MotorolaGroupRegroupChannelGrant {
                service_options: 0,
                channel: ChannelNumber::new(channel),
                supergroup: TalkgroupId::new(supergroup),
                source: SourceId::new(source),
            },
        }
    }

    /// A sink that keeps patch events and call starts.
    #[derive(Default)]
    struct PatchSink {
        patches: Vec<PatchEvent>,
        starts: Vec<CallStart>,
    }

    impl EventSink for PatchSink {
        fn handle(&mut self, event: DecoderEvent) -> bool {
            match event {
                DecoderEvent::Patch(patch) => self.patches.push(patch),
                DecoderEvent::Call(CallEvent::Started(start)) => self.starts.push(start),
                _ => {}
            }
            true
        }
    }

    #[test]
    fn a_call_on_a_patched_supergroup_carries_the_members_everywhere() {
        let mut config = decoder_config(None);
        config.json_output = true;
        let mut decoder = capped_decoder(&config);
        decoder.quality = Some(QualityTally::new(config.modulation));
        let mut sink = PatchSink::default();
        let nac = Nac::new(0x5FC);

        // Talkgroup 100 is patched with 300, then a call on 100.
        decoder.handle_cc_event(
            nac,
            ReceiverEvent::Tsbk(patch_announcement(100, [100, 100, 300])),
        );
        assert!(decoder.report_patch_events(Some(&mut sink)));
        decoder.handle_cc_event(
            nac,
            ReceiverEvent::Tsbk(supergroup_grant(0x6009, 100, 4242)),
        );
        decoder.voice_events = vec![frame_with_quality(), terminator()];
        decoder.dispatch_voice_events(Some(&mut sink));
        decoder.finish(Some(&mut sink));

        let out = String::from_utf8(decoder.out.clone()).unwrap();
        let lines: Vec<serde_json::Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let kind = |line: &serde_json::Value| {
            line["type"]
                .as_str()
                .or(line["name"].as_str())
                .unwrap_or_default()
                .to_string()
        };
        let kinds: Vec<String> = lines.iter().map(kind).collect();
        assert_eq!(
            kinds,
            [
                "MOT_GRG_ADD_CMD",
                "patch_started",
                "MOT_GRG_CN_GRANT",
                "voice_frame",
                "call_quality",
                "patch_ended",
                "channel_quality",
                "channel_quality",
            ],
            "{out}"
        );
        let members = serde_json::json!([100, 300]);
        assert_eq!(lines[1]["supergroup"], 100);
        assert_eq!(lines[1]["members"], members);
        assert_eq!(lines[3]["patched_talkgroups"], members, "voice context");
        assert_eq!(lines[4]["patched_talkgroups"], members, "call_quality");
        assert_eq!(lines[5]["members"], members);
        assert!(
            lines[2].get("patched_talkgroups").is_none(),
            "TSBKs unchanged"
        );

        let names: Vec<&str> = sink.patches.iter().map(PatchEvent::name).collect();
        assert_eq!(names, ["patch_started", "patch_ended"]);
        let [start] = sink.starts.as_slice() else {
            panic!("one call: {:?}", sink.starts);
        };
        let patched = [TalkgroupId::new(100), TalkgroupId::new(300)];
        assert_eq!(start.patched_talkgroups, patched);
    }

    #[test]
    fn calls_on_unpatched_talkgroups_carry_no_members() {
        let mut config = decoder_config(None);
        config.json_output = true;
        let mut decoder = capped_decoder(&config);
        let mut sink = PatchSink::default();
        let nac = Nac::new(0x5FC);

        // 100 is a member of supergroup 300, not a supergroup.
        decoder.handle_cc_event(
            nac,
            ReceiverEvent::Tsbk(patch_announcement(300, [300, 300, 100])),
        );
        decoder.handle_cc_event(nac, ReceiverEvent::Tsbk(grant(0x6009, 100, 4242)));
        decoder.voice_events = vec![frame_with_quality(), terminator()];
        decoder.dispatch_voice_events(Some(&mut sink));

        assert!(sink.starts[0].patched_talkgroups.is_empty());
        let out = String::from_utf8(decoder.out.clone()).unwrap();
        assert!(!out.contains("patched_talkgroups"), "{out}");
    }

    #[test]
    fn a_standard_grant_of_a_supergroup_ends_its_patch_before_the_call() {
        let mut config = decoder_config(None);
        config.json_output = true;
        let mut decoder = capped_decoder(&config);
        decoder.quality = Some(QualityTally::new(config.modulation));
        let mut sink = PatchSink::default();
        let nac = Nac::new(0x5FC);

        // 100 is patched with 300, then granted as a plain talkgroup: the
        // patch was torn down, and the call is not a supergroup call.
        decoder.handle_cc_event(
            nac,
            ReceiverEvent::Tsbk(patch_announcement(100, [100, 100, 300])),
        );
        decoder.handle_cc_event(nac, ReceiverEvent::Tsbk(grant(0x6009, 100, 4242)));
        assert!(decoder.report_patch_events(Some(&mut sink)));
        decoder.voice_events = vec![frame_with_quality(), terminator()];
        decoder.dispatch_voice_events(Some(&mut sink));

        let names: Vec<&str> = sink.patches.iter().map(PatchEvent::name).collect();
        assert_eq!(names, ["patch_started", "patch_ended"]);
        assert!(sink.starts[0].patched_talkgroups.is_empty());
        let out = String::from_utf8(decoder.out.clone()).unwrap();
        assert!(!out.contains("patched_talkgroups"), "{out}");
        assert!(out.contains("\"call_quality\""), "{out}");
        assert!(decoder.voice.patches.is_empty());
    }

    #[test]
    fn reacquiring_the_control_channel_renews_the_patches() {
        let config = decoder_config(None);
        let mut decoder = capped_decoder(&config);
        let nac = Nac::new(0x5FC);
        decoder.handle_cc_event(
            nac,
            ReceiverEvent::Tsbk(patch_announcement(100, [100, 100, 300])),
        );
        assert!(decoder.report_patch_events(None::<&mut PatchSink>));
        // Beyond the expiry, the control channel is acquired again.
        for _ in 0..=PATCH_EXPIRY_SAMPLES {
            decoder.cc_follower.tick(&mut Vec::new());
        }
        assert!(
            decoder.stream_time() > crate::patch::PATCH_EXPIRY,
            "stale by now"
        );
        decoder
            .follow_events
            .push(FollowEvent::Acquired(CcAcquired {
                frequency: Frequency::from_hz(config.center_frequency),
                nac,
                site: None,
            }));
        assert!(
            decoder
                .handle_follow_events(None::<&mut PatchSink>)
                .unwrap()
        );
        decoder.handle_cc_event(nac, ReceiverEvent::Tsbk(grant(0x6009, 200, 4242)));
        assert!(decoder.patch_events.is_empty(), "still active");
        assert_eq!(decoder.voice.patches.len(), 1);
    }

    /// Wideband samples in [`PATCH_EXPIRY`] at the test sample rate.
    const PATCH_EXPIRY_SAMPLES: u64 = crate::patch::PATCH_EXPIRY.as_secs() * 2_400_000;

    #[test]
    fn quality_lines_are_not_printed_in_stats_mode() {
        let config = decoder_config(None);
        let decoder = decode_one_call(&config, true);
        assert!(decoder.out.is_empty());
        let tally = decoder.quality.as_ref().unwrap();
        let channels = tally.channels(decoder.voice.channel_manager.idle_power());
        assert_eq!(channels[0].quality.clean, 2, "still tallied for the table");
    }

    #[test]
    fn dropped_calls_are_not_printed_in_stats_mode() {
        let mut config = decoder_config(None);
        config.max_voices = Some(1);
        let mut decoder = capped_decoder(&config);
        let nac = Nac::new(0x5FC);

        decoder.handle_cc_event(nac, ReceiverEvent::Tsbk(grant(0x6009, 100, 4242)));
        decoder.handle_cc_event(nac, ReceiverEvent::Tsbk(grant(0x600A, 200, 4343)));

        assert!(decoder.out.is_empty());
        assert_eq!(decoder.voice.channel_manager.dropped_calls(), 1);
        assert_eq!(
            decoder.voice.channel_manager.drain_dropped_calls().count(),
            0,
            "reported calls are not kept"
        );
    }

    #[test]
    fn dropped_calls_summary_is_only_given_for_drops() {
        let unlimited = decoder_config(None);
        let decoder = capped_decoder(&unlimited);
        assert_eq!(
            dropped_calls_summary(&decoder.voice.channel_manager, 0),
            None
        );

        let mut config = decoder_config(None);
        config.max_voices = Some(1);
        let mut decoder = capped_decoder(&config);
        let nac = Nac::new(0x5FC);
        decoder.handle_cc_event(nac, ReceiverEvent::Tsbk(grant(0x6009, 100, 4242)));
        decoder.handle_cc_event(nac, ReceiverEvent::Tsbk(grant(0x600A, 200, 4343)));
        decoder.handle_cc_event(nac, ReceiverEvent::Tsbk(grant(0x600A, 200, 4343)));
        assert_eq!(
            dropped_calls_summary(&decoder.voice.channel_manager, 1).as_deref(),
            Some(
                "1 calls (2 grants) not decoded: --max-voices 1 reached; \
                 peak demand 2 channels; raise it or use 0"
            )
        );
    }

    #[test]
    fn file_input_is_decoded_losslessly() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let reader = crate::sdr::cf32_reader::Cf32Reader::open(file.path(), 2_400_000).unwrap();
        let source = SampleSource::Cf32(reader);
        assert_eq!(iq_delivery_for(&source), IqDelivery::Lossless);
    }

    /// `/dev/null` stands in for a FIFO: neither is a regular file.
    #[cfg(unix)]
    #[test]
    fn non_regular_file_input_drops_when_lagging() {
        let path = std::path::Path::new("/dev/null");
        let reader = crate::sdr::cf32_reader::Cf32Reader::open(path, 2_400_000).unwrap();
        let source = SampleSource::Cf32(reader);
        assert_eq!(iq_delivery_for(&source), IqDelivery::DropWhenLagging);
    }
}
