//! A control channel at the capture's centre under the receiver's DC,
//! present from the first sample (#169 review).
//!
//! `p25 cc` tuned to the control channel puts it on 0 Hz, where an
//! RTL-SDR's LO leakage and ADC offset sit, often well above a weak
//! carrier. The channelizer's DC blocker averages its first time constant
//! (0.32 s) and then subtracts that mean, so the DC is gone 0.32 s after
//! the start, whatever its size. How soon the channel acquires after that
//! is the receiver's business: at 0 dBc it is at once, at +20 dBc after
//! the AGC catches up with the carrier (#201), and at +6 dBc the receiver
//! locks wrongly under the DC first (#234).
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

/// The DC's power over the carrier's, dB, and the seconds the channel
/// may take to its first TSBK under it.
///
/// At 0 dB the bound is the blocker's warm-up (0.32 s) and a TSDU's worth
/// more: the first TSBK comes at 0.364 s (0.038 s with no DC; 0.268 s
/// with the estimate started from zero).
///
/// At +20 dB it is the warm-up and the AGC's catch-up: 0.465 s. Until the
/// blocker switches, the AGC's power estimate holds the DC, so the
/// channel comes out 20 dB too quiet after it, and the estimate rises to
/// the carrier at the AGC's rate (alpha 0.001 since #201: from 101 times
/// the carrier's power to within 2x of its amplitude, 4 times its power,
/// takes ln(100/3)/alpha = 3500 IF samples, 0.15 s). That costs two TSDUs
/// of 33 ms against alpha 0.005 (0.398 s), one at +15 dB and four at
/// +35 dB. Real captures sit far below it: the RTL-SDR recordings with
/// the control channel at 0 Hz carry DC at −21 dBc (the CC capture as
/// its dongle's bytes) and −39 dBc (the wideband capture), and the live
/// one (`srrcs_live.u8`) keeps its 2,541 TSBKs byte-identical.
///
/// At +6 dB the receiver, not the blocker, is the limit (#234): frame
/// syncs found under the DC confirm the AFC's carrier with the Costas loop
/// pulled off by the DC, and the loop is then held between data units, so
/// the first TSBK comes at 1.06 s (0.99 s before #201's slower
/// loops). Its bound only guards that against getting worse.
const DC_CASES: [(f32, f64); 3] = [(0.0, 0.45), (6.0, 1.1), (20.0, 0.5)];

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
    for (dc_db, max_seconds) in DC_CASES {
        let magnitude = (power * 10_f32.powf(dc_db / 10.0)).sqrt();
        let dc = Complex::from_polar(magnitude, 0.7);
        let with_dc: Vec<Complex<f32>> = clean.iter().map(|&s| s + dc).collect();
        let dc_seconds = acquisition_seconds(&with_dc).expect("acquires under the DC");
        eprintln!(
            "first TSBK: {clean_seconds:.3} s with no DC, {dc_seconds:.3} s under {dc_db} dBc"
        );
        assert!(
            dc_seconds <= max_seconds,
            "first TSBK under DC at {dc_db} dBc at {dc_seconds:.3} s (with none, {clean_seconds:.3} s)"
        );
    }
}
