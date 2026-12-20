//! `p25 find` gold test on the start of the rush-hour recording (#134).
//!
//! The capture (2026-12-17, 6 MS/s, centre 852.453125 MHz, an SDRplay
//! with its 5 MHz tuner filter) holds the SRRCS control channel on
//! 853.45 MHz and the control channels of two other P25 sites. The scan
//! must find exactly those three, with the identities their own
//! RFSS_STS_BCST and NET_STS_BCST give (checked against `p25 cc` on each
//! frequency over the same 10 s: one NAC, every RFSS_STS_BCST and
//! NET_STS_BCST alike, and each naming its own frequency as the control
//! channel), and none of the 23 SRRCS voice channels of the gold decode.
//! Each is reported on its raster channel: the receiver's carrier offset
//! there is 0.42 to 0.44 kHz (half a ppm). The scan stops once every
//! candidate is judged, 5 s in, and is run twice to check that it is
//! deterministic.
//!
//! The capture is git-ignored (7.3 GB), so the test is `#[ignore]`. A
//! missing capture fails the test unless `TRUNKER_ALLOW_MISSING_SAMPLES=1`
//! is set; set `TRUNKER_RUSH_WAV` to read it from another path. Run with:
//!
//! ```text
//! cargo test --release -p trunker --test find_gold -- --ignored --nocapture
//! ```

mod common;

use std::path::Path;
use std::sync::atomic::AtomicBool;

use trunker::decode::find::{self, FindConfig, FindReport};
use trunker::p25::types::Frequency;
use trunker::pipeline::Modulation;
use trunker::sdr::sample_source::SampleSource;
use trunker::sdr::wav_reader::WavIqReader;

use common::{Sample, require_sample};

/// Rush-hour capture, as SDRconnect wrote it.
const RUSH_WAV: Sample = Sample {
    path: "samples/iq/SDRconnect_IQ_20261217_101353_852453125HZ.wav",
    variable: "TRUNKER_RUSH_WAV",
};

/// Centre frequency in the file name, in Hz.
const CENTER_FREQUENCY_HZ: u64 = 852_453_125;

/// Sample rate of the capture, in hertz.
const SAMPLE_RATE: u32 = 6_000_000;

/// Samples scanned (measured): the 1 s screen and one 4 s listen, to the
/// channelizer block that ends it (5.005 s).
const SCANNED_SAMPLES: u64 = 30_029_500;

/// Candidates the screen finds (measured).
const CANDIDATES: usize = 13;

/// One control channel found: frequency (Hz), NAC, WACN, system, RFSS,
/// site and CRC-valid TSBKs (measured), and the announced alternates (Hz).
struct Expected {
    frequency_hz: u64,
    nac: u16,
    wacn: u32,
    system_id: u16,
    rfss_id: u8,
    site_id: u8,
    tsbks: u32,
    announced_hz: &'static [u64],
}

/// The three control channels, ascending by frequency.
const EXPECTED: [Expected; 3] = [
    Expected {
        frequency_hz: 853_350_000,
        nac: 0x73B,
        wacn: 0xBEE01,
        system_id: 0x73B,
        rfss_id: 1,
        site_id: 1,
        tsbks: 158,
        announced_hz: &[851_575_000, 852_375_000, 852_825_000],
    },
    // SRRCS: its SCCBs name the other three channels it rotates among.
    Expected {
        frequency_hz: 853_450_000,
        nac: 0x5FC,
        wacn: 0xBEE00,
        system_id: 0x5F2,
        rfss_id: 1,
        site_id: 12,
        tsbks: 158,
        announced_hz: &[852_350_000, 853_187_500, 853_875_000],
    },
    Expected {
        frequency_hz: 854_756_250,
        nac: 0x942,
        wacn: 0xBEE00,
        system_id: 0x94C,
        rfss_id: 1,
        site_id: 2,
        tsbks: 157,
        announced_hz: &[855_756_250, 856_331_250, 857_306_250],
    },
];

/// Scan the capture at `path`.
fn scan(path: &Path) -> FindReport {
    let reader = WavIqReader::open(path).expect("open the rush-hour WAV");
    let source = SampleSource::Wav(reader);
    let config = FindConfig {
        sample_rate: SAMPLE_RATE,
        center_frequency: Frequency::from_hz(CENTER_FREQUENCY_HZ),
        passband: source.passband(),
    };
    let running = AtomicBool::new(true);
    find::find_control_channels(source, config, &running).expect("scan the capture")
}

#[test]
#[ignore = "needs the git-ignored rush-hour recording"]
fn find_on_rush_hour_reports_the_three_control_channels() {
    let Some(path) = require_sample(&RUSH_WAV) else {
        return;
    };
    let report = scan(&path);
    println!("{report:#?}");

    let scanned_samples = (report.scanned_seconds * f64::from(SAMPLE_RATE)).round() as u64;
    assert_eq!(scanned_samples, SCANNED_SAMPLES);
    assert_eq!(report.candidates, CANDIDATES);
    assert_eq!((report.checked, report.unchecked), (CANDIDATES, 0));
    assert_eq!(report.control_channels.len(), EXPECTED.len());
    for (found, expected) in report.control_channels.iter().zip(&EXPECTED) {
        let identity = &found.identity;
        assert_eq!(found.frequency.hz(), expected.frequency_hz);
        assert_eq!(identity.nac.value(), expected.nac);
        assert_eq!(identity.wacn.map(|wacn| wacn.value()), Some(expected.wacn));
        assert_eq!(identity.site.system_id.value(), expected.system_id);
        assert_eq!(identity.site.rfss_id.value(), expected.rfss_id);
        assert_eq!(identity.site.site_id.value(), expected.site_id);
        assert_eq!(found.receiver, Modulation::Cqpsk);
        assert_eq!(found.tsbks, expected.tsbks);
        let announced: Vec<u64> = found.announced.iter().map(|f| f.hz()).collect();
        assert_eq!(announced, expected.announced_hz);
    }

    // SRRCS: every in-band channel it rotates among, found one first.
    let srrcs = &report.control_channels[1];
    let site = report.site_of(srrcs).expect("a suggestion for SRRCS");
    let frequencies: Vec<u64> = site.frequencies.iter().map(|f| f.hz()).collect();
    assert_eq!(
        frequencies,
        [853_450_000, 852_350_000, 853_187_500, 853_875_000]
    );

    let again = scan(&path);
    assert_eq!(
        format!("{again:?}"),
        format!("{report:?}"),
        "not deterministic"
    );
}
