//! Where in a capture a channel can be decoded (#168).
//!
//! A channel is decoded only when all of it, ±6.25 kHz around its centre,
//! lies inside the source's usable band, a guard away from the band's
//! edge. Two edges bound that band, and the nearer one counts:
//!
//! - **Digital (Nyquist).** Complex samples at Fs hold ±Fs/2. The
//!   channelizer wraps its bins around Fs/2, so a channel filter reaching
//!   past it picks up the opposite edge of the band, where the source's
//!   own anti-alias filter has folded in what lay beyond. Every source
//!   has this edge.
//! - **Analog.** A tuner filter narrower than the sample rate (the
//!   SDRplay's 1.536 MHz filter at 2.4 to 4.8 MS/s) leaves the band
//!   beyond its passband attenuated, with gain and group delay that are
//!   not flat. A channel there decodes badly, and that looks like a DSP
//!   problem.
//!
//! What each source knows of its analog filter is a [`Passband`]; the
//! channel manager and the control channel follower turn it into a
//! [`UsableBand`] for the capture's sample rate.

use crate::p25::consts::CHANNEL_BANDWIDTH_HZ;

/// Half a P25 channel in hertz: a channel at offset f occupies f ± this
/// (12.5 kHz channels, TIA-102.BAAA-B).
pub const CHANNEL_HALF_WIDTH_HZ: f64 = CHANNEL_BANDWIDTH_HZ as f64 / 2.0;

/// Margin between a channel's edge and the edge of an analog passband,
/// in hertz.
///
/// Measured on the RUSH1M recording (RSPdx, 5 MHz tuner filter at
/// 6 MS/s): the noise floor is within 0.3 dB of the centre's at
/// ±2.48 MHz and 2.6 dB down at ±2.58 MHz, so the filter is flat to its
/// nominal edge and 25 kHz inside it is clear of the skirt.
pub const ANALOG_EDGE_GUARD_HZ: f64 = 25_000.0;

/// Margin between a channel's edge and the Nyquist edge ±Fs/2, in hertz.
///
/// The channel filter (the decimation cascade) is more than 100 dB down
/// from 25 kHz beyond a channel's edge at every supported rate (see the
/// tests), so it takes in nothing from the folded opposite edge of the
/// band. What remains is the source's own anti-alias filter near Fs/2,
/// which the same 25 kHz keeps clear of, as the analog guard does.
pub const NYQUIST_EDGE_GUARD_HZ: f64 = 25_000.0;

/// Rejection of the channel filter from [`NYQUIST_EDGE_GUARD_HZ`] beyond
/// a channel's edge outwards, in dB below its passband, that the tests
/// require.
#[cfg(test)]
const NYQUIST_GUARD_REJECTION_DB: f64 = 90.0;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Passband {
    /// No analog filter narrower than the sample rate: the band is usable
    /// up to its digital limit. Files, whose filter is not recorded, and
    /// RTL-SDR dongles: the OLD recording (RTL-SDR at 2.4 MS/s) is flat
    /// to within 4 dB out to ±1.2 MHz, and channels 1.09 MHz from its
    /// centre decode clean.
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
        let digital_hz = f64::from(sample_rate) / 2.0 - NYQUIST_EDGE_GUARD_HZ;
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
            let expected = f64::from(rate) / 2.0 - NYQUIST_EDGE_GUARD_HZ - CHANNEL_HALF_WIDTH_HZ;
            assert_edge(band, expected);
        }
        // RTL-SDR at 2.4 MS/s: 1.16875 MHz, where 80% of the band gave
        // 0.96 MHz.
        assert_edge(UsableBand::new(2_400_000, Passband::Flat), 1_168_750.0);
    }

    #[test]
    fn the_sdrplay_default_filter_bounds_the_band() {
        // (rate, default tuner filter, largest channel offset)
        let cases = [
            (2_400_000, 1_536_000, 736_750.0),
            (2_880_000, 1_536_000, 736_750.0),
            (3_000_000, 1_536_000, 736_750.0),
            (4_800_000, 1_536_000, 736_750.0),
            (6_000_000, 5_000_000, 2_468_750.0),
            (7_200_000, 6_000_000, 2_968_750.0),
            (9_600_000, 8_000_000, 3_968_750.0),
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
    /// in hertz: from the guard's far side out past the 240 kHz images of
    /// the 2.4 MS/s cascade, every 500 Hz.
    fn stopband_offsets() -> impl Iterator<Item = f64> {
        const STEP_HZ: f64 = 500.0;
        const LAST_HZ: f64 = 300_000.0;
        let first_hz = CHANNEL_HALF_WIDTH_HZ + NYQUIST_EDGE_GUARD_HZ;
        let steps = ((LAST_HZ - first_hz) / STEP_HZ) as usize;
        (0..=steps).map(move |step| first_hz + step as f64 * STEP_HZ)
    }

    #[test]
    fn the_nyquist_guard_puts_the_channel_filter_in_its_stopband() {
        let decimation = ReceiverParams::production().decimation;
        for rate in RATES {
            let channelizer = Channelizer::new(rate, &decimation).unwrap();
            let prototype = channelizer.prototype();
            for offset_hz in stopband_offsets() {
                let response_db = channel_filter_db(prototype, rate, offset_hz);
                assert!(
                    response_db < -NYQUIST_GUARD_REJECTION_DB,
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
