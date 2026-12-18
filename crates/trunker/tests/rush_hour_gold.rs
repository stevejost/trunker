//! Rush-hour gold regression test, read straight from the SDRconnect WAV.
//!
//! The rush-hour recording (2026-12-17, 304 s, 6 MS/s, centre
//! 852.453125 MHz) covers the whole SRRCS system during morning traffic,
//! with the control channel on 853.45 MHz. It is the busiest capture we
//! have, so it pins down the full decode: WAV input (#143), unlimited
//! voice pipelines (#142) and the quality figures (#135).
//!
//! The capture is decoded twice at the same time, through the public
//! library API and with no voice limit: once with the default output and
//! once with `--quality`. The test checks that
//!
//! - the voice frame, voice frequency and talkgroup counts, and a digest
//!   of the whole default JSON output, match the measured gold values;
//! - every call starts and ends once, every call's talkgroup was granted
//!   on the control channel, nearly every voice frame belongs to a call,
//!   and the measured number of calls name their source unit at start;
//! - the two runs give the same decode (same digest over every line that
//!   is not a quality line, and the same call events), so the decode is
//!   deterministic and `--quality` does not change it;
//! - the quality lines count every voice frame once: each call's decoded
//!   frames match its end event, and the call and channel lines each sum
//!   to the decode's voice frames;
//! - the `channel_quality` lines separate the channels that sound bad
//!   from the ones that sound clean, with margin.
//!
//! The capture is git-ignored (7.3 GB), so the test is `#[ignore]`. A
//! missing capture fails the test unless `TRUNKER_ALLOW_MISSING_SAMPLES=1`
//! is set; set `TRUNKER_RUSH_WAV` to read it from another path. Run with:
//!
//! ```text
//! cargo test --release -p trunker --test rush_hour_gold -- --ignored --nocapture
//! ```

mod common;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use trunker::call_stream::CallEvent;
use trunker::decode::trunked::{self, TrunkedDecoderConfig};
use trunker::decode::{DecoderEvent, EventSink};
use trunker::output::call_writer::AudioFormat;
use trunker::p25::nid::NidIntegrityPolicy;
use trunker::p25::tsbk::TsbkPayload;
use trunker::pipeline::Modulation;
use trunker::sdr::sample_source::SampleSource;
use trunker::sdr::wav_reader::{self, WavIqReader};

use common::{Sample, require_sample};

/// Rush-hour capture, as SDRconnect wrote it.
const RUSH_WAV: Sample = Sample {
    path: "samples/iq/SDRconnect_IQ_20261217_101353_852453125HZ.wav",
    variable: "TRUNKER_RUSH_WAV",
};

/// Sample rate in the WAV header, in samples per second.
const SAMPLE_RATE: u32 = 6_000_000;

/// Centre frequency in the file name, in Hz.
const CENTER_FREQUENCY_HZ: u64 = 852_453_125;

/// The control channel during the capture, in Hz.
const CONTROL_CHANNEL_HZ: u64 = 853_450_000;

// Gold values, measured on feat/measure-round (2026-12-17) with this test
// (`--nocapture` prints them) and with `p25 trunk --input <wav> --frequency
// 853450000 --modulation cqpsk --max-voices 0 --json-output` (release
// build). That JSON is byte-identical to the epic/live-sdr build's on the
// CF32 conversion of the capture (md5 f83589e142a3ea34cad512f19745b554).
// An intended change to the decode must re-measure them.
//
// Re-measured on fix/golay (#146): the complete Golay (23,12) decoder adds
// 557 voice frames (56,435 -> 56,992) that the old decoder dropped as
// uncorrectable, and 557 lines. Every frame decoded before is unchanged
// and every other line is identical; only the digest, the line count and
// the voice frame count moved.
//
// Re-measured on feat/rx-filter (#155): the CQPSK receive filter is now
// flat over the TIA-102.BAAA-B transmitted spectrum instead of a root
// raised cosine, which left about 22 dB of ISI. Voice frames 56,992 ->
// 58,720 (+1,728): 1,368 frames that were lost inside calls now decode,
// 297 more frames sit at call edges (LDUs before or after the first and
// last decoded one, which `lost` does not count), and two calls are new
// (852.6875 TG 3277, 54 frames; 851.85 TG 3671, 9 frames), so calls
// 329 -> 331. Of the +1,728, the weak
// four give 1,485 and 853.6125 144. The control channel loses no TSBK and
// gains two whole TSDUs (6 TSBKs): one at the start, where it acquires
// earlier (an IDEN_UP that also resolves the frequency of 23 earlier
// TSBKs), and one mid-run. Lines 91,026 -> 93,495.
//
// Re-measured on feat/sync-flywheel (#156): the CQPSK frame sync accepts
// 6 of 48 bit errors (3 of 24 dibits before), a missed sync inside a
// voice transmission is coasted, and the slicer recalibrates only from
// clean syncs. Voice frames 58,720 -> 59,071 (+351): 306 frames lost
// inside calls now decode and 45 more sit at call edges. By channel:
// 853.1625 +126, 852.7375 +90, 851.825 +72, 851.625 +45, 851.85 +9 and
// 853.6125 +9; no other channel's voice frames change. The weak four's
// missed LDUs fall 55 -> 23. The new lines are those frames plus the link
// control (+44), low-speed data (+38), encryption sync (+19) and one
// header word of the recovered LDUs and HDU. One of the link control
// words is a TDULC on 853.8 between two calls (MFID 0x90, opcode 0x05).
// No line is removed, and no recovered GRP_V_CH_USR names another
// talkgroup than its call's. The
// control channel is unchanged (12,147 TSBK lines). Lines 93,495 ->
// 93,948.
//
// Re-measured for the LSD fix (feat/nid-candidates): the low-speed data
// no longer leaves voice frame 9 eight dibits early when its first code
// word fails. 72 frame 9s change in place, so only the digest moves: 8
// go from 14 or 15 errors to fewer than 10, and 63 of the other 64 sit
// in LDUs whose other frames are noisy too (most at a call's end). Voice
// frames, lines and the control channel are unchanged.
//
// Re-measured for #157 (feat/nid-candidates). Voice frames 59,071 ->
// 59,143 (+72), lines 93,948 -> 94,053 (+105):
// - On a voice channel locked to a NAC, a NID that BCH cannot correct is
//   matched against the call NIDs with that NAC. 15 LDUs (+135 frames,
//   with their link control, encryption sync and low-speed data) and 12
//   TDULC link control words are recovered: 851.625 +54, 851.825 +36,
//   852.7375 +27, 853.1625 +9, 853.6125 +9. Every recovered GRP_V_CH_USR
//   names its call's talkgroup. One recovered LDU1, the last before a
//   call's TDULCs, decodes as garbage (frames of 13 to 15 errors).
// - A NID that BCH decodes to another NAC is rejected. Those were 7 LDUs
//   read one dibit late (the cyclic code turns 0x5FC into 0x7F1/0x7F2),
//   emitted under those NACs with 12 to 15 errors per frame: 851.625 -36,
//   851.825 -18, 853.6125 -9 (-63 frames).
// Calls, talkgroups and the control channel (12,147 TSBK lines) are
// unchanged. Weak four: impaired 7.27% -> 6.64%, LDUs missed 23 -> 18.

/// FNV-1a digest of the default JSON output (every line).
const EXPECTED_DECODE_DIGEST: u64 = 0xda19_0a6f_5c0c_c15b;
/// JSON lines in the default output.
const EXPECTED_LINES: usize = 94_053;

/// `voice_frame` lines in the decode.
const EXPECTED_VOICE_FRAMES: usize = 59_143;
/// Distinct voice channel frequencies carrying voice frames.
const EXPECTED_VOICE_FREQUENCIES: usize = 23;
/// Distinct talkgroups carrying voice frames.
const EXPECTED_TALKGROUPS: usize = 42;
/// Calls announced (and ended) by the call stream.
const EXPECTED_CALLS: usize = 331;
/// Calls whose start named a non-zero source unit. A call started from a
/// grant update or from voice on a known channel has no source yet.
///
/// 319 before #155: of the two calls the receive filter recovers (TG 3671
/// on 851.85 and TG 3277 on 852.6875), one starts with a source.
const EXPECTED_SOURCED_CALLS: usize = 320;
/// Most calls open at the same time. (The peak of voice pipelines is 11:
/// a pipeline can run with no call, e.g. after a terminator.)
const EXPECTED_PEAK_CALLS: usize = 10;

/// Fewest voice frames that must belong to a call. All of them did when
/// measured; frames heard on a channel no grant has named yet would not.
const MIN_ATTRIBUTED_FRACTION: f64 = 0.999;

/// Channels that sound bad (weak or distorted at the antenna), in MHz.
const WEAK_CHANNELS_MHZ: [f64; 4] = [851.625, 851.825, 852.7375, 853.1625];

/// Channels that sound clean, in MHz.
const GOOD_CHANNELS_MHZ: [f64; 3] = [851.05, 853.9, 853.2625];

// Quality thresholds sit in the gaps between the two groups, with margin
// on both sides. Measured with the spec receive filter (#155): the weak
// channels 11.3-13.4 degrees, 14.1-15.8 dB, 6.4-12.8 % impaired; the good
// ones 4.1-6.3 degrees, 22.6-40.0 dB, 0.0-0.96 % impaired. (With the RRC
// before #155: weak 17.0-18.1 degrees, 10.6-11.2 dB, 20.8-32.4 %; good
// 10.2-12.3 degrees, 14.7-17.0 dB, 0.0-0.96 %.) With the frame sync
// flywheel (#156) the weak channels lose fewer frames: 5.9-9.8 %
// impaired; the other figures are unchanged.

/// A weak channel's RMS phase error is at least this, in degrees.
const WEAK_MIN_PHASE_ERROR_DEG: f64 = 9.0;
/// A weak channel's SNR estimate is at most this, in dB.
const WEAK_MAX_SNR_DB: f64 = 19.0;
/// At least this percentage of a weak channel's frames is impaired.
const WEAK_MIN_IMPAIRED_PCT: f64 = 3.5;

/// A good channel's RMS phase error is at most this, in degrees.
const GOOD_MAX_PHASE_ERROR_DEG: f64 = 8.0;
/// A good channel's SNR estimate is at least this, in dB.
const GOOD_MIN_SNR_DB: f64 = 20.0;
/// At most this percentage of a good channel's frames is impaired.
const GOOD_MAX_IMPAIRED_PCT: f64 = 2.5;

/// FNV-1a 64-bit offset basis.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64-bit prime.
const FNV_PRIME: u64 = 0x0100_0000_01b3;

/// JSON line types only `--quality` adds.
const QUALITY_LINE_TYPES: [&str; 2] = ["call_quality", "channel_quality"];

/// One call as seen through the sink.
#[derive(Debug, Default, PartialEq)]
struct CallRecord {
    talkgroup: u16,
    source_at_start: Option<u32>,
    frame_count: Option<u32>,
}

/// Collects call events and voice grants, and checks the call contract.
#[derive(Default)]
struct GoldSink {
    calls: HashMap<u64, CallRecord>,
    /// Every call event in arrival order, as `(kind, call id)`.
    event_order: Vec<(char, u64)>,
    grant_talkgroups: HashSet<u16>,
    open_calls: usize,
    peak_calls: usize,
    violations: Vec<String>,
}

impl GoldSink {
    fn record_call_event(&mut self, event: CallEvent) {
        match event {
            CallEvent::Started(start) => self.start(
                start.id.value(),
                CallRecord {
                    talkgroup: start.talkgroup.value(),
                    source_at_start: start.source.map(|source| source.value()),
                    frame_count: None,
                },
            ),
            CallEvent::Ended(end) => self.end(end.id.value(), end.frame_count),
            CallEvent::Updated(update) => self.event_order.push(('u', update.id.value())),
            CallEvent::Audio(_) => {}
        }
    }

    fn start(&mut self, id: u64, record: CallRecord) {
        self.event_order.push(('s', id));
        if self.calls.insert(id, record).is_some() {
            self.violations.push(format!("call {id} started twice"));
        }
        self.open_calls += 1;
        self.peak_calls = self.peak_calls.max(self.open_calls);
    }

    fn end(&mut self, id: u64, frame_count: u32) {
        self.event_order.push(('e', id));
        match self.calls.get_mut(&id) {
            Some(call) if call.frame_count.is_none() => {
                call.frame_count = Some(frame_count);
                self.open_calls -= 1;
            }
            Some(_) => self.violations.push(format!("call {id} ended twice")),
            None => self.violations.push(format!("call {id} ended unstarted")),
        }
    }

    /// Record the talkgroups of every voice grant, read straight from the
    /// payload so this oracle shares no code with the call stream.
    fn record_grant(&mut self, payload: &TsbkPayload) {
        let talkgroups = match payload {
            TsbkPayload::GroupVoiceChannelGrant { talkgroup, .. }
            | TsbkPayload::GroupVoiceChannelGrantUpdateExplicit { talkgroup, .. } => {
                vec![*talkgroup]
            }
            TsbkPayload::GroupVoiceChannelGrantUpdate {
                talkgroup_a,
                talkgroup_b,
                ..
            } => vec![*talkgroup_a, *talkgroup_b],
            TsbkPayload::MotorolaGroupRegroupChannelGrant { supergroup, .. } => vec![*supergroup],
            TsbkPayload::MotorolaGroupRegroupChannelGrantUpdate {
                supergroup_a,
                supergroup_b,
                ..
            } => vec![*supergroup_a, *supergroup_b],
            _ => return,
        };
        self.grant_talkgroups
            .extend(talkgroups.into_iter().map(|talkgroup| talkgroup.value()));
    }

    /// Calls whose start named a non-zero source unit.
    fn sourced_calls(&self) -> usize {
        let sourced = |call: &&CallRecord| call.source_at_start.is_some_and(|source| source != 0);
        self.calls.values().filter(sourced).count()
    }

    /// Voice frames counted by the ended calls.
    fn attributed_frames(&self) -> u64 {
        let frames = |call: &CallRecord| u64::from(call.frame_count.unwrap_or(0));
        self.calls.values().map(frames).sum()
    }

    /// The contract violations seen while running, plus calls that never
    /// ended or whose talkgroup no grant named.
    fn contract_violations(&self) -> Vec<String> {
        let mut violations = self.violations.clone();
        for (id, call) in &self.calls {
            if call.frame_count.is_none() {
                violations.push(format!("call {id} never ended"));
            }
            if !self.grant_talkgroups.contains(&call.talkgroup) {
                violations.push(format!(
                    "call {id} talkgroup {} never granted",
                    call.talkgroup
                ));
            }
        }
        violations
    }
}

impl EventSink for GoldSink {
    fn handle(&mut self, event: DecoderEvent) -> bool {
        match event {
            DecoderEvent::Call(call_event) => self.record_call_event(call_event),
            DecoderEvent::Tsbk(tsbk) => self.record_grant(&tsbk.payload),
            _ => {}
        }
        true
    }
}

/// What one decode of the capture produced.
struct GoldRun {
    sink: GoldSink,
    lines: String,
}

fn decoder_config(sample_rate: u32, center_frequency: u64) -> TrunkedDecoderConfig {
    TrunkedDecoderConfig {
        sample_rate,
        center_frequency,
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

/// Decode the WAV at `path` once, taking the sample rate from its header
/// and the centre frequency from its name.
fn decode(path: &Path, quality: bool) -> GoldRun {
    let reader = WavIqReader::open(path).expect("open rush-hour WAV");
    let sample_rate = reader.sample_rate();
    let center_frequency =
        wav_reader::center_frequency_from_filename(path).expect("centre frequency in file name");
    assert_eq!(sample_rate, SAMPLE_RATE, "WAV header sample rate");
    assert_eq!(center_frequency, CENTER_FREQUENCY_HZ, "file name centre");
    let config = decoder_config(sample_rate, center_frequency);
    let mut source = SampleSource::Wav(reader);
    let running = Arc::new(AtomicBool::new(true));
    let mut sink = GoldSink::default();
    let mut out = Vec::new();
    trunked::decode_trunked_to(
        &mut source,
        &config,
        quality,
        &running,
        Some(&mut sink),
        &mut out,
    )
    .expect("decode_trunked_to should finish cleanly");
    let lines = String::from_utf8(out).expect("JSON lines are UTF-8");
    GoldRun { sink, lines }
}

/// The `type` of a JSON line, or `None` for TSBK lines (which have none).
fn line_type(value: &serde_json::Value) -> Option<&str> {
    value["type"].as_str()
}

/// FNV-1a digest over every line that is not a quality line, with the
/// number of lines hashed.
fn decode_digest(lines: &str) -> (u64, usize) {
    let mut digest = FNV_OFFSET_BASIS;
    let mut count = 0;
    for line in lines.lines() {
        let value: serde_json::Value = serde_json::from_str(line).expect("a JSON line");
        if line_type(&value).is_some_and(|kind| QUALITY_LINE_TYPES.contains(&kind)) {
            continue;
        }
        for byte in line.bytes().chain(std::iter::once(b'\n')) {
            digest = (digest ^ u64::from(byte)).wrapping_mul(FNV_PRIME);
        }
        count += 1;
    }
    (digest, count)
}

/// Voice frame count, distinct voice frequencies (Hz) and distinct
/// talkgroups over the `voice_frame` lines.
fn voice_frame_figures(lines: &str) -> (usize, BTreeSet<u64>, BTreeSet<u64>) {
    let mut frames = 0;
    let mut frequencies = BTreeSet::new();
    let mut talkgroups = BTreeSet::new();
    for line in lines.lines() {
        let value: serde_json::Value = serde_json::from_str(line).expect("a JSON line");
        if line_type(&value) != Some("voice_frame") {
            continue;
        }
        frames += 1;
        frequencies.insert(hertz(value["frequency"].as_f64().expect("a frequency")));
        talkgroups.insert(value["talkgroup"].as_u64().expect("a talkgroup"));
    }
    (frames, frequencies, talkgroups)
}

/// The figures of one `channel_quality` line this test checks.
#[derive(Debug)]
struct ChannelFigures {
    impaired_pct: f64,
    phase_error_rms_deg: f64,
    snr_est_db: f64,
}

/// The quality lines of a `--quality` run.
#[derive(Debug, Default)]
struct QualityLines {
    /// Voice `channel_quality` figures, keyed by frequency in Hz.
    channels: BTreeMap<u64, ChannelFigures>,
    /// Decoded frames of each `call_quality` line, keyed by call id.
    call_decoded_frames: BTreeMap<u64, u64>,
    /// Decoded frames summed over the voice `channel_quality` lines.
    channel_decoded_frames: u64,
}

/// Frame classes that make up a line's decoded frames.
const DECODED_CLASSES: [&str; 5] = ["clean", "corrected", "repeated", "muted", "silence"];

/// Decoded frames of a quality line: the sum of its frame classes.
fn decoded_frames(value: &serde_json::Value) -> u64 {
    let count = |name: &str| {
        value[name]
            .as_u64()
            .unwrap_or_else(|| panic!("{name} missing in {value}"))
    };
    DECODED_CLASSES.into_iter().map(count).sum()
}

fn quality_figures(lines: &str) -> QualityLines {
    let mut quality = QualityLines::default();
    for line in lines.lines() {
        let value: serde_json::Value = serde_json::from_str(line).expect("a JSON line");
        match line_type(&value) {
            Some("call_quality") => {
                let id = value["call_id"].as_u64().expect("a call id");
                let previous = quality
                    .call_decoded_frames
                    .insert(id, decoded_frames(&value));
                assert_eq!(previous, None, "two call_quality lines for call {id}");
            }
            Some("channel_quality") if value["role"] == "voice" => {
                let frequency = hertz(value["frequency"].as_f64().expect("a frequency"));
                quality.channels.insert(frequency, channel_figures(&value));
                quality.channel_decoded_frames += decoded_frames(&value);
            }
            _ => {}
        }
    }
    quality
}

fn channel_figures(value: &serde_json::Value) -> ChannelFigures {
    let figure = |name: &str| {
        value[name]
            .as_f64()
            .unwrap_or_else(|| panic!("{name} missing in {value}"))
    };
    ChannelFigures {
        impaired_pct: figure("impaired_pct"),
        phase_error_rms_deg: figure("phase_error_rms_deg"),
        snr_est_db: figure("snr_est_db"),
    }
}

/// A frequency in MHz as whole Hz.
fn hertz(megahertz: f64) -> u64 {
    (megahertz * 1_000_000.0).round() as u64
}

fn channel(channels: &BTreeMap<u64, ChannelFigures>, megahertz: f64) -> &ChannelFigures {
    channels
        .get(&hertz(megahertz))
        .unwrap_or_else(|| panic!("no voice channel_quality line for {megahertz} MHz"))
}

fn assert_weak(megahertz: f64, figures: &ChannelFigures) {
    assert!(
        figures.phase_error_rms_deg >= WEAK_MIN_PHASE_ERROR_DEG
            && figures.snr_est_db <= WEAK_MAX_SNR_DB
            && figures.impaired_pct >= WEAK_MIN_IMPAIRED_PCT,
        "{megahertz} MHz should measure weak: {figures:?}"
    );
}

fn assert_good(megahertz: f64, figures: &ChannelFigures) {
    assert!(
        figures.phase_error_rms_deg <= GOOD_MAX_PHASE_ERROR_DEG
            && figures.snr_est_db >= GOOD_MIN_SNR_DB
            && figures.impaired_pct <= GOOD_MAX_IMPAIRED_PCT,
        "{megahertz} MHz should measure good: {figures:?}"
    );
}

/// Print the measured figures of both runs, so a failing run shows all
/// of them (and a passing one can re-measure the gold values).
fn report(plain: &GoldRun, quality: &GoldRun) {
    let (digest, hashed_lines) = decode_digest(&plain.lines);
    let (frames, frequencies, talkgroups) = voice_frame_figures(&plain.lines);
    let sink = &plain.sink;
    eprintln!(
        "decode digest {digest:016x} over {hashed_lines} lines\n\
         voice_frames={frames} voice_frequencies={} talkgroups={} calls={} \
         sourced_calls={} peak_calls={} attributed_frames={}",
        frequencies.len(),
        talkgroups.len(),
        sink.calls.len(),
        sink.sourced_calls(),
        sink.peak_calls,
        sink.attributed_frames(),
    );
    let lines = quality_figures(&quality.lines);
    eprintln!(
        "call_quality lines={} decoded frames: calls={} channels={}",
        lines.call_decoded_frames.len(),
        lines.call_decoded_frames.values().sum::<u64>(),
        lines.channel_decoded_frames,
    );
    for (hz, figures) in &lines.channels {
        eprintln!("{:.4} MHz {figures:?}", *hz as f64 / 1e6);
    }
}

/// Check the default run's decode against the gold values.
fn check_decode(run: &GoldRun) {
    let (frames, frequencies, talkgroups) = voice_frame_figures(&run.lines);
    let sink = &run.sink;
    let violations = sink.contract_violations();
    assert!(violations.is_empty(), "call contract: {violations:#?}");
    assert_eq!(frames, EXPECTED_VOICE_FRAMES, "voice frames");
    assert_eq!(
        frequencies.len(),
        EXPECTED_VOICE_FREQUENCIES,
        "voice frequencies"
    );
    assert_eq!(talkgroups.len(), EXPECTED_TALKGROUPS, "talkgroups");
    assert_eq!(sink.calls.len(), EXPECTED_CALLS, "calls");
    assert_eq!(
        sink.sourced_calls(),
        EXPECTED_SOURCED_CALLS,
        "sourced calls"
    );
    assert_eq!(sink.peak_calls, EXPECTED_PEAK_CALLS, "peak open calls");
    let fraction = sink.attributed_frames() as f64 / frames.max(1) as f64;
    assert!(
        fraction >= MIN_ATTRIBUTED_FRACTION,
        "only {:.2}% of voice frames belong to a call",
        fraction * 100.0
    );
    assert_eq!(
        decode_digest(&run.lines),
        (EXPECTED_DECODE_DIGEST, EXPECTED_LINES),
        "the default JSON output changed"
    );
}

/// Check that the quality lines count every voice frame exactly once:
/// each call's decoded frames are its end event's frame count, and the
/// call and channel lines each sum to the decode's voice frames.
fn check_frame_conservation(lines: &QualityLines, sink: &GoldSink) {
    for (id, decoded) in &lines.call_decoded_frames {
        let call = sink.calls.get(id).expect("call_quality names a known call");
        assert_eq!(
            Some(*decoded),
            call.frame_count.map(u64::from),
            "call {id}: call_quality decoded frames vs its end frame count"
        );
    }
    let call_sum: u64 = lines.call_decoded_frames.values().sum();
    assert_eq!(
        call_sum, EXPECTED_VOICE_FRAMES as u64,
        "call_quality frames"
    );
    assert_eq!(
        lines.channel_decoded_frames, EXPECTED_VOICE_FRAMES as u64,
        "voice channel_quality frames"
    );
}

/// Check the `--quality` run's quality lines.
fn check_quality(run: &GoldRun) {
    let lines = quality_figures(&run.lines);
    assert_eq!(
        lines.call_decoded_frames.len(),
        run.sink.calls.len(),
        "one call_quality per call"
    );
    check_frame_conservation(&lines, &run.sink);
    for megahertz in WEAK_CHANNELS_MHZ {
        assert_weak(megahertz, channel(&lines.channels, megahertz));
    }
    for megahertz in GOOD_CHANNELS_MHZ {
        assert_good(megahertz, channel(&lines.channels, megahertz));
    }
}

#[test]
#[ignore = "needs the 7.3 GB rush-hour WAV in samples/iq/"]
fn rush_hour_wav_matches_gold() {
    let Some(path) = require_sample(&RUSH_WAV) else {
        return;
    };
    // Two independent decoders on their own threads: wall time stays that
    // of one decode on a machine with cores to spare.
    let (plain, quality) = std::thread::scope(|scope| {
        let plain = scope.spawn(|| decode(&path, false));
        let quality = scope.spawn(|| decode(&path, true));
        let join = |handle: std::thread::ScopedJoinHandle<'_, GoldRun>| {
            handle.join().expect("decode thread panicked")
        };
        (join(plain), join(quality))
    });

    report(&plain, &quality);
    check_decode(&plain);
    assert_eq!(
        decode_digest(&quality.lines),
        decode_digest(&plain.lines),
        "the --quality run decoded differently: non-determinism, or quality changed the decode"
    );
    assert_eq!(
        quality.sink.event_order, plain.sink.event_order,
        "call events differ between the runs"
    );
    assert_eq!(
        quality.sink.calls, plain.sink.calls,
        "calls differ between the runs"
    );
    check_quality(&quality);
}

/// The digest skips quality lines and nothing else.
#[test]
fn digest_ignores_only_quality_lines() {
    let decode = "{\"nac\":\"0x5FC\"}\n{\"type\":\"voice_frame\"}\n";
    let with_quality = "{\"nac\":\"0x5FC\"}\n{\"type\":\"call_quality\",\"call_id\":1}\n\
                        {\"type\":\"voice_frame\"}\n{\"type\":\"channel_quality\"}\n";
    assert_eq!(decode_digest(decode), decode_digest(with_quality));
    assert_eq!(decode_digest(decode).1, 2);
    let changed = "{\"nac\":\"0x5FD\"}\n{\"type\":\"voice_frame\"}\n";
    assert_ne!(decode_digest(decode), decode_digest(changed));
}

/// Frame conservation passes when the lines match the end events, and
/// names the call whose counts differ.
#[test]
fn frame_conservation_compares_each_call_with_its_end() {
    let mut sink = GoldSink::default();
    let record = CallRecord {
        talkgroup: 100,
        source_at_start: None,
        frame_count: None,
    };
    sink.start(1, record);
    sink.end(1, EXPECTED_VOICE_FRAMES as u32);
    let mut lines = QualityLines {
        channel_decoded_frames: EXPECTED_VOICE_FRAMES as u64,
        ..QualityLines::default()
    };
    lines
        .call_decoded_frames
        .insert(1, EXPECTED_VOICE_FRAMES as u64);
    check_frame_conservation(&lines, &sink);

    lines.call_decoded_frames.insert(1, 9);
    let failure = std::panic::catch_unwind(|| check_frame_conservation(&lines, &sink));
    let message = failure.expect_err("a mismatch must fail");
    let message = message.downcast_ref::<String>().expect("a formatted panic");
    assert!(message.contains("call 1"), "{message}");
}

/// Decoded frames sum the five frame classes, not lost frames.
#[test]
fn decoded_frames_sum_the_classes() {
    let value = serde_json::json!({
        "clean": 1, "corrected": 2, "repeated": 3, "muted": 4, "silence": 5, "lost": 100
    });
    assert_eq!(decoded_frames(&value), 15);
}

/// The sink flags a call ended twice, one never ended, and one whose
/// talkgroup no grant named.
#[test]
fn sink_reports_contract_violations() {
    let mut sink = GoldSink::default();
    let record = |talkgroup| CallRecord {
        talkgroup,
        source_at_start: Some(7),
        frame_count: None,
    };
    sink.start(1, record(100));
    sink.start(2, record(200));
    sink.end(1, 10);
    sink.end(1, 10);
    sink.grant_talkgroups.insert(100);
    let violations = sink.contract_violations();
    assert_eq!(sink.peak_calls, 2);
    assert_eq!(sink.attributed_frames(), 10);
    assert_eq!(sink.sourced_calls(), 2);
    assert!(
        violations.contains(&"call 1 ended twice".to_owned()),
        "{violations:?}"
    );
    assert!(
        violations.contains(&"call 2 never ended".to_owned()),
        "{violations:?}"
    );
    assert!(
        violations.contains(&"call 2 talkgroup 200 never granted".to_owned()),
        "{violations:?}"
    );
}
