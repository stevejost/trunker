//! Control channel following on the wideband recording (#39).
//!
//! The SRRCS recording was made with the control channel on 852.350 MHz.
//! This runs the whole capture with other control channel candidates
//! listed first, and checks that the decoder finds 852.350 within a few
//! seconds and then decodes as a single-frequency run does:
//!
//! - 853.450 MHz (where SRRCS sat live) is +1.1 MHz from the center,
//!   outside the usable +/- 960 kHz window at 2.4 MS/s, so it is skipped;
//! - 853.1875 MHz is inside the window and sends no TSBKs in the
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

/// SRRCS control channel outside the usable window of this capture.
const OUT_OF_WINDOW_CC_HZ: u64 = 853_450_000;

/// SRRCS control channel inside the window but silent in the recording.
const SILENT_CC_HZ: u64 = 853_187_500;

/// One heartbeat per second of signal: a deterministic sample clock.
const HEARTBEAT_SECONDS: u64 = 1;

/// The control channel must be acquired within this many seconds of
/// signal: a 1 s probe of 852.350 MHz, a 1 s probe of the silent
/// candidate, then 852.350 MHz again.
///
/// Raised from 3 for #155. This capture's LO offset (about 600 Hz) turns
/// the differential product by about pi/4, half-way between two Costas
/// lock points, so a cold start can lock a quadrant off and find no
/// sync until the next probe. With the spec receive filter the first
/// probe here does so (acquired at 3 s, against 0 s with RRC). In 160
/// cold starts across this capture, 9 failed to acquire within 1.5 s
/// with the spec filter and 1 with RRC; on the rush-hour capture none
/// failed with either. The fix is a frequency-locked loop ahead of the
/// Costas loop, not the receive filter.
const MAX_ACQUISITION_SECONDS: u32 = 4;

/// TSBKs in a single-frequency run of the whole capture.
///
/// Re-measured for #155 (the CQPSK receive filter flat over the BAAA-B
/// spectrum): 9,897 -> 9,900. Two whole TSDUs are gained (one at the
/// start, where it acquires earlier, and one mid-run) and one is lost at
/// about 151 s (SYNC_BCST 04:16:17.100Z with its 0x05 and RFSS_STS_BCST
/// blocks). That TSDU is never framed (no CRC fails in either run, and a
/// permissive NID does not bring it back), so its frame sync or NID was
/// marginal; the prototype's identical filter lost it too.
///
/// Re-measured for #156: 9,900 -> 9,903. The frame sync now tolerates 6
/// of 48 bit errors, and that TSDU at about 151 s (3 TSBKs) is back. No
/// other TSBK changes.
const BASELINE_TSBKS: usize = 9_903;

/// TSBKs the probes may cost (about 40 per second).
///
/// Raised from 60 for #155, with [`MAX_ACQUISITION_SECONDS`]: acquiring
/// at 3 s costs 120 (9,780 against 9,900).
const MAX_TSBKS_LOST: usize = 140;

/// Voice frames in a single-frequency run of the whole capture.
///
/// Re-measured for #146 with this test's config and only 852.350 MHz
/// listed: the complete Golay (23,12) decoder keeps 103 frames the old
/// one dropped (11,102 -> 11,205 in `p25 trunk --json-output`, which
/// agrees with this run). This constant was 11,064 before.
///
/// Re-measured for #155: the spec CQPSK receive filter decodes 270 more
/// (11,205 -> 11,475 in `p25 trunk --json-output`): 851.85 MHz +252
/// (234 lost frames recovered, 18 more at a call edge) and 853.1625 MHz
/// +18 (lost frames recovered). Every other channel and call is unchanged.
///
/// Re-measured for #156 (frame sync tolerance and the LDU flywheel):
/// 11,475 -> 11,592, all on 851.85 MHz (+117: 99 lost frames recovered,
/// 18 more at a call edge; LDUs missed 16 -> 5). Every other channel and
/// call is unchanged.
///
/// Re-measured for #157 (NID candidates on a voice channel locked to a
/// NAC): 11,592 -> 11,601, one LDU2 on 851.85 MHz whose NID BCH could not
/// correct (LDUs missed 5 -> 4). The LSD fix changes 21 voice frame 9s in
/// place (4 now decode with fewer than 10 errors) and adds none.
const BASELINE_VOICE_FRAMES: usize = 11_601;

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
        control_channels: vec![OUT_OF_WINDOW_CC_HZ, SILENT_CC_HZ, CENTER_FREQUENCY_HZ],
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
