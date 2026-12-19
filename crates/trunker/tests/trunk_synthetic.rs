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
//! test checks the call events, the IMBE frames decoded and a digest of
//! the call's PCM. All IDs are synthetic.

mod synthetic;

use std::f64::consts::TAU;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use num_complex::Complex;

use trunker::call_stream::CallEvent;
use trunker::decode::trunked::{self, TrunkedDecoderConfig};
use trunker::decode::{DecoderEvent, EventSink};
use trunker::dsp::cqpsk_mod::cqpsk_modulate;
use trunker::output::call_writer::AudioFormat;
use trunker::p25::nid::NidIntegrityPolicy;
use trunker::p25::types::Dibit;
use trunker::pipeline::Modulation;
use trunker::sdr::cf32_reader::Cf32Reader;
use trunker::sdr::sample_source::SampleSource;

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

/// FNV-1a digest of the call's PCM sample bits, on x86_64 Linux. The
/// vocoder's noise comes from a seeded generator, so the PCM is fixed by
/// the IMBE frames, up to the platform's floating-point library.
const EXPECTED_PCM_DIGEST: u64 = 0x6e05_fc1c_4518_1cc6;

/// PCM samples per voice frame (20 ms at 8 kHz).
const SAMPLES_PER_FRAME: usize = 160;

/// 64-bit FNV-1a parameters.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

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

/// Control channel dibits, `length` long.
fn control_channel(length: usize) -> Vec<Dibit> {
    let mut dibits = synthetic::idle_dibits(CONTROL_WARMUP_SYMBOLS);
    while dibits.len() < length {
        let granting = (GRANT_START_SYMBOL..VOICE_START_SYMBOL).contains(&dibits.len());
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
    let link_control = synthetic::link_control_pieces(&group_voice_link_control());
    let encryption_sync = synthetic::encryption_sync_pieces(&clear_encryption_sync());
    let mut dibits = synthetic::idle_dibits(VOICE_START_SYMBOL);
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
    let start = dibits.len();
    dibits.extend((start..start + TAIL_SYMBOLS).map(synthetic::idle));
    dibits
}

/// The two channels, each shifted to its offset from the center.
fn wideband_signal(frames: &[ImbeChunks]) -> Vec<Complex<f32>> {
    let voice = voice_channel(frames);
    let control = control_channel(voice.len());
    let channels = [(control, CONTROL_HZ), (voice, VOICE_HZ)].map(|(dibits, hz)| {
        let offset = hz as f64 - CENTER_HZ as f64;
        (
            cqpsk_modulate(&dibits, SAMPLES_PER_SYMBOL, EXCESS_BANDWIDTH),
            offset,
        )
    });
    let length = channels[0].0.len();
    (0..length)
        .map(|n| {
            let mut sum = Complex::new(0.0, 0.0);
            for (baseband, offset) in &channels {
                let phase = TAU * offset * n as f64 / f64::from(SAMPLE_RATE);
                sum += baseband[n] * Complex::new(phase.cos() as f32, phase.sin() as f32);
            }
            sum * 0.5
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
    /// FNV-1a digest of the bits of every call PCM sample.
    pcm_digest: u64,
    /// Call PCM samples.
    pcm_samples: usize,
    /// Call PCM samples that are not zero.
    pcm_nonzero: usize,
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
                for sample in &audio.samples {
                    for byte in sample.to_bits().to_le_bytes() {
                        self.pcm_digest =
                            (self.pcm_digest ^ u64::from(byte)).wrapping_mul(FNV_PRIME);
                    }
                }
                self.pcm_samples += audio.samples.len();
                self.pcm_nonzero += audio
                    .samples
                    .iter()
                    .filter(|&&sample| sample != 0.0)
                    .count();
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
    };
    let reader = Cf32Reader::open(file.path(), SAMPLE_RATE).expect("open the capture");
    let mut source = SampleSource::Cf32(reader);
    let running = Arc::new(AtomicBool::new(true));
    let mut decoded = Decoded {
        pcm_digest: FNV_OFFSET_BASIS,
        ..Decoded::default()
    };
    let mut json = Vec::new();
    trunked::decode_trunked_to(
        &mut source,
        &config,
        false,
        &running,
        Some(&mut decoded),
        &mut json,
    )
    .expect("the decode finishes cleanly");
    (decoded, String::from_utf8(json).expect("UTF-8 JSON"))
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

    assert_eq!(
        decoded.pcm_samples,
        FRAMES * SAMPLES_PER_FRAME,
        "PCM samples"
    );
    assert!(
        decoded.pcm_nonzero > decoded.pcm_samples / 2,
        "the call is mostly silent: {} of {} samples non-zero",
        decoded.pcm_nonzero,
        decoded.pcm_samples
    );
    assert_eq!(
        decoded.pcm_digest, EXPECTED_PCM_DIGEST,
        "PCM digest {:#018x}",
        decoded.pcm_digest
    );
}
