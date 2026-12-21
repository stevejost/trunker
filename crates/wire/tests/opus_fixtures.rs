//! Opus audio fixtures for the TypeScript decoder
//! (`clients/packages/client-core/src/audio/`, spike #249).
//!
//! Three seconds of a synthetic signal (a chirp, a voice-like harmonic
//! signal, silence and a tone; no radio audio), encoded as `p25 trunk`
//! encodes a call, and written to `clients/packages/client-core/test/fixtures/opus/`:
//!
//! - `voice_sweep.bin`: the call's audio frames back to back, as a TCP
//!   stream carries them (each frame is also one WebSocket message).
//! - `voice_sweep_source.pcm`: the encoder's input, 16-bit little-endian.
//! - `voice_sweep_libopus.pcm`: what native libopus decodes the packets to,
//!   16-bit little-endian; the browser decoders are compared with it.
//! - `voice_sweep.json`: format, encoder settings and segments.
//!
//! Opus encoders are not bit-exact across builds and platforms, so the
//! packets are checked in and only re-encoded on request. The test checks
//! the source and metadata against a fresh generation and checks that this
//! build's libopus decodes the checked-in packets to the checked-in
//! reference. Regenerate with:
//!
//! ```text
//! TRUNKER_REGENERATE=1 cargo test -p trunker-wire --test opus_fixtures
//! ```

use std::f64::consts::TAU;
use std::path::{Path, PathBuf};
use std::sync::Once;

use serde_json::{Value, json};
use trunker_wire::{
    AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE_HZ, AudioPacket, CallId, FrameKind, read_frame,
    write_frame,
};

/// Set to re-encode the fixtures instead of checking them.
const REGENERATE: &str = "TRUNKER_REGENERATE";

/// Fixture file stem.
const NAME: &str = "voice_sweep";

/// The call id every packet carries.
const CALL_ID: u64 = 42;

/// Encoder settings, mirroring `create_call_encoder` in
/// `crates/p25/src/serve.rs` (this crate cannot depend on `p25`).
const OPUS_BITRATE: i32 = 12_000;
const OPUS_COMPLEXITY: i32 = 10;

/// Largest Opus packet accepted from the encoder, in bytes.
const MAX_PACKET_BYTES: usize = 4000;

/// The TOC byte of a SILK-only, narrowband, 20 ms, mono, one-frame Opus
/// packet (RFC 6716 §3.1: configuration 1).
const SILK_NARROWBAND_20_MS_TOC: u8 = 0x08;

/// Sample rate as a float, for signal synthesis.
const RATE: f64 = AUDIO_SAMPLE_RATE_HZ as f64;

/// The signal's segments: name, start and end in samples (8 kHz).
const SEGMENTS: [(&str, usize, usize); 4] = [
    ("chirp_300_3400_hz", 0, 8_000),
    ("voice_like", 8_000, 19_200),
    ("silence", 19_200, 20_800),
    ("tone_1000_hz", 20_800, 24_000),
];

/// Total length in samples: 3 s, 150 packets.
const TOTAL_SAMPLES: usize = 24_000;

/// Peak amplitude of the chirp and tone, in 16-bit units.
const TONE_AMPLITUDE: f64 = 8_000.0;

/// Fade at each segment edge, in samples (5 ms), so the source has no clicks.
const FADE_SAMPLES: usize = 40;

/// Chirp sweep limits, in hertz.
const CHIRP_START_HZ: f64 = 300.0;
const CHIRP_END_HZ: f64 = 3_400.0;

/// Tone frequency, in hertz.
const TONE_HZ: f64 = 1_000.0;

/// Voice-like segment: fundamental glide (hertz), vibrato (hertz, depth in
/// hertz), syllable rate (hertz), formant centres and widths (hertz), and
/// the highest harmonic frequency (hertz, below Nyquist).
const VOICE_F0_START_HZ: f64 = 110.0;
const VOICE_F0_END_HZ: f64 = 150.0;
const VIBRATO_HZ: f64 = 5.0;
const VIBRATO_DEPTH_HZ: f64 = 3.0;
const SYLLABLE_HZ: f64 = 4.0;
const FORMANTS: [(f64, f64); 3] = [(700.0, 150.0), (1_200.0, 200.0), (2_500.0, 300.0)];
const VOICE_TOP_HZ: f64 = 3_600.0;
const VOICE_AMPLITUDE: f64 = 6_000.0;

/// Least SNR, in decibels, of a fresh libopus decode against the checked-in
/// one. Opus decoders agree closely but not bit for bit across builds
/// (fixed and floating point); the same build matches exactly.
const MIN_DECODE_MATCH_DB: f64 = 40.0;

/// Edge fade gain at `index` within a segment of `length` samples.
fn fade(index: usize, length: usize) -> f64 {
    let edge = index.min(length - 1 - index);
    if edge >= FADE_SAMPLES {
        1.0
    } else {
        0.5 - 0.5 * (std::f64::consts::PI * edge as f64 / FADE_SAMPLES as f64).cos()
    }
}

/// A linear chirp from `CHIRP_START_HZ` to `CHIRP_END_HZ` over `length` samples.
fn chirp(length: usize) -> Vec<f64> {
    let duration = length as f64 / RATE;
    let rate = (CHIRP_END_HZ - CHIRP_START_HZ) / duration;
    (0..length)
        .map(|n| {
            let t = n as f64 / RATE;
            let phase = TAU * (CHIRP_START_HZ * t + 0.5 * rate * t * t);
            TONE_AMPLITUDE * phase.sin() * fade(n, length)
        })
        .collect()
}

/// A harmonic signal shaped by three formants, with a gliding, vibrato
/// fundamental and a syllable envelope: roughly what IMBE produces.
fn voice_like(length: usize) -> Vec<f64> {
    let duration = length as f64 / RATE;
    let mut phase = 0.0;
    (0..length)
        .map(|n| {
            let t = n as f64 / RATE;
            let glide = VOICE_F0_START_HZ + (VOICE_F0_END_HZ - VOICE_F0_START_HZ) * t / duration;
            let f0 = glide + VIBRATO_DEPTH_HZ * (TAU * VIBRATO_HZ * t).sin();
            phase += TAU * f0 / RATE;
            let syllable = 0.5 - 0.5 * (TAU * SYLLABLE_HZ * t).cos();
            let harmonics = (1..)
                .take_while(|k| f64::from(*k) * f0 < VOICE_TOP_HZ)
                .map(|k| {
                    let k = f64::from(k);
                    formant_gain(k * f0) * (k * phase).sin() / k.sqrt()
                })
                .sum::<f64>();
            VOICE_AMPLITUDE * syllable * harmonics * fade(n, length)
        })
        .collect()
}

/// Spectral envelope at `frequency`: a sum of Gaussian formants.
fn formant_gain(frequency: f64) -> f64 {
    FORMANTS
        .iter()
        .map(|(centre, width)| (-((frequency - centre) / width).powi(2) / 2.0).exp())
        .sum()
}

/// A tone at `TONE_HZ` over `length` samples.
fn tone(length: usize) -> Vec<f64> {
    (0..length)
        .map(|n| TONE_AMPLITUDE * (TAU * TONE_HZ * n as f64 / RATE).sin() * fade(n, length))
        .collect()
}

/// The encoder's input: every segment in order, as 16-bit samples.
fn source() -> Vec<i16> {
    let mut samples = Vec::with_capacity(TOTAL_SAMPLES);
    for (name, start, end) in SEGMENTS {
        let length = end - start;
        let segment = match name {
            "chirp_300_3400_hz" => chirp(length),
            "voice_like" => voice_like(length),
            "silence" => vec![0.0; length],
            "tone_1000_hz" => tone(length),
            other => panic!("no synthesis for segment {other}"),
        };
        samples.extend(segment.iter().map(|value| value.round() as i16));
    }
    assert_eq!(samples.len(), TOTAL_SAMPLES);
    samples
}

/// An encoder configured as `p25 trunk` configures one per call.
fn call_encoder() -> opus::Encoder {
    let mut encoder = opus::Encoder::new(
        AUDIO_SAMPLE_RATE_HZ,
        opus::Channels::Mono,
        opus::Application::Voip,
    )
    .unwrap();
    encoder.set_signal(opus::Signal::Voice).unwrap();
    encoder.set_bandwidth(opus::Bandwidth::Narrowband).unwrap();
    encoder
        .set_bitrate(opus::Bitrate::Bits(OPUS_BITRATE))
        .unwrap();
    encoder.set_complexity(OPUS_COMPLEXITY).unwrap();
    encoder.set_inband_fec(false).unwrap();
    encoder.set_packet_loss_perc(0).unwrap();
    encoder.set_dtx(false).unwrap();
    encoder
}

/// Encode `samples` as one call's audio frames, back to back.
fn encode(samples: &[i16]) -> Vec<u8> {
    let mut encoder = call_encoder();
    let mut stream = Vec::new();
    for (sequence, block) in samples.chunks_exact(AUDIO_FRAME_SAMPLES).enumerate() {
        let data = encoder.encode_vec(block, MAX_PACKET_BYTES).unwrap();
        let packet = AudioPacket {
            call_id: CallId(CALL_ID),
            sequence: u32::try_from(sequence).unwrap(),
            data,
        };
        write_frame(&mut stream, FrameKind::Audio, &packet.to_payload()).unwrap();
    }
    stream
}

/// Read every audio packet from a stream of frames.
fn packets(mut stream: &[u8]) -> Vec<AudioPacket> {
    let mut packets = Vec::new();
    while !stream.is_empty() {
        let frame = read_frame(&mut stream).unwrap();
        assert_eq!(frame.kind, FrameKind::Audio);
        packets.push(AudioPacket::from_payload(&frame.payload).unwrap());
    }
    packets
}

/// Decode `packets` with one native libopus decoder, as `p25 listen` does.
fn decode(packets: &[AudioPacket]) -> Vec<i16> {
    let mut decoder = opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Mono).unwrap();
    let mut samples = Vec::with_capacity(packets.len() * AUDIO_FRAME_SAMPLES);
    for packet in packets {
        let mut block = [0_i16; AUDIO_FRAME_SAMPLES];
        let decoded = decoder.decode(&packet.data, &mut block, false).unwrap();
        assert_eq!(decoded, AUDIO_FRAME_SAMPLES);
        samples.extend_from_slice(&block);
    }
    samples
}

/// Samples as 16-bit little-endian bytes.
fn to_bytes(samples: &[i16]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect()
}

/// 16-bit little-endian bytes as samples.
fn from_bytes(bytes: &[u8]) -> Vec<i16> {
    bytes
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect()
}

/// SNR of `test` against `reference`, in decibels.
fn snr_db(reference: &[i16], test: &[i16]) -> f64 {
    assert_eq!(reference.len(), test.len());
    let (signal, noise) = reference
        .iter()
        .zip(test)
        .fold((0.0, 0.0), |(s, n), (r, t)| {
            let (r, t) = (f64::from(*r), f64::from(*t));
            (s + r * r, n + (r - t) * (r - t))
        });
    if noise == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (signal / noise).log10()
    }
}

/// What the TypeScript tests need to know about the fixture.
fn metadata() -> Value {
    let segments: Vec<Value> = SEGMENTS
        .iter()
        .map(|(name, start, end)| json!({ "name": name, "start": start, "end": end }))
        .collect();
    json!({
        "about": "Opus packets as p25 trunk encodes one call, for the client decoders (#249). \
                  Generated by crates/wire/tests/opus_fixtures.rs; regenerate with: \
                  TRUNKER_REGENERATE=1 cargo test -p trunker-wire --test opus_fixtures",
        "stream": format!("{NAME}.bin"),
        "source_pcm": format!("{NAME}_source.pcm"),
        "libopus_pcm": format!("{NAME}_libopus.pcm"),
        "pcm_format": "s16le",
        "sample_rate": AUDIO_SAMPLE_RATE_HZ,
        "frame_samples": AUDIO_FRAME_SAMPLES,
        "packets": TOTAL_SAMPLES / AUDIO_FRAME_SAMPLES,
        "call_id": CALL_ID,
        "encoder": {
            "application": "voip",
            "signal": "voice",
            "bandwidth": "narrowband",
            "bitrate": OPUS_BITRATE,
            "complexity": OPUS_COMPLEXITY,
            "inband_fec": false,
            "dtx": false,
        },
        "segments": segments,
    })
}

/// The fixture directory, first rewritten from a fresh encode when
/// `TRUNKER_REGENERATE` is set (once, however many tests run in parallel).
fn fixture_dir() -> PathBuf {
    static REGENERATED: Once = Once::new();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../clients/packages/client-core/test/fixtures/opus");
    if std::env::var_os(REGENERATE).is_some() {
        REGENERATED.call_once(|| regenerate(&dir));
    }
    dir
}

/// Write every fixture file from a fresh encode.
fn regenerate(dir: &Path) {
    let source = source();
    let stream = encode(&source);
    let decoded = decode(&packets(&stream));
    let mut json = serde_json::to_string_pretty(&metadata()).unwrap();
    json.push('\n');
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{NAME}.bin")), stream).unwrap();
    std::fs::write(dir.join(format!("{NAME}_source.pcm")), to_bytes(&source)).unwrap();
    std::fs::write(dir.join(format!("{NAME}_libopus.pcm")), to_bytes(&decoded)).unwrap();
    std::fs::write(dir.join(format!("{NAME}.json")), json).unwrap();
}

fn read(dir: &Path, file: &str) -> Vec<u8> {
    let hint =
        format!("regenerate with {REGENERATE}=1 cargo test -p trunker-wire --test opus_fixtures");
    std::fs::read(dir.join(file)).unwrap_or_else(|error| panic!("{file}: {error}; {hint}"))
}

#[test]
fn checked_in_source_and_metadata_match_a_fresh_generation() {
    let dir = fixture_dir();
    let on_disk = from_bytes(&read(&dir, &format!("{NAME}_source.pcm")));
    let fresh = source();
    assert_eq!(on_disk.len(), fresh.len(), "source length; regenerate");
    // Float synthesis may differ by one rounding step across platforms.
    let worst = on_disk
        .iter()
        .zip(&fresh)
        .map(|(a, b)| (i32::from(*a) - i32::from(*b)).abs())
        .max();
    assert!(
        worst <= Some(1),
        "source is stale (worst {worst:?}); regenerate"
    );
    let json: Value = serde_json::from_slice(&read(&dir, &format!("{NAME}.json"))).unwrap();
    assert_eq!(json, metadata(), "{NAME}.json is stale; regenerate");
}

#[test]
fn packets_are_one_call_of_silk_narrowband_20_ms_frames() {
    let stream = read(&fixture_dir(), &format!("{NAME}.bin"));
    let packets = packets(&stream);
    assert_eq!(packets.len(), TOTAL_SAMPLES / AUDIO_FRAME_SAMPLES);
    for (index, packet) in packets.iter().enumerate() {
        assert_eq!(packet.call_id, CallId(CALL_ID));
        assert_eq!(packet.sequence, u32::try_from(index).unwrap());
        assert_eq!(packet.data[0], SILK_NARROWBAND_20_MS_TOC, "packet {index}");
    }
}

#[test]
fn libopus_decodes_the_packets_to_the_checked_in_reference() {
    let dir = fixture_dir();
    let decoded = decode(&packets(&read(&dir, &format!("{NAME}.bin"))));
    let reference = from_bytes(&read(&dir, &format!("{NAME}_libopus.pcm")));
    let snr = snr_db(&reference, &decoded);
    assert!(
        snr >= MIN_DECODE_MATCH_DB,
        "fresh decode vs reference: {snr:.1} dB"
    );
}
