//! `p25 find` end to end on a synthetic wideband signal (#134).
//!
//! The capture holds three P25 channels and noise, built here so the
//! test needs no recording:
//!
//! - a CQPSK control channel of one site, sending TSDUs back to back:
//!   IDEN_UP, RFSS_STS_BCST, NET_STS_BCST and an SCCB naming two
//!   alternate control channels;
//! - a C4FM control channel of a second site of the same system;
//! - a busy voice channel of the first site's NAC: a call of LDU1s and
//!   LDU2s for the whole capture, so it is on the air throughout.
//!
//! The scan must report both control channels with their identity and
//! the alternates the first site announces, and not the voice channel.
//! A second capture moves the first site's channels 4 kHz off their
//! frequencies, as a radio with that frequency error hears them: the
//! control channel must still be reported on its own frequency, which
//! its RFSS_STS_BCST names. All IDs are synthetic.

mod synthetic;

use std::sync::atomic::AtomicBool;

use num_complex::Complex;

use trunker::decode::find::{self, FindConfig, Rejection};
use trunker::dsp::cqpsk_mod::cqpsk_modulate;
use trunker::p25::types::{Dibit, Frequency};
use trunker::pipeline::Modulation;
use trunker::sdr::passband::Passband;

use synthetic::{DUID_LDU1, DUID_LDU2, FRAMES_PER_LDU, ImbeChunks, TSBK_DATA_BYTES};

/// Wideband sample rate: usable to ±31.75 kHz.
const SAMPLE_RATE: u32 = 96_000;

/// Samples per symbol at [`SAMPLE_RATE`] (4800 baud).
const SAMPLES_PER_SYMBOL: usize = 20;

/// Capture centre, on the 6.25 kHz raster (hertz).
const CENTER_HZ: u64 = 851_000_000;

/// The CQPSK control channel (hertz).
const CQPSK_CONTROL_HZ: u64 = CENTER_HZ - 12_500;

/// The C4FM control channel of the second site (hertz).
const C4FM_CONTROL_HZ: u64 = CENTER_HZ + 25_000;

/// The voice channel (hertz).
const VOICE_HZ: u64 = CENTER_HZ + 12_500;

/// Seconds of signal: the 1 s screen, a 4 s listen, and a margin.
const SECONDS: f64 = 5.5;

/// Noise power against each channel's unit power (about 25 dB of SNR in
/// a channel's ±4 kHz once mixed).
const NOISE_POWER: f64 = 1e-3;

/// Synthetic system.
const NAC: u16 = 0x293;
const SECOND_NAC: u16 = 0x294;
const WACN: u32 = 0xABCDE;
const SYSTEM: u16 = 0x123;
const RFSS: u8 = 2;
const SITE: u8 = 7;
const SECOND_SITE: u8 = 8;

/// IDEN_UP identifier 0: base 850 MHz, 6.25 kHz spacing, so channel n
/// is at 850 MHz + n × 6.25 kHz.
const BASE_HZ: u64 = 850_000_000;
const SPACING_HZ: u64 = 6_250;

/// Channel number of `hz` under identifier 0.
fn channel(hz: u64) -> u16 {
    ((hz - BASE_HZ) / SPACING_HZ) as u16
}

/// Alternate control channels the first site's SCCB announces: one
/// inside the capture and one outside it.
const ALTERNATE_IN_BAND_HZ: u64 = CENTER_HZ;
const ALTERNATE_OUT_OF_BAND_HZ: u64 = CENTER_HZ + 500_000;

// ---------------------------------------------------------------------------
// Messages (TIA-102.AABC-E)
// ---------------------------------------------------------------------------

/// A standard TSBK's data octets; `last` sets the last-block flag.
fn tsbk(opcode: u8, last: bool, arguments: [u8; 8]) -> [u8; TSBK_DATA_BYTES] {
    synthetic::tsbk_data(if last { 0x80 | opcode } else { opcode }, arguments)
}

/// IDEN_UP (0x3D, §6.2.9) for identifier 0.
fn iden_up(last: bool) -> [u8; TSBK_DATA_BYTES] {
    let bandwidth: u64 = 12_500 / 125;
    let transmit_offset: u64 = 45_000_000 / 250_000;
    let spacing = SPACING_HZ / 125;
    let base = BASE_HZ / 5;
    let fields = (bandwidth << 51) | (transmit_offset << 42) | (spacing << 32) | base;
    tsbk(0x3D, last, fields.to_be_bytes())
}

/// RFSS_STS_BCST (0x3A, §6.2.15) for `site` on `control_hz`.
fn rfss_status(site: u8, control_hz: u64, last: bool) -> [u8; TSBK_DATA_BYTES] {
    let [system_high, system_low] = SYSTEM.to_be_bytes();
    let [channel_high, channel_low] = channel(control_hz).to_be_bytes();
    tsbk(
        0x3A,
        last,
        [
            0,
            0x30 | system_high,
            system_low,
            RFSS,
            site,
            channel_high,
            channel_low,
            0x70,
        ],
    )
}

/// NET_STS_BCST (0x3B, §6.2.11) on `control_hz`.
fn network_status(control_hz: u64, last: bool) -> [u8; TSBK_DATA_BYTES] {
    let [_, wacn_high, wacn_mid, wacn_low] = (WACN << 4).to_be_bytes();
    let [system_high, system_low] = SYSTEM.to_be_bytes();
    let [channel_high, channel_low] = channel(control_hz).to_be_bytes();
    tsbk(
        0x3B,
        last,
        [
            0,
            wacn_high,
            wacn_mid,
            wacn_low | system_high,
            system_low,
            channel_high,
            channel_low,
            0x70,
        ],
    )
}

/// SCCB (0x39) of the first site naming the two alternates.
fn sccb(last: bool) -> [u8; TSBK_DATA_BYTES] {
    let [first_high, first_low] = channel(ALTERNATE_IN_BAND_HZ).to_be_bytes();
    let [second_high, second_low] = channel(ALTERNATE_OUT_OF_BAND_HZ).to_be_bytes();
    tsbk(
        0x39,
        last,
        [
            RFSS,
            SITE,
            first_high,
            first_low,
            0x70,
            second_high,
            second_low,
            0x70,
        ],
    )
}

// ---------------------------------------------------------------------------
// Signal
// ---------------------------------------------------------------------------

/// Symbols in the capture.
fn symbols() -> usize {
    (SECONDS * 4_800.0) as usize
}

/// A control channel's dibits: triple-TSBK TSDUs back to back.
fn control_channel(nac: u16, site: u8, control_hz: u64) -> Vec<Dibit> {
    let mut dibits = synthetic::idle_dibits(100);
    let mut turn = 0;
    while dibits.len() < symbols() {
        let third = if turn % 2 == 0 {
            sccb(true)
        } else {
            iden_up(true)
        };
        let tsbks = [
            rfss_status(site, control_hz, false),
            network_status(control_hz, false),
            third,
        ];
        dibits.extend(synthetic::tsdu(nac, &tsbks));
        turn += 1;
    }
    dibits.truncate(symbols());
    dibits
}

/// A voice channel's dibits: one call of LDU1s and LDU2s throughout.
fn voice_channel() -> Vec<Dibit> {
    let frames: [ImbeChunks; FRAMES_PER_LDU] =
        [[0x123, 0x456, 0x789, 0xABC, 0x12, 0x34, 0x56, 0x7]; FRAMES_PER_LDU];
    let link_control = synthetic::link_control_pieces(&[0, 0, 0, 0, 0x03, 0xE9, 0, 0x10, 0x92]);
    let mut encryption_sync = [0u8; 12];
    encryption_sync[9] = synthetic::ALGORITHM_CLEAR;
    let encryption_sync = synthetic::encryption_sync_pieces(&encryption_sync);
    let mut dibits = synthetic::idle_dibits(100);
    let mut index = 0;
    while dibits.len() < symbols() {
        let (duid, pieces) = if index % 2 == 0 {
            (DUID_LDU1, &link_control)
        } else {
            (DUID_LDU2, &encryption_sync)
        };
        dibits.extend(synthetic::ldu(NAC, duid, &frames, pieces));
        index += 1;
    }
    dibits.truncate(symbols());
    dibits
}

/// Deviation of one C4FM level step, in hertz: the ±1 and ±3 symbols
/// deviate ±600 and ±1800 Hz (TIA-102.BAAA-B §8.2, Table 20).
const HERTZ_PER_LEVEL: f64 = 600.0;

/// C4FM at unit amplitude with a rectangular frequency pulse: each
/// symbol holds its deviation for its whole period, so the phase changes
/// by exactly level × π/4 over it.
fn c4fm_modulate(dibits: &[Dibit]) -> Vec<Complex<f32>> {
    let step = std::f64::consts::TAU * HERTZ_PER_LEVEL / f64::from(SAMPLE_RATE);
    let mut phase = 0.0_f64;
    let mut samples = Vec::with_capacity(dibits.len() * SAMPLES_PER_SYMBOL);
    for dibit in dibits {
        // Table 20: 01 → +3, 00 → +1, 10 → −1, 11 → −3.
        let level = match dibit.bits() {
            0b01 => 3.0,
            0b00 => 1.0,
            0b10 => -1.0,
            _ => -3.0,
        };
        for _ in 0..SAMPLES_PER_SYMBOL {
            phase += level * step;
            samples.push(Complex::from_polar(1.0, phase as f32));
        }
    }
    samples
}

/// `baseband` scaled to unit mean power.
fn unit_power(baseband: Vec<Complex<f32>>) -> Vec<Complex<f32>> {
    let power = baseband.iter().map(|x| x.norm_sqr()).sum::<f32>() / baseband.len() as f32;
    let scale = 1.0 / power.sqrt();
    baseband.into_iter().map(|x| x * scale).collect()
}

/// Complex Gaussian noise of `power`, from a fixed xorshift sequence.
fn noise(length: usize, power: f64) -> Vec<Complex<f32>> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut uniform = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ((state >> 11) + 1) as f64 / (1u64 << 53) as f64
    };
    let sigma = (power / 2.0).sqrt();
    (0..length)
        .map(|_| {
            let radius = (-2.0 * uniform().ln()).sqrt() * sigma;
            let phase = std::f64::consts::TAU * uniform();
            Complex::new((radius * phase.cos()) as f32, (radius * phase.sin()) as f32)
        })
        .collect()
}

/// Offset of `hz` from the capture's centre, in hertz.
fn offset(hz: u64) -> f64 {
    hz as f64 - CENTER_HZ as f64
}

/// A CQPSK channel's samples at unit power.
fn cqpsk(dibits: &[Dibit]) -> Vec<Complex<f32>> {
    unit_power(cqpsk_modulate(dibits, SAMPLES_PER_SYMBOL, 0.2))
}

/// `channels` at their offsets, plus noise.
fn with_noise(channels: &[(Vec<Complex<f32>>, f64)]) -> Vec<Complex<f32>> {
    let mixed = synthetic::mix(channels, SAMPLE_RATE);
    let noise = noise(mixed.len(), NOISE_POWER);
    mixed.iter().zip(noise).map(|(x, n)| x + n).collect()
}

/// The capture: the three channels at their offsets, plus noise.
fn capture() -> Vec<Complex<f32>> {
    let c4fm = c4fm_modulate(&control_channel(SECOND_NAC, SECOND_SITE, C4FM_CONTROL_HZ));
    with_noise(&[
        (
            cqpsk(&control_channel(NAC, SITE, CQPSK_CONTROL_HZ)),
            offset(CQPSK_CONTROL_HZ),
        ),
        (unit_power(c4fm), offset(C4FM_CONTROL_HZ)),
        (cqpsk(&voice_channel()), offset(VOICE_HZ)),
    ])
}

/// The scan of `samples` centred on [`CENTER_HZ`].
fn scan(samples: Vec<Complex<f32>>) -> find::FindReport {
    let config = FindConfig {
        sample_rate: SAMPLE_RATE,
        center_frequency: Frequency::from_hz(CENTER_HZ),
        passband: Passband::Flat,
    };
    let running = AtomicBool::new(true);
    find::find_control_channels(samples.into_iter(), config, &running).unwrap()
}

// ---------------------------------------------------------------------------
// The scan
// ---------------------------------------------------------------------------

#[test]
fn find_reports_both_control_channels_and_not_the_voice_channel() {
    let report = scan(capture());

    assert_eq!(report.candidates, 3, "{report:?}");
    assert_eq!((report.checked, report.unchecked), (3, 0));
    let voice = Rejection::TooFewTsbks { tsbks: 0 }.name();
    assert_eq!(report.rejections.get(voice), Some(&1), "{report:?}");

    let found: Vec<u64> = report
        .control_channels
        .iter()
        .map(|c| c.frequency.hz())
        .collect();
    assert_eq!(found, [CQPSK_CONTROL_HZ, C4FM_CONTROL_HZ]);

    let first = &report.control_channels[0];
    assert_eq!(first.identity.nac.value(), NAC);
    assert_eq!(first.identity.wacn.map(|w| w.value()), Some(WACN));
    assert_eq!(first.identity.site.system_id.value(), SYSTEM);
    assert_eq!(first.identity.site.rfss_id.value(), RFSS);
    assert_eq!(first.identity.site.site_id.value(), SITE);
    assert_eq!(first.receiver, Modulation::Cqpsk);
    assert!(first.tsbks >= find::MIN_CONTROL_TSBKS, "{first:?}");
    let announced: Vec<u64> = first.announced.iter().map(|f| f.hz()).collect();
    assert_eq!(announced, [ALTERNATE_IN_BAND_HZ, ALTERNATE_OUT_OF_BAND_HZ]);

    let second = &report.control_channels[1];
    assert_eq!(second.identity.nac.value(), SECOND_NAC);
    assert_eq!(second.identity.site.site_id.value(), SECOND_SITE);
    assert!(second.announced.is_empty(), "{second:?}");
    // A clean C4FM transmitter decodes alike on both receivers (BAAA-B
    // §8.1), so the tie goes to the CQPSK receiver: `receiver` names the
    // receiver to use, not what the transmitter is.
    assert_eq!(second.receiver, Modulation::Cqpsk);

    // One suggestion per site; the out-of-band alternate is left out.
    assert_eq!(report.sites.len(), 2);
    assert_eq!(
        report.sites[0].trunk_arguments(Frequency::from_hz(CENTER_HZ)),
        [
            "-f",
            "851000000",
            "--frequency",
            "850987500",
            "--frequency",
            "851000000"
        ]
    );
}

/// The radio's frequency error in the second capture, in hertz: its
/// carriers land this far above their frequencies.
const LO_ERROR_HZ: f64 = 4_000.0;

#[test]
fn a_control_channel_heard_off_frequency_is_reported_on_its_own_channel() {
    // The control channel lands 4 kHz above 850.9875 MHz, nearer the
    // 850.99375 MHz raster point, which is where it is listened to.
    let samples = with_noise(&[
        (
            cqpsk(&control_channel(NAC, SITE, CQPSK_CONTROL_HZ)),
            offset(CQPSK_CONTROL_HZ) + LO_ERROR_HZ,
        ),
        (cqpsk(&voice_channel()), offset(VOICE_HZ) + LO_ERROR_HZ),
    ]);
    let report = scan(samples);

    let found: Vec<u64> = report
        .control_channels
        .iter()
        .map(|c| c.frequency.hz())
        .collect();
    assert_eq!(found, [CQPSK_CONTROL_HZ], "{report:?}");
    let channel = &report.control_channels[0];
    assert_eq!(channel.identity.site.site_id.value(), SITE);
    // Its own channel is not also listed as announced, not found.
    let announced: Vec<u64> = channel.announced.iter().map(|f| f.hz()).collect();
    assert_eq!(announced, [ALTERNATE_IN_BAND_HZ, ALTERNATE_OUT_OF_BAND_HZ]);
    assert_eq!(report.sites.len(), 1);
    let frequencies: Vec<u64> = report.sites[0].frequencies.iter().map(|f| f.hz()).collect();
    assert_eq!(frequencies, [CQPSK_CONTROL_HZ, ALTERNATE_IN_BAND_HZ]);
}
