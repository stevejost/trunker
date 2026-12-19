//! Voice decoding of a file is deterministic (#102).
//!
//! Two runs over the same IQ must produce the same voice events in the
//! same order. Before #102 voice threads discarded a scheduling-dependent
//! number of IQ batches at startup, so frame counts varied by ~4% between
//! identical runs.
//!
//! - `synthetic_two_channel_run_is_deterministic` drives the
//!   [`ChannelManager`] with a synthesized two-channel CQPSK signal.
//! - `wideband_first_minute_is_deterministic` decodes the first 60 s of
//!   the SRRCS wideband capture twice. The capture is git-ignored, so the
//!   test is `#[ignore]`; a missing capture fails it unless
//!   `TRUNKER_ALLOW_MISSING_SAMPLES=1` is set:
//!
//! ```text
//! cargo test --release -p trunker --test voice_determinism -- --ignored
//! ```
//!
//! Set `TRUNKER_WIDEBAND_IQ` to read the capture from another path.

mod common;

use std::collections::BTreeMap;
use std::f64::consts::TAU;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use num_complex::Complex;

use trunker::call_stream::{CallEvent, CallInput, voice_grants};
use trunker::channel_manager::{ChannelManager, ChannelManagerConfig, IqDelivery};
use trunker::decode::trunked::{self, TrunkedDecoderConfig};
use trunker::decode::{DecoderEvent, EventSink};
use trunker::dsp::channelizer::FrontEnd;
use trunker::dsp::cqpsk_mod::cqpsk_modulate;
use trunker::output::call_writer::AudioFormat;
use trunker::p25::ident::IdentTable;
use trunker::p25::nid::{DataUnit, NidIntegrityPolicy, NidWord};
use trunker::p25::service_options::ServiceOptions;
use trunker::p25::tsbk::{Tsbk, TsbkHeader, TsbkOpcode, TsbkPayload};
use trunker::p25::types::{ChannelNumber, Dibit, Frequency, Nac, SourceId, TalkgroupId};
use trunker::pipeline::Modulation;
use trunker::sdr::cf32_reader::Cf32Reader;
use trunker::sdr::passband::Passband;
use trunker::sdr::sample_source::SampleSource;

use common::{Sample, require_sample};

// ---------------------------------------------------------------------------
// Synthetic two-channel signal
// ---------------------------------------------------------------------------

/// Wideband sample rate of the synthetic signal: wide enough that both
/// channels, 12.5 kHz either side of the centre, lie inside the usable
/// band, 10 kHz inside Nyquist at this rate (see `trunker::sdr::passband`).
const SYNTHETIC_RATE: u32 = 96_000;

/// Samples per symbol at the synthetic rate (4800 baud).
const SAMPLES_PER_SYMBOL: usize = 20;

/// Raised cosine roll-off of the CQPSK transmit filter (TIA-102.BAAA-B §8.3).
const EXCESS_BANDWIDTH: f32 = 0.2;

/// Base frequency of the test channel identifier (hertz).
const BASE_FREQUENCY_HZ: u64 = 851_000_000;

/// Capture center: halfway between the two test channels (hertz).
const CENTER_HZ: u64 = BASE_FREQUENCY_HZ + 12_500;

/// Channel numbers of the two voice channels (identifier 6): 851.000
/// and 851.025 MHz, 12.5 kHz either side of the center.
const CHANNELS: [u16; 2] = [0x6000, 0x6004];

/// Idle symbols before the first frame, for demodulator lock.
const WARMUP_SYMBOLS: usize = 2000;

/// Extra idle symbols before the second channel's frames, so the two
/// channels' events interleave rather than coincide.
const SECOND_CHANNEL_DELAY_SYMBOLS: usize = 77;

/// Synthetic frames per channel.
const FRAMES: usize = 30;

/// Symbols per frame: sync, NID, idle padding.
const FRAME_SYMBOLS: usize = 180;

/// Every 36th symbol from the start of frame sync is a status symbol.
const STATUS_PERIOD: usize = 36;

/// Network access code of the synthetic channels.
const TEST_NAC: u16 = 0x293;

/// DUID of a voice simple terminator (TDU): a NID with no payload.
const TDU_DUID: u8 = 0x3;

/// Frame sync pattern (48 bits).
const FRAME_SYNC: u64 = 0x5575_F5FF_77FF;

/// Alternating outer constellation points used for idle symbols.
fn idle(index: usize) -> Dibit {
    Dibit::new(if index.is_multiple_of(2) { 0b01 } else { 0b11 })
}

/// NID word as transmitted: BCH codeword and TIA-102.BAAA-B Table 18 P
/// bit.
fn nid_word(nac: u16, duid: u8) -> u64 {
    NidWord::encode(Nac::new(nac), DataUnit::from_bits(duid)).value()
}

/// The low `count` dibits of `word`, most significant first.
fn word_dibits(word: u64, count: usize) -> impl Iterator<Item = Dibit> {
    (0..count)
        .rev()
        .map(move |i| Dibit::new(((word >> (2 * i)) & 0x03) as u8))
}

/// One frame: sync and a TDU NID with status symbols inserted, then idle.
fn frame_dibits() -> Vec<Dibit> {
    let mut data = word_dibits(FRAME_SYNC, 24).chain(word_dibits(nid_word(TEST_NAC, TDU_DUID), 32));
    (0..FRAME_SYMBOLS)
        .map(|position| {
            if (position + 1).is_multiple_of(STATUS_PERIOD) {
                Dibit::new(0b11)
            } else {
                data.next().unwrap_or_else(|| idle(position))
            }
        })
        .collect()
}

/// CQPSK baseband for one channel, `delay_symbols` of extra idle first.
fn channel_baseband(delay_symbols: usize) -> Vec<Complex<f32>> {
    let mut dibits: Vec<Dibit> = (0..WARMUP_SYMBOLS + delay_symbols).map(idle).collect();
    for _ in 0..FRAMES {
        dibits.extend(frame_dibits());
    }
    dibits.extend((0..WARMUP_SYMBOLS).map(idle));
    cqpsk_modulate(&dibits, SAMPLES_PER_SYMBOL, EXCESS_BANDWIDTH)
}

/// Sum of the two channels, each shifted to its offset from the center.
fn two_channel_signal() -> Vec<Complex<f32>> {
    let offsets = [-12_500.0, 12_500.0];
    let channels = [
        channel_baseband(0),
        channel_baseband(SECOND_CHANNEL_DELAY_SYMBOLS),
    ];
    let length = channels.iter().map(Vec::len).max().unwrap_or(0);
    (0..length)
        .map(|n| {
            let mut sum = Complex::new(0.0, 0.0);
            for (channel, offset) in channels.iter().zip(offsets) {
                let phase = TAU * offset * n as f64 / f64::from(SYNTHETIC_RATE);
                let tone = Complex::new(phase.cos() as f32, phase.sin() as f32);
                sum += channel.get(n).copied().unwrap_or_default() * tone;
            }
            sum * 0.5
        })
        .collect()
}

fn tsbk(opcode: TsbkOpcode, payload: TsbkPayload) -> Tsbk {
    Tsbk {
        header: TsbkHeader {
            last_block: true,
            protected: false,
            opcode,
            manufacturer_id: 0,
        },
        payload,
    }
}

fn ident_table() -> IdentTable {
    let mut table = IdentTable::new();
    table.update(&tsbk(
        TsbkOpcode::IdentifierUpdate,
        TsbkPayload::IdentifierUpdate {
            identifier: 6,
            bandwidth: Some(12_500),
            transmit_offset: Some(-45_000_000),
            channel_spacing: 6_250,
            base_frequency: BASE_FREQUENCY_HZ,
            channel_type: None,
        },
    ));
    table
}

fn grant(channel: u16, talkgroup: u16) -> Tsbk {
    tsbk(
        TsbkOpcode::GroupVoiceChannelGrant,
        TsbkPayload::GroupVoiceChannelGrant {
            service_options: ServiceOptions::new(0x04),
            channel: ChannelNumber::new(channel),
            talkgroup: TalkgroupId::new(talkgroup),
            source: SourceId::new(1),
        },
    )
}

/// Decode the signal through a fresh manager with `front_end`; describe
/// each event.
fn decode_synthetic(signal: &[Complex<f32>], front_end: FrontEnd) -> Vec<String> {
    let config = ChannelManagerConfig {
        center_frequency: Frequency::from_hz(CENTER_HZ),
        sample_rate: SYNTHETIC_RATE,
        call_timeout_seconds: 3.0,
        modulation: Modulation::Cqpsk,
        nid_integrity: NidIntegrityPolicy::Strict,
        decode_audio: false,
        max_channels: None,
        iq_delivery: IqDelivery::Lossless,
        passband: Passband::Flat,
    };
    let mut manager = ChannelManager::with_front_end(config, front_end).unwrap();
    let table = ident_table();
    for (talkgroup, channel) in (100..).zip(CHANNELS) {
        manager.handle_grants(&voice_grants(&grant(channel, talkgroup), &table));
    }
    assert_eq!(manager.active_channel_count(), 2);

    let mut inputs: Vec<CallInput> = Vec::new();
    for &sample in signal {
        manager.process_sample(sample, &mut inputs);
    }
    manager.finish(&mut inputs);
    inputs
        .iter()
        .filter_map(CallInput::voice_event)
        .map(|event| format!("{} {:?}", event.frequency, event.event))
        .collect()
}

#[test]
fn synthetic_two_channel_run_is_deterministic() {
    let signal = two_channel_signal();

    let first = decode_synthetic(&signal, FrontEnd::Channelizer);
    let second = decode_synthetic(&signal, FrontEnd::Channelizer);

    for frequency_hz in [BASE_FREQUENCY_HZ, BASE_FREQUENCY_HZ + 25_000] {
        let prefix = format!("{} Nid", Frequency::from_hz(frequency_hz));
        let nids = first
            .iter()
            .filter(|line| line.starts_with(&prefix))
            .count();
        assert!(
            nids >= FRAMES / 2,
            "{prefix}: only {nids} of {FRAMES} NIDs decoded"
        );
    }
    assert_eq!(first, second, "two runs over the same IQ must match");
}

#[test]
fn the_channelizer_decodes_the_synthetic_run_as_the_ddc_does() {
    // #145: the channelizer is the decimation cascade computed by FFT, so
    // a clean signal decodes to the same events, in the same order.
    let signal = two_channel_signal();

    let channelizer = decode_synthetic(&signal, FrontEnd::Channelizer);
    let ddc = decode_synthetic(&signal, FrontEnd::Ddc);

    assert_eq!(channelizer, ddc);
    assert_eq!(
        ddc,
        decode_synthetic(&signal, FrontEnd::Ddc),
        "the DDC too is deterministic"
    );
}

// ---------------------------------------------------------------------------
// Wideband capture
// ---------------------------------------------------------------------------

/// Wideband capture. `TRUNKER_WIDEBAND_IQ` overrides the path (for example
/// from a worktree without `samples/`).
const WIDEBAND: Sample = Sample {
    path: "samples/iq/srrcs_wideband_852350000_2400k_cf32.iq",
    variable: "TRUNKER_WIDEBAND_IQ",
};

/// Capture sample rate in samples per second.
const WIDEBAND_RATE: u32 = 2_400_000;

/// Capture center frequency (also the control channel) in hertz.
const WIDEBAND_CENTER_HZ: u64 = 852_350_000;

/// Seconds between heartbeats; heartbeats are counted in samples, so they
/// are a deterministic clock for bounding the run.
const HEARTBEAT_SECONDS: u64 = 10;

/// Heartbeats before the sink stops the decoder (6 x 10 s = 60 s).
const HEARTBEATS_TO_RUN: u32 = 6;

/// Fewest decoded voice frames expected in the first 60 s.
const MIN_VOICE_FRAMES: usize = 1000;

/// Records the voice frame stream of a run.
///
/// The decoder forwards each voice frame's IMBE codewords, then its
/// decoded audio, which names the frequency. The vocoder's noise comes
/// from a seeded generator, so the PCM must match bit for bit too.
#[derive(Default)]
struct VoiceFrameSink {
    /// (frequency in hertz, IMBE codewords) per decoded voice frame.
    frames: Vec<(u64, [u32; 8])>,
    /// Bit patterns of every decoded PCM sample, in arrival order.
    pcm_bits: Vec<u32>,
    /// Codewords of the voice frame whose audio comes next.
    last_codewords: Option<[u32; 8]>,
    /// One timestamp-free line per call event (see [`describe_call`]).
    calls: Vec<String>,
    heartbeats: u32,
}

/// A call event without its wall-clock timestamp or PCM, for comparing
/// the call stream of two runs.
fn describe_call(event: &CallEvent) -> String {
    match event {
        CallEvent::Started(start) => format!(
            "start {} tg{} src{:?} {}",
            start.id.value(),
            start.talkgroup.value(),
            start.source.map(|source| source.value()),
            start.frequency.hz()
        ),
        CallEvent::Audio(audio) => format!("audio {} #{}", audio.id.value(), audio.sequence),
        CallEvent::Updated(update) => format!(
            "update {} src{:?} emergency{:?} encrypted{:?}",
            update.id.value(),
            update.source.map(|source| source.value()),
            update.emergency,
            update.encrypted
        ),
        CallEvent::Ended(end) => format!(
            "end {} {:?} frames{}",
            end.id.value(),
            end.reason,
            end.frame_count
        ),
    }
}

impl EventSink for VoiceFrameSink {
    fn handle(&mut self, event: DecoderEvent) -> bool {
        match event {
            DecoderEvent::VoiceFrame(frame) => self.last_codewords = Some(frame.chunks),
            DecoderEvent::AudioFrame {
                frequency, samples, ..
            } => {
                if let Some(codewords) = self.last_codewords.take() {
                    self.frames.push((frequency, codewords));
                }
                self.pcm_bits
                    .extend(samples.iter().map(|sample| sample.to_bits()));
            }
            DecoderEvent::Call(call) => self.calls.push(describe_call(&call)),
            DecoderEvent::Heartbeat { .. } => self.heartbeats += 1,
            _ => {}
        }
        self.heartbeats < HEARTBEATS_TO_RUN
    }
}

impl VoiceFrameSink {
    fn frames_per_frequency(&self) -> BTreeMap<u64, usize> {
        let mut counts = BTreeMap::new();
        for (frequency, _) in &self.frames {
            *counts.entry(*frequency).or_default() += 1;
        }
        counts
    }
}

fn decode_first_minute(path: &Path) -> VoiceFrameSink {
    let config = TrunkedDecoderConfig {
        sample_rate: WIDEBAND_RATE,
        center_frequency: WIDEBAND_CENTER_HZ,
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
        control_channels: Vec::new(),
        realtime: false,
        front_end: FrontEnd::default(),
    };
    let reader = Cf32Reader::open(path, WIDEBAND_RATE).expect("open wideband capture");
    let mut source = SampleSource::Cf32(reader);
    let running = Arc::new(AtomicBool::new(true));
    let mut sink = VoiceFrameSink::default();
    trunked::decode_trunked(&mut source, &config, &running, Some(&mut sink))
        .expect("decode_trunked should finish cleanly");
    assert_eq!(sink.heartbeats, HEARTBEATS_TO_RUN, "run not bounded");
    sink
}

#[test]
#[ignore = "needs the 4.5 GB wideband capture in samples/iq/"]
fn wideband_first_minute_is_deterministic() {
    let Some(path) = require_sample(&WIDEBAND) else {
        return;
    };

    let first = decode_first_minute(&path);
    let second = decode_first_minute(&path);

    eprintln!(
        "voice frames: {} / {}; per frequency: {:?}",
        first.frames.len(),
        second.frames.len(),
        first.frames_per_frequency()
    );
    assert!(
        first.frames.len() >= MIN_VOICE_FRAMES,
        "only {} voice frames decoded in 60 s",
        first.frames.len()
    );
    assert_eq!(
        first.frames_per_frequency(),
        second.frames_per_frequency(),
        "voice frame counts per frequency differ between runs"
    );
    assert!(
        first.frames == second.frames,
        "voice frame streams differ between runs"
    );
    assert!(!first.pcm_bits.is_empty(), "no PCM decoded in 60 s");
    assert!(
        first.pcm_bits == second.pcm_bits,
        "PCM differs between runs ({} / {} samples)",
        first.pcm_bits.len(),
        second.pcm_bits.len()
    );
    assert!(
        first.calls.iter().any(|line| line.starts_with("start")),
        "no calls announced in 60 s"
    );
    assert!(
        first.calls == second.calls,
        "call event streams differ between runs ({} / {} events)",
        first.calls.len(),
        second.calls.len()
    );
}
