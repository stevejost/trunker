//! Wideband trunked decoder loop (CC + voice channels).
//!
//! Extracts `decode_trunked` from main.rs into the library so it can be
//! reused by multiple frontends (CLI, LiveKit server).

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::call_stream::{CallEvent, CallStream, voice_grants};
use crate::channel_manager::{ChannelManager, ChannelManagerConfig, IqDelivery, VoiceChannelEvent};
use crate::decode::cc_hunter;
use crate::decode::control_channel::emit_heartbeat_event;
use crate::decode::event::{DecoderEvent, EventSink};
use crate::decode::heartbeat::HeartbeatState;
use crate::dsp::nco::Nco;
use crate::output::call_recorder::{CallRecorder, CompletedRecording};
use crate::output::call_writer::AudioFormat;
use crate::output::json;
use crate::p25::ident::IdentTable;
use crate::p25::nid::NidIntegrityPolicy;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::tsbk::{Tsbk, TsbkPayload};
use crate::p25::types::Frequency;
use crate::pipeline::{self, ChannelPipeline, PipelineConfig};
use crate::sdr::pacer::Pacer;
use crate::sdr::sample_source::{SampleSource, SdrStatsHandles};

/// Configuration for the wideband trunked decoder.
pub struct TrunkedDecoderConfig {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Center frequency of the capture in Hz.
    pub center_frequency: u64,
    /// NCO offset to shift CC to baseband (Hz).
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
    /// Candidate control channel frequencies for CC hunting (Hz).
    ///
    /// If non-empty, the decoder uses [`CcHunter`](super::cc_hunter::CcHunter)
    /// to find the active CC before starting normal trunked decode.
    /// If empty, uses `cc_offset_hz` directly (legacy behavior).
    pub control_channels: Vec<u64>,
    /// Pace sample processing at the sample rate (wall-clock real time).
    ///
    /// For streaming a recorded file to live listeners. Live SDR input is
    /// already real time and should leave this off.
    pub realtime: bool,
}

/// Run the wideband trunked decoder (CC + voice channels).
///
/// If `event_sink` is provided, decoded events (TSBKs, heartbeats,
/// CC sync, voice events) are forwarded to it in addition to the
/// normal JSON/stats output.
pub fn decode_trunked(
    source: &mut SampleSource,
    config: &TrunkedDecoderConfig,
    running: &Arc<AtomicBool>,
    mut event_sink: Option<&mut dyn EventSink>,
) -> anyhow::Result<()> {
    let mut ident_table = IdentTable::new();
    let mut tsbk_count: u64 = 0;

    // Determine CC pipeline: hunt from candidates or direct offset.
    let (mut cc_pipeline, mut cc_nco, collected_tsbks) = if !config.control_channels.is_empty() {
        hunt_for_cc(source, config, running)?
    } else {
        let pipeline_config = PipelineConfig {
            sample_rate: config.sample_rate,
            modulation: config.modulation,
            nid_integrity: config.nid_integrity,
            sync_timeout_samples: Some(pipeline::CC_SYNC_TIMEOUT_SAMPLES),
        };
        let cc_pipeline = ChannelPipeline::new(pipeline_config)?;
        let cc_nco = if config.cc_offset_hz.abs() > 0.1 {
            Some(Nco::new(config.cc_offset_hz, f64::from(config.sample_rate)))
        } else {
            None
        };
        (cc_pipeline, cc_nco, Vec::new())
    };

    // Seed ident table from TSBKs collected during hunting.
    for tsbk in &collected_tsbks {
        if matches!(tsbk.payload, TsbkPayload::IdentifierUpdate { .. }) {
            ident_table.update(tsbk);
        }
    }
    tsbk_count += collected_tsbks.len() as u64;

    let mut voice = VoiceCalls::new(config, iq_delivery_for(source));
    let mut voice_events = Vec::new();
    let mut pacer = config
        .realtime
        .then(|| Pacer::new(config.sample_rate))
        .transpose()?;
    let mut stdout = std::io::LineWriter::new(std::io::stdout().lock());

    let sdr_handles = source.sdr_stats_handles();

    let heartbeat_samples = u64::from(config.sample_rate) * config.heartbeat_seconds;
    let mut heartbeat = HeartbeatState::new();

    // Stats mode: report every 10 seconds instead of per-event JSON.
    let stats_interval_samples = u64::from(config.sample_rate) * 10;
    let mut stats = TrunkStats::new();
    let mut samples_since_report: u64 = 0;
    let mut total_elapsed_seconds: u64 = 0;

    // CC loss tracking (only active when CC hunting is enabled).
    let hunting_enabled = !config.control_channels.is_empty();
    let mut samples_since_last_tsbk: u64 = 0;
    let cc_loss_threshold = u64::from(config.sample_rate) * 10;
    let cc_warn_threshold = u64::from(config.sample_rate) * 3;
    let mut cc_warn_emitted = false;

    for iq_sample in source.by_ref() {
        if !running.load(Ordering::Relaxed) {
            tracing::info!("interrupted by signal");
            break;
        }
        if let Some(pacer) = &mut pacer {
            pacer.tick();
        }

        // Accumulate raw IQ power for diagnostics.
        stats.iq_power_sum += (iq_sample.re * iq_sample.re + iq_sample.im * iq_sample.im) as f64;
        stats.iq_power_count += 1;

        // Shift CC to baseband if needed, then feed to CC pipeline.
        let cc_sample = match &mut cc_nco {
            Some(nco) => nco.shift(iq_sample),
            None => iq_sample,
        };
        if let Some(event) = cc_pipeline.process_sample(cc_sample) {
            // A TSBK may carry a grant: handle every voice event from
            // earlier samples first, so calls see inputs in sample order.
            if matches!(event, ReceiverEvent::Tsbk(_)) {
                voice_events.clear();
                voice.channel_manager.sync(&mut voice_events);
                if !dispatch_voice_events(
                    &mut voice,
                    &voice_events,
                    &mut stats,
                    config.json_output,
                    &mut stdout,
                    event_sink.as_deref_mut(),
                ) {
                    tracing::info!("event sink requested shutdown");
                    break;
                }
            }

            let nac = cc_pipeline.current_nac();

            // Keep voice channel Costas seed in sync with CC's locked state.
            voice.channel_manager.update_costas_seed(&cc_pipeline);

            // Count CC syncs for stats mode and heartbeat.
            if matches!(event, ReceiverEvent::Nid(_)) {
                stats.cc_syncs += 1;
                heartbeat.record_cc_sync();
                if let Some(sink) = &mut event_sink
                    && !sink.handle(DecoderEvent::CcSync)
                {
                    tracing::info!("event sink requested shutdown");
                    break;
                }
            }

            // Forward TSBK events to the event sink.
            if let ReceiverEvent::Tsbk(ref tsbk) = event
                && let Some(sink) = &mut event_sink
                && !sink.handle(DecoderEvent::Tsbk(tsbk.clone()))
            {
                tracing::info!("event sink requested shutdown");
                break;
            }

            // Reset CC loss counter on any TSBK.
            if matches!(event, ReceiverEvent::Tsbk(_)) {
                samples_since_last_tsbk = 0;
                cc_warn_emitted = false;
            }

            if config.json_output {
                handle_cc_event(
                    nac,
                    &mut ident_table,
                    &mut tsbk_count,
                    &mut voice,
                    event,
                    &mut stdout,
                );
            } else {
                // Stats mode: process the event without JSON output.
                handle_cc_event_quiet(&mut ident_table, &mut tsbk_count, &mut voice, event);
            }
        }

        // Feed to all active voice channel pipelines.
        voice_events.clear();
        voice
            .channel_manager
            .process_sample(iq_sample, &mut voice_events);
        if !dispatch_voice_events(
            &mut voice,
            &voice_events,
            &mut stats,
            config.json_output,
            &mut stdout,
            event_sink.as_deref_mut(),
        ) {
            tracing::info!("event sink requested shutdown");
            break;
        }

        // Periodic heartbeat (independent of stats mode).
        if let Some(hb_event) = heartbeat.maybe_produce(
            heartbeat_samples,
            config.heartbeat_seconds,
            tsbk_count,
            voice.channel_manager.active_channel_count() as u32,
        ) {
            emit_heartbeat_event(&hb_event, &mut stdout);
            if let Some(sink) = &mut event_sink
                && !sink.handle(hb_event)
            {
                tracing::info!("event sink requested shutdown");
                break;
            }
        }

        // Periodic stats reporting.
        if !config.json_output {
            samples_since_report += 1;
            if samples_since_report >= stats_interval_samples {
                total_elapsed_seconds += 10;
                report_stats(
                    &mut stats,
                    total_elapsed_seconds,
                    tsbk_count,
                    &voice.channel_manager,
                    &cc_pipeline,
                    sdr_handles.as_ref(),
                );
                samples_since_report = 0;
            }
        }

        // CC loss detection (only when CC hunting is active).
        if hunting_enabled {
            samples_since_last_tsbk += 1;
            if samples_since_last_tsbk >= cc_loss_threshold {
                tracing::warn!("control channel lost (no TSBKs for 10s)");
                anyhow::bail!("control channel lost after 10 seconds without TSBKs");
            }
            if !cc_warn_emitted && samples_since_last_tsbk >= cc_warn_threshold {
                tracing::warn!("control channel degraded (no TSBKs for 3s)");
                cc_warn_emitted = true;
            }
        }
    }

    // Handle the voice events of samples already fed, then finalize open
    // recordings and end open calls.
    let active_voice_channels = voice.channel_manager.active_channel_count();
    voice_events.clear();
    voice.channel_manager.finish(&mut voice_events);
    dispatch_voice_events(
        &mut voice,
        &voice_events,
        &mut stats,
        config.json_output,
        &mut stdout,
        event_sink.as_deref_mut(),
    );
    voice.finish();
    voice.deliver_call_events(event_sink);

    tracing::info!(
        samples = cc_pipeline.sample_count(),
        tsbks = tsbk_count,
        active_voice_channels,
        dropped_iq_batches = voice.channel_manager.dropped_iq_batches(),
        unattributed_voice_frames = voice.call_stream.unattributed_frames(),
        "trunked decode complete"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// CC hunting
// ---------------------------------------------------------------------------

/// Run the CC hunting loop, retrying on timeout until a CC is found.
///
/// Returns the locked pipeline, its NCO (if offset), and any TSBKs
/// collected during hunting for ident table seeding.
fn hunt_for_cc(
    source: &mut SampleSource,
    config: &TrunkedDecoderConfig,
    running: &Arc<AtomicBool>,
) -> anyhow::Result<(ChannelPipeline, Option<Nco>, Vec<Tsbk>)> {
    let make_hunter_config = || cc_hunter::CcHunterConfig {
        sample_rate: config.sample_rate,
        center_frequency: config.center_frequency,
        control_channels: config.control_channels.clone(),
        modulation: config.modulation,
        nid_integrity: config.nid_integrity,
        lock_threshold: 2,
        expected_nac: None,
        hunt_timeout_samples: u64::from(config.sample_rate) * 5,
    };
    let mut hunter = cc_hunter::CcHunter::new(make_hunter_config())?;

    loop {
        if !running.load(Ordering::Relaxed) {
            anyhow::bail!("interrupted during CC hunting");
        }
        let sample = match source.next() {
            Some(s) => s,
            None => anyhow::bail!("sample source exhausted during CC hunting"),
        };
        match hunter.process_sample(sample) {
            cc_hunter::HuntResult::Scanning => continue,
            cc_hunter::HuntResult::Locked {
                frequency,
                offset_hz,
                pipeline,
                collected_tsbks,
            } => {
                let nco = if offset_hz.abs() > 0.1 {
                    Some(Nco::new(offset_hz, f64::from(config.sample_rate)))
                } else {
                    None
                };
                tracing::info!(
                    frequency = %frequency,
                    "CC hunting complete, starting trunked decode"
                );
                return Ok((*pipeline, nco, collected_tsbks));
            }
            cc_hunter::HuntResult::Timeout => {
                tracing::warn!("CC hunt timed out, retrying...");
                hunter = cc_hunter::CcHunter::new(make_hunter_config())?;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Voice event processing
// ---------------------------------------------------------------------------

/// Choose how IQ reaches voice threads for a sample source.
///
/// Files are decoded losslessly, so the output is deterministic. A live
/// SDR drops IQ for a lagging voice thread rather than stall the radio.
fn iq_delivery_for(source: &SampleSource) -> IqDelivery {
    match source {
        SampleSource::Cf32(_) | SampleSource::U8(_) => IqDelivery::Lossless,
        SampleSource::Soapy(_) => IqDelivery::DropWhenLagging,
    }
}

/// Hand released voice events to every consumer: stats, JSON output, call
/// stream, expiry handling, then the recorder and the event sink.
///
/// Returns `false` if the sink requested shutdown.
fn dispatch_voice_events<S: EventSink + ?Sized>(
    voice: &mut VoiceCalls,
    voice_events: &[VoiceChannelEvent],
    stats: &mut TrunkStats,
    json_output: bool,
    out: &mut impl Write,
    mut sink: Option<&mut S>,
) -> bool {
    process_voice_events(voice_events, stats, json_output, out);
    voice.track_voice_events(voice_events);
    voice.handle_expired_channels();

    // Forward voice frames, decoded audio and call events to the sink.
    forward_voice_events(voice_events, sink.as_deref_mut()) && voice.deliver_call_events(sink)
}

/// Process voice channel events: count frames and emit JSON.
fn process_voice_events(
    voice_events: &[VoiceChannelEvent],
    stats: &mut TrunkStats,
    json_output: bool,
    out: &mut impl Write,
) {
    for voice_event in voice_events {
        if matches!(voice_event.event, ReceiverEvent::VoiceFrame(_)) {
            stats.voice_frames += 1;
        }
        if json_output {
            emit_voice_event(voice_event, out);
        }
    }
}

/// Forward voice frames and their decoded audio to the event sink.
///
/// Returns `false` if the sink requested shutdown.
fn forward_voice_events<S: EventSink + ?Sized>(
    voice_events: &[VoiceChannelEvent],
    sink: Option<&mut S>,
) -> bool {
    let Some(sink) = sink else {
        return true;
    };
    for voice_event in voice_events {
        let ReceiverEvent::VoiceFrame(ref vf) = voice_event.event else {
            continue;
        };
        if !sink.handle(DecoderEvent::VoiceFrame(vf.clone())) {
            return false;
        }
        if let Some(ref samples) = voice_event.audio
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
}

impl VoiceCalls {
    /// Build the channel manager and recorder from the decoder config.
    fn new(config: &TrunkedDecoderConfig, iq_delivery: IqDelivery) -> Self {
        let channel_manager = ChannelManager::new(ChannelManagerConfig {
            center_frequency: Frequency::from_hz(config.center_frequency),
            sample_rate: config.sample_rate,
            call_timeout_seconds: config.call_timeout,
            nid_integrity: config.nid_integrity,
            modulation: config.modulation,
            decode_audio: config.decode_audio,
            max_channels: config.max_voices,
            iq_delivery,
        });
        let recorder = config
            .output_dir
            .as_deref()
            .map(|dir| CallRecorder::new(dir, config.audio_format));
        Self::with_parts(channel_manager, recorder)
    }

    /// Assemble from an existing channel manager and recorder.
    fn with_parts(channel_manager: ChannelManager, recorder: Option<CallRecorder>) -> Self {
        Self {
            channel_manager,
            recorder,
            call_stream: CallStream::new(),
            call_events: Vec::new(),
        }
    }

    /// Spawn or refresh voice channels for a TSBK's grants, then start
    /// the matching calls. Non-grant TSBKs are ignored.
    fn handle_grants(&mut self, tsbk: &Tsbk, ident_table: &IdentTable) {
        let grants = voice_grants(tsbk, ident_table);
        self.channel_manager.handle_grants(&grants);
        for grant in &grants {
            // Only a running pipeline can produce voice or expire; a call
            // for any other grant (out of band, over the cap) would leak.
            if self.channel_manager.is_channel_active(grant.frequency) {
                self.call_stream.handle_grant(*grant, &mut self.call_events);
            }
        }
    }

    /// Feed voice channel events to the call stream.
    fn track_voice_events(&mut self, voice_events: &[VoiceChannelEvent]) {
        for voice_event in voice_events {
            self.call_stream
                .handle_voice_event(voice_event, &mut self.call_events);
        }
    }

    /// End the calls of voice channels torn down by the channel manager
    /// since the last check.
    fn handle_expired_channels(&mut self) {
        for frequency in self.channel_manager.take_expired() {
            self.call_stream
                .handle_channel_expired(frequency, &mut self.call_events);
        }
    }

    /// End every open call (for shutdown).
    fn finish(&mut self) {
        self.call_stream.finish(&mut self.call_events);
    }

    /// Hand pending call events to the recorder, then to the event sink,
    /// emptying the buffer.
    ///
    /// The recorder sees every event, so each announced call is recorded
    /// with the boundaries it is served with. The sink gets events until
    /// it asks to stop; the rest are dropped for it. Returns `false` if the
    /// sink requested shutdown.
    fn deliver_call_events<S: EventSink + ?Sized>(&mut self, mut sink: Option<&mut S>) -> bool {
        let mut accepting = true;
        for event in self.call_events.drain(..) {
            if let Some(recorder) = self.recorder.as_mut()
                && let Some(completed) = recorder.handle_event(&event)
            {
                log_completed_recording(&completed);
            }
            if accepting && let Some(sink) = sink.as_deref_mut() {
                accepting = sink.handle(DecoderEvent::Call(event));
            }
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
    cc_pipeline: &ChannelPipeline,
    sdr_handles: Option<&SdrStatsHandles>,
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
        costas_freq: cc_pipeline.costas_frequency(),
        expired_timeout: channel_manager.expired_timeout(),
        expired_no_carrier: channel_manager.expired_no_carrier(),
        sdr_stats: sdr_handles.map(|h| h.snapshot()),
        iq_power_db,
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

/// Handle a CC pipeline event: print JSON, update ident table, forward
/// grant events to the channel manager, and start recordings.
fn handle_cc_event(
    nac: crate::p25::types::Nac,
    ident_table: &mut IdentTable,
    tsbk_count: &mut u64,
    voice: &mut VoiceCalls,
    event: ReceiverEvent,
    out: &mut impl Write,
) {
    match event {
        ReceiverEvent::Nid(nid) => {
            tracing::debug!(
                nac = %nid.access_code,
                duid = ?nid.data_unit,
                parity_ok = nid.parity_ok,
                "CC NID decoded"
            );
        }
        ReceiverEvent::Tsbk(tsbk) => {
            process_tsbk(ident_table, tsbk_count, voice, &tsbk);
            let line = json::to_json_line(nac, &tsbk, ident_table);
            let _ = writeln!(out, "{line}");
        }
        ReceiverEvent::Error(err) => {
            tracing::debug!(error = %err, "CC decode error");
        }
        // CC shouldn't produce voice events, but handle gracefully.
        _ => {}
    }
}

/// Handle a CC pipeline event in stats mode: update ident table, forward
/// grant events, and bump counters -- but skip JSON output.
fn handle_cc_event_quiet(
    ident_table: &mut IdentTable,
    tsbk_count: &mut u64,
    voice: &mut VoiceCalls,
    event: ReceiverEvent,
) {
    match event {
        ReceiverEvent::Tsbk(tsbk) => {
            process_tsbk(ident_table, tsbk_count, voice, &tsbk);
        }
        ReceiverEvent::Error(err) => {
            tracing::debug!(error = %err, "CC decode error");
        }
        _ => {}
    }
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
        "call recording completed"
    );
}

/// Emit a voice channel event as a JSON line with call context.
fn emit_voice_event(voice_event: &VoiceChannelEvent, out: &mut impl Write) {
    let nac = voice_event.nac;
    let freq = voice_event.frequency;
    let tg = voice_event.talkgroup;
    let src = voice_event.source;

    match &voice_event.event {
        ReceiverEvent::VoiceFrame(vf) => {
            let line = json::voice_frame_with_context(nac, vf, freq, tg, src);
            let _ = writeln!(out, "{line}");
        }
        ReceiverEvent::LinkControl(lc) => {
            let line = json::link_control_with_context(nac, lc, freq, tg, src);
            let _ = writeln!(out, "{line}");
        }
        ReceiverEvent::CryptoControl(cc) => {
            let line = json::crypto_control_with_context(nac, cc, freq, tg, src);
            let _ = writeln!(out, "{line}");
        }
        ReceiverEvent::VoiceHeader(hdr) => {
            let line = json::voice_header_with_context(nac, hdr, freq, tg, src);
            let _ = writeln!(out, "{line}");
        }
        ReceiverEvent::DataFragment(frag) => {
            let line = json::data_fragment_with_context(nac, *frag, freq, tg, src);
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
    costas_freq: f32,
    expired_timeout: u64,
    expired_no_carrier: u64,
    /// `(chunk_count, overflow_count)` from the SDR reader thread, if live.
    sdr_stats: Option<(u64, u64)>,
    /// Average raw IQ power (|sample|^2) over this interval.
    iq_power_db: f32,
}

impl TrunkStats {
    fn new() -> Self {
        Self {
            cc_syncs: 0,
            voice_frames: 0,
            prev_tsbk_count: 0,
            prev_expired_timeout: 0,
            prev_expired_no_carrier: 0,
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
             costas_freq={:.4} iq_power={:.1}dB expired={} (no_carrier={})",
            snap.elapsed_seconds,
            snap.tsbk_count,
            tsbk_delta,
            snap.active_voices,
            self.voice_frames,
            self.cc_syncs,
            snap.costas_freq,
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

        let _ = writeln!(out);

        // Reset interval counters.
        self.cc_syncs = 0;
        self.voice_frames = 0;
        self.prev_tsbk_count = snap.tsbk_count;
        self.prev_expired_timeout = snap.expired_timeout;
        self.prev_expired_no_carrier = snap.expired_no_carrier;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_tracker::EndReason;
    use crate::p25::nid::{DataUnit, NetworkId};
    use crate::p25::tsbk::{TsbkHeader, TsbkOpcode};
    use crate::p25::types::{ChannelNumber, Nac, SourceId, TalkgroupId};
    use crate::p25::voice::control::LinkControlFields;
    use crate::p25::voice::frame::VoiceFrame;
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
        }
    }

    fn ident_table() -> IdentTable {
        let mut table = IdentTable::new();
        table.update(&tsbk(
            TsbkOpcode::IdentifierUpdate,
            TsbkPayload::IdentifierUpdate {
                identifier: 6,
                bandwidth: 12_500,
                transmit_offset: -45_000_000,
                channel_spacing: 6_250,
                base_frequency: 851_006_250,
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

    fn grant_update_explicit(receive_channel: u16, talkgroup: u16) -> Tsbk {
        tsbk(
            TsbkOpcode::GroupVoiceChannelGrantUpdateExplicit,
            TsbkPayload::GroupVoiceChannelGrantUpdateExplicit {
                service_options: 0,
                transmit_channel: ChannelNumber::new(receive_channel),
                receive_channel: ChannelNumber::new(receive_channel),
                talkgroup: TalkgroupId::new(talkgroup),
            },
        )
    }

    fn voice_event(event: ReceiverEvent, audio: Option<Vec<f32>>) -> VoiceChannelEvent {
        VoiceChannelEvent {
            frequency: Frequency::from_hz(IN_BAND_HZ),
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(0),
            nac: Nac::new(0x5FC),
            event,
            audio,
        }
    }

    fn frame_with_audio() -> VoiceChannelEvent {
        let frame = VoiceFrame {
            chunks: [0; 8],
            errors: [0; 7],
        };
        voice_event(ReceiverEvent::VoiceFrame(frame), Some(vec![0.5; 160]))
    }

    fn terminator() -> VoiceChannelEvent {
        let nid = NetworkId {
            access_code: Nac::new(0x5FC),
            data_unit: DataUnit::VoiceSimpleTerminator,
            parity_ok: true,
        };
        voice_event(ReceiverEvent::Nid(nid), None)
    }

    /// A standard Group Voice Channel User link control.
    fn link_control(talkgroup: u16, source: u32) -> VoiceChannelEvent {
        let [_, s2, s1, s0] = source.to_be_bytes();
        let [t1, t0] = talkgroup.to_be_bytes();
        let lc = LinkControlFields::new([0x00, 0x00, 0, 0, t1, t0, s2, s1, s0]);
        voice_event(ReceiverEvent::LinkControl(lc), None)
    }

    /// A sink that keeps call events and can refuse after a limit.
    struct CollectingSink {
        calls: Vec<CallEvent>,
        accept_limit: usize,
    }

    impl CollectingSink {
        fn new() -> Self {
            Self {
                calls: Vec::new(),
                accept_limit: usize::MAX,
            }
        }
    }

    impl EventSink for CollectingSink {
        fn handle(&mut self, event: DecoderEvent) -> bool {
            if let DecoderEvent::Call(call) = event {
                self.calls.push(call);
            }
            self.calls.len() < self.accept_limit
        }
    }

    #[test]
    fn grant_not_spawned_does_not_create_call() {
        let table = ident_table();
        let mut config = manager_config();
        config.max_channels = Some(0);
        let mut capped = VoiceCalls::with_parts(ChannelManager::new(config), None);
        capped.handle_grants(&grant(0x6009, 100, 1), &table);
        assert_eq!(capped.call_stream.active_call_count(), 0, "over the cap");

        let mut voice = VoiceCalls::with_parts(ChannelManager::new(manager_config()), None);
        voice.handle_grants(&grant(OUT_OF_BAND_CHANNEL, 100, 1), &table);
        assert_eq!(voice.call_stream.active_call_count(), 0, "out of band");

        voice.handle_grants(&grant(0x6009, 100, 1), &table);
        assert_eq!(voice.call_stream.active_call_count(), 1, "spawned channel");
    }

    #[test]
    fn grants_start_calls_on_every_resolvable_channel() {
        let table = ident_table();
        let mut voice = VoiceCalls::with_parts(ChannelManager::new(manager_config()), None);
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
        let mut voice = VoiceCalls::with_parts(ChannelManager::new(manager_config()), None);
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.track_voice_events(&[frame_with_audio(), frame_with_audio(), terminator()]);

        let mut sink = CollectingSink::new();
        assert!(voice.deliver_call_events(Some(&mut sink)));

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
        let mut voice = VoiceCalls::with_parts(ChannelManager::new(manager_config()), None);
        voice.handle_grants(&grant_update_explicit(0x6009, 100), &table);
        voice.track_voice_events(&[frame_with_audio(), link_control(100, 55)]);

        let mut sink = CollectingSink::new();
        assert!(voice.deliver_call_events(Some(&mut sink)));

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
        assert_eq!(update.source, SourceId::new(55));
    }

    #[test]
    fn deliver_call_events_stops_when_sink_shuts_down() {
        let table = ident_table();
        let mut voice = VoiceCalls::with_parts(ChannelManager::new(manager_config()), None);
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.track_voice_events(&[frame_with_audio(), frame_with_audio()]);

        let mut sink = CollectingSink::new();
        sink.accept_limit = 1;
        assert!(!voice.deliver_call_events(Some(&mut sink)));
        assert_eq!(sink.calls.len(), 1);
        assert!(voice.call_events.is_empty(), "the rest are dropped");
    }

    #[test]
    fn deliver_call_events_without_sink_discards() {
        let table = ident_table();
        let mut voice = VoiceCalls::with_parts(ChannelManager::new(manager_config()), None);
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.track_voice_events(&[frame_with_audio()]);

        assert!(voice.deliver_call_events::<CollectingSink>(None));
        assert!(voice.call_events.is_empty());
    }

    #[test]
    fn shutdown_ends_open_calls_through_voice_calls() {
        let table = ident_table();
        let mut voice = VoiceCalls::with_parts(ChannelManager::new(manager_config()), None);
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.track_voice_events(&[frame_with_audio()]);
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
        VoiceCalls::with_parts(ChannelManager::new(config), Some(recorder))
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
        voice.track_voice_events(&[frame_with_audio(), frame_with_audio(), terminator()]);
        // Hang-time voice on the same talkgroup is a second call.
        voice.track_voice_events(&[frame_with_audio(), terminator()]);

        let mut sink = CollectingSink::new();
        assert!(voice.deliver_call_events(Some(&mut sink)));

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
    fn displaced_call_recording_ends_with_the_call() {
        let dir = tempfile::tempdir().unwrap();
        let table = ident_table();
        let mut voice = recording_voice(dir.path(), manager_config());
        voice.handle_grants(&grant(0x6009, 100, 4242), &table);
        voice.track_voice_events(&[frame_with_audio()]);
        voice.handle_grants(&grant(0x6009, 200, 7), &table);
        voice.track_voice_events(&[frame_with_audio()]);

        assert!(voice.deliver_call_events::<CollectingSink>(None));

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
        voice.track_voice_events(&[frame_with_audio()]);
        assert!(voice.deliver_call_events::<CollectingSink>(None));
        assert_eq!(recorder_of(&voice).active_recording_count(), 1);

        let mut sink = CollectingSink::new();
        let mut events = Vec::new();
        for _ in 0..crate::channel_manager::SYNC_INTERVAL_SAMPLES {
            voice
                .channel_manager
                .process_sample(Complex::new(0.0, 0.0), &mut events);
            voice.handle_expired_channels();
            assert!(voice.deliver_call_events(Some(&mut sink)));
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
        voice.track_voice_events(&[frame_with_audio(), terminator()]);

        let mut sink = CollectingSink::new();
        sink.accept_limit = 1;
        assert!(!voice.deliver_call_events(Some(&mut sink)));

        assert_eq!(sink.calls.len(), 1, "only the start was accepted");
        assert_eq!(recorder_of(&voice).active_recording_count(), 0, "ended");
        assert_eq!(recording_names(dir.path()), ["100_1.wav"]);
    }

    fn recorder_of(voice: &VoiceCalls) -> &CallRecorder {
        voice.recorder.as_ref().unwrap()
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
        };
        assert_eq!(config.sample_rate, 2_400_000);
        assert_eq!(config.center_frequency, 852_350_000);
        assert!(!config.json_output);
        assert!(config.control_channels.is_empty());
    }

    #[test]
    fn trunk_stats_report_writes_output() {
        let mut stats = TrunkStats::new();
        let snap = StatsSnapshot {
            elapsed_seconds: 10,
            tsbk_count: 42,
            active_voices: 2,
            costas_freq: 0.001,
            expired_timeout: 1,
            expired_no_carrier: 0,
            sdr_stats: None,
            iq_power_db: -30.0,
        };
        let mut buf = Vec::new();
        stats.report(&snap, &mut buf);
        let line = String::from_utf8(buf).unwrap();
        assert!(line.contains("tsbks=42"));
        assert!(line.contains("voices=2"));
        assert!(line.ends_with('\n'));
    }

    #[test]
    fn trunk_stats_report_resets_interval_counters() {
        let mut stats = TrunkStats::new();
        stats.cc_syncs = 5;
        stats.voice_frames = 10;
        let snap = StatsSnapshot {
            elapsed_seconds: 10,
            tsbk_count: 42,
            active_voices: 0,
            costas_freq: 0.0,
            expired_timeout: 0,
            expired_no_carrier: 0,
            sdr_stats: None,
            iq_power_db: -100.0,
        };
        let mut buf = Vec::new();
        stats.report(&snap, &mut buf);
        assert_eq!(stats.cc_syncs, 0);
        assert_eq!(stats.voice_frames, 0);
        assert_eq!(stats.prev_tsbk_count, 42);
    }

    #[test]
    fn trunk_stats_report_includes_sdr_stats() {
        let mut stats = TrunkStats::new();
        let snap = StatsSnapshot {
            elapsed_seconds: 10,
            tsbk_count: 0,
            active_voices: 0,
            costas_freq: 0.0,
            expired_timeout: 0,
            expired_no_carrier: 0,
            sdr_stats: Some((100, 2)),
            iq_power_db: -30.0,
        };
        let mut buf = Vec::new();
        stats.report(&snap, &mut buf);
        let line = String::from_utf8(buf).unwrap();
        assert!(line.contains("sdr_chunks=100"));
        assert!(line.contains("overflows=2"));
    }
}
