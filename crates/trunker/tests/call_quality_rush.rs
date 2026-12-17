//! Voice quality on the rush-hour capture (#135).
//!
//! The rush-hour recording covers the whole SRRCS system at 6 MS/s. Four
//! of its voice channels are known to sound bad: weak or distorted at the
//! antenna (851.625, 851.825, 852.7375 and 853.1625 MHz). Three sound
//! clean (851.05, 853.9 and 853.2625 MHz). This decodes the capture with
//! `--quality` and checks that the `channel_quality` lines tell the two
//! groups apart: by the phase error and SNR estimate (why it sounds bad),
//! and by the impaired frames (what the listener hears).
//!
//! The capture is git-ignored, so the test is `#[ignore]`. A missing
//! capture fails the test unless `TRUNKER_ALLOW_MISSING_SAMPLES=1` is set;
//! set `TRUNKER_RUSH_IQ` to read it from another path. Run with:
//!
//! ```text
//! cargo test --release -p trunker --test call_quality_rush -- --ignored --nocapture
//! ```

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use trunker::decode::trunked::{self, TrunkedDecoderConfig};
use trunker::output::call_writer::AudioFormat;
use trunker::p25::nid::NidIntegrityPolicy;
use trunker::pipeline::Modulation;
use trunker::sdr::cf32_reader::Cf32Reader;
use trunker::sdr::sample_source::SampleSource;

use common::{Sample, require_sample};

/// Rush-hour capture.
const RUSH: Sample = Sample {
    path: "samples/iq/srrcs_rush_852453125_6000k_cf32.iq",
    variable: "TRUNKER_RUSH_IQ",
};

/// Capture sample rate in samples per second.
const SAMPLE_RATE: u32 = 6_000_000;

/// Capture center frequency in Hz.
const CENTER_FREQUENCY_HZ: u64 = 852_453_125;

/// The control channel during the capture, in Hz.
const CONTROL_CHANNEL_HZ: u64 = 853_450_000;

/// Voice frames the capture decodes with `--max-voices 0`.
const EXPECTED_VOICE_FRAMES: usize = 56_435;

/// Channels that sound bad, in MHz.
const WEAK_CHANNELS_MHZ: [f64; 4] = [851.625, 851.825, 852.7375, 853.1625];

/// Channels that sound clean, in MHz.
const GOOD_CHANNELS_MHZ: [f64; 3] = [851.05, 853.9, 853.2625];

/// A weak channel's RMS phase error is at least this, in degrees.
const WEAK_MIN_PHASE_ERROR_DEG: f64 = 15.0;
/// A weak channel's SNR estimate is at most this, in dB.
const WEAK_MAX_SNR_DB: f64 = 12.5;
/// At least this percentage of a weak channel's frames is impaired.
const WEAK_MIN_IMPAIRED_PCT: f64 = 15.0;

/// A good channel's RMS phase error is at most this, in degrees.
const GOOD_MAX_PHASE_ERROR_DEG: f64 = 12.5;
/// A good channel's SNR estimate is at least this, in dB.
const GOOD_MIN_SNR_DB: f64 = 13.5;
/// At most this percentage of a good channel's frames is impaired.
const GOOD_MAX_IMPAIRED_PCT: f64 = 3.0;

/// The figures of one `channel_quality` line this test checks.
#[derive(Debug)]
struct ChannelFigures {
    role: String,
    frames_expected: u64,
    impaired_pct: Option<f64>,
    phase_error_rms_deg: Option<f64>,
    snr_est_db: Option<f64>,
    power_dbfs: Option<f64>,
    idle_power_dbfs: Option<f64>,
}

fn decoder_config() -> TrunkedDecoderConfig {
    TrunkedDecoderConfig {
        sample_rate: SAMPLE_RATE,
        center_frequency: CENTER_FREQUENCY_HZ,
        cc_offset_hz: 0.0,
        modulation: Modulation::Cqpsk,
        nid_integrity: NidIntegrityPolicy::Strict,
        call_timeout: 3.0,
        decode_audio: false,
        output_dir: None,
        audio_format: AudioFormat::Wav,
        max_voices: None,
        json_output: true,
        heartbeat_seconds: 0,
        control_channels: vec![CONTROL_CHANNEL_HZ],
        realtime: false,
    }
}

#[test]
#[ignore = "needs the rush-hour capture in samples/iq/"]
fn quality_tells_weak_channels_from_good_ones() {
    let Some(path) = require_sample(&RUSH) else {
        return;
    };
    let reader = Cf32Reader::open(&path, SAMPLE_RATE).expect("open rush-hour capture");
    let mut source = SampleSource::Cf32(reader);
    let running = Arc::new(AtomicBool::new(true));
    let mut out = Vec::new();

    trunked::decode_trunked_to(
        &mut source,
        &decoder_config(),
        true,
        &running,
        None,
        &mut out,
    )
    .expect("decode_trunked_to should finish cleanly");

    let (voice_frames, channels) = parse_output(&out);
    print_table(&channels);
    assert_eq!(
        voice_frames, EXPECTED_VOICE_FRAMES,
        "quality changed the decode"
    );
    for frequency in WEAK_CHANNELS_MHZ {
        assert_weak(frequency, channel(&channels, frequency));
    }
    for frequency in GOOD_CHANNELS_MHZ {
        assert_good(frequency, channel(&channels, frequency));
    }
}

/// Count the voice frame lines, and collect the `channel_quality` lines
/// keyed by frequency in Hz.
fn parse_output(out: &[u8]) -> (usize, BTreeMap<u64, ChannelFigures>) {
    let text = std::str::from_utf8(out).expect("JSON lines are UTF-8");
    let mut voice_frames = 0;
    let mut channels = BTreeMap::new();
    for line in text.lines() {
        let value: serde_json::Value = serde_json::from_str(line).expect("a JSON line");
        match value["type"].as_str() {
            Some("voice_frame") => voice_frames += 1,
            Some("channel_quality") => {
                let frequency = value["frequency"].as_f64().expect("a frequency");
                channels.insert(hertz(frequency), figures(&value));
            }
            _ => {}
        }
    }
    (voice_frames, channels)
}

fn figures(value: &serde_json::Value) -> ChannelFigures {
    ChannelFigures {
        role: value["role"].as_str().unwrap_or_default().to_owned(),
        frames_expected: value["frames_expected"].as_u64().unwrap_or_default(),
        impaired_pct: value["impaired_pct"].as_f64(),
        phase_error_rms_deg: value["phase_error_rms_deg"].as_f64(),
        snr_est_db: value["snr_est_db"].as_f64(),
        power_dbfs: value["power_dbfs"].as_f64(),
        idle_power_dbfs: value["idle_power_dbfs"].as_f64(),
    }
}

/// A frequency in MHz as whole Hz.
fn hertz(megahertz: f64) -> u64 {
    (megahertz * 1_000_000.0).round() as u64
}

fn channel(channels: &BTreeMap<u64, ChannelFigures>, megahertz: f64) -> &ChannelFigures {
    channels
        .get(&hertz(megahertz))
        .unwrap_or_else(|| panic!("no channel_quality line for {megahertz} MHz"))
}

fn assert_weak(megahertz: f64, figures: &ChannelFigures) {
    let phase = figures.phase_error_rms_deg.expect("phase error measured");
    let snr = figures.snr_est_db.expect("SNR estimated");
    let impaired = figures.impaired_pct.expect("frames expected");
    assert!(
        phase >= WEAK_MIN_PHASE_ERROR_DEG,
        "{megahertz} MHz phase {phase}"
    );
    assert!(snr <= WEAK_MAX_SNR_DB, "{megahertz} MHz SNR {snr}");
    assert!(
        impaired >= WEAK_MIN_IMPAIRED_PCT,
        "{megahertz} MHz impaired {impaired}"
    );
}

fn assert_good(megahertz: f64, figures: &ChannelFigures) {
    let phase = figures.phase_error_rms_deg.expect("phase error measured");
    let snr = figures.snr_est_db.expect("SNR estimated");
    let impaired = figures.impaired_pct.expect("frames expected");
    assert!(
        phase <= GOOD_MAX_PHASE_ERROR_DEG,
        "{megahertz} MHz phase {phase}"
    );
    assert!(snr >= GOOD_MIN_SNR_DB, "{megahertz} MHz SNR {snr}");
    assert!(
        impaired <= GOOD_MAX_IMPAIRED_PCT,
        "{megahertz} MHz impaired {impaired}"
    );
}

fn print_table(channels: &BTreeMap<u64, ChannelFigures>) {
    eprintln!("frequency  role     frames  impaired%  phase_deg  snr_db  power_dbfs  idle_dbfs");
    for (hz, figures) in channels {
        eprintln!(
            "{:<10.4} {:<8} {:>6}  {:>9}  {:>9}  {:>6}  {:>10}  {:>9}",
            *hz as f64 / 1e6,
            figures.role,
            figures.frames_expected,
            show(figures.impaired_pct),
            show(figures.phase_error_rms_deg),
            show(figures.snr_est_db),
            show(figures.power_dbfs),
            show(figures.idle_power_dbfs),
        );
    }
}

fn show(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}
