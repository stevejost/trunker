//! Control channel decode loop.
//!
//! Extracts the `decode_control_channel` function from main.rs into the
//! library so it can be reused by multiple frontends (CLI, LiveKit server).

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::decode::DecoderEvent;
use crate::decode::event::CarrierEstimate;
use crate::decode::heartbeat::HeartbeatState;
use crate::decode::quality::{CallQuality, ChannelQuality, ChannelRole};
use crate::dsp::afc::LoError;
use crate::dsp::nco::Nco;
use crate::dsp::quality::PowerMeter;
use crate::output::event_handler;
use crate::output::json;
use crate::output::time::format_utc_timestamp;
use crate::output::wav::WavWriter;
use crate::p25::ident::IdentTable;
use crate::p25::nid::NidIntegrityPolicy;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::Frequency;
use crate::pipeline::{self, ChannelPipeline, PipelineConfig};
use crate::sdr::sample_source::SampleSource;
use crate::vocoder::ImbeDecoder;

/// Configuration for the control channel decoder.
pub struct ControlChannelConfig {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// NCO frequency offset in hertz (0.0 = no shift).
    pub offset_hz: f64,
    /// Modulation type (C4FM or CQPSK).
    pub modulation: pipeline::Modulation,
    /// NID integrity policy.
    pub nid_integrity: NidIntegrityPolicy,
    /// Whether to decode IMBE voice frames into audio.
    pub decode_audio: bool,
    /// Optional path to write decoded audio as a WAV file.
    pub audio_file: Option<String>,
    /// Heartbeat interval in seconds (0 = disabled).
    pub heartbeat_seconds: u64,
    /// Print the control channel's `channel_quality` line at the end
    /// (`--quality`, #135).
    pub quality: bool,
    /// Frequency of the decoded channel, for the quality report (0 when
    /// unknown).
    pub channel_frequency: Frequency,
}

/// Run the control channel decode pipeline.
///
/// Reads IQ samples from `source`, demodulates, decodes TSBKs, and
/// writes JSON lines to stdout. Stops when `running` is set to `false`
/// or the sample source is exhausted.
pub fn decode_control_channel(
    source: &mut SampleSource,
    config: &ControlChannelConfig,
    running: &Arc<AtomicBool>,
) -> anyhow::Result<()> {
    let pipeline_config = PipelineConfig {
        sample_rate: config.sample_rate,
        modulation: config.modulation,
        nid_integrity: config.nid_integrity,
        sync_timeout_samples: Some(pipeline::CC_SYNC_TIMEOUT_SAMPLES),
    };
    let mut pipeline = ChannelPipeline::new(pipeline_config)?;
    let mut ident_table = IdentTable::new();
    let mut tsbk_count: u64 = 0;
    let mut decoder = if config.decode_audio {
        Some(ImbeDecoder::new())
    } else {
        None
    };

    let mut wav_writer = if let Some(path) = &config.audio_file {
        let writer = WavWriter::create(Path::new(path))
            .map_err(|e| anyhow::anyhow!("failed to create WAV file '{path}': {e}"))?;
        tracing::info!(path, "writing decoded audio to WAV file");
        Some(writer)
    } else {
        None
    };

    let mut nco = if config.offset_hz != 0.0 {
        tracing::info!(
            offset_hz = config.offset_hz,
            "applying NCO shift from center"
        );
        Some(Nco::new(config.offset_hz, config.sample_rate as f64))
    } else {
        None
    };

    let heartbeat_samples = u64::from(config.sample_rate) * config.heartbeat_seconds;
    let mut heartbeat = HeartbeatState::new();

    let mut stdout = std::io::LineWriter::new(std::io::stdout().lock());

    for iq_sample in source.by_ref() {
        if !running.load(Ordering::Relaxed) {
            tracing::info!("interrupted by signal");
            break;
        }

        let sample = match nco.as_mut() {
            Some(nco) => nco.shift(iq_sample),
            None => iq_sample,
        };

        if let Some(event) = pipeline.process_sample(sample) {
            if matches!(event, ReceiverEvent::Nid(_)) {
                heartbeat.record_cc_sync();
            }
            heartbeat.record_carrier(carrier_estimate(&pipeline, config.channel_frequency));
            let nac = pipeline.current_nac();
            event_handler::handle_receiver_event(
                nac,
                &mut ident_table,
                &mut tsbk_count,
                &mut decoder,
                wav_writer.as_mut(),
                event,
                &mut stdout,
            );
        }

        // CC mode has no voice channels.
        if let Some(event) =
            heartbeat.maybe_produce(heartbeat_samples, config.heartbeat_seconds, tsbk_count, 0)
        {
            emit_heartbeat_event(&event, &mut stdout);
        }
    }

    if let Some(writer) = wav_writer {
        writer
            .finalize()
            .map_err(|e| anyhow::anyhow!("failed to finalize WAV file: {e}"))?;
        tracing::info!("WAV file finalized");
    }

    report_control_quality(&mut pipeline, config, &mut stdout);

    tracing::info!(
        samples = pipeline.sample_count(),
        tsbks = tsbk_count,
        "decode complete"
    );
    Ok(())
}

/// The carrier offset `pipeline` measures on the channel at `frequency`
/// (zero when unknown: no ppm), once it knows it.
pub(crate) fn carrier_estimate(
    pipeline: &ChannelPipeline,
    frequency: Frequency,
) -> Option<CarrierEstimate> {
    let offset_hz = pipeline.carrier_offset_hz()?;
    Some(CarrierEstimate {
        offset_hz,
        lo_ppm: LoError::from_offset(offset_hz, frequency).map(LoError::ppm),
    })
}

/// With `--quality`, print the control channel's `channel_quality` line.
fn report_control_quality(
    pipeline: &mut ChannelPipeline,
    config: &ControlChannelConfig,
    out: &mut impl Write,
) {
    if config.quality {
        let line = control_quality_line(pipeline, config);
        let _ = writeln!(out, "{line}");
    }
}

/// The `channel_quality` line of a control channel decode: the symbol
/// quality of every data unit the pipeline decoded.
fn control_quality_line(pipeline: &mut ChannelPipeline, config: &ControlChannelConfig) -> String {
    let channel = ChannelQuality {
        frequency: config.channel_frequency,
        role: ChannelRole::Control,
        calls: 0,
        quality: CallQuality {
            symbols: pipeline.take_symbol_quality(),
            ..CallQuality::default()
        },
        idle_power: PowerMeter::default(),
        carrier_offset_hz: pipeline.carrier_offset_hz(),
    };
    json::channel_quality_line(&channel, config.modulation)
}

/// Emit a heartbeat event as a JSON line.
pub(crate) fn emit_heartbeat_event(event: &DecoderEvent, out: &mut impl Write) {
    if let DecoderEvent::Heartbeat {
        timestamp,
        uptime_seconds,
        tsbk_count,
        tsbk_rate,
        active_voice_channels,
        cc_sync,
        carrier,
    } = event
    {
        let heartbeat = json::HeartbeatJson {
            event_type: "heartbeat",
            timestamp: format_utc_timestamp(*timestamp),
            uptime_seconds: *uptime_seconds,
            tsbk_count: *tsbk_count,
            tsbk_rate: *tsbk_rate,
            active_voice_channels: *active_voice_channels,
            cc_sync: *cc_sync,
            cc_offset_hz: json::rounded(carrier.map(|c| c.offset_hz), 1),
            lo_ppm: json::rounded(carrier.and_then(|c| c.lo_ppm), 4),
        };
        let line = json::heartbeat_line(&heartbeat);
        let _ = writeln!(out, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_are_sensible() {
        let config = ControlChannelConfig {
            sample_rate: 2_400_000,
            offset_hz: 0.0,
            modulation: pipeline::Modulation::C4fm,
            nid_integrity: NidIntegrityPolicy::Strict,
            decode_audio: false,
            audio_file: None,
            heartbeat_seconds: 10,
            quality: false,
            channel_frequency: Frequency::from_hz(0),
        };
        assert_eq!(config.sample_rate, 2_400_000);
        assert_eq!(config.heartbeat_seconds, 10);
        assert!(!config.decode_audio);
    }

    #[test]
    fn emit_heartbeat_writes_json_line() {
        let event = DecoderEvent::Heartbeat {
            timestamp: std::time::SystemTime::UNIX_EPOCH,
            uptime_seconds: 42,
            tsbk_count: 100,
            tsbk_rate: 2.5,
            active_voice_channels: 0,
            cc_sync: true,
            carrier: None,
        };
        let mut buf = Vec::new();
        emit_heartbeat_event(&event, &mut buf);
        let line = String::from_utf8(buf).unwrap();
        assert!(line.contains("\"type\":\"heartbeat\""));
        assert!(line.contains("\"cc_offset_hz\":null,\"lo_ppm\":null"));
        assert!(line.ends_with('\n'));
    }

    #[test]
    fn heartbeat_reports_the_carrier_offset_and_ppm() {
        let event = DecoderEvent::Heartbeat {
            timestamp: std::time::SystemTime::UNIX_EPOCH,
            uptime_seconds: 1,
            tsbk_count: 0,
            tsbk_rate: 0.0,
            active_voice_channels: 0,
            cc_sync: true,
            carrier: Some(CarrierEstimate {
                offset_hz: 446.04,
                lo_ppm: Some(0.522_632),
            }),
        };
        let mut buf = Vec::new();
        emit_heartbeat_event(&event, &mut buf);
        let line = String::from_utf8(buf).unwrap();
        assert!(
            line.contains("\"cc_offset_hz\":446.0,\"lo_ppm\":0.5226"),
            "{line}"
        );
    }

    #[test]
    fn carrier_estimate_needs_a_known_offset_and_frequency_for_ppm() {
        let mut pipeline = ChannelPipeline::new(PipelineConfig {
            sample_rate: 48_000,
            modulation: pipeline::Modulation::Cqpsk,
            nid_integrity: NidIntegrityPolicy::Strict,
            sync_timeout_samples: None,
        })
        .unwrap();
        let frequency = Frequency::from_hz(853_450_000);
        assert_eq!(carrier_estimate(&pipeline, frequency), None);
        pipeline.seed_carrier_offset(446.0);
        let estimate = carrier_estimate(&pipeline, frequency).unwrap();
        assert_eq!(estimate.offset_hz, 446.0);
        assert!((estimate.lo_ppm.unwrap() - 0.5226).abs() < 1e-4);
        let unknown = carrier_estimate(&pipeline, Frequency::from_hz(0)).unwrap();
        assert_eq!(unknown.lo_ppm, None);
    }

    #[test]
    fn control_quality_line_reports_symbols_only() {
        let config = ControlChannelConfig {
            sample_rate: 48_000,
            offset_hz: 0.0,
            modulation: pipeline::Modulation::Cqpsk,
            nid_integrity: NidIntegrityPolicy::Strict,
            decode_audio: false,
            audio_file: None,
            heartbeat_seconds: 0,
            quality: true,
            channel_frequency: Frequency::from_hz(853_450_000),
        };
        let mut pipeline = ChannelPipeline::new(PipelineConfig {
            sample_rate: config.sample_rate,
            modulation: config.modulation,
            nid_integrity: config.nid_integrity,
            sync_timeout_samples: None,
        })
        .unwrap();
        let line = control_quality_line(&mut pipeline, &config);
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["type"], "channel_quality");
        assert_eq!(value["role"], "control");
        assert_eq!(value["frequency"], 853.45);
        assert_eq!(value["frames_expected"], 0);
        assert_eq!(value["symbols"], 0);
        assert!(value["snr_est_db"].is_null());
        assert!(value["clean_pct"].is_null());
        assert!(value["idle_power_dbfs"].is_null());
    }

    #[test]
    fn emit_heartbeat_ignores_non_heartbeat_events() {
        let event = DecoderEvent::CcSync;
        let mut buf = Vec::new();
        emit_heartbeat_event(&event, &mut buf);
        assert!(buf.is_empty());
    }
}
