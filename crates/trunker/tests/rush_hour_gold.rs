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
//!
//! To check a decode that already ran instead of decoding again, set
//! `TRUNKER_RUSH_JSONL` to the stdout of `p25 trunk --input <wav>
//! --frequency 853450000 --modulation cqpsk --json-output --quality`, e.g.
//! a decode cache entry (docs/TUNING.md). That checks the digest, the
//! counts and the quality lines; the call-event checks need the sink, so
//! only the full decode runs them.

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

/// Names a finished `--quality` decode of the capture to check instead.
const RUSH_JSONL_VARIABLE: &str = "TRUNKER_RUSH_JSONL";

/// Sample rate in the WAV header, in samples per second.
const SAMPLE_RATE: u32 = 6_000_000;

/// Centre frequency in the file name, in Hz.
const CENTER_FREQUENCY_HZ: u64 = 852_453_125;

/// The control channel during the capture, in Hz.
const CONTROL_CHANNEL_HZ: u64 = 853_450_000;

// Gold values, measured with this test (`--nocapture` prints them) and with
// `p25 trunk --input <wav> --frequency 853450000 --modulation cqpsk
// --max-voices 0 --json-output` (release build). An intended change to the
// decode must re-measure them and explain every difference, per frequency
// and for the control channel, in its commit message. docs/DECODER.md
// ("Gold Baseline History") keeps the account of each past change.
//
// Withheld arguments (#182 review), on top of the TSBK fields below. The
// decode is the same: voice frames, calls, talkgroups, voice frequencies,
// TSBK lines (12,151, every one in place) and lines (94,407); the --quality
// run's other lines are byte-identical. The 116 UNKNOWN 0x2B lines (78
// with last_block false, 38 true) lose `data` and nothing else; no 0x18
// or 0x1C occurs. tools/score.py --extends: 116 changed (UNKNOWN.data),
// none missing, extra or moved.
//
// Change before (TSBK fields: #183, AABC-E field meanings and spec names;
// #182, eleven more outbound TSBKs), on top of #221 below. The decode is the same: voice
// frames (59,296), calls (331), talkgroups, voice frequencies, TSBK lines
// (12,151) and lines (94,407) are unchanged, and every TSBK is in its old
// place. The --quality run's other lines are byte-identical. Of the default
// lines, 3,021 change, all on TSBKs and each one of these:
// - 735 SNDCP_DATA_CH_GRANT and 662 SNDCP_DATA_CH_ANN_EXP are renamed
//   SN-DATA_CHN_GNT and SN-DATA_CHN_ANN_EXP (AABC-E Table 5.2-1); nothing
//   else on them changes.
// - 524 ADJ_STS_BCST gain lra, service_class and the C/F/V/A flags (all
//   LRA 0, class 0x70, conventional and failure false, valid and
//   network_active true; sites 3, 13, 14).
// - 523 RFSS_STS_BCST gain lra, service_class, roamer_reaccess_control and
//   network_active (all LRA 0, class 0x70, R and A set).
// - 523 NET_STS_BCST gain lra (all 0).
// - 16 DENY_RSP (all AIV = 1) decode the additional information by service
//   type: the 14 GRP_V_REQ denials (reasons 0x67 and 0x77) gain
//   call_options (0) and talkgroup, the 2 UU_V_REQ denials (0x66) gain
//   call_target; `additional`, the raw octets 4-6 as a number before, is
//   now null (it is kept, as hex, only for a form with no layout).
// - 30 UNKNOWN 0x2A become GRP_AFF_Q and 8 UNKNOWN 0x15 become
//   SN-DATA_PAGE_REQ: `data` gives way to the decoded fields (the page
//   requests: data service options 0, DAC 0xFFFF).
// No other opcode of the new set occurs. ACK_RSP_FNE (all AIV = 1) is
// unchanged. LOC_REG_RSP (0x2B) stays UNKNOWN by choice. tools/score.py
// --extends: 1,435 missing and 1,435 extra (the renames and the newly named
// lines), 16 changed (DENY_RSP additional), no line moves.
//
// Change before (#221: the end-of-transmission fill, quality lines only), on
// top of #174 below. The default output, and so the digest and every count
// here, is unchanged; the --quality run's other lines are byte-identical. The
// call_quality and channel_quality lines gain `fill`: 302 frames (227
// counted repeated before, all FC0, and 75 silence, all D80) in 71 of the
// 320 clear calls move out of every figure, so frames_expected falls by
// 302. Clear calls' mean mos_estimate 3.29 -> 3.47, calls below 3.0
// 69 -> 32, impaired share 0.93 -> 0.53 %. docs/DECODER.md lists the
// channels. EXPECTED_FILL_FRAMES pins the 302.
//
// Change before (#174: supergroup patches), on top of #180 (docs/DECODER.md).
// The decode is the same: voice frames (59,296), calls (331), talkgroups, voice
// frequencies and all 12,151 TSBKs are unchanged and in place. Lines
// 94,397 -> 94,407. With the patch lines and the new field removed, the
// output is byte-identical to before. The changes:
// - 10 new lines, 5 patch_started and 5 patch_ended. 3571 (3565, 3571),
//   3705 (3705, 3707) and 3327 (3327, 3329) start at 0.2-0.6 s and last
//   the whole run. 4013 (4013 alone) runs 19.2-27.9 s and 103.6-107.1 s;
//   each time it ends at the first of three MOT_GRG_DEL_CMD (0x01/$90)
//   naming 4013, a few hundred ms after its last announcement. Standard
//   grants of 4013 follow (the first at 49.4 s and 110.5 s).
// - The 6 MOT_GRG_DEL_CMD lines, UNKNOWN with raw data 0FAD0FAD0FAD0FAD
//   before, now carry supergroup 4013 and talkgroups [4013, 4013, 4013].
// - 6,851 lines of calls granted on an active supergroup gain
//   patched_talkgroups: 4,878 voice_frame, 1,151 link_control, 524
//   data_fragment, 259 crypto_control and 39 voice_header (3571 4,005,
//   3705 1,276, 3327 973, 4013 597). The 42 call_quality lines of those
//   calls (not in the digest) gain it too. 4013's calls on standard grants
//   are not labelled.
// tools/score.py --extends against the #180 decode: the other 12,145
// TSBKs match in order with no value changed; the 6 delete commands show
// as 6 missing (UNKNOWN) and 6 extra (MOT_GRG_DEL_CMD) at the same
// places; line kinds only in B: MOT_GRG_DEL_CMD 6, patch_started 5,
// patch_ended 5.
//

/// FNV-1a digest of the default JSON output (every line), on an x86_64
/// host with AVX and FMA: the channelizer's FFTs pick SIMD kernels for
/// the CPU at run time, and another CPU's rounding may change a few
/// marginal frames.
const EXPECTED_DECODE_DIGEST: u64 = 0x6b35_c1ad_2a56_bdf6;
/// JSON lines in the default output.
const EXPECTED_LINES: usize = 94_407;

/// `voice_frame` lines in the decode.
const EXPECTED_VOICE_FRAMES: usize = 59_296;
/// Distinct voice channel frequencies carrying voice frames.
const EXPECTED_VOICE_FREQUENCIES: usize = 23;
/// Distinct talkgroups carrying voice frames.
const EXPECTED_TALKGROUPS: usize = 42;
/// Calls announced (and ended) by the call stream.
const EXPECTED_CALLS: usize = 331;
/// Voice frames proven to be the end-of-transmission fill (#221), summed
/// over the call_quality lines and over the voice channel_quality lines:
/// 227 that the classifier counts repeated (FC0) and 75 silence (D80).
/// None is in an encrypted call. Fewer means the rule stopped matching;
/// more, that it may be taking real RF repeats out of the loss figures.
const EXPECTED_FILL_FRAMES: u64 = 302;
/// Calls whose start named a non-zero source unit. A call started from a
/// grant update or from voice on a known channel has no source yet.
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
// on both sides. Measured on the current decode: the weak channels
// 7.2-11.0 degrees, 15.1-18.8 dB, 0.99-3.12 % impaired; the good ones
// 1.8-3.2 degrees, 26.5-32.9 dB, 0.0-0.57 % impaired. (#221 took the
// end-of-transmission fill out of the impaired share: the weak channels
// were 0.99-3.2 %, the good ones 0.0-0.96 %. #165 moved both
// groups: the weak channels from 11.3-13.4 degrees and 5.1-9.2 %, the good
// ones from 4.1-6.3 degrees.) The receiver round decodes 851.625 with
// only 0.99 % impaired, as clean as 851.05, so the impaired share no
// longer tells the groups apart: the weak channels are told by phase error
// and SNR, which measure the signal, and the good channels must still stay
// under GOOD_MAX_IMPAIRED_PCT.

/// A weak channel's RMS phase error is at least this, in degrees.
const WEAK_MIN_PHASE_ERROR_DEG: f64 = 6.0;
/// A weak channel's SNR estimate is at most this, in dB.
const WEAK_MAX_SNR_DB: f64 = 21.0;

/// A good channel's RMS phase error is at most this, in degrees.
const GOOD_MAX_PHASE_ERROR_DEG: f64 = 5.0;
/// A good channel's SNR estimate is at least this, in dB.
const GOOD_MIN_SNR_DB: f64 = 23.0;
/// At most this percentage of a good channel's frames is impaired.
const GOOD_MAX_IMPAIRED_PCT: f64 = 1.5;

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
    /// Fill frames summed over the `call_quality` lines.
    call_fill: u64,
    /// Fill frames summed over the encrypted `call_quality` lines.
    encrypted_call_fill: u64,
    /// Fill frames summed over the voice `channel_quality` lines.
    channel_fill: u64,
}

/// Counts that make up a line's voice frames: its frame classes and the
/// end-of-transmission fill (#221), which is in no class.
const DECODED_CLASSES: [&str; 6] = ["clean", "corrected", "repeated", "muted", "silence", "fill"];

/// Voice frames of a quality line: the sum of its frame classes and fill.
fn decoded_frames(value: &serde_json::Value) -> u64 {
    let count = |name: &str| {
        value[name]
            .as_u64()
            .unwrap_or_else(|| panic!("{name} missing in {value}"))
    };
    DECODED_CLASSES.into_iter().map(count).sum()
}

/// Fill frames of a quality line.
fn fill_frames(value: &serde_json::Value) -> u64 {
    value["fill"]
        .as_u64()
        .unwrap_or_else(|| panic!("fill missing in {value}"))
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
                let fill = fill_frames(&value);
                quality.call_fill += fill;
                if value["encrypted"] == true {
                    quality.encrypted_call_fill += fill;
                }
            }
            Some("channel_quality") if value["role"] == "voice" => {
                let frequency = hertz(value["frequency"].as_f64().expect("a frequency"));
                quality.channels.insert(frequency, channel_figures(&value));
                quality.channel_decoded_frames += decoded_frames(&value);
                quality.channel_fill += fill_frames(&value);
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
            && figures.snr_est_db <= WEAK_MAX_SNR_DB,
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

/// Print the digest and the voice figures of one output.
fn report_output(lines: &str) {
    let (digest, hashed_lines) = decode_digest(lines);
    let (frames, frequencies, talkgroups) = voice_frame_figures(lines);
    eprintln!(
        "decode digest {digest:016x} over {hashed_lines} lines\n\
         voice_frames={frames} voice_frequencies={} talkgroups={}",
        frequencies.len(),
        talkgroups.len(),
    );
}

/// Print the frame sums and channel figures of a `--quality` output.
fn report_quality(lines: &str) {
    let lines = quality_figures(lines);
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

/// Print the measured figures of both runs, so a failing run shows all
/// of them (and a passing one can re-measure the gold values).
fn report(plain: &GoldRun, quality: &GoldRun) {
    report_output(&plain.lines);
    let sink = &plain.sink;
    eprintln!(
        "calls={} sourced_calls={} peak_calls={} attributed_frames={}",
        sink.calls.len(),
        sink.sourced_calls(),
        sink.peak_calls,
        sink.attributed_frames(),
    );
    report_quality(&quality.lines);
}

/// Check an output's voice figures and digest against the gold values.
fn check_output(lines: &str) {
    let (frames, frequencies, talkgroups) = voice_frame_figures(lines);
    assert_eq!(frames, EXPECTED_VOICE_FRAMES, "voice frames");
    assert_eq!(
        frequencies.len(),
        EXPECTED_VOICE_FREQUENCIES,
        "voice frequencies"
    );
    assert_eq!(talkgroups.len(), EXPECTED_TALKGROUPS, "talkgroups");
    assert_eq!(
        decode_digest(lines),
        (EXPECTED_DECODE_DIGEST, EXPECTED_LINES),
        "the default JSON output changed"
    );
}

/// Check the default run's decode against the gold values.
fn check_decode(run: &GoldRun) {
    let sink = &run.sink;
    let violations = sink.contract_violations();
    assert!(violations.is_empty(), "call contract: {violations:#?}");
    check_output(&run.lines);
    assert_eq!(sink.calls.len(), EXPECTED_CALLS, "calls");
    assert_eq!(
        sink.sourced_calls(),
        EXPECTED_SOURCED_CALLS,
        "sourced calls"
    );
    assert_eq!(sink.peak_calls, EXPECTED_PEAK_CALLS, "peak open calls");
    let fraction = sink.attributed_frames() as f64 / EXPECTED_VOICE_FRAMES as f64;
    assert!(
        fraction >= MIN_ATTRIBUTED_FRACTION,
        "only {:.2}% of voice frames belong to a call",
        fraction * 100.0
    );
}

/// Check that the call and the channel quality lines each sum to the
/// decode's voice frames.
fn check_frame_totals(lines: &QualityLines) {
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

/// Check the end-of-transmission fill (#221) against the gold count, in
/// the call lines and the channel lines, and that no encrypted call has
/// any (its b0 is ciphertext).
fn check_fill(lines: &QualityLines) {
    assert_eq!(lines.call_fill, EXPECTED_FILL_FRAMES, "call_quality fill");
    assert_eq!(
        lines.channel_fill, EXPECTED_FILL_FRAMES,
        "voice channel_quality fill"
    );
    assert_eq!(lines.encrypted_call_fill, 0, "fill in encrypted calls");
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
    check_frame_totals(lines);
}

/// Check that the weak channels measure weak and the good ones good.
fn check_channel_classes(lines: &QualityLines) {
    for megahertz in WEAK_CHANNELS_MHZ {
        assert_weak(megahertz, channel(&lines.channels, megahertz));
    }
    for megahertz in GOOD_CHANNELS_MHZ {
        assert_good(megahertz, channel(&lines.channels, megahertz));
    }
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
    check_fill(&lines);
    check_channel_classes(&lines);
}

/// Check a finished `--quality` decode, read back from its JSON lines:
/// the output, one `call_quality` line per gold call, the frame totals and
/// the channel classes. The call events are not in the JSON.
fn check_cached_output(lines: &str) {
    let quality = quality_figures(lines);
    assert!(
        !quality.channels.is_empty(),
        "{RUSH_JSONL_VARIABLE} has no voice channel_quality lines: decode with --quality"
    );
    check_output(lines);
    assert_eq!(
        quality.call_decoded_frames.len(),
        EXPECTED_CALLS,
        "call_quality lines (one per call)"
    );
    check_frame_totals(&quality);
    check_fill(&quality);
    check_channel_classes(&quality);
}

/// Check the decode output named by `TRUNKER_RUSH_JSONL`. This checks a
/// decode some binary made earlier, not the code under test: say which
/// binary, from the `meta.json` that `tools/decode.py` writes next to it.
fn check_cached_decode(path: &Path) {
    let lines = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    eprintln!(
        "checked a cached decode, not the code under test: {}",
        path.display()
    );
    let meta = path.with_file_name("meta.json");
    match std::fs::read_to_string(&meta) {
        Ok(text) => {
            let meta: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            for field in [
                "binary",
                "binary_sha256",
                "binary_version",
                "cwd_git_describe",
            ] {
                eprintln!("  {field}: {}", meta[field]);
            }
        }
        Err(_) => eprintln!("  no {} next to it: the binary is unknown", meta.display()),
    }
    report_output(&lines);
    report_quality(&lines);
    check_cached_output(&lines);
}

#[test]
#[ignore = "needs the 7.3 GB rush-hour WAV in samples/iq/, or TRUNKER_RUSH_JSONL"]
fn rush_hour_wav_matches_gold() {
    if let Some(path) = std::env::var_os(RUSH_JSONL_VARIABLE) {
        check_cached_decode(Path::new(&path));
        return;
    }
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

/// A cached decode without quality lines is refused with the fix, and one
/// whose counts differ fails on them.
#[test]
fn cached_output_needs_quality_lines_and_gold_counts() {
    let plain =
        "{\"nac\":\"0x5FC\"}\n{\"type\":\"voice_frame\",\"frequency\":851.05,\"talkgroup\":1}\n";
    let failure = std::panic::catch_unwind(|| check_cached_output(plain));
    let message = failure.expect_err("an output without quality lines must fail");
    let message = message.downcast_ref::<String>().expect("a formatted panic");
    assert!(message.contains("--quality"), "{message}");

    let quality = format!(
        "{plain}{{\"type\":\"channel_quality\",\"role\":\"voice\",\"frequency\":851.05,\
         \"impaired_pct\":0.0,\"phase_error_rms_deg\":4.0,\"snr_est_db\":30.0,\
         \"clean\":1,\"corrected\":0,\"repeated\":0,\"muted\":0,\"silence\":0,\"fill\":0}}\n"
    );
    let failure = std::panic::catch_unwind(|| check_cached_output(&quality));
    let message = failure.expect_err("one voice frame is not the gold count");
    let message = message.downcast_ref::<String>().expect("a formatted panic");
    assert!(message.contains("voice frames"), "{message}");
}

/// The fill check reads the call and channel lines' `fill`, and fails on
/// a count off the gold value and on fill in an encrypted call.
#[test]
fn fill_is_checked_against_the_gold_count() {
    let call = |id: u64, fill: u64, encrypted: bool| {
        format!(
            "{{\"type\":\"call_quality\",\"call_id\":{id},\"encrypted\":{encrypted},\
             \"clean\":0,\"corrected\":0,\"repeated\":0,\"muted\":0,\"silence\":0,\
             \"fill\":{fill}}}\n"
        )
    };
    let channel = |fill: u64| {
        format!(
            "{{\"type\":\"channel_quality\",\"role\":\"voice\",\"frequency\":851.05,\
             \"impaired_pct\":0.0,\"phase_error_rms_deg\":4.0,\"snr_est_db\":30.0,\
             \"clean\":0,\"corrected\":0,\"repeated\":0,\"muted\":0,\"silence\":0,\
             \"fill\":{fill}}}\n"
        )
    };
    let gold = EXPECTED_FILL_FRAMES;
    let lines = format!(
        "{}{}{}",
        call(1, gold - 2, false),
        call(2, 2, false),
        channel(gold)
    );
    check_fill(&quality_figures(&lines));

    for (lines, expected) in [
        (
            format!("{}{}", call(1, gold - 1, false), channel(gold)),
            "call_quality fill",
        ),
        (
            format!("{}{}", call(1, gold, false), channel(gold + 1)),
            "channel_quality fill",
        ),
        (
            format!(
                "{}{}{}",
                call(1, gold - 1, false),
                call(2, 1, true),
                channel(gold)
            ),
            "encrypted",
        ),
    ] {
        let failure = std::panic::catch_unwind(|| check_fill(&quality_figures(&lines)));
        let message = failure.expect_err("a fill off the gold value must fail");
        let message = message.downcast_ref::<String>().expect("a formatted panic");
        assert!(message.contains(expected), "{message}");
    }
}

/// Voice frames sum the five frame classes and the fill, not lost frames.
#[test]
fn decoded_frames_sum_the_classes() {
    let value = serde_json::json!({
        "clean": 1, "corrected": 2, "repeated": 3, "muted": 4, "silence": 5, "fill": 6,
        "lost": 100
    });
    assert_eq!(decoded_frames(&value), 21);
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
