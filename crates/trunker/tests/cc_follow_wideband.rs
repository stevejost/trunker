//! Control channel following on the wideband recording (#39).
//!
//! The SRRCS recording was made with the control channel on 852.350 MHz.
//! This runs the whole capture with other control channel candidates
//! listed first, and checks that the decoder finds 852.350 within a few
//! seconds and then decodes as a single-frequency run does:
//!
//! - 853.450 MHz (where SRRCS sat live) is +1.1 MHz from the center,
//!   outside the usable band of this RTL-SDR capture (channel centres
//!   within +/- 943.75 kHz at 2.4 MS/s, see `sdr/passband.rs`), so it is
//!   skipped;
//! - 853.1875 MHz is inside the band and sends no TSBKs in the
//!   recording, so it is probed for a second and given up;
//! - 852.350 MHz is acquired once and never lost.
//!
//! The capture is git-ignored (4.5 GB), so the test is `#[ignore]`. A
//! missing capture fails the test unless `TRUNKER_ALLOW_MISSING_SAMPLES=1`
//! is set; set `TRUNKER_WIDEBAND_IQ` to read it from another path. Run with:
//!
//! ```text
//! cargo test --release -p trunker --test cc_follow_wideband -- --ignored
//! ```

mod common;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use trunker::call_stream::CallEvent;
use trunker::decode::trunked::{self, TrunkedDecoderConfig};
use trunker::decode::{DecoderEvent, EventSink};
use trunker::output::call_writer::AudioFormat;
use trunker::p25::nid::NidIntegrityPolicy;
use trunker::pipeline::Modulation;
use trunker::sdr::cf32_reader::Cf32Reader;
use trunker::sdr::sample_source::SampleSource;

use common::{Sample, require_sample};

/// Wideband capture.
const WIDEBAND: Sample = Sample {
    path: "samples/iq/srrcs_wideband_852350000_2400k_cf32.iq",
    variable: "TRUNKER_WIDEBAND_IQ",
};

/// Capture sample rate in samples per second.
const SAMPLE_RATE: u32 = 2_400_000;

/// Capture center frequency, and the recording's control channel, in Hz.
const CENTER_FREQUENCY_HZ: u64 = 852_350_000;

/// SRRCS control channel outside the usable band of this capture.
const OUT_OF_BAND_CC_HZ: u64 = 853_450_000;

/// SRRCS control channel inside the band but silent in the recording.
const SILENT_CC_HZ: u64 = 853_187_500;

/// One heartbeat per second of signal: a deterministic sample clock.
const HEARTBEAT_SECONDS: u64 = 1;

/// The control channel must be acquired within this many seconds of
/// signal: a 1 s probe of 852.350 MHz, a 1 s probe of the silent
/// candidate, then 852.350 MHz again.
///
/// #155 raised this to 4: this capture's LO offset (about 600 Hz) turns
/// the differential product by about pi/4, half-way between two Costas
/// lock points, so a cold start could lock a quadrant off and find no
/// sync until the next probe (9 of 160 cold starts failed within 1.5 s).
/// Restored to 3 by #162/#108: a rotated frame sync steps a Costas loop
/// that locked a quadrant off into the right one, and a start that still
/// finds no sync runs the AFC's coarse acquisition before it retries.
/// `tests/cold_start_wideband.rs` checks 640 cold starts at offsets up to
/// 2.1 kHz.
const MAX_ACQUISITION_SECONDS: u32 = 3;

/// TSBKs in a single-frequency run of the whole capture.
///
/// Last changed by #169's warm DC estimate (9,906 -> 9,903): the first
/// TSDU of the capture, at 0.04 s, is lost again. The control channel
/// sits on 0 Hz, and in the first tenth of a second the DC blocker's
/// running mean is mostly the channel's own signal (-17 dBc at 20 ms),
/// where an estimate started from zero held only the capture's DC
/// (-39 dBc). Every other TSBK is kept, in order and unchanged. The
/// receiver round (#162, #163, #108; 9,903 -> 9,906) had won that TSDU;
/// #156 (9,900 -> 9,903) brought back a TSDU at about 151 s.
/// docs/DECODER.md ("Gold Baseline History") has the earlier changes.
const BASELINE_TSBKS: usize = 9_903;

/// TSBKs the probes may cost (about 40 per second).
///
/// Raised to 140 for #155 with [`MAX_ACQUISITION_SECONDS`], and restored
/// to 60 with it by #162/#108.
const MAX_TSBKS_LOST: usize = 60;

/// Voice frames in a single-frequency run of the whole capture, which
/// agrees with `p25 trunk --json-output`.
///
/// Last changed by #165 (11,601 -> 11,628): the receive filter matched to
/// the measured on-air pulse recovers frames on the two weak channels
/// only, 851.85 MHz +18 (impaired 12.48% -> 8.30%, LDUs missed 4 -> 2)
/// and 853.1625 MHz +9 (one more LDU found; 3.21% -> 1.45%). No other
/// channel changes, and the single-frequency run keeps all 9,903 TSBKs,
/// in order and unchanged. The receiver round (#162, #163, #108) leaves
/// the count unchanged and lowers 851.85 MHz's impaired share to 7.43%.
/// The channelizer (#145) leaves this count and [`BASELINE_TSBKS`]
/// unchanged; with the probes this run decodes 9,864 TSBKs. #169 leaves
/// this count unchanged.
/// docs/DECODER.md ("Gold Baseline History") has the earlier changes.
const BASELINE_VOICE_FRAMES: usize = 11_628;

/// Largest fraction of voice frames the probe may cost (one call is
/// granted in the first 1.25 s).
const MAX_VOICE_FRAME_LOSS: f64 = 0.005;

/// What the run delivered to the sink.
#[derive(Default)]
struct CollectingSink {
    /// Frequencies of `CcAcquired` events, in hertz, each with the number
    /// of heartbeats (seconds) before it.
    acquired: Vec<(u64, u32)>,
    /// Frequencies of `CcLost` events, in hertz.
    lost: Vec<u64>,
    heartbeats: u32,
    tsbks: usize,
    voice_frames: usize,
    decoded_audio_frames: usize,
    attributed_audio_frames: usize,
    started_calls: HashSet<u64>,
    ended_calls: HashSet<u64>,
    sourced_calls: usize,
}

impl CollectingSink {
    fn record_call(&mut self, event: CallEvent) {
        match event {
            CallEvent::Started(start) => {
                self.started_calls.insert(start.id.value());
                if start.source.is_some_and(|source| source.value() != 0) {
                    self.sourced_calls += 1;
                }
            }
            CallEvent::Audio(_) => self.attributed_audio_frames += 1,
            CallEvent::Ended(end) => {
                self.ended_calls.insert(end.id.value());
            }
            CallEvent::Updated(_) => {}
        }
    }
}

impl EventSink for CollectingSink {
    fn handle(&mut self, event: DecoderEvent) -> bool {
        match event {
            DecoderEvent::CcAcquired(acquired) => {
                self.acquired
                    .push((acquired.frequency.hz(), self.heartbeats));
            }
            DecoderEvent::CcLost(lost) => self.lost.push(lost.frequency.hz()),
            DecoderEvent::Heartbeat { .. } => self.heartbeats += 1,
            DecoderEvent::Tsbk(_) => self.tsbks += 1,
            DecoderEvent::VoiceFrame(_) => self.voice_frames += 1,
            DecoderEvent::AudioFrame { .. } => self.decoded_audio_frames += 1,
            DecoderEvent::Call(call) => self.record_call(call),
            _ => {}
        }
        true
    }
}

fn decoder_config() -> TrunkedDecoderConfig {
    TrunkedDecoderConfig {
        sample_rate: SAMPLE_RATE,
        center_frequency: CENTER_FREQUENCY_HZ,
        cc_offset_hz: 0.0,
        modulation: Modulation::Cqpsk,
        nid_integrity: NidIntegrityPolicy::Strict,
        call_timeout: 3.0,
        decode_audio: true,
        output_dir: None,
        audio_format: AudioFormat::Wav,
        max_voices: None,
        json_output: false,
        heartbeat_seconds: HEARTBEAT_SECONDS,
        control_channels: vec![OUT_OF_BAND_CC_HZ, SILENT_CC_HZ, CENTER_FREQUENCY_HZ],
        realtime: false,
    }
}

#[test]
#[ignore = "needs the 4.5 GB wideband capture in samples/iq/"]
fn decoder_finds_the_recorded_control_channel_among_candidates() {
    let Some(path) = require_sample(&WIDEBAND) else {
        return;
    };
    let reader = Cf32Reader::open(&path, SAMPLE_RATE).expect("open wideband capture");
    let mut source = SampleSource::Cf32(reader);
    let running = Arc::new(AtomicBool::new(true));
    let mut sink = CollectingSink::default();

    trunked::decode_trunked(&mut source, &decoder_config(), &running, Some(&mut sink))
        .expect("decode_trunked should finish cleanly");

    eprintln!(
        "acquired={:?} lost={:?} tsbks={} voice_frames={} calls={} sourced_calls={} \
         attributed_audio={} decoded_audio={}",
        sink.acquired,
        sink.lost,
        sink.tsbks,
        sink.voice_frames,
        sink.started_calls.len(),
        sink.sourced_calls,
        sink.attributed_audio_frames,
        sink.decoded_audio_frames,
    );
    assert_one_acquisition(&sink);
    assert_decodes_like_baseline(&sink);
}

/// 852.350 MHz was acquired once, in time, and never lost.
fn assert_one_acquisition(sink: &CollectingSink) {
    let [(frequency, seconds)] = sink.acquired.as_slice() else {
        panic!("expected exactly one acquisition: {:?}", sink.acquired);
    };
    assert_eq!(*frequency, CENTER_FREQUENCY_HZ);
    assert!(
        *seconds < MAX_ACQUISITION_SECONDS,
        "acquired after {seconds} s, expected under {MAX_ACQUISITION_SECONDS} s"
    );
    assert!(
        sink.lost.is_empty(),
        "control channel lost: {:?}",
        sink.lost
    );
}

/// TSBKs, voice frames and calls match a single-frequency run, less what
/// the probe cost.
fn assert_decodes_like_baseline(sink: &CollectingSink) {
    assert!(
        sink.tsbks >= BASELINE_TSBKS - MAX_TSBKS_LOST,
        "only {} TSBKs, baseline {BASELINE_TSBKS}",
        sink.tsbks
    );
    let min_voice_frames = (BASELINE_VOICE_FRAMES as f64 * (1.0 - MAX_VOICE_FRAME_LOSS)) as usize;
    assert!(
        sink.voice_frames >= min_voice_frames,
        "only {} voice frames, baseline {BASELINE_VOICE_FRAMES}",
        sink.voice_frames
    );
    assert_eq!(sink.started_calls, sink.ended_calls, "every call must end");
    assert_eq!(
        sink.attributed_audio_frames, sink.decoded_audio_frames,
        "every decoded audio frame belongs to a call"
    );
    assert_eq!(
        sink.sourced_calls,
        sink.started_calls.len(),
        "every call starts with a source"
    );
}
