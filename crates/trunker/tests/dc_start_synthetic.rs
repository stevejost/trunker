//! A control channel at the capture's centre under the receiver's DC,
//! present from the first sample (#169 review).
//!
//! `p25 cc` tuned to the control channel puts it on 0 Hz, where an
//! RTL-SDR's LO leakage and ADC offset sit, often well above a weak
//! carrier. The channelizer's DC blocker averages its first time constant
//! (0.32 s) and then subtracts that mean, so DC of any size is gone 0.32 s
//! after the start, and the channel acquires soon after. A blocker started
//! from zero removes it at 27 dB a second: DC 20 dB over the carrier stays
//! on the channel for about a second.
//!
//! The signal is synthetic CQPSK (TIA-102.BAAA-B §8.5), built here, so
//! the test runs in plain `cargo test`. All IDs are synthetic.

mod synthetic;

use num_complex::Complex;

use trunker::dsp::channelizer::SingleChannel;
use trunker::dsp::cqpsk_mod::cqpsk_modulate;
use trunker::p25::nid::NidIntegrityPolicy;
use trunker::p25::receiver::ReceiverEvent;
use trunker::params::ReceiverParams;
use trunker::pipeline::{self, ChannelPipeline, Modulation, PipelineConfig};

use synthetic::TSBK_DATA_BYTES;

/// Wideband sample rate, samples per second.
const SAMPLE_RATE: u32 = 96_000;

/// Samples per symbol at [`SAMPLE_RATE`] (4800 baud).
const SAMPLES_PER_SYMBOL: usize = 20;

/// Raised cosine roll-off of the CQPSK transmit filter (TIA-102.BAAA-B §8.3).
const EXCESS_BANDWIDTH: f32 = 0.2;

/// Synthetic network access code.
const NAC: u16 = 0x293;

/// Symbols of signal: 2 s.
const SYMBOLS: usize = 9_600;

/// The DC's power over the carrier's, dB: as strong as the carrier, and
/// 20 dB stronger.
///
/// In between, at +6 dB, the receiver is the limit, not the blocker: frame
/// syncs found under the DC confirm the AFC's carrier with the Costas loop
/// pulled off by the DC, and the loop is then held between data units, so
/// the first TSBK comes at 0.99 s (0.86 s with the estimate started from
/// zero, 0.038 s with it subtracted from the first sample).
const DC_OVER_CARRIER_DB: [f32; 2] = [0.0, 20.0];

/// Seconds the channel may take to its first TSBK: the blocker's warm-up
/// (0.32 s) and a TSDU's worth more. With no DC it takes 0.038 s (the
/// first TSDU); under the DC 0.364 s at 0 dB and 0.398 s at +20 dB. With
/// the estimate started from zero, 0.268 s and 1.059 s.
const MAX_ACQUISITION_SECONDS: f64 = 0.45;

/// A standard (MFID 0) last-block TSBK, opcode 0x3D (IDEN_UP), with
/// synthetic arguments.
fn tsbk() -> [u8; TSBK_DATA_BYTES] {
    const LAST_BLOCK_IDEN_UP: u8 = 0x80 | 0x3D;
    synthetic::tsbk_data(
        LAST_BLOCK_IDEN_UP,
        [0x61, 0x04, 0xB4, 0x32, 0x0A, 0x25, 0x81, 0x20],
    )
}

/// The control channel at baseband: TSDUs back to back from the first
/// sample, as a control channel sends them. (Idle dibits would not do:
/// their alternating ±135° steps have a mean, which the DC estimate
/// would take as DC.)
fn control_channel() -> Vec<Complex<f32>> {
    let mut dibits = Vec::new();
    while dibits.len() < SYMBOLS {
        dibits.extend(synthetic::tsdu(NAC, &[tsbk()]));
    }
    dibits.truncate(SYMBOLS);
    cqpsk_modulate(&dibits, SAMPLES_PER_SYMBOL, EXCESS_BANDWIDTH)
}

/// Seconds from the first sample to the first CRC-valid TSBK of a fresh
/// control channel at 0 Hz, or `None` if it decodes none.
fn acquisition_seconds(samples: &[Complex<f32>]) -> Option<f64> {
    let decimation = ReceiverParams::production().decimation;
    let mut channel = SingleChannel::new(SAMPLE_RATE, 0.0, &decimation).expect("a valid rate");
    let config = PipelineConfig {
        sample_rate: SAMPLE_RATE,
        modulation: Modulation::Cqpsk,
        nid_integrity: NidIntegrityPolicy::Strict,
        sync_timeout_samples: Some(pipeline::CC_SYNC_TIMEOUT_SAMPLES),
    };
    let mut pipeline = ChannelPipeline::for_channelizer(config).expect("the IF rate is valid");
    for (index, &sample) in samples.iter().enumerate() {
        for &if_sample in channel.push(sample) {
            if let Some(ReceiverEvent::Tsbk(_)) = pipeline.process_sample(if_sample) {
                return Some((index + 1) as f64 / f64::from(SAMPLE_RATE));
            }
        }
    }
    None
}

#[test]
fn a_centred_control_channel_acquires_after_the_dc_blockers_warm_up() {
    let clean = control_channel();
    let power = clean.iter().map(|s| s.norm_sqr()).sum::<f32>() / clean.len() as f32;
    let clean_seconds = acquisition_seconds(&clean).expect("acquires with no DC");
    for dc_db in DC_OVER_CARRIER_DB {
        let magnitude = (power * 10_f32.powf(dc_db / 10.0)).sqrt();
        let dc = Complex::from_polar(magnitude, 0.7);
        let with_dc: Vec<Complex<f32>> = clean.iter().map(|&s| s + dc).collect();
        let dc_seconds = acquisition_seconds(&with_dc).expect("acquires under the DC");
        eprintln!(
            "first TSBK: {clean_seconds:.3} s with no DC, {dc_seconds:.3} s under {dc_db} dBc"
        );
        assert!(
            dc_seconds <= MAX_ACQUISITION_SECONDS,
            "first TSBK under DC at {dc_db} dBc at {dc_seconds:.3} s (with none, {clean_seconds:.3} s)"
        );
    }
}
