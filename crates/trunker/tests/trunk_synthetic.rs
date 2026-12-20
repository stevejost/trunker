//! `p25 trunk` end to end on a synthetic wideband signal (#68).
//!
//! The signal is built here, so the test needs no recording and runs in
//! plain `cargo test`. It holds two CQPSK channels 25 kHz apart:
//!
//! - a control channel sending IDEN_UP, then GRP_V_CH_GRANT of the voice
//!   channel to a talkgroup for a while, then IDEN_UP again;
//! - the voice channel, idle until after the first grant, then one clear
//!   call: HDU, LDU1, LDU2, LDU1, LDU2 carrying known IMBE frames, and a
//!   TDU.
//!
//! It is written to a CF32 file and decoded by the trunked decoder, so the
//! whole path runs: file reader, channelizer, control channel following,
//! grants, channel manager, voice threads, call stream and vocoder. The
//! test checks the call events, the IMBE frames decoded and the call's
//! PCM, against the vocoder run here on the frames sent. All IDs are
//! synthetic.

mod synthetic;

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use num_complex::Complex;

use trunker::call_stream::CallEvent;
use trunker::decode::trunked::{self, TrunkedDecoderConfig};
use trunker::decode::{DecoderEvent, EventSink};
use trunker::dsp::cqpsk_mod::cqpsk_modulate;
use trunker::investigate::bundle::{self, RunSettings};
use trunker::investigate::{
    InvestigateConfig, InvestigateHandle, Investigation, SaveAccepted, SaveRefusal,
};
use trunker::output::call_writer::AudioFormat;
use trunker::p25::nid::NidIntegrityPolicy;
use trunker::p25::types::{Dibit, Frequency};
use trunker::pipeline::Modulation;
use trunker::sdr::cf32_reader::Cf32Reader;
use trunker::sdr::passband::Passband;
use trunker::sdr::sample_source::SampleSource;
use trunker::signal::{SignalControl, SignalOutput, SignalSetup, SignalSubscription};
use trunker::vocoder::{AudioBuffer, ImbeDecoder, ReceivedFrame, SAMPLES_PER_FRAME};
use trunker_wire::{
    CompareSide, ShadowCompare, ShadowInspect, ShadowState, SignalEvent, SignalInspect,
    SignalWindow,
};

use synthetic::{
    ALGORITHM_CLEAR, DUID_LDU1, DUID_LDU2, FRAMES_PER_LDU, ImbeChunks, TSBK_DATA_BYTES,
};

// ---------------------------------------------------------------------------
// The system
// ---------------------------------------------------------------------------

/// Wideband sample rate: both channels, 12.5 kHz either side of the
/// center, lie well inside its usable band.
const SAMPLE_RATE: u32 = 96_000;

/// Samples per symbol at [`SAMPLE_RATE`] (4800 baud).
const SAMPLES_PER_SYMBOL: usize = 20;

/// Raised cosine roll-off of the CQPSK transmit filter (TIA-102.BAAA-B §8.3).
const EXCESS_BANDWIDTH: f32 = 0.2;

/// Network access code of both channels.
const NAC: u16 = 0x293;

/// Channel identifier announced by IDEN_UP.
const IDENTIFIER: u8 = 6;

/// Base frequency of [`IDENTIFIER`] (hertz).
const BASE_FREQUENCY_HZ: u64 = 851_000_000;

/// Channel spacing of [`IDENTIFIER`] (hertz).
const CHANNEL_SPACING_HZ: u64 = 6_250;

/// The voice channel: identifier 6, channel 4, so 851.025 MHz.
const VOICE_CHANNEL: u16 = 0x6004;

/// Voice channel frequency (hertz).
const VOICE_HZ: u64 = BASE_FREQUENCY_HZ + 4 * CHANNEL_SPACING_HZ;

/// Control channel frequency (hertz), 25 kHz below the voice channel.
const CONTROL_HZ: u64 = VOICE_HZ - 25_000;

/// Capture center, halfway between the two channels (hertz).
const CENTER_HZ: u64 = VOICE_HZ - 12_500;

/// Synthetic talkgroup of the call.
const TALKGROUP: u16 = 1001;

/// Synthetic unit that keys up.
const SOURCE: u32 = 4242;

/// Grant service options: clear, not emergency, priority 4.
const SERVICE_OPTIONS: u8 = 0x04;

// ---------------------------------------------------------------------------
// Timeline, in symbols from the start of the capture
// ---------------------------------------------------------------------------

/// Idle symbols before the control channel's first TSDU.
const CONTROL_WARMUP_SYMBOLS: usize = 1_000;

/// TSDUs starting in `GRANT_START_SYMBOL..VOICE_START_SYMBOL` carry the
/// grant; the others carry only IDEN_UP.
const GRANT_START_SYMBOL: usize = 2_000;

/// Start of the voice channel's HDU, 0.21 s after the first grant: time
/// for the new voice pipeline to lock to the idle carrier.
const VOICE_START_SYMBOL: usize = 3_000;

/// Idle symbols after the TDU.
const TAIL_SYMBOLS: usize = 1_000;

/// LDUs in the call: two superframes.
const LDUS: usize = 4;

/// Voice frames in the call.
const FRAMES: usize = LDUS * FRAMES_PER_LDU;

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// Last-block flag of a TSBK's opcode octet.
const LAST_BLOCK: u8 = 0x80;

/// TSBK opcodes (TIA-102.AABC-E §4.2.1.1, §6.2.9).
const GRP_V_CH_GRANT: u8 = 0x00;
const IDEN_UP: u8 = 0x3D;

/// A standard (MFID 0) TSBK's data octets.
fn tsbk(opcode: u8, last_block: bool, arguments: [u8; 8]) -> [u8; TSBK_DATA_BYTES] {
    let octet0 = if last_block {
        LAST_BLOCK | opcode
    } else {
        opcode
    };
    synthetic::tsbk_data(octet0, arguments)
}

/// IDEN_UP for [`IDENTIFIER`] (TIA-102.AABC-E §6.2.9): 12.5 kHz
/// bandwidth, transmit offset -45 MHz, [`CHANNEL_SPACING_HZ`] and
/// [`BASE_FREQUENCY_HZ`].
fn iden_up(last_block: bool) -> [u8; TSBK_DATA_BYTES] {
    let bandwidth = 12_500 / 125; // 9 bits, 125 Hz units
    let transmit_offset = 45_000_000 / 250_000; // 9 bits: sign 0 (below), 250 kHz units
    let spacing = CHANNEL_SPACING_HZ / 125; // 10 bits, 125 Hz units
    let base = BASE_FREQUENCY_HZ / 5; // 32 bits, 5 Hz units
    let fields = (u64::from(IDENTIFIER) << 60)
        | (bandwidth << 51)
        | (transmit_offset << 42)
        | (spacing << 32)
        | base;
    tsbk(IDEN_UP, last_block, fields.to_be_bytes())
}

/// GRP_V_CH_GRANT of [`VOICE_CHANNEL`] to [`TALKGROUP`] for [`SOURCE`]
/// (TIA-102.AABC-E §4.2.1.1).
fn group_voice_grant() -> [u8; TSBK_DATA_BYTES] {
    let [channel_high, channel_low] = VOICE_CHANNEL.to_be_bytes();
    let [talkgroup_high, talkgroup_low] = TALKGROUP.to_be_bytes();
    let [_, source_high, source_mid, source_low] = SOURCE.to_be_bytes();
    tsbk(
        GRP_V_CH_GRANT,
        true,
        [
            SERVICE_OPTIONS,
            channel_high,
            channel_low,
            talkgroup_high,
            talkgroup_low,
            source_high,
            source_mid,
            source_low,
        ],
    )
}

/// GRP_V_CH_USR link control naming the same call as the grant
/// (TIA-102.AABF-D §7.3.1).
fn group_voice_link_control() -> [u8; 9] {
    let mut link_control = [0u8; 9];
    link_control[2] = SERVICE_OPTIONS;
    link_control[4..6].copy_from_slice(&TALKGROUP.to_be_bytes());
    link_control[6..9].copy_from_slice(&SOURCE.to_be_bytes()[1..]);
    link_control
}

/// Encryption sync of a clear call: zero MI, clear algorithm, key 0.
fn clear_encryption_sync() -> [u8; 12] {
    let mut encryption_sync = [0u8; 12];
    encryption_sync[9] = ALGORITHM_CLEAR;
    encryption_sync
}

// ---------------------------------------------------------------------------
// Signal
// ---------------------------------------------------------------------------

/// The call's IMBE frames: chunks from a fixed xorshift sequence, each
/// cut to its width.
fn imbe_frames() -> Vec<ImbeChunks> {
    const WIDTHS: [u32; 8] = [12, 12, 12, 12, 11, 11, 11, 7];
    let mut state: u32 = 0x1234_5678;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    (0..FRAMES)
        .map(|_| WIDTHS.map(|width| next() & ((1 << width) - 1)))
        .collect()
}

/// Control channel dibits, `length` long, granting the call.
fn control_channel(length: usize) -> Vec<Dibit> {
    control_channel_granting(length, &[VOICE_START_SYMBOL])
}

/// Control channel dibits, `length` long, granting a call starting at
/// each of `call_starts` for the [`GRANT_START_SYMBOL`] to
/// [`VOICE_START_SYMBOL`] lead before it.
fn control_channel_granting(length: usize, call_starts: &[usize]) -> Vec<Dibit> {
    let lead = VOICE_START_SYMBOL - GRANT_START_SYMBOL;
    let mut dibits = synthetic::idle_dibits(CONTROL_WARMUP_SYMBOLS);
    while dibits.len() < length {
        let position = dibits.len();
        let granting = call_starts
            .iter()
            .any(|&start| (start - lead..start).contains(&position));
        let second = if granting {
            group_voice_grant()
        } else {
            iden_up(true)
        };
        dibits.extend(synthetic::tsdu(NAC, &[iden_up(false), second]));
    }
    dibits.truncate(length);
    dibits
}

/// Voice channel dibits: idle, the call, then idle.
fn voice_channel(frames: &[ImbeChunks]) -> Vec<Dibit> {
    voice_channel_calls(frames, &[VOICE_START_SYMBOL])
}

/// Voice channel dibits: idle, then the call starting at each of
/// `call_starts` (in order, each after the last ended), then idle.
fn voice_channel_calls(frames: &[ImbeChunks], call_starts: &[usize]) -> Vec<Dibit> {
    let link_control = synthetic::link_control_pieces(&group_voice_link_control());
    let encryption_sync = synthetic::encryption_sync_pieces(&clear_encryption_sync());
    let mut dibits = Vec::new();
    for &call_start in call_starts {
        let idle_start = dibits.len();
        dibits.extend((idle_start..call_start).map(synthetic::idle));
        dibits.extend(synthetic::hdu(NAC, TALKGROUP));
        for (index, ldu_frames) in frames.chunks_exact(FRAMES_PER_LDU).enumerate() {
            let (duid, pieces) = if index % 2 == 0 {
                (DUID_LDU1, &link_control)
            } else {
                (DUID_LDU2, &encryption_sync)
            };
            let ldu_frames = ldu_frames.try_into().expect("9 frames per LDU");
            dibits.extend(synthetic::ldu(NAC, duid, ldu_frames, pieces));
        }
        dibits.extend(synthetic::tdu(NAC));
    }
    let start = dibits.len();
    dibits.extend((start..start + TAIL_SYMBOLS).map(synthetic::idle));
    dibits
}

/// The two channels, each shifted to its offset from the center.
fn wideband_signal(frames: &[ImbeChunks]) -> Vec<Complex<f32>> {
    wideband_signal_calls(frames, &[VOICE_START_SYMBOL])
}

/// [`wideband_signal`] with the call made at each of `call_starts`.
fn wideband_signal_calls(frames: &[ImbeChunks], call_starts: &[usize]) -> Vec<Complex<f32>> {
    let voice = voice_channel_calls(frames, call_starts);
    let control = control_channel_granting(voice.len(), call_starts);
    let channels = [(control, CONTROL_HZ), (voice, VOICE_HZ)].map(|(dibits, hz)| {
        let offset = hz as f64 - CENTER_HZ as f64;
        (
            cqpsk_modulate(&dibits, SAMPLES_PER_SYMBOL, EXCESS_BANDWIDTH),
            offset,
        )
    });
    synthetic::mix(&channels, SAMPLE_RATE)
}

/// The vocoder's PCM for `frames` received without errors, as one call's
/// voice thread decodes it.
fn expected_pcm(frames: &[ImbeChunks]) -> Vec<f32> {
    let mut decoder = ImbeDecoder::new();
    let mut buffer: AudioBuffer = [0.0; SAMPLES_PER_FRAME];
    frames
        .iter()
        .flat_map(|&chunks| {
            decoder.decode(ReceivedFrame::new(chunks, [0; 7]), &mut buffer);
            buffer
        })
        .collect()
}

/// `signal` as a CF32 file.
fn cf32_file(signal: &[Complex<f32>]) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().expect("create a temporary file");
    let bytes: Vec<u8> = signal
        .iter()
        .flat_map(|sample| [sample.re, sample.im])
        .flat_map(f32::to_ne_bytes)
        .collect();
    file.write_all(&bytes).expect("write the capture");
    file
}

// ---------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------

/// What the decoder reported.
#[derive(Default)]
struct Decoded {
    /// Frequencies of the control channels acquired (hertz).
    acquired: Vec<u64>,
    /// IMBE chunks of every voice frame, in order.
    voice_frames: Vec<ImbeChunks>,
    /// One line per call event, without timestamps or PCM.
    calls: Vec<String>,
    /// Every call PCM sample, in order.
    pcm: Vec<f32>,
}

impl Decoded {
    fn record_call(&mut self, event: &CallEvent) {
        let line = match event {
            CallEvent::Started(start) => format!(
                "start tg{} src{:?} {} encrypted={} emergency={}",
                start.talkgroup.value(),
                start.source.map(|source| source.value()),
                start.frequency.hz(),
                start.encrypted,
                start.emergency,
            ),
            CallEvent::Audio(audio) => {
                self.pcm.extend(&audio.samples);
                format!("audio #{}", audio.sequence)
            }
            CallEvent::Updated(update) => format!("update {update:?}"),
            CallEvent::Ended(end) => format!(
                "end {:?} frames={} encrypted={}",
                end.reason, end.frame_count, end.encrypted
            ),
        };
        self.calls.push(line);
    }
}

impl EventSink for Decoded {
    fn handle(&mut self, event: DecoderEvent) -> bool {
        match event {
            DecoderEvent::CcAcquired(acquired) => self.acquired.push(acquired.frequency.hz()),
            DecoderEvent::VoiceFrame(frame) => self.voice_frames.push(frame.chunks),
            DecoderEvent::Call(call) => self.record_call(&call),
            _ => {}
        }
        true
    }
}

/// The voice headers, link control words, encryption syncs and
/// low-speed data of the decoder's JSON output, one line each.
fn voice_data(json: &str) -> Vec<String> {
    json.lines()
        .filter_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).expect("a JSON line");
            let text = |key: &str| value[key].to_string();
            match value["type"].as_str()? {
                "voice_header" => {
                    Some(format!("HDU tg{} {}", text("talkgroup"), text("algorithm")))
                }
                "link_control" => Some(format!("LC {}", text("lc_data"))),
                "crypto_control" => Some(format!("ES {}", text("algorithm"))),
                "data_fragment" => Some(format!("LSD {}", text("data"))),
                _ => None,
            }
        })
        .collect()
}

/// Decode `signal` with the trunked decoder, following [`CONTROL_HZ`]:
/// the events it reported and its JSON output.
fn decode(signal: &[Complex<f32>]) -> (Decoded, String) {
    let mut decoded = Decoded::default();
    let json = decode_into(signal, Run::default(), &mut decoded);
    (decoded, json)
}

/// What a decode runs besides the decoder.
#[derive(Default)]
struct Run {
    /// Keep the channels in this investigate buffer.
    investigate: Option<InvestigateHandle>,
    /// Run this signal feed.
    signal: Option<Arc<SignalControl>>,
    /// Report quality (`--quality`).
    quality: bool,
}

/// Decode `signal` into `sink` with `run`; return the JSON output.
fn decode_into(signal: &[Complex<f32>], run: Run, sink: &mut dyn EventSink) -> String {
    let file = cf32_file(signal);
    let config = TrunkedDecoderConfig {
        sample_rate: SAMPLE_RATE,
        center_frequency: CENTER_HZ,
        cc_offset_hz: 0.0,
        modulation: Modulation::Cqpsk,
        nid_integrity: NidIntegrityPolicy::Strict,
        call_timeout: 3.0,
        decode_audio: true,
        output_dir: None,
        audio_format: AudioFormat::Wav,
        max_voices: None,
        json_output: true,
        heartbeat_seconds: 0,
        control_channels: vec![CONTROL_HZ],
        realtime: false,
        investigate: run.investigate,
        signal: run.signal,
    };
    let reader = Cf32Reader::open(file.path(), SAMPLE_RATE).expect("open the capture");
    let mut source = SampleSource::Cf32(reader);
    let running = Arc::new(AtomicBool::new(true));
    let mut json = Vec::new();
    trunked::decode_trunked_to(
        &mut source,
        &config,
        run.quality,
        &running,
        Some(sink),
        &mut json,
    )
    .expect("the decode finishes cleanly");
    String::from_utf8(json).expect("UTF-8 JSON")
}

#[test]
fn synthetic_call_is_decoded_end_to_end() {
    let frames = imbe_frames();
    let (decoded, json) = decode(&wideband_signal(&frames));

    assert_eq!(
        decoded.acquired,
        [CONTROL_HZ],
        "control channel acquisition"
    );

    let mut expected_calls = vec![format!(
        "start tg{TALKGROUP} srcSome({SOURCE}) {VOICE_HZ} encrypted=false emergency=false"
    )];
    expected_calls.extend((0..FRAMES).map(|sequence| format!("audio #{sequence}")));
    expected_calls.push(format!(
        "end SimpleTerminator frames={FRAMES} encrypted=false"
    ));
    assert_eq!(decoded.calls, expected_calls, "call events");

    let link_control: String = group_voice_link_control()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect();
    let link_control = format!("LC \"{link_control}\"");
    let mut expected_data = vec![format!("HDU tg{TALKGROUP} \"Unencrypted\"")];
    for _ in 0..LDUS / 2 {
        expected_data.extend([link_control.clone(), "LSD 0".into()]);
        expected_data.extend(["ES \"Unencrypted\"".into(), "LSD 0".into()]);
    }
    assert_eq!(voice_data(&json), expected_data, "voice data units");

    assert!(
        decoded.voice_frames == frames,
        "IMBE frames: {} decoded, {} sent, first difference at {:?}",
        decoded.voice_frames.len(),
        frames.len(),
        decoded
            .voice_frames
            .iter()
            .zip(&frames)
            .position(|(got, sent)| got != sent)
    );

    // Raw vocoder output, so equal to the bit: the same frames through the
    // same vocoder on the same platform.
    let expected = expected_pcm(&frames);
    assert_eq!(decoded.pcm.len(), FRAMES * SAMPLES_PER_FRAME, "PCM samples");
    let nonzero = expected.iter().filter(|&&sample| sample != 0.0).count();
    assert!(
        nonzero > expected.len() / 2,
        "the call is mostly silent: {nonzero} of {} samples non-zero",
        expected.len()
    );
    assert!(
        decoded
            .pcm
            .iter()
            .map(|s| s.to_bits())
            .eq(expected.iter().map(|s| s.to_bits())),
        "PCM differs from the vocoder's at sample {:?}",
        decoded
            .pcm
            .iter()
            .zip(&expected)
            .position(|(got, want)| got.to_bits() != want.to_bits())
    );
}

// ---------------------------------------------------------------------------
// The investigate buffer (#236)
// ---------------------------------------------------------------------------

/// A sink that asks for a save of the first call as soon as it starts.
struct Investigating {
    decoded: Decoded,
    investigate: InvestigateHandle,
    answer: Option<Result<SaveAccepted, SaveRefusal>>,
}

impl EventSink for Investigating {
    fn handle(&mut self, event: DecoderEvent) -> bool {
        if let DecoderEvent::Call(CallEvent::Started(start)) = &event
            && self.answer.is_none()
        {
            self.answer = Some(self.investigate.request_save(start.id));
        }
        self.decoded.handle(event)
    }
}

#[test]
fn a_saved_call_replays_to_the_frames_the_decoder_decoded() {
    let frames = imbe_frames();
    let signal = wideband_signal(&frames);
    let (plain, plain_json) = decode(&signal);

    let root = tempfile::tempdir().expect("a temporary folder");
    let settings = RunSettings {
        sample_rate: SAMPLE_RATE,
        center_frequency_hz: CENTER_HZ,
        modulation: Modulation::Cqpsk,
        nid_integrity: NidIntegrityPolicy::Strict,
        cqpsk_rx_filter: trunker::dsp::cqpsk_rx_filter::CqpskRxFilter::Spec,
        call_timeout_s: 3.0,
        window_s: 120,
        binary_version: "test".into(),
        git_sha: None,
    };
    let config = InvestigateConfig::new(120, root.path().join("saves"), settings);
    let investigation = Investigation::start(config).expect("the buffer starts");
    let mut sink = Investigating {
        decoded: Decoded::default(),
        investigate: investigation.handle(),
        answer: None,
    };
    let run = Run {
        investigate: Some(investigation.handle()),
        ..Run::default()
    };
    let json = decode_into(&signal, run, &mut sink);
    investigation.finish();

    // The buffer changes nothing the decoder outputs.
    assert_eq!(json, plain_json, "JSON output with the buffer on");
    assert_eq!(sink.decoded.calls, plain.calls, "call events");
    assert!(
        sink.decoded.voice_frames == plain.voice_frames,
        "voice frames"
    );

    let accepted = sink
        .answer
        .expect("a save was asked for")
        .expect("the save is accepted");
    let bundle_dir = root.path().join("saves").join(&accepted.bundle);
    let manifest = bundle::read_manifest(&bundle_dir).expect("a manifest");
    assert_eq!(manifest.status, "complete", "{manifest:?}");
    assert_eq!(manifest.talkgroup, TALKGROUP);
    let roles: Vec<(&str, u64)> = manifest
        .channels
        .iter()
        .map(|channel| (channel.role.as_str(), channel.frequency_hz))
        .collect();
    assert_eq!(roles, [("voice", VOICE_HZ), ("control", CONTROL_HZ)]);
    assert_eq!(manifest.frames as usize, FRAMES, "frames saved");
    assert!(manifest.cc_lines > 0, "control channel lines saved");

    // The saved IF decodes again to exactly the frames decoded live.
    let args = trunker::debug::replay::ReplayArgs {
        bundle: bundle_dir.clone(),
        out: None,
    };
    let mut report = Vec::new();
    trunker::debug::replay::run(&args, &mut report).expect("the replay runs");
    let summary: serde_json::Value = serde_json::from_slice(
        &std::fs::read(bundle_dir.join("replay/replay.json")).expect("a replay summary"),
    )
    .expect("JSON");
    let channel = &summary[0];
    assert_eq!(channel["frequency_hz"], VOICE_HZ, "{summary}");
    assert_eq!(channel["partial_runs"], 0, "{summary}");
    assert_eq!(channel["saved_frames"], FRAMES, "{summary}");
    assert_eq!(channel["matching"], FRAMES, "{summary}");
    assert_eq!(channel["replayed_frames"], FRAMES, "{summary}");
    let replayed =
        std::fs::read_to_string(bundle_dir.join("replay/frames.jsonl")).expect("replayed frames");
    assert_eq!(replayed.lines().count(), FRAMES);
    let wav = std::fs::metadata(bundle_dir.join(format!("replay/{VOICE_HZ}.wav")))
        .expect("the replayed audio");
    assert_eq!(wav.len() as usize, 44 + FRAMES * SAMPLES_PER_FRAME * 2);
}

// ---------------------------------------------------------------------------
// Signal feed (--signal-debug)
// ---------------------------------------------------------------------------

/// The events of a decode, with the signal feed's apart.
#[derive(Default)]
struct WithSignal {
    decoded: Decoded,
    outputs: Vec<SignalOutput>,
}

impl EventSink for WithSignal {
    fn handle(&mut self, event: DecoderEvent) -> bool {
        match event {
            DecoderEvent::Signal(output) => {
                self.outputs.push(*output);
                true
            }
            other => self.decoded.handle(other),
        }
    }
}

/// The signal feed for the synthetic capture.
fn signal_control() -> Arc<SignalControl> {
    let setup = SignalSetup {
        system: "srrcs".into(),
        device: "file".into(),
        sample_rate: SAMPLE_RATE,
        center: Frequency::from_hz(CENTER_HZ),
        passband: Passband::Flat,
        modulation: Modulation::Cqpsk,
    };
    Arc::new(SignalControl::new(setup).expect("a valid sample rate"))
}

/// Decode `signal` with the feed `control` running: the events, the
/// feed's outputs and the JSON output.
fn decode_with_signal(
    signal: &[Complex<f32>],
    control: &Arc<SignalControl>,
    quality: bool,
) -> (WithSignal, String) {
    let mut sink = WithSignal::default();
    let run = Run {
        signal: Some(Arc::clone(control)),
        quality,
        ..Run::default()
    };
    let json = decode_into(signal, run, &mut sink);
    (sink, json)
}

/// The feed's outputs as the JSON its clients get.
fn serialized(outputs: &[SignalOutput]) -> String {
    outputs
        .iter()
        .map(|output| {
            let event = match output {
                SignalOutput::Spectrum(row) => return format!("{:?}\n", row.to_payload()),
                SignalOutput::Table(table) => SignalEvent::Table(table.clone()),
                SignalOutput::Inspect { inspect, .. } => {
                    SignalEvent::Inspect(inspect.as_ref().clone())
                }
                SignalOutput::Log(entries) => SignalEvent::Log {
                    entries: entries.clone(),
                },
            };
            serde_json::to_string(&event).expect("JSON") + "\n"
        })
        .collect()
}

/// The signal feed reads the decode and never changes it: the decoder's
/// output is byte-identical without the feed, with it and no subscriber,
/// and with a subscriber inspecting the voice channel and another the
/// control channel. The subscribed run gets spectrum rows, tables and
/// inspect events, none carrying a unit ID.
#[test]
fn the_signal_feed_never_changes_the_decode() {
    let signal = wideband_signal(&imbe_frames());
    let (plain, plain_json) = decode(&signal);

    let control = signal_control();
    let (idle, idle_json) = decode_with_signal(&signal, &control, false);
    assert_eq!(idle_json, plain_json, "JSON output with the feed on");
    assert_eq!(idle.decoded.calls, plain.calls, "call events");
    assert!(idle.outputs.is_empty(), "nothing without a subscriber");

    let window = SignalWindow::ThirtySeconds;
    let voice = control.subscribe(window, Some(VOICE_HZ)).subscription;
    let cc = control.subscribe(window, Some(CONTROL_HZ)).subscription;
    assert!(voice.is_some() && cc.is_some(), "both accepted");
    let (watched, watched_json) = decode_with_signal(&signal, &control, false);
    assert_eq!(watched_json, plain_json, "JSON output while inspected");
    assert_eq!(watched.decoded.calls, plain.calls, "call events");
    assert!(watched.decoded.pcm == plain.pcm, "call audio");
    assert!(
        watched.decoded.voice_frames == plain.voice_frames,
        "voice frames"
    );

    let outputs = &watched.outputs;
    let rows = outputs
        .iter()
        .filter(|output| matches!(output, SignalOutput::Spectrum(_)))
        .count();
    let seconds = signal.len() as f64 / f64::from(SAMPLE_RATE);
    let expected = 5.0 * seconds;
    assert!(
        (rows as f64 - expected).abs() <= 1.0,
        "{rows} rows in {seconds} s"
    );
    assert!(
        outputs
            .iter()
            .any(|output| matches!(output, SignalOutput::Table(_))),
        "a table"
    );
    for frequency in [VOICE_HZ, CONTROL_HZ] {
        let points = outputs
            .iter()
            .filter_map(|output| match output {
                SignalOutput::Inspect { inspect, .. } if inspect.frequency_hz == frequency => {
                    Some(inspect.constellation.len())
                }
                _ => None,
            })
            .sum::<usize>();
        assert!(points > 0, "constellation points of {frequency}");
    }
    let text = serialized(outputs);
    assert!(
        !text.contains(&SOURCE.to_string()),
        "the synthetic unit ID never reaches the feed"
    );
}

/// The control channel's power over `range` of its samples, dBFS in the
/// mixed capture.
fn control_power_dbfs(range: std::ops::Range<usize>) -> f64 {
    let length = voice_channel(&imbe_frames()).len();
    let baseband = cqpsk_modulate(
        &control_channel(length),
        SAMPLES_PER_SYMBOL,
        EXCESS_BANDWIDTH,
    );
    let span = &baseband[range];
    let power = span.iter().map(|x| f64::from(x.norm_sqr())).sum::<f64>() / span.len() as f64;
    // `synthetic::mix` scales each of the two channels by 1/2.
    10.0 * (power / 4.0).log10()
}

/// The table's spectral power of the control channel is its power over
/// the stream second the table measured, and agrees with the power
/// `--quality` measures on its symbols. The two spans differ: the first
/// second starts with the idle warmup, whose fixed pattern has less power
/// than the TSBKs the symbol power counts once synced. So each is checked
/// against the signal's own power over its span, and they against each
/// other within the difference of the spans.
#[test]
fn spectral_power_agrees_with_the_symbol_power() {
    let signal = wideband_signal(&imbe_frames());
    let control = signal_control();
    let _subscription = control.subscribe(SignalWindow::ThirtySeconds, None);
    let (watched, json) = decode_with_signal(&signal, &control, true);

    let symbol_power = json
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON"))
        .find(|value| value["type"] == "channel_quality" && value["role"] == "control")
        .and_then(|value| value["power_dbfs"].as_f64())
        .expect("the control channel's symbol power");
    let tables: Vec<f64> = watched
        .outputs
        .iter()
        .filter_map(|output| match output {
            SignalOutput::Table(table) => table
                .rows
                .iter()
                .find(|row| row.frequency_hz == CONTROL_HZ)
                .and_then(|row| row.power_dbfs),
            _ => None,
        })
        .collect();
    let [spectral_power] = tables[..] else {
        panic!("one table with the control channel's power: {tables:?}");
    };
    let first_second = control_power_dbfs(0..SAMPLE_RATE as usize);
    let synced = control_power_dbfs(CONTROL_WARMUP_SYMBOLS * SAMPLES_PER_SYMBOL..signal.len());
    assert!(
        (spectral_power - first_second).abs() <= 0.2,
        "spectral {spectral_power} dBFS, signal {first_second} dBFS"
    );
    assert!(
        (symbol_power - synced).abs() <= 0.2,
        "symbols {symbol_power} dBFS, signal {synced} dBFS"
    );
    assert!(
        (spectral_power - symbol_power).abs() <= 0.5 + (first_second - synced).abs(),
        "spectral {spectral_power} dBFS, symbols {symbol_power} dBFS"
    );
}

/// The capture padded with silence to `seconds`, so a later table covers
/// the whole call.
fn padded(signal: &[Complex<f32>], seconds: f64) -> Vec<Complex<f32>> {
    let mut padded = signal.to_vec();
    padded.resize(
        (seconds * f64::from(SAMPLE_RATE)) as usize,
        Complex::default(),
    );
    padded
}

/// The table's voice frame figures are `--quality`'s: the last table,
/// whose window covers the whole call, counts the voice channel's frames
/// and impaired share as the `channel_quality` line does.
#[test]
fn the_table_counts_the_frames_quality_counts() {
    let signal = padded(&wideband_signal(&imbe_frames()), 2.1);
    let control = signal_control();
    let _subscription = control.subscribe(SignalWindow::ThirtySeconds, None);
    let (watched, json) = decode_with_signal(&signal, &control, true);

    let quality = json
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON"))
        .find(|value| value["type"] == "channel_quality" && value["role"] == "voice")
        .expect("the voice channel's quality");
    let row = watched
        .outputs
        .iter()
        .rev()
        .find_map(|output| match output {
            SignalOutput::Table(table) => Some(table),
            _ => None,
        })
        .and_then(|table| table.rows.iter().find(|row| row.frequency_hz == VOICE_HZ))
        .expect("the voice channel's row");
    assert_eq!(Some(row.frames), quality["frames_expected"].as_u64());
    assert!(row.frames > 0);
    let impaired = quality["impaired_pct"].as_f64().expect("impaired %");
    let row_impaired = row.impaired_pct.expect("impaired % in the row");
    assert!(
        (row_impaired - impaired).abs() < 0.01,
        "{row_impaired} vs {impaired}"
    );
}

/// The spectrum rows and the tables depend only on the stream: two runs
/// give the same. (Inspect events read voice threads at their own pace,
/// and log entries carry wall-clock times, so those are not compared.)
#[test]
fn the_spectrum_and_tables_are_reproducible() {
    let signal = wideband_signal(&imbe_frames());
    let run = || {
        let control = signal_control();
        let _subscription = control.subscribe(SignalWindow::ThirtySeconds, None);
        let (watched, _) = decode_with_signal(&signal, &control, false);
        watched
            .outputs
            .into_iter()
            .filter(|output| matches!(output, SignalOutput::Spectrum(_) | SignalOutput::Table(_)))
            .collect::<Vec<_>>()
    };
    let first = run();
    assert!(!first.is_empty());
    assert_eq!(first, run());
}

// ---------------------------------------------------------------------------
// The shadow receiver (shadow receiver design §5)
// ---------------------------------------------------------------------------

/// A change a [`Tuning`] sink makes to its subscription's session.
#[derive(Clone, Copy)]
enum Change {
    Tune(&'static str, f64),
    Reset,
}

/// A sink that makes `changes` to `subscription`'s shadow receiver
/// session as the stream passes each one's stream time, in milliseconds,
/// as a client would, and keeps the replies.
struct Tuning {
    with_signal: WithSignal,
    subscription: SignalSubscription,
    changes: std::collections::VecDeque<(u64, Change)>,
    replies: Vec<SignalEvent>,
}

impl Tuning {
    fn new(subscription: SignalSubscription, changes: &[(u64, Change)]) -> Self {
        Self {
            with_signal: WithSignal::default(),
            subscription,
            changes: changes.iter().copied().collect(),
            replies: Vec::new(),
        }
    }

    /// Make the changes due by `stream_ms`.
    fn tune_to(&mut self, stream_ms: u64) {
        while let Some(&(at, change)) = self.changes.front() {
            if at > stream_ms {
                break;
            }
            self.changes.pop_front();
            self.replies.push(match change {
                Change::Tune(param, value) => self.subscription.tune(param, value),
                Change::Reset => self.subscription.tune_reset(),
            });
        }
    }

    /// The inspects of the channel at `frequency_hz`.
    fn inspects(&self, frequency_hz: u64) -> Vec<&SignalInspect> {
        self.with_signal
            .outputs
            .iter()
            .filter_map(|output| match output {
                SignalOutput::Inspect { inspect, .. } if inspect.frequency_hz == frequency_hz => {
                    Some(inspect.as_ref())
                }
                _ => None,
            })
            .collect()
    }

    /// The shadow receivers the inspects of `frequency_hz` carried.
    fn shadows(&self, frequency_hz: u64) -> Vec<&ShadowInspect> {
        self.inspects(frequency_hz)
            .into_iter()
            .filter_map(|inspect| inspect.shadow.as_deref())
            .collect()
    }
}

impl EventSink for Tuning {
    fn handle(&mut self, event: DecoderEvent) -> bool {
        if let DecoderEvent::Signal(output) = &event
            && let SignalOutput::Spectrum(row) = output.as_ref()
        {
            self.tune_to(row.stream_ms);
        }
        self.with_signal.handle(event)
    }
}

/// Subscribe to `control` inspecting `frequency_hz`, and decode `signal`
/// making `changes` (the first before the decode starts, at 0 ms).
fn decode_tuning(
    signal: &[Complex<f32>],
    control: &Arc<SignalControl>,
    frequency_hz: u64,
    changes: &[(u64, Change)],
) -> (Tuning, String) {
    let subscription = control
        .subscribe(SignalWindow::ThirtySeconds, Some(frequency_hz))
        .subscription
        .expect("accepted");
    let mut sink = Tuning::new(subscription, changes);
    sink.tune_to(0);
    let run = Run {
        signal: Some(Arc::clone(control)),
        ..Run::default()
    };
    let json = decode_into(signal, run, &mut sink);
    (sink, json)
}

/// The live value of `param` on the channel profile of `control_channel`,
/// as the feed offers it.
fn live_value(control: &Arc<SignalControl>, param: &str, control_channel: bool) -> f64 {
    let subscribed = control.subscribe(SignalWindow::ThirtySeconds, None);
    let Some(SignalEvent::Info(info)) = subscribed.replies.first() else {
        panic!("{:?}", subscribed.replies);
    };
    let knobs = info.knobs.as_ref().expect("the knobs");
    let list = if control_channel {
        &knobs.control
    } else {
        &knobs.voice
    };
    list.iter()
        .find(|knob| knob.param == param)
        .map(|knob| knob.live)
        .expect("the knob")
}

/// The number of TSBK lines in the decoder's JSON output.
fn tsbk_lines(json: &str) -> u64 {
    json.lines()
        .filter(|line| {
            let value: serde_json::Value = serde_json::from_str(line).expect("a JSON line");
            value.get("opcode").is_some()
        })
        .count() as u64
}

/// Whether a shadow receiver's two sides differ.
fn sides_differ(shadow: &ShadowInspect) -> bool {
    shadow
        .compare
        .as_ref()
        .is_some_and(|compare| compare.reference != compare.shadow)
}

/// The shadow receiver never changes the decode (design §5, test 1):
/// with knobs moved before the decode and at 0.5 s, and the session reset
/// at 1 s, on the control channel and on the voice channel, the decoder's
/// output is byte-identical to a decode without the feed. The extreme
/// timing gain changes only the shadow: its side of the comparison
/// differs from the twin's. Every tune is accepted, and no feed message
/// carries the unit ID.
#[test]
fn the_shadow_receiver_never_changes_the_decode() {
    let signal = wideband_signal(&imbe_frames());
    let (plain, plain_json) = decode(&signal);
    let changes = [
        (0, Change::Tune("gardner.gain_mu", 0.05)),
        (500, Change::Tune("rx_filter.taps", 21.0)),
        (1_000, Change::Reset),
    ];
    for frequency_hz in [CONTROL_HZ, VOICE_HZ] {
        let control = signal_control();
        let (tuning, json) = decode_tuning(&signal, &control, frequency_hz, &changes);
        assert_eq!(json, plain_json, "JSON output, shadowing {frequency_hz}");
        let decoded = &tuning.with_signal.decoded;
        assert_eq!(decoded.calls, plain.calls, "call events");
        assert!(decoded.pcm == plain.pcm, "call audio");
        assert!(decoded.voice_frames == plain.voice_frames, "voice frames");
        assert_eq!(tuning.replies.len(), 3, "every change made");
        assert!(
            tuning
                .replies
                .iter()
                .all(|reply| matches!(reply, SignalEvent::Shadow(_))),
            "{:?}",
            tuning.replies
        );
        let shadows = tuning.shadows(frequency_hz);
        assert!(
            shadows.iter().any(|shadow| sides_differ(shadow)),
            "the knobs move the shadow of {frequency_hz}"
        );
        assert!(
            tuning
                .inspects(frequency_hz)
                .last()
                .is_some_and(|last| last.shadow.is_none()),
            "the reset ends the session"
        );
        assert!(!serialized(&tuning.with_signal.outputs).contains(&SOURCE.to_string()));
    }
}

/// A knob tuned to its live value makes the shadow the twin, exactly
/// (design §5, test 2), and the twin is the live receiver: shadowed from
/// its start, the voice channel's twin hears every frame of the call, and
/// the control channel's counts the TSBKs the decoder decoded up to the
/// last inspect, which the table counts too (#274).
#[test]
fn a_live_value_makes_the_shadow_the_twin_and_the_twin_is_live() {
    let signal = wideband_signal(&imbe_frames());
    for (frequency_hz, control_channel) in [(CONTROL_HZ, true), (VOICE_HZ, false)] {
        let control = signal_control();
        let live = live_value(&control, "costas.alpha", control_channel);
        let changes = [(0, Change::Tune("costas.alpha", live))];
        let (tuning, json) = decode_tuning(&signal, &control, frequency_hz, &changes);
        let compares: Vec<_> = tuning
            .shadows(frequency_hz)
            .into_iter()
            .filter_map(|shadow| shadow.compare.as_ref())
            .collect();
        assert!(!compares.is_empty(), "compared on {frequency_hz}");
        for compare in &compares {
            assert_eq!(compare.shadow, compare.reference, "on {frequency_hz}");
        }
        let last: &CompareSide = &compares.last().expect("a comparison").reference;
        assert!(last.symbols > 0 && last.acquired_ms.is_some());
        if !control_channel {
            let frames = last.frames.as_ref().expect("the voice channel's frames");
            let received = frames.clean + frames.corrected + frames.repeated + frames.muted;
            assert_eq!(received, FRAMES as u64, "the twin heard the whole call");
            continue;
        }
        let tsbks = tsbk_lines(&json);
        assert!(tsbks > 0);
        // The last inspect may precede the last TSBKs by up to its 250 ms,
        // and the lines count what the follower kept, so this is loose;
        // `signal::shadow`'s unit tests prove the twin is the live
        // receiver exactly.
        let twin = last.tsbks.expect("the control channel's TSBKs");
        assert!(
            twin <= tsbks && tsbks - twin <= 12,
            "twin {twin}, decoded {tsbks}"
        );
        let row = tuning
            .with_signal
            .outputs
            .iter()
            .rev()
            .find_map(|output| match output {
                SignalOutput::Table(table) => table
                    .rows
                    .iter()
                    .find(|row| row.frequency_hz == CONTROL_HZ)
                    .cloned(),
                _ => None,
            })
            .expect("the control channel's row");
        assert!(
            row.tsbks
                .is_some_and(|counted| counted > 0 && counted <= tsbks)
        );
    }
}

/// A session opened on a channel with no receiver says so (design §8,
/// test 5).
#[test]
fn a_session_without_a_receiver_says_so() {
    let signal = wideband_signal(&imbe_frames());
    let control = signal_control();
    let idle_hz = VOICE_HZ + 2 * CHANNEL_SPACING_HZ;
    let changes = [(0, Change::Tune("costas.alpha", 0.02))];
    let (tuning, _) = decode_tuning(&signal, &control, idle_hz, &changes);
    let shadows = tuning.shadows(idle_hz);
    assert!(!shadows.is_empty());
    assert!(
        shadows
            .iter()
            .all(|shadow| shadow.state == ShadowState::NoReceiver
                && shadow.compare.is_none()
                && shadow.overrides.len() == 1)
    );
}

/// Symbols from the end of the first call to the start of the second in
/// [`the_pair_restarts_in_lockstep_with_the_next_call`]: 4 s, past the
/// 3 s call timeout, so the first call's voice thread is gone.
const SECOND_CALL_GAP_SYMBOLS: usize = 4 * 4_800;

/// Milliseconds of stream time at symbol `symbol` (4800 baud).
fn symbol_ms(symbol: usize) -> u64 {
    (symbol * 1_000 / 4_800) as u64
}

/// The pair lives and dies with the voice thread (design §2.3): the
/// session outlasts the first call's thread, says it has no receiver
/// while none runs, and its pair restarts with the next call's thread,
/// in lockstep: from that thread's start, the shadow is the twin and the
/// twin hears the whole second call (design §8, test 5).
#[test]
fn the_pair_restarts_in_lockstep_with_the_next_call() {
    let frames = imbe_frames();
    let call_symbols = voice_channel_calls(&frames, &[0]).len() - TAIL_SYMBOLS;
    let first_end = VOICE_START_SYMBOL + call_symbols;
    let second_start = first_end + SECOND_CALL_GAP_SYMBOLS;
    let signal = wideband_signal_calls(&frames, &[VOICE_START_SYMBOL, second_start]);
    let control = signal_control();
    let live = live_value(&control, "costas.alpha", false);
    let changes = [(0, Change::Tune("costas.alpha", live))];
    let (tuning, _) = decode_tuning(&signal, &control, VOICE_HZ, &changes);
    let shadows = tuning.shadows(VOICE_HZ);

    let mut epochs: Vec<u64> = shadows
        .iter()
        .filter_map(|shadow| shadow.epoch_ms)
        .collect();
    epochs.dedup();
    let [first, second] = epochs[..] else {
        panic!("one pair per call: epochs {epochs:?}");
    };
    let lead = VOICE_START_SYMBOL - GRANT_START_SYMBOL;
    assert!((symbol_ms(GRANT_START_SYMBOL)..symbol_ms(VOICE_START_SYMBOL)).contains(&first));
    let second_grant = symbol_ms(second_start - lead);
    assert!(
        (second_grant..symbol_ms(second_start)).contains(&second),
        "second pair from {second} ms, granted at {second_grant} ms"
    );
    assert!(
        shadows
            .iter()
            .any(|shadow| shadow.state == ShadowState::NoReceiver),
        "no receiver between the calls"
    );

    let compares: Vec<&ShadowCompare> = shadows
        .iter()
        .filter(|shadow| shadow.epoch_ms == Some(second))
        .filter_map(|shadow| shadow.compare.as_ref())
        .collect();
    assert!(!compares.is_empty(), "the second pair compared");
    for compare in &compares {
        assert_eq!(compare.shadow, compare.reference);
    }
    let last = &compares.last().expect("a comparison").reference;
    let frames = last.frames.as_ref().expect("the voice channel's frames");
    let received = frames.clean + frames.corrected + frames.repeated + frames.muted;
    assert_eq!(
        received, FRAMES as u64,
        "the twin heard the whole second call"
    );
}
