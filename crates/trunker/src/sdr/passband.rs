//! Where in a capture a channel can be decoded (#168).
//!
//! A channel is decoded only when all of it, ±6.25 kHz around its centre,
//! lies inside the source's usable band, a guard away from the band's
//! edge. Two edges bound that band, and the nearer one counts:
//!
//! - **Digital (Nyquist).** Complex samples at Fs hold ±Fs/2. What lay
//!   beyond ±Fs/2 at the antenna is folded in from the band's other edge,
//!   as far as the source's anti-alias filter lets it through, so a
//!   channel near one edge can hear a transmitter beyond the other. Every
//!   source has this edge.
//! - **Analog.** A tuner filter narrower than the sample rate (the
//!   SDRplay's 1.536 MHz filter at 2.4 to 4.8 MS/s) leaves the band
//!   beyond its passband attenuated, with gain and group delay that are
//!   not flat. A channel there decodes badly, and that looks like a DSP
//!   problem.
//!
//! What each source knows of its analog filter is a [`Passband`]; the
//! channel manager and the control channel follower turn it into a
//! [`UsableBand`] for the capture's sample rate.
//!
//! Offsets are taken from the tuned centre. Voice channels test the
//! offset they are tuned to, the LO error included (#162). The control
//! channel follower picks its candidates before the LO error is known and
//! tests the nominal offset, so an LO error eats into its guard: 20 ppm,
//! a dongle without a TCXO, is 17 kHz at 852 MHz.

use serde::{Deserialize, Serialize};

use crate::p25::consts::CHANNEL_BANDWIDTH_HZ;

/// Half a P25 channel in hertz: a channel at offset f occupies f ± this
/// (12.5 kHz channelization, TIA-102.CAAB-C §3.2.8, Tables 3-16 and 3-17).
pub const CHANNEL_HALF_WIDTH_HZ: f64 = CHANNEL_BANDWIDTH_HZ as f64 / 2.0;

/// Margin between a channel's edge and the edge of an analog passband,
/// in hertz.
///
/// Measured on the RUSH1M recording (RSPdx, 5 MHz tuner filter at
/// 6 MS/s): the noise floor is within 0.3 dB of the centre's at
/// ±2.48 MHz and 2.6 dB down at ±2.58 MHz, so the filter is flat to its
/// nominal edge and 25 kHz inside it is clear of the skirt.
pub const ANALOG_EDGE_GUARD_HZ: f64 = 25_000.0;

/// Margin between a channel's edge and the Nyquist edge ±Fs/2 at
/// [`NYQUIST_GUARD_MEASURED_RATE`], in hertz: where the source's
/// anti-alias filter stops folding in what lies beyond the other edge.
///
/// Measured on OLD (RTL-SDR at 2.4 MS/s, centre 852.35 MHz) by comparing
/// the power at the mirror of each SRRCS channel beyond Nyquist while it
/// is granted with the power while it is not (in-band SRRCS channels rise
/// about 26 dB over the floor when granted). A channel centred 62.5 kHz
/// past Nyquist shows at its mirror 20 dB over the floor, one 162.5 kHz
/// past 6.6 dB over, and ones 250 and 350 kHz past not at all (within
/// 0.1 dB). A channel nearer Nyquist than this would decode another
/// transmitter of the same system during its own hang time or a fade.
///
/// The channel filter itself needs far less: it is more than 90 dB down
/// 25 kHz past a channel's edge at every supported rate (see the tests).
pub const NYQUIST_GUARD_MEASURED_HZ: f64 = 250_000.0;

/// Sample rate [`NYQUIST_GUARD_MEASURED_HZ`] was measured at, in hertz.
pub const NYQUIST_GUARD_MEASURED_RATE: f64 = 2_400_000.0;

/// Margin between a channel's edge and the Nyquist edge ±Fs/2 at
/// `sample_rate` hertz, in hertz: [`NYQUIST_GUARD_MEASURED_HZ`] scaled
/// with the rate, on the assumption that a source's anti-alias filter
/// scales with it; only 2.4 MS/s has been measured. The guard applies to
/// every source, which has no other measured alias limit; with an
/// SDRplay's default filter it is the nearer edge at 6 MS/s and above.
pub fn nyquist_guard_hz(sample_rate: u32) -> f64 {
    f64::from(sample_rate) * NYQUIST_GUARD_MEASURED_HZ / NYQUIST_GUARD_MEASURED_RATE
}

/// Fraction of the sample rate taken as the analog passband of a live
/// radio that reports no filter bandwidth: the 80% the channel manager
/// applied to every source before #168, which is known to work.
const UNKNOWN_PASSBAND_FRACTION: f64 = 0.8;

/// SoapySDR driver key of RTL-SDR dongles (SoapyRTLSDR), compared
/// ignoring case.
const RTLSDR_DRIVER_KEY: &str = "rtlsdr";

/// Distance from the tuned centre inside which the zero-IF DC spike can
/// hurt a channel, in hertz.
pub const DC_GUARD_HZ: u64 = 12_500;

/// What a sample source knows of the analog filter in front of it.
///
/// Serialized in a `--record-iq` sidecar as `{"kind":"flat"}` or
/// `{"kind":"analog","bandwidth_hz":5000000}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Passband {
    /// No analog filter narrower than the sample rate: the band is usable
    /// up to its digital limit, [`nyquist_guard_hz`] inside ±Fs/2.
    /// RTL-SDR dongles (the OLD recording's noise floor is within 4 dB of
    /// the centre's out to ±1.2 MHz), and CF32 and U8 files, which are
    /// assumed to come from one. A CF32 file converted from an SDRplay
    /// WAV is a known gap: it is taken as flat although its tuner filter
    /// was narrower.
    Flat,
    /// An analog filter of this full bandwidth, in hertz, centred on the
    /// tuned frequency.
    Analog {
        /// Full (two-sided) bandwidth in hertz.
        bandwidth_hz: u64,
    },
}

impl Passband {
    /// The passband assumed for a live radio at `sample_rate` hertz that
    /// reports no filter bandwidth: [`UNKNOWN_PASSBAND_FRACTION`] of it.
    pub fn unknown(sample_rate: u32) -> Self {
        let bandwidth_hz = f64::from(sample_rate) * UNKNOWN_PASSBAND_FRACTION;
        Self::Analog {
            bandwidth_hz: bandwidth_hz as u64,
        }
    }

    /// The passband of a SoapySDR device whose driver key is `driver_key`
    /// and which reports an analog bandwidth of `bandwidth_hz` (0 or less
    /// when it reports none), streaming at `sample_rate` hertz.
    ///
    /// RTL-SDR dongles are [`Passband::Flat`]; any other device reporting
    /// a bandwidth gets it, and one reporting none [`Passband::unknown`].
    pub fn for_soapy(driver_key: &str, bandwidth_hz: f64, sample_rate: u32) -> Self {
        if driver_key.eq_ignore_ascii_case(RTLSDR_DRIVER_KEY) {
            Self::Flat
        } else if bandwidth_hz.is_finite() && bandwidth_hz >= 1.0 {
            Self::Analog {
                bandwidth_hz: bandwidth_hz.round() as u64,
            }
        } else {
            Self::unknown(sample_rate)
        }
    }
}

/// The channel offsets a capture can decode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UsableBand {
    /// Largest distance of a channel's edge from the centre, in hertz.
    edge_hz: f64,
}

impl UsableBand {
    /// The usable band of a capture at `sample_rate` hertz from a source
    /// with `passband`: a guard inside the nearer of the Nyquist edge and
    /// the analog passband's edge.
    pub fn new(sample_rate: u32, passband: Passband) -> Self {
        let digital_hz = f64::from(sample_rate) / 2.0 - nyquist_guard_hz(sample_rate);
        let edge_hz = match passband {
            Passband::Flat => digital_hz,
            Passband::Analog { bandwidth_hz } => {
                let analog_hz = bandwidth_hz as f64 / 2.0 - ANALOG_EDGE_GUARD_HZ;
                analog_hz.min(digital_hz)
            }
        };
        Self { edge_hz }
    }

    /// Whether the whole of a channel `offset_hz` hertz from the centre
    /// lies inside the band.
    pub fn contains(&self, offset_hz: f64) -> bool {
        offset_hz.abs() + CHANNEL_HALF_WIDTH_HZ <= self.edge_hz
    }

    /// The band's edge: the largest distance from the centre of any part
    /// of a channel inside it, in hertz.
    pub fn edge_hz(&self) -> f64 {
        self.edge_hz
    }

    /// The largest offset from the centre of a channel inside the band,
    /// in hertz.
    pub fn max_offset_hz(&self) -> f64 {
        self.edge_hz - CHANNEL_HALF_WIDTH_HZ
    }
}

/// Whether a channel at `channel_hz` sits on the zero-IF DC spike of a
/// radio tuned to `center_hz`.
pub fn near_dc(center_hz: u64, channel_hz: u64) -> bool {
    center_hz.abs_diff(channel_hz) < DC_GUARD_HZ
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::channelizer::Channelizer;
    use crate::params::ReceiverParams;
    use crate::sdr::sdrplay_config::TunerBandwidth;

    /// Every sample rate the decoders are tested at: RTL-SDR's 2.4 MS/s
    /// and the SDRplay rates that are multiples of 24 kHz.
    const RATES: [u32; 7] = [
        2_400_000, 2_880_000, 3_000_000, 4_800_000, 6_000_000, 7_200_000, 9_600_000,
    ];

    /// SRRCS centre used live and on the RUSH recording.
    const SRRCS_CENTER_HZ: u64 = 852_453_125;

    /// How far past a channel's edge the channel filter must be in its
    /// stopband, in hertz: far less than [`nyquist_guard_hz`], which the
    /// source's anti-alias filter sets.
    const CHANNEL_FILTER_GUARD_HZ: f64 = 25_000.0;

    /// Rejection the tests require of the channel filter from
    /// [`CHANNEL_FILTER_GUARD_HZ`] past a channel's edge outwards, in dB
    /// below its passband.
    const CHANNEL_FILTER_REJECTION_DB: f64 = 90.0;

    /// The largest channel offset `band` accepts, found by stepping in
    /// 1 Hz: checks `contains` and `max_offset_hz` agree.
    fn assert_edge(band: UsableBand, max_offset_hz: f64) {
        assert_eq!(band.max_offset_hz(), max_offset_hz);
        for sign in [1.0, -1.0] {
            assert!(band.contains(sign * max_offset_hz), "{max_offset_hz}");
            assert!(
                !band.contains(sign * (max_offset_hz + 1.0)),
                "{max_offset_hz}"
            );
        }
        assert!(band.contains(0.0));
    }

    #[test]
    fn a_flat_source_is_usable_to_a_guard_inside_nyquist() {
        for rate in RATES {
            let band = UsableBand::new(rate, Passband::Flat);
            let expected = f64::from(rate) / 2.0 - nyquist_guard_hz(rate) - CHANNEL_HALF_WIDTH_HZ;
            assert_edge(band, expected);
        }
        // RTL-SDR at 2.4 MS/s: 943.75 kHz, where 80% of the band gave
        // 960 kHz.
        assert_edge(UsableBand::new(2_400_000, Passband::Flat), 943_750.0);
    }

    #[test]
    fn a_flat_source_skips_channels_that_hear_measured_aliases() {
        // OLD (RTL-SDR, 2.4 MS/s): a channel at offset -(1.2 MHz - d)
        // hears the SRRCS channel d past +1.2 MHz. Its image was measured
        // 20 dB over the floor at d = 62.5 kHz and 6.6 dB over at
        // 162.5 kHz, and at the floor at 250 and 350 kHz.
        const RATE: u32 = 2_400_000;
        let band = UsableBand::new(RATE, Passband::Flat);
        let nyquist_hz = f64::from(RATE) / 2.0;
        for d in [62_500.0, 162_500.0] {
            assert!(!band.contains(d - nyquist_hz), "{d}");
            assert!(!band.contains(nyquist_hz - d), "{d}");
        }
        assert!(band.contains(350_000.0 - nyquist_hz));
        // OLD's band-edge SRRCS channels 851.2625, 851.325 and 851.3875
        // MHz hear 853.6625, 853.725 and 853.7875 MHz, 112.5 to 237.5 kHz
        // past Nyquist; 851.4375 MHz is the outermost one kept.
        for offset_hz in [-1_087_500.0, -1_025_000.0, -962_500.0] {
            assert!(!band.contains(offset_hz), "{offset_hz}");
        }
        assert!(band.contains(-912_500.0));
    }

    #[test]
    fn the_nearer_of_the_sdrplay_filter_and_nyquist_bounds_the_band() {
        // (rate, default tuner filter, largest channel offset)
        let cases = [
            (2_400_000, 1_536_000, 736_750.0),
            (2_880_000, 1_536_000, 736_750.0),
            (3_000_000, 1_536_000, 736_750.0),
            (4_800_000, 1_536_000, 736_750.0),
            // From 6 MS/s the Nyquist guard is the nearer edge.
            (6_000_000, 5_000_000, 2_368_750.0),
            (7_200_000, 6_000_000, 2_843_750.0),
            (9_600_000, 8_000_000, 3_793_750.0),
        ];
        for (rate, bandwidth_hz, max_offset_hz) in cases {
            let passband = TunerBandwidth::default_for(rate).passband();
            assert_eq!(passband, Passband::Analog { bandwidth_hz }, "{rate}");
            assert_edge(UsableBand::new(rate, passband), max_offset_hz);
        }
    }

    #[test]
    fn an_analog_filter_wider_than_the_rate_leaves_the_nyquist_limit() {
        let band = UsableBand::new(
            2_400_000,
            Passband::Analog {
                bandwidth_hz: 8_000_000,
            },
        );
        assert_eq!(band, UsableBand::new(2_400_000, Passband::Flat));
    }

    #[test]
    fn soapy_devices_report_their_passband() {
        let rate = 2_400_000;
        assert_eq!(Passband::for_soapy("RTLSDR", 0.0, rate), Passband::Flat);
        assert_eq!(Passband::for_soapy("rtlsdr", 1.5e6, rate), Passband::Flat);
        assert_eq!(
            Passband::for_soapy("SDRplay", 1_536_000.0, rate),
            Passband::Analog {
                bandwidth_hz: 1_536_000
            }
        );
        assert_eq!(
            Passband::for_soapy("airspy", 0.0, rate),
            Passband::Analog {
                bandwidth_hz: 1_920_000
            }
        );
        assert_eq!(
            Passband::for_soapy("hackrf", f64::NAN, rate),
            Passband::unknown(rate)
        );
    }

    #[test]
    fn an_unknown_radio_keeps_most_of_the_old_80_percent() {
        // 0.4 × 2.4 MHz less the guard and half a channel.
        let band = UsableBand::new(2_400_000, Passband::unknown(2_400_000));
        assert_edge(band, 928_750.0);
    }

    /// The channel filter's response at `offset_hz` from its centre, in
    /// dB relative to 0 Hz: the DTFT of its taps at the input rate.
    fn channel_filter_db(prototype: &[f32], sample_rate: u32, offset_hz: f64) -> f64 {
        let step = std::f64::consts::TAU * offset_hz / f64::from(sample_rate);
        let (mut re, mut im, mut dc) = (0.0, 0.0, 0.0);
        for (n, &tap) in prototype.iter().enumerate() {
            let tap = f64::from(tap);
            re += tap * (step * n as f64).cos();
            im -= tap * (step * n as f64).sin();
            dc += tap;
        }
        20.0 * (re.hypot(im) / dc.abs()).log10()
    }

    /// Offsets from a channel's centre at which the stopband is checked,
    /// in hertz: from [`CHANNEL_FILTER_GUARD_HZ`] past its edge out past
    /// the 240 kHz images of the 2.4 MS/s cascade, every 500 Hz.
    fn stopband_offsets() -> impl Iterator<Item = f64> {
        const STEP_HZ: f64 = 500.0;
        const LAST_HZ: f64 = 300_000.0;
        let first_hz = CHANNEL_HALF_WIDTH_HZ + CHANNEL_FILTER_GUARD_HZ;
        let steps = ((LAST_HZ - first_hz) / STEP_HZ) as usize;
        (0..=steps).map(move |step| first_hz + step as f64 * STEP_HZ)
    }

    #[test]
    fn the_channel_filter_rejects_the_band_25_khz_past_a_channel() {
        let decimation = ReceiverParams::production().decimation;
        for rate in RATES {
            let channelizer = Channelizer::new(rate, &decimation).unwrap();
            let prototype = channelizer.prototype();
            for offset_hz in stopband_offsets() {
                let response_db = channel_filter_db(prototype, rate, offset_hz);
                assert!(
                    response_db < -CHANNEL_FILTER_REJECTION_DB,
                    "{rate} S/s: {response_db:.1} dB at {offset_hz} Hz"
                );
            }
        }
    }

    #[test]
    fn near_dc_guard() {
        assert!(near_dc(852_350_000, 852_350_000));
        assert!(near_dc(852_350_000, 852_362_499));
        assert!(!near_dc(852_350_000, 852_362_500));
        assert!(!near_dc(SRRCS_CENTER_HZ, 852_350_000));
    }
}
