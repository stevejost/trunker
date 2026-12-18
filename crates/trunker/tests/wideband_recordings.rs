//! Wideband call recording regression test (#122, #114).
//!
//! Runs the first two minutes of the Sacramento SRRCS wideband capture
//! through `decode_trunked` with `--output-dir` set and a collecting
//! [`EventSink`], twice, and checks that:
//!
//! - recordings equal served calls one to one: every call that carried
//!   audio has exactly one file, `{talkgroup}_{call_id}.wav`, and there are
//!   no other files;
//! - each file holds exactly the audio blocks served for its call;
//! - two runs give the same file names with byte-identical contents.
//!
//! The capture is git-ignored (4.5 GB), so the test is `#[ignore]`. A
//! missing capture fails the test unless `TRUNKER_ALLOW_MISSING_SAMPLES=1`
//! is set; set `TRUNKER_WIDEBAND_IQ` to read it from another path. Run with:
//!
//! ```text
//! cargo test --release -p trunker --test wideband_recordings -- --ignored
//! ```

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use trunker::call_stream::CallEvent;
use trunker::decode::trunked::{self, TrunkedDecoderConfig};
use trunker::decode::{DecoderEvent, EventSink};
use trunker::dsp::channelizer::FrontEnd;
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

/// Capture center frequency (also the control channel) in hertz.
const CENTER_FREQUENCY_HZ: u64 = 852_350_000;

/// Seconds between heartbeats; heartbeats are counted in samples, so they
/// double as a deterministic clock for bounding the run.
const HEARTBEAT_SECONDS: u64 = 10;

/// Heartbeats to run before the sink asks the decoder to stop
/// (12 x 10 s = 120 s of signal).
const HEARTBEATS_TO_RUN: u32 = 12;

/// Fewest calls with audio expected in the first 120 s (35 when written);
/// guards against a silent pipeline.
const MIN_RECORDED_CALLS: usize = 15;

/// Size of the WAV header in bytes.
const WAV_HEADER_BYTES: u64 = 44;

/// Bytes of one 20 ms audio block in a recording (160 16-bit samples).
const WAV_BYTES_PER_BLOCK: u64 = 320;

/// Counts the audio blocks served for each call, keyed by
/// `{talkgroup}_{call_id}`, the name its recording should have.
#[derive(Default)]
struct ServedCalls {
    talkgroups: BTreeMap<u64, u16>,
    audio_blocks: BTreeMap<String, u64>,
    heartbeats: u32,
}

impl EventSink for ServedCalls {
    fn handle(&mut self, event: DecoderEvent) -> bool {
        match event {
            DecoderEvent::Call(CallEvent::Started(start)) => {
                self.talkgroups
                    .insert(start.id.value(), start.talkgroup.value());
            }
            DecoderEvent::Call(CallEvent::Audio(audio)) => {
                let id = audio.id.value();
                let name = format!("{}_{id}", self.talkgroups[&id]);
                *self.audio_blocks.entry(name).or_default() += 1;
            }
            DecoderEvent::Heartbeat { .. } => self.heartbeats += 1,
            _ => {}
        }
        self.heartbeats < HEARTBEATS_TO_RUN
    }
}

fn decoder_config(output_dir: &Path) -> TrunkedDecoderConfig {
    TrunkedDecoderConfig {
        sample_rate: SAMPLE_RATE,
        center_frequency: CENTER_FREQUENCY_HZ,
        cc_offset_hz: 0.0,
        modulation: Modulation::Cqpsk,
        nid_integrity: NidIntegrityPolicy::Strict,
        call_timeout: 3.0,
        decode_audio: true,
        output_dir: Some(output_dir.to_path_buf()),
        audio_format: AudioFormat::Wav,
        max_voices: None,
        json_output: false,
        heartbeat_seconds: HEARTBEAT_SECONDS,
        control_channels: Vec::new(),
        realtime: false,
        front_end: FrontEnd::default(),
    }
}

/// Decode the capture into `output_dir`, returning what was served.
fn decode_into(capture: &Path, output_dir: &Path) -> ServedCalls {
    let reader = Cf32Reader::open(capture, SAMPLE_RATE).expect("open wideband capture");
    let mut source = SampleSource::Cf32(reader);
    let running = Arc::new(AtomicBool::new(true));
    let mut served = ServedCalls::default();
    trunked::decode_trunked(
        &mut source,
        &decoder_config(output_dir),
        &running,
        Some(&mut served),
    )
    .expect("decode_trunked should finish cleanly");
    assert_eq!(served.heartbeats, HEARTBEATS_TO_RUN, "run not bounded");
    served
}

/// Every recording in `dir`, by file name, with its contents.
fn recordings(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .expect("read output directory")
        .map(|entry| {
            let entry = entry.expect("directory entry");
            let name = entry.file_name().into_string().expect("UTF-8 name");
            let bytes = std::fs::read(entry.path()).expect("read recording");
            (name, bytes)
        })
        .collect()
}

/// Audio blocks in each recording, keyed by name without the extension.
fn recorded_blocks(files: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, u64> {
    files
        .iter()
        .map(|(name, bytes)| {
            let stem = name.strip_suffix(".wav").expect("only WAV recordings");
            let audio_bytes = bytes.len() as u64 - WAV_HEADER_BYTES;
            assert_eq!(audio_bytes % WAV_BYTES_PER_BLOCK, 0, "{name} is ragged");
            (stem.to_string(), audio_bytes / WAV_BYTES_PER_BLOCK)
        })
        .collect()
}

#[test]
#[ignore = "needs the 4.5 GB wideband capture in samples/iq/"]
fn recordings_match_served_calls_and_repeat_exactly() {
    let Some(capture) = require_sample(&WIDEBAND) else {
        return;
    };
    let first_dir = tempfile::tempdir().expect("temp dir");
    let second_dir = tempfile::tempdir().expect("temp dir");

    let served = decode_into(&capture, first_dir.path());
    decode_into(&capture, second_dir.path());

    let first = recordings(first_dir.path());
    eprintln!(
        "calls={} calls_with_audio={} recordings={}",
        served.talkgroups.len(),
        served.audio_blocks.len(),
        first.len()
    );
    assert_eq!(
        recorded_blocks(&first),
        served.audio_blocks,
        "recordings differ from served calls"
    );
    assert!(
        first.len() >= MIN_RECORDED_CALLS,
        "only {} recordings in {} s",
        first.len(),
        u64::from(HEARTBEATS_TO_RUN) * HEARTBEAT_SECONDS
    );
    assert!(
        recordings(second_dir.path()) == first,
        "second run wrote different recordings"
    );
}
