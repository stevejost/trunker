//! Cold starts of the control channel across the wideband recording
//! (#162, #108).
//!
//! The recording's LO error puts the control channel about 600 Hz off,
//! which turns each symbol's differential product by about π/4: half-way
//! between two lock points of the Costas loop. Before the AFC, a cold
//! start locked a quadrant off at random and found no frame sync; 9 of
//! 160 cold starts spread across this capture failed to decode a TSBK
//! within 1.5 s. Now a rotated frame sync steps a loop that locked a
//! quadrant off into the right one, and a start that still finds no sync
//! runs the AFC's coarse acquisition before it retries, so every start
//! must acquire.
//!
//! Each start is a fresh CQPSK control channel, as `p25 trunk` builds
//! one (a channelizer tap and a pipeline at the IF, #145), fed from a
//! different point of the capture. Acquisition is its first CRC-valid
//! TSBK, counted at the end of the channelizer block it came from. Since
//! #165's receive filter the capture's own offset rarely defeats a cold
//! Costas loop, so the starts are repeated
//! with the capture shifted further, as a worse oscillator would put it:
//! to about 1.2 kHz (a whole quadrant), 2.1 kHz and -1.2 kHz.
//!
//! Measured when written: all 640 starts acquire, median 0.09 s, slowest
//! 0.89 s. With coarse acquisition turned off (`afc.coarse_blocks` 0)
//! all 640 still acquire, through the rotated frame syncs, in about the
//! same time. With the receiver round's loops (#163: the AGC cold start
//! and the timing gear-shift) and coarse acquisition deferred to a start
//! that timed out, all 640 acquire, median 0.08 s, slowest 0.12 s. Behind
//! the channelizer (#145) all 640 acquire, median 0.076 to 0.086 s per
//! offset, slowest 0.121 s (counted at the end of each 5 ms block).
//!
//! The capture is git-ignored (4.5 GB), so the test is `#[ignore]`. A
//! missing capture fails the test unless `TRUNKER_ALLOW_MISSING_SAMPLES=1`
//! is set; set `TRUNKER_WIDEBAND_IQ` to read it from another path. Run with:
//!
//! ```text
//! cargo test --release -p trunker --test cold_start_wideband -- --ignored --nocapture
//! ```

mod common;

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use num_complex::Complex;
use trunker::dsp::channelizer::{FrontEnd, SingleChannel};
use trunker::p25::nid::NidIntegrityPolicy;
use trunker::p25::receiver::ReceiverEvent;
use trunker::params::ReceiverParams;
use trunker::pipeline::{self, ChannelPipeline, Modulation, PipelineConfig};

use common::{Sample, require_sample};

/// Wideband capture, with the control channel at its centre.
const WIDEBAND: Sample = Sample {
    path: "samples/iq/srrcs_wideband_852350000_2400k_cf32.iq",
    variable: "TRUNKER_WIDEBAND_IQ",
};

/// Capture sample rate in samples per second.
const SAMPLE_RATE: u32 = 2_400_000;

/// Bytes of one CF32 sample (two little-endian f32).
const BYTES_PER_SAMPLE: u64 = 8;

/// Cold starts, spread evenly across the capture.
const STARTS: u64 = 160;

/// Seconds of signal each start may take to decode a TSBK.
const MAX_ACQUISITION_SECONDS: f64 = 1.5;

/// Shifts added to the capture's own offset (about +520 to +600 Hz), in
/// hertz.
const ADDED_OFFSETS_HZ: [f64; 4] = [0.0, 600.0, 1_500.0, -1_800.0];

/// Samples read from the capture per chunk.
const CHUNK_SAMPLES: usize = 65_536;

/// Samples a fresh control channel pipeline takes from `start` (in
/// capture samples), with the capture shifted up by `added_hz`, to its
/// first CRC-valid TSBK, or `None` if it decodes none within `limit`
/// samples.
fn acquisition_samples(path: &Path, start: u64, limit: u64, added_hz: f64) -> Option<u64> {
    let decimation = ReceiverParams::production().decimation;
    let mut channel =
        SingleChannel::new(SAMPLE_RATE, 0.0, &decimation).expect("2.4 MS/s is a valid rate");
    let config = PipelineConfig {
        sample_rate: SAMPLE_RATE,
        modulation: Modulation::Cqpsk,
        nid_integrity: NidIntegrityPolicy::Strict,
        sync_timeout_samples: Some(pipeline::CC_SYNC_TIMEOUT_SAMPLES),
    };
    let mut pipeline = ChannelPipeline::for_front_end(config, FrontEnd::Channelizer)
        .expect("the IF rate is valid");
    let mut file = File::open(path).expect("open the capture");
    file.seek(SeekFrom::Start(start * BYTES_PER_SAMPLE))
        .expect("seek in the capture");
    let mut reader = BufReader::new(file);
    let mut bytes = vec![0u8; CHUNK_SAMPLES * BYTES_PER_SAMPLE as usize];
    let mut fed = 0u64;
    while fed < limit {
        reader.read_exact(&mut bytes).expect("read the capture");
        for pair in bytes.chunks_exact(BYTES_PER_SAMPLE as usize) {
            let re = f32::from_le_bytes([pair[0], pair[1], pair[2], pair[3]]);
            let im = f32::from_le_bytes([pair[4], pair[5], pair[6], pair[7]]);
            let phase = std::f64::consts::TAU * added_hz * fed as f64 / f64::from(SAMPLE_RATE);
            let shifted = Complex::new(re, im) * Complex::from_polar(1.0, phase as f32);
            fed += 1;
            for &sample in channel.push(shifted) {
                if let Some(ReceiverEvent::Tsbk(_)) = pipeline.process_sample(sample) {
                    return Some(fed);
                }
            }
            if fed >= limit {
                break;
            }
        }
    }
    None
}

/// Cold starts that fail to acquire, over every added offset; prints
/// each offset's figures.
fn failed_cold_starts(path: &Path) -> usize {
    let total = std::fs::metadata(path).expect("capture metadata").len() / BYTES_PER_SAMPLE;
    let limit = (MAX_ACQUISITION_SECONDS * f64::from(SAMPLE_RATE)) as u64;
    let spacing = (total - limit - CHUNK_SAMPLES as u64) / STARTS;
    let mut failed = 0;
    for added_hz in ADDED_OFFSETS_HZ {
        let mut failures = Vec::new();
        let mut seconds = Vec::new();
        for index in 0..STARTS {
            let start = index * spacing;
            match acquisition_samples(path, start, limit, added_hz) {
                Some(samples) => seconds.push(samples as f64 / f64::from(SAMPLE_RATE)),
                None => failures.push(start as f64 / f64::from(SAMPLE_RATE)),
            }
        }
        seconds.sort_by(f64::total_cmp);
        let median = seconds.get(seconds.len() / 2).copied().unwrap_or(f64::NAN);
        let slowest = seconds.last().copied().unwrap_or(f64::NAN);
        eprintln!(
            "{added_hz:+} Hz: {} of {STARTS} cold starts acquired; \
             median {median:.3} s, slowest {slowest:.3} s; failed at {failures:.1?} s",
            seconds.len()
        );
        failed += failures.len();
    }
    failed
}

#[test]
#[ignore = "needs the git-ignored wideband capture"]
fn every_cold_start_acquires_the_control_channel_within_1_5_s() {
    let Some(path) = require_sample(&WIDEBAND) else {
        return;
    };
    assert_eq!(failed_cold_starts(&path), 0, "cold starts failed");
}
