//! Soft-decision decoding measurements (#167).
//!
//! Every test here is `#[ignore]`d: they measure and print, they do not
//! gate. Run them in release:
//!
//! ```text
//! cargo test --release -p trunker --test soft_decision -- --ignored --nocapture
//! ```
//!
//! - [`synthetic_sweep`]: voice LDUs and TSDUs from the BAAA-B CQPSK
//!   modulator, through white noise (and a flat two-ray beat, a crude
//!   simulcast fade, #151), into the real receiver. Every sent voice frame
//!   and TSBK is decoded hard and soft from the very same received symbols
//!   and checked against what was sent; the receiver's own voice frames
//!   are decoded once with `voice.soft_decision` on and once off. It
//!   also tries one variant the decoder does not use: reliabilities
//!   scaled by each symbol's IF amplitude ([`decode_weighted`]).
//! - [`clip_frame_pairs`]: decodes IF clips twice, `voice.soft_decision`
//!   on and off, and writes one JSON line per voice frame with both
//!   decodes and the vocoder's class of each, for the garbage check on
//!   real signals (no truth there).

use std::collections::HashSet;
use std::io::Write as _;
use std::path::Path;

use num_complex::Complex;
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};
use rand_distr::{Distribution, Normal};
use trunker::debug::probe::pulse::encode_tsbk;
use trunker::decode::quality::VoiceQualityTap;
use trunker::dsp::cqpsk_mod::{TransmitPulse, cqpsk_modulate_with};
use trunker::dsp::probe::Probe;
use trunker::p25::coding::{golay, hamming};
use trunker::p25::crc::crc16;
use trunker::p25::interleave::deinterleave;
use trunker::p25::nid::{DataUnit, NidIntegrityPolicy, NidWord};
use trunker::p25::receiver::ReceiverEvent;
use trunker::p25::soft::SoftDibit;
use trunker::p25::trellis;
use trunker::p25::types::{Dibit, Frequency, Nac};
use trunker::p25::voice::descramble::{descramble, reliabilities};
use trunker::p25::voice::frame::{VoiceDecoding, VoiceFrame};
use trunker::p25::voice::pn::PseudoRandom;
use trunker::params::ReceiverParams;
use trunker::pipeline::{ChannelPipeline, Modulation, PipelineConfig};
use trunker::vocoder::{FrameClass, FrameClassifier, ReceivedFrame};

/// The receiver's IF rate, hertz.
const IF_RATE: u32 = 24_000;
/// IF samples per symbol (4800 baud).
const SAMPLES_PER_SYMBOL: usize = 5;
/// Every 36th symbol from the start of frame sync is a status symbol.
const STATUS_PERIOD: usize = 36;
/// Frame sync, 24 dibits (TIA-102.BAAA-B §7.2).
const FRAME_SYNC: u64 = 0x5575_F5FF_77FF;
/// Dibits of frame sync and of the NID.
const SYNC_DIBITS: usize = 24;
const NID_DIBITS: usize = 32;
/// Symbols of an LDU (status symbols included) and of a one-TSBK TSDU
/// as a control channel spaces them.
const LDU_SYMBOLS: usize = 864;
const TSDU_SYMBOLS: usize = 360;
/// Data dibits of an LDU after its NID: 9 voice frames, 6 extra pieces
/// and the low-speed data (BAAA-B §7.4).
const LDU_PAYLOAD_DIBITS: usize = 784;
/// Where the nine voice frames start among those payload dibits.
const VOICE_FRAME_OFFSETS: [usize; 9] = [0, 72, 164, 256, 348, 440, 532, 624, 712];
/// Dibits of one voice frame.
const VOICE_FRAME_DIBITS: usize = 72;
/// Coded bits of the chunks u_0..u_7.
const CHUNK_BITS: [usize; 8] = [23, 23, 23, 23, 15, 15, 15, 7];
/// Data bits of the chunks u_0..u_7.
const DATA_BITS: [usize; 8] = [12, 12, 12, 12, 11, 11, 11, 7];
/// The FEC-protected chunks, u_0..u_6.
const PROTECTED_CHUNKS: usize = 7;
/// Largest pitch index b_0 of a voice frame (BABA: 0..=207).
const MAX_VOICE_PITCH: u32 = 207;
/// DUIDs (BAAA-B Table 15).
const LDU1_DUID: u8 = 0x5;
const LDU2_DUID: u8 = 0xA;
const TSDU_DUID: u8 = 0x7;
/// NAC of the synthetic transmissions.
const TEST_NAC: u16 = 0x293;
/// Idle symbols before the first data unit.
const WARMUP_SYMBOLS: usize = 2000;
/// Octet 0 of the synthetic TSBKs: last block, opcode 0x3A.
const TSBK_OCTET0: u8 = 0x80 | 0x3A;
/// TSBK data dibits (12 octets).
const TSBK_DIBITS: usize = 48;
/// Coded TSBK dibits.
const TSBK_CODED_DIBITS: usize = 98;
/// Voice LDUs and TSDUs per sweep point.
const LDUS_PER_POINT: usize = 400;
const TSDUS_PER_POINT: usize = 1000;
/// Rate at which the sweep reads off each curve's Es/N0.
const TARGET_RATE: f64 = 0.01;

// ---------------------------------------------------------------------------
// What is sent
// ---------------------------------------------------------------------------

/// A voice frame as sent: its chunks and the stream index of each of its
/// 72 dibits.
struct SentFrame {
    chunks: [u32; 8],
    symbols: [usize; VOICE_FRAME_DIBITS],
}

/// A TSBK as sent: its 48 data dibits and the stream index of each of its
/// 98 coded dibits.
struct SentTsbk {
    data: [Dibit; TSBK_DIBITS],
    symbols: [usize; TSBK_CODED_DIBITS],
}

/// A transmitted symbol stream and the frames and TSBKs in it.
#[derive(Default)]
struct Stream {
    dibits: Vec<Dibit>,
    frames: Vec<SentFrame>,
    tsbks: Vec<SentTsbk>,
}

/// The low `count` dibits of `word`, most significant first.
fn word_dibits(word: u64, count: usize) -> impl Iterator<Item = Dibit> {
    (0..count)
        .rev()
        .map(move |i| Dibit::new(((word >> (2 * i)) & 0x03) as u8))
}

/// Alternating outer points, for idle symbols.
fn idle(index: usize) -> Dibit {
    Dibit::new(if index.is_multiple_of(2) { 0b01 } else { 0b11 })
}

impl Stream {
    fn new() -> Self {
        Self {
            dibits: (0..WARMUP_SYMBOLS).map(idle).collect(),
            ..Self::default()
        }
    }

    /// Append a data unit of `symbols` symbols: frame sync, the NID of
    /// `duid`, `payload`, idle filler, and a status symbol every 36th.
    /// Returns the stream index of each payload dibit.
    fn push_unit(&mut self, duid: u8, payload: &[Dibit], symbols: usize) -> Vec<usize> {
        let nid = NidWord::encode(Nac::new(TEST_NAC), DataUnit::from_bits(duid)).value();
        let header: Vec<Dibit> = word_dibits(FRAME_SYNC, SYNC_DIBITS)
            .chain(word_dibits(nid, NID_DIBITS))
            .collect();
        let mut data = header.iter().chain(payload).copied().enumerate();
        let mut positions = Vec::with_capacity(payload.len());
        for position in 0..symbols {
            let dibit = if (position + 1).is_multiple_of(STATUS_PERIOD) {
                Dibit::new(0b11)
            } else if let Some((index, dibit)) = data.next() {
                if index >= header.len() {
                    positions.push(self.dibits.len());
                }
                dibit
            } else {
                idle(position)
            };
            self.dibits.push(dibit);
        }
        assert_eq!(positions.len(), payload.len(), "payload fits the unit");
        positions
    }

    /// Append an LDU of nine random voice frames.
    fn push_ldu(&mut self, index: usize, map: &InterleaveMap, rng: &mut SmallRng) {
        let duid = if index.is_multiple_of(2) {
            LDU1_DUID
        } else {
            LDU2_DUID
        };
        let mut payload: Vec<Dibit> = (0..LDU_PAYLOAD_DIBITS)
            .map(|_| Dibit::new(rng.random_range(0..4)))
            .collect();
        let chunks: Vec<[u32; 8]> = (0..VOICE_FRAME_OFFSETS.len())
            .map(|_| random_frame(rng))
            .collect();
        for (offset, frame) in VOICE_FRAME_OFFSETS.iter().zip(&chunks) {
            payload[*offset..][..VOICE_FRAME_DIBITS].copy_from_slice(&map.encode(frame));
        }
        let positions = self.push_unit(duid, &payload, LDU_SYMBOLS);
        for (offset, frame) in VOICE_FRAME_OFFSETS.iter().zip(chunks) {
            self.frames.push(SentFrame {
                chunks: frame,
                symbols: std::array::from_fn(|i| positions[offset + i]),
            });
        }
    }

    /// Append a TSDU of one random TSBK.
    fn push_tsdu(&mut self, rng: &mut SmallRng) {
        let mut bytes = [0u8; 12];
        bytes[0] = TSBK_OCTET0;
        for byte in &mut bytes[2..10] {
            *byte = rng.random();
        }
        let crc = crc16(&bytes[..10]);
        bytes[10..].copy_from_slice(&crc.to_be_bytes());
        let positions = self.push_unit(TSDU_DUID, &encode_tsbk(&bytes), TSDU_SYMBOLS);
        let data: Vec<Dibit> = bytes
            .iter()
            .flat_map(|&byte| word_dibits(u64::from(byte), 4))
            .collect();
        self.tsbks.push(SentTsbk {
            data: std::array::from_fn(|i| data[i]),
            symbols: std::array::from_fn(|i| positions[i]),
        });
    }
}

/// Random voice chunks whose pitch index b_0 (u_0's six MSBs, then u_7
/// bits 2..1) is a voice pitch, so the vocoder takes the frame as voice.
fn random_frame(rng: &mut SmallRng) -> [u32; 8] {
    loop {
        let chunks: [u32; 8] = std::array::from_fn(|i| rng.random_range(0..1u32 << DATA_BITS[i]));
        let pitch = ((chunks[0] >> 6) << 2) | ((chunks[7] >> 1) & 0b11);
        if pitch <= MAX_VOICE_PITCH {
            return chunks;
        }
    }
}

/// Where each coded bit of a voice frame travels: `[chunk][bit]` (bit 0
/// the LSB) to (dibit, whether the dibit's MSB). Read off the decoder's
/// own deinterleaver, so the encoder is its exact inverse.
struct InterleaveMap([[(usize, bool); 23]; 8]);

impl InterleaveMap {
    fn new() -> Self {
        let mut map = [[(usize::MAX, false); 23]; 8];
        for dibit in 0..VOICE_FRAME_DIBITS {
            for msb in [true, false] {
                let mut dibits = [Dibit::new(0); VOICE_FRAME_DIBITS];
                dibits[dibit] = Dibit::new(if msb { 0b10 } else { 0b01 });
                for (chunk, bits) in map.iter_mut().enumerate() {
                    let word = descramble(&dibits, chunk);
                    if word != 0 {
                        bits[word.trailing_zeros() as usize] = (dibit, msb);
                    }
                }
            }
        }
        for (chunk, bits) in map.iter().enumerate() {
            assert!(
                bits[..CHUNK_BITS[chunk]]
                    .iter()
                    .all(|b| b.0 < VOICE_FRAME_DIBITS)
            );
        }
        Self(map)
    }

    /// The 72 dibits of a voice frame carrying `chunks`: Golay and
    /// Hamming coded, PN scrambled from u_0 and interleaved.
    fn encode(&self, chunks: &[u32; 8]) -> [Dibit; VOICE_FRAME_DIBITS] {
        let coded = code_chunks(chunks);
        let mut bits = [0u8; VOICE_FRAME_DIBITS];
        for (chunk, word) in coded.iter().enumerate() {
            for bit in 0..CHUNK_BITS[chunk] {
                let (dibit, msb) = self.0[chunk][bit];
                bits[dibit] |= (((word >> bit) & 1) as u8) << u8::from(msb);
            }
        }
        bits.map(Dibit::new)
    }
}

/// The coded chunks of a voice frame (BAAA-B §7.5, BABA §7.4).
fn code_chunks(chunks: &[u32; 8]) -> [u32; 8] {
    let seed = chunks[0] as u16;
    let mut pn = PseudoRandom::new(seed);
    let mut coded = [0u32; 8];
    coded[0] = golay::standard::encode(seed);
    for i in 1..=3 {
        coded[i] = golay::standard::encode(chunks[i] as u16) ^ pn.next_23();
    }
    for i in 4..=6 {
        coded[i] = u32::from(hamming::standard::encode(chunks[i] as u16)) ^ pn.next_15();
    }
    coded[7] = chunks[7];
    coded
}

// ---------------------------------------------------------------------------
// The channel
// ---------------------------------------------------------------------------

/// The propagation before the white noise.
#[derive(Debug, Clone, Copy)]
enum Fading {
    /// None: white noise only.
    None,
    /// A second, undelayed ray of relative amplitude `ratio`, `hz` off
    /// the first: a flat fade beating at `hz` (#151 measured about 10 Hz
    /// on SRRCS).
    Beat { ratio: f32, hz: f64 },
}

/// `signal` faded, plus white noise at `esn0_db` (energy per dibit
/// symbol over N0, of the faded signal's mean power).
fn channel(signal: &[Complex<f32>], fading: Fading, esn0_db: f64, seed: u64) -> Vec<Complex<f32>> {
    let faded: Vec<Complex<f32>> = match fading {
        Fading::None => signal.to_vec(),
        Fading::Beat { ratio, hz } => signal
            .iter()
            .enumerate()
            .map(|(n, &x)| {
                let phase = std::f64::consts::TAU * hz * n as f64 / f64::from(IF_RATE);
                x * (Complex::new(1.0, 0.0) + Complex::from_polar(ratio, phase as f32))
            })
            .collect(),
    };
    let power = faded.iter().map(|x| f64::from(x.norm_sqr())).sum::<f64>() / faded.len() as f64;
    let variance = power * SAMPLES_PER_SYMBOL as f64 / 10f64.powf(esn0_db / 10.0);
    let normal = Normal::new(0.0, (variance / 2.0).sqrt() as f32).expect("finite deviation");
    let mut rng = SmallRng::seed_from_u64(seed);
    faded
        .into_iter()
        .map(|x| x + Complex::new(normal.sample(&mut rng), normal.sample(&mut rng)))
        .collect()
}

// ---------------------------------------------------------------------------
// The receiver
// ---------------------------------------------------------------------------

/// Records every symbol decision with the IF sample it was made at, and
/// the symbol's amplitude weight: the geometric mean of the IF power
/// (before the AGC) over its span and the previous symbol's, the scale of
/// a differential product |z_k|·|z_k−1|.
#[derive(Default)]
struct SymbolLog {
    now: u64,
    symbols: Vec<(u64, SoftDibit)>,
    weights: Vec<f32>,
    span_power: f32,
    span_samples: u32,
    previous_power: f32,
}

impl Probe for SymbolLog {
    fn if_sample(&mut self, sample: Complex<f32>) {
        self.span_power += sample.norm_sqr();
        self.span_samples += 1;
    }

    fn slicer(&mut self, level: f32, dibit: Dibit) {
        self.symbols.push((self.now, SoftDibit::new(dibit, level)));
        let power = self.span_power / self.span_samples.max(1) as f32;
        self.weights.push((power * self.previous_power).sqrt());
        self.previous_power = power;
        self.span_power = 0.0;
        self.span_samples = 0;
    }
}

/// What the receiver made of a stream.
struct Reception {
    symbols: Vec<(u64, SoftDibit)>,
    weights: Vec<f32>,
    frames: Vec<VoiceFrame>,
    tsbks: usize,
}

/// A voice-channel pipeline as the bench builds one, decoding voice
/// frames soft or hard.
fn pipeline(soft: bool) -> ChannelPipeline {
    let mut params = ReceiverParams::production();
    params.voice.soft_decision = soft;
    let config = PipelineConfig {
        sample_rate: IF_RATE,
        modulation: Modulation::Cqpsk,
        nid_integrity: NidIntegrityPolicy::Strict,
        sync_timeout_samples: Some(params.framing.voice_sync_timeout_samples),
    };
    ChannelPipeline::with_params_at_if(config, &params).expect("the IF rate")
}

fn receive(samples: &[Complex<f32>], soft: bool) -> Reception {
    let mut pipeline = pipeline(soft);
    let mut log = SymbolLog::default();
    let mut frames = Vec::new();
    let mut tsbks = 0;
    for (n, &sample) in samples.iter().enumerate() {
        log.now = n as u64;
        match pipeline.process_sample_probed(sample, &mut log) {
            Some(ReceiverEvent::VoiceFrame(frame)) => frames.push(frame),
            Some(ReceiverEvent::Tsbk(_)) => tsbks += 1,
            _ => {}
        }
    }
    Reception {
        symbols: log.symbols,
        weights: log.weights,
        frames,
        tsbks,
    }
}

/// The stream index a symbol decided at IF sample `sample` belongs to,
/// for a receiver `delay` samples behind the modulator.
fn stream_index(sample: u64, delay: i64) -> i64 {
    ((sample as i64 - delay) as f64 / SAMPLES_PER_SYMBOL as f64).round() as i64
}

/// The receiver's delay in IF samples: the one that maps the most
/// symbols of a noiseless reception onto the dibits sent.
fn calibrate(stream: &Stream, reception: &Reception) -> i64 {
    let matches = |delay: i64| {
        reception
            .symbols
            .iter()
            .filter(|(sample, symbol)| {
                let index = stream_index(*sample, delay);
                usize::try_from(index)
                    .ok()
                    .and_then(|i| stream.dibits.get(i))
                    .is_some_and(|&sent| sent == symbol.dibit())
            })
            .count()
    };
    (0..400).max_by_key(|&delay| matches(delay)).unwrap_or(0)
}

/// The received symbol at each stream index, `None` where the receiver
/// made no decision (a timing slip).
fn align(stream: &Stream, reception: &Reception, delay: i64) -> Vec<Option<SoftDibit>> {
    let mut aligned = vec![None; stream.dibits.len()];
    for &(sample, symbol) in &reception.symbols {
        if let Ok(index) = usize::try_from(stream_index(sample, delay))
            && index < aligned.len()
        {
            aligned[index] = Some(symbol);
        }
    }
    aligned
}

/// The amplitude weight of the symbol at each stream index (1 where the
/// receiver made no decision).
fn align_weights(stream: &Stream, reception: &Reception, delay: i64) -> Vec<f32> {
    let mut aligned = vec![1.0; stream.dibits.len()];
    for (&(sample, _), &weight) in reception.symbols.iter().zip(&reception.weights) {
        if let Ok(index) = usize::try_from(stream_index(sample, delay))
            && index < aligned.len()
        {
            aligned[index] = weight;
        }
    }
    aligned
}

/// A voice frame decoded as [`VoiceDecoding::Soft`] does, but with each
/// bit's reliability scaled by its symbol's amplitude weight: an
/// experiment (#167 follow-up), not what the decoder does.
fn decode_weighted(
    symbols: &[SoftDibit; VOICE_FRAME_DIBITS],
    weights: &[f32; VOICE_FRAME_DIBITS],
    map: &InterleaveMap,
) -> VoiceFrame {
    let dibits = symbols.map(SoftDibit::dibit);
    let weigh = |chunk: usize, reliabilities: &mut [f32]| {
        for (bit, reliability) in reliabilities.iter_mut().enumerate() {
            *reliability *= weights[map.0[chunk][bit].0];
        }
    };
    let golay = |chunk: usize, mask: u32| {
        let mut reliabilities = reliabilities::<23>(symbols, chunk);
        weigh(chunk, &mut reliabilities);
        golay::standard::decode_soft(descramble(&dibits, chunk) ^ mask, &reliabilities)
    };
    let hamming = |chunk: usize, mask: u32| {
        let mut reliabilities = reliabilities::<15>(symbols, chunk);
        weigh(chunk, &mut reliabilities);
        let word = (descramble(&dibits, chunk) ^ mask) as u16;
        hamming::standard::decode_soft(word, &reliabilities)
    };
    let mut chunks = [0u32; 8];
    let mut errors = [0usize; 7];
    let (seed, error) = golay(0, 0);
    (chunks[0], errors[0]) = (u32::from(seed), error);
    let mut pn = PseudoRandom::new(seed);
    for chunk in 1..=3 {
        let (data, error) = golay(chunk, pn.next_23());
        (chunks[chunk], errors[chunk]) = (u32::from(data), error);
    }
    for chunk in 4..=6 {
        let (data, error) = hamming(chunk, pn.next_15());
        (chunks[chunk], errors[chunk]) = (u32::from(data), error);
    }
    chunks[7] = descramble(&dibits, 7);
    VoiceFrame { chunks, errors }
}

// ---------------------------------------------------------------------------
// Scoring
// ---------------------------------------------------------------------------

/// Voice frame counts for one decoding.
#[derive(Debug, Default, Clone, Copy)]
struct VoiceTally {
    /// Frames sent.
    sent: u64,
    /// Frames the decoder produced.
    decoded: u64,
    /// Frames produced with every protected chunk right.
    right: u64,
    /// Frames the vocoder repeats or mutes.
    repeated: u64,
    muted: u64,
    /// Wrong frames the vocoder plays as voice: clean or corrected.
    garbage: u64,
    /// Wrong frames reported with no bit errors at all.
    wrong_clean: u64,
    /// Frames with each protected chunk wrong.
    chunk_wrong: [u64; PROTECTED_CHUNKS],
    /// Frames with a Golay chunk (u_0..u_3: the pitch, the PN seed and
    /// the most significant spectral bits) wrong.
    golay_wrong: u64,
    /// Of those, the frames the vocoder plays as voice.
    golay_garbage: u64,
    /// Coded bits of the frames' protected chunks, and those received wrong.
    bits: u64,
    bit_errors: u64,
}

impl VoiceTally {
    fn add(&mut self, right: bool, class: FrameClass) {
        self.decoded += 1;
        self.right += u64::from(right);
        match class {
            FrameClass::Repeated => self.repeated += 1,
            FrameClass::Muted => self.muted += 1,
            FrameClass::Clean | FrameClass::Corrected if !right => {
                self.garbage += 1;
                self.wrong_clean += u64::from(class == FrameClass::Clean);
            }
            _ => {}
        }
    }

    /// Note which chunks of a frame decoded wrong, given its class.
    fn add_chunks(&mut self, decoded: &[u32; 8], sent: &[u32; 8], class: FrameClass) {
        let wrong: [bool; PROTECTED_CHUNKS] = std::array::from_fn(|i| decoded[i] != sent[i]);
        for (count, wrong) in self.chunk_wrong.iter_mut().zip(wrong) {
            *count += u64::from(wrong);
        }
        if wrong[..4].iter().any(|&w| w) {
            self.golay_wrong += 1;
            self.golay_garbage +=
                u64::from(matches!(class, FrameClass::Clean | FrameClass::Corrected));
        }
    }

    /// Frames with a Golay chunk wrong (framing losses not counted).
    fn golay_error_rate(&self) -> f64 {
        self.golay_wrong as f64 / self.sent as f64
    }

    fn golay_garbage_rate(&self) -> f64 {
        self.golay_garbage as f64 / self.sent as f64
    }

    fn bit_error_rate(&self) -> f64 {
        self.bit_errors as f64 / self.bits.max(1) as f64
    }

    /// Frames not heard right: lost, or wrong in any protected chunk.
    fn frame_error_rate(&self) -> f64 {
        1.0 - self.right as f64 / self.sent as f64
    }

    /// Frames the listener loses: lost, repeated or muted (`impaired_pct`).
    fn impaired_rate(&self) -> f64 {
        (self.sent - self.decoded + self.repeated + self.muted) as f64 / self.sent as f64
    }

    fn garbage_rate(&self) -> f64 {
        self.garbage as f64 / self.sent as f64
    }
}

/// Whether the protected chunks u_0..u_6 of `frame` match `sent`.
fn protected_right(decoded: &[u32; 8], sent: &[u32; 8]) -> bool {
    decoded[..PROTECTED_CHUNKS] == sent[..PROTECTED_CHUNKS]
}

/// The vocoder's class of `frame`, from `classifier`.
fn classify(classifier: &mut FrameClassifier, frame: &VoiceFrame) -> FrameClass {
    classifier.classify(&ReceivedFrame::new(frame.chunks, frame.errors), false)
}

/// Every sent frame decoded `decoding` from the aligned symbols: the FEC
/// alone, with no frame lost to framing. Frames with a timing slip in
/// them are skipped (counted in the returned total of skips).
fn score_fec(
    stream: &Stream,
    aligned: &[Option<SoftDibit>],
    decoding: VoiceDecoding,
) -> (VoiceTally, u64) {
    let mut tally = VoiceTally::default();
    let mut classifier = FrameClassifier::new();
    let mut skipped = 0;
    for sent in &stream.frames {
        let symbols: Option<Vec<SoftDibit>> = sent.symbols.iter().map(|&i| aligned[i]).collect();
        let Some(symbols) = symbols else {
            skipped += 1;
            continue;
        };
        let frame = VoiceFrame::decode(&std::array::from_fn(|i| symbols[i]), decoding);
        tally.sent += 1;
        let class = classify(&mut classifier, &frame);
        tally.add(protected_right(&frame.chunks, &sent.chunks), class);
        tally.add_chunks(&frame.chunks, &sent.chunks, class);
        tally.bits += 2 * VOICE_FRAME_DIBITS as u64;
        tally.bit_errors += sent
            .symbols
            .iter()
            .zip(&symbols)
            .map(|(&i, s)| u64::from((stream.dibits[i].bits() ^ s.dibit().bits()).count_ones()))
            .sum::<u64>();
    }
    (tally, skipped)
}

/// Frames the two decodings of the same symbols disagree on.
#[derive(Debug, Default, Clone, Copy)]
struct Disagreements {
    /// Hard right, soft wrong: soft decoding's own mistakes.
    soft_broke: u64,
    /// Of those, the ones the vocoder plays as voice when decoded soft.
    soft_broke_played: u64,
    /// Hard wrong, soft right.
    soft_fixed: u64,
    /// Both wrong, differently.
    both_wrong: u64,
}

impl std::ops::AddAssign for Disagreements {
    fn add_assign(&mut self, other: Self) {
        self.soft_broke += other.soft_broke;
        self.soft_broke_played += other.soft_broke_played;
        self.soft_fixed += other.soft_fixed;
        self.both_wrong += other.both_wrong;
    }
}

/// Every sent frame decoded hard and soft from the same symbols.
fn score_disagreements(stream: &Stream, aligned: &[Option<SoftDibit>]) -> Disagreements {
    let mut tally = Disagreements::default();
    let mut classifier = FrameClassifier::new();
    for sent in &stream.frames {
        let symbols: Option<Vec<SoftDibit>> = sent.symbols.iter().map(|&i| aligned[i]).collect();
        let Some(symbols) = symbols else {
            continue;
        };
        let symbols: [SoftDibit; VOICE_FRAME_DIBITS] = std::array::from_fn(|i| symbols[i]);
        let hard = VoiceFrame::decode(&symbols, VoiceDecoding::Hard);
        let soft = VoiceFrame::decode(&symbols, VoiceDecoding::Soft);
        let class = classify(&mut classifier, &soft);
        let hard_right = protected_right(&hard.chunks, &sent.chunks);
        let soft_right = protected_right(&soft.chunks, &sent.chunks);
        match (hard_right, soft_right) {
            (true, false) => {
                tally.soft_broke += 1;
                tally.soft_broke_played +=
                    u64::from(matches!(class, FrameClass::Clean | FrameClass::Corrected));
            }
            (false, true) => tally.soft_fixed += 1,
            (false, false)
                if hard.chunks[..PROTECTED_CHUNKS] != soft.chunks[..PROTECTED_CHUNKS] =>
            {
                tally.both_wrong += 1;
            }
            _ => {}
        }
    }
    tally
}

/// [`score_fec`] with [`decode_weighted`].
fn score_weighted(
    stream: &Stream,
    aligned: &[Option<SoftDibit>],
    weights: &[f32],
    map: &InterleaveMap,
) -> VoiceTally {
    let mut tally = VoiceTally::default();
    let mut classifier = FrameClassifier::new();
    for sent in &stream.frames {
        let symbols: Option<Vec<SoftDibit>> = sent.symbols.iter().map(|&i| aligned[i]).collect();
        let Some(symbols) = symbols else {
            continue;
        };
        let frame = decode_weighted(
            &std::array::from_fn(|i| symbols[i]),
            &std::array::from_fn(|i| weights[sent.symbols[i]]),
            map,
        );
        tally.sent += 1;
        let class = classify(&mut classifier, &frame);
        tally.add(protected_right(&frame.chunks, &sent.chunks), class);
        tally.add_chunks(&frame.chunks, &sent.chunks, class);
    }
    tally
}

/// The receiver's own voice frames, matched to the sent ones by content
/// (88 random bits a frame, so a wrong frame never matches by chance).
fn score_receiver(stream: &Stream, frames: &[VoiceFrame]) -> VoiceTally {
    let sent: HashSet<[u32; PROTECTED_CHUNKS]> = stream
        .frames
        .iter()
        .map(|f| std::array::from_fn(|i| f.chunks[i]))
        .collect();
    let mut tally = VoiceTally {
        sent: stream.frames.len() as u64,
        ..VoiceTally::default()
    };
    let mut classifier = FrameClassifier::new();
    let mut seen = HashSet::new();
    for frame in frames {
        let protected: [u32; PROTECTED_CHUNKS] = std::array::from_fn(|i| frame.chunks[i]);
        let right = sent.contains(&protected) && seen.insert(protected);
        let class = classify(&mut classifier, frame);
        tally.add(right, class);
    }
    tally
}

/// TSBKs right out of the hard and the soft Viterbi, from the same
/// aligned symbols; and TSBKs with a timing slip in them.
fn score_tsbks(stream: &Stream, aligned: &[Option<SoftDibit>]) -> (u64, u64, u64) {
    let (mut hard, mut soft, mut skipped) = (0, 0, 0);
    for sent in &stream.tsbks {
        let symbols: Option<Vec<SoftDibit>> = sent.symbols.iter().map(|&i| aligned[i]).collect();
        let Some(symbols) = symbols else {
            skipped += 1;
            continue;
        };
        let coded: [SoftDibit; TSBK_CODED_DIBITS] = std::array::from_fn(|i| symbols[i]);
        let coded = deinterleave(&coded);
        hard += u64::from(trellis::decode(&coded.map(SoftDibit::dibit)) == sent.data);
        soft += u64::from(trellis::decode_soft(&coded) == sent.data);
    }
    (hard, soft, skipped)
}

// ---------------------------------------------------------------------------
// The sweep
// ---------------------------------------------------------------------------

/// One sweep point's results.
#[derive(Debug, Default, Clone, Copy)]
struct Point {
    esn0_db: f64,
    fec_hard: VoiceTally,
    fec_soft: VoiceTally,
    fec_weighted: VoiceTally,
    receiver_hard: VoiceTally,
    receiver_soft: VoiceTally,
    tsbks_sent: u64,
    tsbks_hard: u64,
    tsbks_soft: u64,
    tsbks_receiver: u64,
    skipped: u64,
    disagreements: Disagreements,
}

/// A transmit pulse and a channel: one curve family.
struct Case {
    name: &'static str,
    pulse: TransmitPulse,
    fading: Fading,
    esn0_db: Vec<f64>,
}

fn voice_stream(seed: u64, map: &InterleaveMap) -> Stream {
    let mut rng = SmallRng::seed_from_u64(seed);
    let mut stream = Stream::new();
    for index in 0..LDUS_PER_POINT {
        stream.push_ldu(index, map, &mut rng);
    }
    stream
}

fn tsbk_stream(seed: u64) -> Stream {
    let mut rng = SmallRng::seed_from_u64(seed);
    let mut stream = Stream::new();
    for _ in 0..TSDUS_PER_POINT {
        stream.push_tsdu(&mut rng);
    }
    stream
}

/// Modulate `stream` and find the receiver's delay on it, noiseless.
fn modulate(stream: &Stream, pulse: TransmitPulse) -> (Vec<Complex<f32>>, i64) {
    let signal = cqpsk_modulate_with(&stream.dibits, SAMPLES_PER_SYMBOL, pulse);
    let delay = calibrate(stream, &receive(&signal, true));
    (signal, delay)
}

fn sweep_point(
    case: &Case,
    map: &InterleaveMap,
    esn0_db: f64,
    voice: &(Stream, Vec<Complex<f32>>, i64),
    tsbk: &(Stream, Vec<Complex<f32>>, i64),
) -> Point {
    let seed = (esn0_db * 1000.0) as u64;
    let mut point = Point {
        esn0_db,
        ..Point::default()
    };
    let (stream, signal, delay) = voice;
    let received = channel(signal, case.fading, esn0_db, seed);
    let soft = receive(&received, true);
    let hard = receive(&received, false);
    let aligned = align(stream, &soft, *delay);
    let (fec_hard, skipped) = score_fec(stream, &aligned, VoiceDecoding::Hard);
    let (fec_soft, _) = score_fec(stream, &aligned, VoiceDecoding::Soft);
    let weights = align_weights(stream, &soft, *delay);
    point.fec_weighted = score_weighted(stream, &aligned, &weights, map);
    point.fec_hard = fec_hard;
    point.fec_soft = fec_soft;
    point.skipped = skipped;
    point.disagreements = score_disagreements(stream, &aligned);
    point.receiver_soft = score_receiver(stream, &soft.frames);
    point.receiver_hard = score_receiver(stream, &hard.frames);

    let (stream, signal, delay) = tsbk;
    let received = channel(signal, case.fading, esn0_db, seed + 1);
    let reception = receive(&received, true);
    let (tsbks_hard, tsbks_soft, skipped) = score_tsbks(stream, &align(stream, &reception, *delay));
    point.tsbks_sent = stream.tsbks.len() as u64;
    point.tsbks_hard = tsbks_hard;
    point.tsbks_soft = tsbks_soft;
    point.tsbks_receiver = reception.tsbks as u64;
    point.skipped += skipped;
    point
}

/// The Es/N0 above which `rate` stays below `target` (the last fall
/// through it: garbage rates rise before they fall), interpolating
/// log(rate) linearly between sweep points.
fn crossing(points: &[Point], rate: impl Fn(&Point) -> f64, target: f64) -> Option<f64> {
    points.windows(2).rev().find_map(|pair| {
        let (a, b) = (rate(&pair[0]), rate(&pair[1]));
        (a >= target && b < target).then(|| {
            let (la, lb, lt) = (a.log10(), b.max(1e-6).log10(), target.log10());
            pair[0].esn0_db + (pair[1].esn0_db - pair[0].esn0_db) * (la - lt) / (la - lb)
        })
    })
}

fn percent(rate: f64) -> String {
    format!("{:6.2}", 100.0 * rate)
}

fn print_point(out: &mut impl std::io::Write, p: &Point) {
    let tsbk_error = |right: u64| 1.0 - right as f64 / p.tsbks_sent as f64;
    writeln!(
        out,
        "{:5.1} | FER {} {} | imp {} {} | garb {} {} | rx FER {} {} imp {} {} garb {} {} | TSBK err {} {} rx {} | skip {}",
        p.esn0_db,
        percent(p.fec_hard.frame_error_rate()),
        percent(p.fec_soft.frame_error_rate()),
        percent(p.fec_hard.impaired_rate()),
        percent(p.fec_soft.impaired_rate()),
        percent(p.fec_hard.garbage_rate()),
        percent(p.fec_soft.garbage_rate()),
        percent(p.receiver_hard.frame_error_rate()),
        percent(p.receiver_soft.frame_error_rate()),
        percent(p.receiver_hard.impaired_rate()),
        percent(p.receiver_soft.impaired_rate()),
        percent(p.receiver_hard.garbage_rate()),
        percent(p.receiver_soft.garbage_rate()),
        percent(tsbk_error(p.tsbks_hard)),
        percent(tsbk_error(p.tsbks_soft)),
        percent(tsbk_error(p.tsbks_receiver)),
        p.skipped,
    )
    .expect("stderr");
    let chunks = |t: &VoiceTally| {
        t.chunk_wrong
            .iter()
            .map(|&n| percent(n as f64 / t.sent as f64))
            .collect::<Vec<_>>()
            .join(" ")
    };
    writeln!(
        out,
        "      | raw BER {} | chunk WER u0..u6 hard {} | soft {} | u0..u3 FER {} {} weighted {} | garb {} {}",
        percent(p.fec_hard.bit_error_rate()),
        chunks(&p.fec_hard),
        chunks(&p.fec_soft),
        percent(p.fec_hard.golay_error_rate()),
        percent(p.fec_soft.golay_error_rate()),
        percent(p.fec_weighted.golay_error_rate()),
        percent(p.fec_hard.golay_garbage_rate()),
        percent(p.fec_soft.golay_garbage_rate()),
    )
    .expect("stderr");
}

fn print_crossings(out: &mut impl std::io::Write, name: &str, points: &[Point]) {
    type Rate = fn(&Point) -> f64;
    let curves: [(&str, Rate, Rate); 10] = [
        (
            "voice FER (FEC)",
            |p| p.fec_hard.frame_error_rate(),
            |p| p.fec_soft.frame_error_rate(),
        ),
        (
            "voice u0..u3 FER (FEC)",
            |p| p.fec_hard.golay_error_rate(),
            |p| p.fec_soft.golay_error_rate(),
        ),
        (
            "u0..u3 FER, soft / weighted",
            |p| p.fec_soft.golay_error_rate(),
            |p| p.fec_weighted.golay_error_rate(),
        ),
        (
            "FER, soft / weighted",
            |p| p.fec_soft.frame_error_rate(),
            |p| p.fec_weighted.frame_error_rate(),
        ),
        (
            "voice garbage (FEC)",
            |p| p.fec_hard.garbage_rate(),
            |p| p.fec_soft.garbage_rate(),
        ),
        (
            "voice u0..u3 garbage (FEC)",
            |p| p.fec_hard.golay_garbage_rate(),
            |p| p.fec_soft.golay_garbage_rate(),
        ),
        (
            "voice impaired (FEC)",
            |p| p.fec_hard.impaired_rate(),
            |p| p.fec_soft.impaired_rate(),
        ),
        (
            "voice FER (receiver)",
            |p| p.receiver_hard.frame_error_rate(),
            |p| p.receiver_soft.frame_error_rate(),
        ),
        (
            "voice impaired (receiver)",
            |p| p.receiver_hard.impaired_rate(),
            |p| p.receiver_soft.impaired_rate(),
        ),
        (
            "TSBK error (Viterbi)",
            |p| 1.0 - p.tsbks_hard as f64 / p.tsbks_sent as f64,
            |p| 1.0 - p.tsbks_soft as f64 / p.tsbks_sent as f64,
        ),
    ];
    for (label, hard, soft) in curves {
        let show = |x: Option<f64>| x.map_or("    -".to_string(), |db| format!("{db:5.2}"));
        let (h, s) = (
            crossing(points, hard, TARGET_RATE),
            crossing(points, soft, TARGET_RATE),
        );
        let gain = h.zip(s).map(|(h, s)| h - s);
        writeln!(
            out,
            "{name}: {label:<26} at 1%: hard {} dB, soft {} dB, gain {} dB",
            show(h),
            show(s),
            show(gain)
        )
        .expect("stderr");
    }
}

#[test]
#[ignore = "measurement: prints the #167 noise sweep (about a minute in release)"]
fn synthetic_sweep() {
    let map = InterleaveMap::new();
    let awgn: Vec<f64> = (2..=16).map(f64::from).collect();
    let faded: Vec<f64> = (4..=26).step_by(2).map(f64::from).collect();
    let cases = [
        Case {
            name: "awgn rc0.2",
            pulse: TransmitPulse::RaisedCosine(0.2),
            fading: Fading::None,
            esn0_db: awgn.clone(),
        },
        Case {
            name: "awgn srrcs",
            pulse: TransmitPulse::MeasuredSrrcs,
            fading: Fading::None,
            esn0_db: awgn,
        },
        Case {
            name: "beat10 srrcs",
            pulse: TransmitPulse::MeasuredSrrcs,
            fading: Fading::Beat {
                ratio: 0.8,
                hz: 10.0,
            },
            esn0_db: faded,
        },
    ];
    let mut out = std::io::stderr();
    writeln!(out, "Es/N0 | FER hard soft | impaired hard soft | garbage hard soft | receiver FER, impaired, garbage hard soft | TSBK error hard soft receiver(soft) | slips").expect("stderr");
    for case in &cases {
        let voice_stream = voice_stream(1, &map);
        let tsbk_stream = tsbk_stream(2);
        let (signal, delay) = modulate(&voice_stream, case.pulse);
        let voice = (voice_stream, signal, delay);
        let (signal, delay) = modulate(&tsbk_stream, case.pulse);
        let tsbk = (tsbk_stream, signal, delay);
        writeln!(
            out,
            "== {} ({} frames, {} TSBKs a point; delays {} {})",
            case.name,
            voice.0.frames.len(),
            tsbk.0.tsbks.len(),
            voice.2,
            tsbk.2
        )
        .expect("stderr");
        let points: Vec<Point> = case
            .esn0_db
            .iter()
            .map(|&esn0| sweep_point(case, &map, esn0, &voice, &tsbk))
            .collect();
        for point in &points {
            print_point(&mut out, point);
        }
        print_crossings(&mut out, case.name, &points);
        let total = |f: fn(&Point) -> VoiceTally| {
            points.iter().fold((0, 0, 0), |acc, p| {
                let t = f(p);
                (acc.0 + t.garbage, acc.1 + t.wrong_clean, acc.2 + t.sent)
            })
        };
        for (label, f) in [
            (
                "FEC hard",
                (|p: &Point| p.fec_hard) as fn(&Point) -> VoiceTally,
            ),
            ("FEC soft", |p: &Point| p.fec_soft),
            ("receiver hard", |p: &Point| p.receiver_hard),
            ("receiver soft", |p: &Point| p.receiver_soft),
        ] {
            let (garbage, wrong_clean, sent) = total(f);
            writeln!(out, "{}: {label}: wrong frames played as voice {garbage} of {sent} sent, {wrong_clean} of them reported error-free", case.name).expect("stderr");
        }
        let mut disagreements = Disagreements::default();
        for point in &points {
            disagreements += point.disagreements;
        }
        writeln!(
            out,
            "{}: same symbols, hard right and soft wrong {} ({} of them played as voice), hard wrong and soft right {}, both wrong differently {}",
            case.name,
            disagreements.soft_broke,
            disagreements.soft_broke_played,
            disagreements.soft_fixed,
            disagreements.both_wrong
        )
        .expect("stderr");
    }
}

// ---------------------------------------------------------------------------
// Real signals: both decodes of every voice frame of an IF clip
// ---------------------------------------------------------------------------

/// Environment variable: comma-separated IF clips (`.cf32` beside their
/// `.json` sidecars) for [`clip_frame_pairs`].
const CLIPS_VARIABLE: &str = "TRUNKER_SOFT_AB_CLIPS";
/// Environment variable: where [`clip_frame_pairs`] writes its JSON lines.
const OUTPUT_VARIABLE: &str = "TRUNKER_SOFT_AB_OUT";

/// A voice frame the bench pipeline decoded, with its vocoder class.
struct DecodedFrame {
    sample: u64,
    frame: VoiceFrame,
    class: Option<FrameClass>,
}

fn read_clip(path: &Path) -> (Vec<Complex<f32>>, u64) {
    let sidecar: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path.with_extension("json")).expect("clip sidecar"))
            .expect("sidecar JSON");
    assert_eq!(sidecar["sample_rate_hz"], IF_RATE, "a 24 kHz IF clip");
    let frequency = sidecar["frequency_hz"].as_u64().expect("frequency_hz");
    let bytes = std::fs::read(path).expect("clip data");
    let samples = bytes
        .chunks_exact(8)
        .map(|c| {
            let re = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            let im = f32::from_le_bytes([c[4], c[5], c[6], c[7]]);
            Complex::new(re, im)
        })
        .collect();
    (samples, frequency)
}

/// Decode a voice clip as the bench does, voice frames soft or hard.
fn decode_clip(samples: &[Complex<f32>], frequency: u64, soft: bool) -> Vec<DecodedFrame> {
    let mut pipeline = pipeline(soft);
    pipeline.set_voice_frequency(Frequency::from_hz(frequency));
    let mut tap = VoiceQualityTap::new(IF_RATE);
    let mut frames = Vec::new();
    for (n, &sample) in samples.iter().enumerate() {
        let Some(event) = pipeline.process_sample(sample) else {
            continue;
        };
        let quality = tap.observe(&event, n as u64);
        if let ReceiverEvent::VoiceFrame(frame) = event {
            frames.push(DecodedFrame {
                sample: n as u64,
                frame,
                class: quality.and_then(|q| q.frame).map(|f| f.class),
            });
        }
    }
    frames
}

fn frame_json(decoded: &DecodedFrame) -> serde_json::Value {
    serde_json::json!({
        "chunks": decoded.frame.chunks,
        "errors": decoded.frame.errors,
        "class": decoded.class.map(|c| format!("{c:?}")),
    })
}

#[test]
#[ignore = "measurement: needs TRUNKER_SOFT_AB_CLIPS and TRUNKER_SOFT_AB_OUT"]
fn clip_frame_pairs() {
    let clips = std::env::var(CLIPS_VARIABLE).expect("TRUNKER_SOFT_AB_CLIPS");
    let output = std::env::var(OUTPUT_VARIABLE).expect("TRUNKER_SOFT_AB_OUT");
    let mut out = std::io::BufWriter::new(std::fs::File::create(output).expect("output file"));
    for clip in clips.split(',') {
        let (samples, frequency) = read_clip(Path::new(clip));
        let soft = decode_clip(&samples, frequency, true);
        let hard = decode_clip(&samples, frequency, false);
        assert_eq!(
            soft.len(),
            hard.len(),
            "{clip}: soft and hard frame the same"
        );
        for (index, (s, h)) in soft.iter().zip(&hard).enumerate() {
            assert_eq!(
                s.sample, h.sample,
                "{clip}: frame {index} at the same sample"
            );
            let line = serde_json::json!({
                "clip": clip,
                "frequency_hz": frequency,
                "index": index,
                "sample": s.sample,
                "soft": frame_json(s),
                "hard": frame_json(h),
            });
            writeln!(out, "{line}").expect("write");
        }
        eprintln!("{clip}: {} frames", soft.len());
    }
}
