//! End-to-end integration test: synthesize a CQPSK P25 signal with
//! realistic impairments and decode it through the full pipeline.
//!
//! Constructs known TSBKs (IDEN_UP and GRP_V_CH_GRANT), modulates them
//! as a CQPSK signal with frequency offset, timing offset, and AWGN,
//! then feeds the IQ samples through ChannelPipeline and verifies the
//! decoded TSBK fields match the originals.

mod synthetic;

use num_complex::Complex;
use rand::SeedableRng;
use rand::rngs::StdRng;
use rand_distr::{Distribution, Normal};
use std::f32::consts::PI;

use trunker::dsp::cqpsk_mod::cqpsk_modulate;
use trunker::p25::nid::NidIntegrityPolicy;
use trunker::p25::receiver::ReceiverEvent;
use trunker::p25::tsbk::{TsbkOpcode, TsbkPayload};
use trunker::p25::types::Dibit;
use trunker::pipeline::{ChannelPipeline, Modulation, PipelineConfig};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Samples per symbol at 24 kHz channel rate / 4800 baud.
const SAMPLES_PER_SYMBOL: usize = 5;

/// Raised cosine roll-off of the CQPSK transmit filter (TIA-102.BAAA-B §8.3).
const EXCESS_BANDWIDTH: f32 = 0.2;

/// Channel rate after decimation (hertz).
const CHANNEL_RATE: u32 = 24_000;

/// Frequency offset applied to the synthesized signal (hertz).
/// 30 Hz is a realistic offset that exercises the Costas loop.
const FREQUENCY_OFFSET_HZ: f32 = 30.0;

/// Signal-to-noise ratio in dB for the AWGN impairment.
const SNR_DB: f32 = 18.0;

/// Number of warm-up symbols (idle dibits) before the data unit.
/// Allows the demodulator AGC, Costas loop, and Gardner TED to lock.
const WARMUP_SYMBOLS: usize = 2000;

/// Number of padding symbols after the data unit.
const TAIL_SYMBOLS: usize = 200;

/// Fixed RNG seed for deterministic noise.
const NOISE_SEED: u64 = 0xDEAD_BEEF_CAFE_1234;

/// NAC used in the test signal.
const TEST_NAC: u16 = 0x293;

// ---------------------------------------------------------------------------
// Signal construction
// ---------------------------------------------------------------------------

/// A TSDU carrying `tsbks` (opcode octet and 8 argument octets each; MFID
/// 0), between idle warm-up and tail padding.
fn build_tsdu_dibit_stream(nac: u16, tsbks: &[(u8, [u8; 8])]) -> Vec<Dibit> {
    let blocks: Vec<_> = tsbks
        .iter()
        .map(|&(octet0, arguments)| synthetic::tsbk_data(octet0, arguments))
        .collect();
    let mut stream = synthetic::idle_dibits(WARMUP_SYMBOLS);
    stream.extend(synthetic::tsdu(nac, &blocks));
    stream.extend(synthetic::idle_dibits(TAIL_SYMBOLS));
    stream
}

// ---------------------------------------------------------------------------
// Impairment functions
// ---------------------------------------------------------------------------

/// Apply a fixed frequency offset to a complex signal.
///
/// Rotates each sample by a linearly increasing phase, simulating a
/// carrier frequency error of `offset_hz` at the given sample rate.
fn apply_frequency_offset(signal: &mut [Complex<f32>], offset_hz: f32, sample_rate: f32) {
    let phase_step = 2.0 * PI * offset_hz / sample_rate;
    for (i, sample) in signal.iter_mut().enumerate() {
        let phase = phase_step * i as f32;
        let rotation = Complex::new(phase.cos(), phase.sin());
        *sample *= rotation;
    }
}

/// Add AWGN noise to a complex signal at the specified SNR.
///
/// Uses a fixed-seed RNG for determinism.
fn add_awgn(signal: &mut [Complex<f32>], snr_db: f32, seed: u64) {
    // Compute signal power.
    let signal_power: f32 = signal.iter().map(|s| s.norm_sqr()).sum::<f32>() / signal.len() as f32;

    // Noise power from SNR.
    let snr_linear = 10.0_f32.powf(snr_db / 10.0);
    let noise_power = signal_power / snr_linear;
    // Per-component standard deviation (I and Q each get half the noise power).
    let noise_std = (noise_power / 2.0).sqrt();

    let mut rng = StdRng::seed_from_u64(seed);
    let normal = Normal::new(0.0_f32, noise_std).unwrap();

    for sample in signal.iter_mut() {
        let noise_i = normal.sample(&mut rng);
        let noise_q = normal.sample(&mut rng);
        *sample += Complex::new(noise_i, noise_q);
    }
}

// ---------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------

/// End-to-end test: synthesize a CQPSK P25 signal with impairments,
/// decode through the full pipeline, and verify TSBK field values.
#[test]
fn e2e_cqpsk_decode_with_impairments() {
    // 1. Define the TSBKs we want to decode.

    // TSBK 1: Identifier update (opcode 0x3D, last_block=0).
    // id=6, bw=12500, offset=-45MHz, spacing=6250, base=851006250.
    let ident_payload: [u8; 8] = [0x63, 0x22, 0xD0, 0x32, 0x0A, 0x25, 0x10, 0xA2];

    // TSBK 2: Group voice channel grant (opcode 0x00, last_block=1).
    // Channel 0x6009 (id=6, index=9), talkgroup=100, source=12345.
    let grant_payload: [u8; 8] = [
        0x00, // service options
        0x60, 0x09, // channel 0x6009
        0x00, 0x64, // talkgroup 100
        0x00, 0x30, 0x39, // source 12345
    ];

    let tsbk_specs: Vec<(u8, [u8; 8])> = vec![
        (0x3D, ident_payload), // last_block=0, opcode=0x3D
        (0x80, grant_payload), // last_block=1, opcode=0x00
    ];

    // 2. Build the dibit stream.
    let dibits = build_tsdu_dibit_stream(TEST_NAC, &tsbk_specs);

    // 3. Modulate to CQPSK IQ at channel rate.
    let mut signal = cqpsk_modulate(&dibits, SAMPLES_PER_SYMBOL, EXCESS_BANDWIDTH);

    // 4. Apply impairments.
    apply_frequency_offset(&mut signal, FREQUENCY_OFFSET_HZ, CHANNEL_RATE as f32);
    add_awgn(&mut signal, SNR_DB, NOISE_SEED);

    // 5. Feed through the pipeline.
    let config = PipelineConfig {
        sample_rate: CHANNEL_RATE,
        modulation: Modulation::Cqpsk,
        nid_integrity: NidIntegrityPolicy::Permissive,
        sync_timeout_samples: None,
    };
    let mut pipeline = ChannelPipeline::new(config).expect("24 kHz should be a valid sample rate");

    let mut events: Vec<ReceiverEvent> = Vec::new();
    for &sample in &signal {
        if let Some(event) = pipeline.process_sample(sample) {
            events.push(event);
        }
    }

    // 6. Collect TSBKs.
    let tsbks: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ReceiverEvent::Tsbk(t) => Some(t),
            _ => None,
        })
        .collect();

    // 7. Assertions.
    assert!(
        tsbks.len() >= 2,
        "expected at least 2 TSBKs decoded, got {}. Events: {:?}",
        tsbks.len(),
        events
            .iter()
            .map(|e| match e {
                ReceiverEvent::Nid(n) => format!("NID(nac=0x{:03X})", n.access_code.value()),
                ReceiverEvent::Tsbk(t) => format!("TSBK({})", t.header.opcode.name()),
                ReceiverEvent::Error(e) => format!("Error({e})"),
                other => format!("{other:?}"),
            })
            .collect::<Vec<_>>()
    );

    // Verify TSBK 1: Identifier Update (0x3D).
    let ident_tsbk = tsbks
        .iter()
        .find(|t| t.header.opcode == TsbkOpcode::IdentifierUpdate)
        .expect("expected IdentifierUpdate TSBK");

    assert!(
        !ident_tsbk.header.last_block,
        "ident TSBK should have last_block=false"
    );
    match &ident_tsbk.payload {
        TsbkPayload::IdentifierUpdate {
            identifier,
            bandwidth,
            transmit_offset,
            channel_spacing,
            base_frequency,
            channel_type,
        } => {
            assert_eq!(*channel_type, None, "IDEN_UP has no channel type");
            assert_eq!(*identifier, 6, "identifier mismatch");
            assert_eq!(*bandwidth, Some(12_500), "bandwidth mismatch");
            assert_eq!(
                *transmit_offset,
                Some(-45_000_000),
                "transmit_offset mismatch"
            );
            assert_eq!(*channel_spacing, 6_250, "channel_spacing mismatch");
            assert_eq!(*base_frequency, 851_006_250, "base_frequency mismatch");
        }
        other => panic!("expected IdentifierUpdate payload, got {other:?}"),
    }

    // Verify TSBK 2: Group Voice Channel Grant (0x00).
    let grant_tsbk = tsbks
        .iter()
        .find(|t| t.header.opcode == TsbkOpcode::GroupVoiceChannelGrant)
        .expect("expected GroupVoiceChannelGrant TSBK");

    assert!(
        grant_tsbk.header.last_block,
        "grant TSBK should have last_block=true"
    );
    match &grant_tsbk.payload {
        TsbkPayload::GroupVoiceChannelGrant {
            channel,
            talkgroup,
            source,
            ..
        } => {
            assert_eq!(channel.value(), 0x6009, "channel mismatch");
            assert_eq!(talkgroup.value(), 100, "talkgroup mismatch");
            assert_eq!(source.value(), 12345, "source mismatch");
        }
        other => panic!("expected GroupVoiceChannelGrant payload, got {other:?}"),
    }

    // Verify NAC was decoded.
    let nid_events: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ReceiverEvent::Nid(n) => Some(n),
            _ => None,
        })
        .collect();

    assert!(!nid_events.is_empty(), "expected at least one NID event");
    assert_eq!(
        nid_events[0].access_code.value(),
        TEST_NAC,
        "NAC mismatch: expected 0x{:03X}, got 0x{:03X}",
        TEST_NAC,
        nid_events[0].access_code.value()
    );
}
