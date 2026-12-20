//! SDRplay settings: CLI flags, validation and device selection.
//!
//! Everything here is plain Rust with no FFI, so it builds and is tested
//! with or without the `sdrplay` feature. The values follow the SDRplay
//! API 3.15 specification for the RSPdx and RSPdx-R2.

use super::error::SdrError;
use super::iq_sidecar::{GainSettings, RadioDescription};
use super::passband::Passband;

/// Hertz in a kilohertz.
const HZ_PER_KHZ: u64 = 1_000;

/// Lowest sample rate the native source accepts, in hertz.
///
/// Below 2 MS/s the RSP needs its own decimation, which v1 does not use.
pub const MIN_SAMPLE_RATE_HZ: u32 = 2_000_000;

/// Highest sample rate the native source accepts, in hertz.
pub const MAX_SAMPLE_RATE_HZ: u32 = 10_000_000;

/// Lowest tunable frequency of the RSPdx, in hertz (1 kHz).
pub const MIN_FREQUENCY_HZ: u64 = 1_000;

/// Highest tunable frequency of the RSPdx, in hertz (2 GHz).
pub const MAX_FREQUENCY_HZ: u64 = 2_000_000_000;

/// Fraction of the sample rate the default tuner filter may fill.
///
/// 6 MS/s gives a 5 MHz filter and 2.4 MS/s gives 1.536 MHz.
pub const BANDWIDTH_FILL_FRACTION: f64 = 0.85;

/// Smallest IF gain reduction in dB (`sdrplay_api_NORMAL_MIN_GR`).
pub const MIN_IF_GAIN_REDUCTION_DB: u8 = 20;

/// Largest IF gain reduction in dB (`MAX_BB_GR`).
pub const MAX_IF_GAIN_REDUCTION_DB: u8 = 59;

/// Default IF gain reduction in dB.
pub const DEFAULT_IF_GAIN_REDUCTION_DB: u8 = 40;

/// Default LNA state (0 is the most gain).
pub const DEFAULT_LNA_STATE: u8 = 5;

/// AGC set point used with `--auto-gain`, in dBFS.
///
/// The API allows -72 to -20 dBFS below 8.064 MS/s.
pub const AGC_SET_POINT_DBFS: i32 = -30;

/// `hwVer` of the RSPdx (`SDRPLAY_RSPdx_ID`).
pub const HW_VERSION_RSPDX: u8 = 4;

/// `hwVer` of the RSPdx-R2 (`SDRPLAY_RSPdxR2_ID`).
pub const HW_VERSION_RSPDX_R2: u8 = 7;

/// `--device` value that selects the native SDRplay source.
pub const SDRPLAY_DRIVER: &str = "sdrplay";

/// Number of RSPdx LNA states per frequency band (API spec section 5).
///
/// Each entry is `(upper band edge in Hz, exclusive; number of states)`.
const RSPDX_LNA_STATES_BY_BAND: [(u64, u8); 7] = [
    (12_000_000, 19),
    (50_000_000, 20),
    (60_000_000, 25),
    (250_000_000, 27),
    (420_000_000, 28),
    (1_000_000_000, 21),
    (MAX_FREQUENCY_HZ + 1, 19),
];

/// Tuner (IF) filter bandwidth, `sdrplay_api_Bw_MHzT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunerBandwidth {
    /// 200 kHz.
    Khz200,
    /// 300 kHz.
    Khz300,
    /// 600 kHz.
    Khz600,
    /// 1.536 MHz.
    Khz1536,
    /// 5 MHz.
    Khz5000,
    /// 6 MHz.
    Khz6000,
    /// 7 MHz.
    Khz7000,
    /// 8 MHz.
    Khz8000,
}

impl TunerBandwidth {
    /// Every bandwidth, narrowest first.
    pub const ALL: [TunerBandwidth; 8] = [
        Self::Khz200,
        Self::Khz300,
        Self::Khz600,
        Self::Khz1536,
        Self::Khz5000,
        Self::Khz6000,
        Self::Khz7000,
        Self::Khz8000,
    ];

    /// Bandwidth in kHz, which is also the `sdrplay_api_Bw_MHzT` value.
    pub fn khz(self) -> u32 {
        match self {
            Self::Khz200 => 200,
            Self::Khz300 => 300,
            Self::Khz600 => 600,
            Self::Khz1536 => 1536,
            Self::Khz5000 => 5000,
            Self::Khz6000 => 6000,
            Self::Khz7000 => 7000,
            Self::Khz8000 => 8000,
        }
    }

    /// The analog passband this filter gives the stream.
    pub fn passband(self) -> Passband {
        Passband::Analog {
            bandwidth_hz: u64::from(self.khz()) * HZ_PER_KHZ,
        }
    }

    /// Look up a bandwidth by its kHz value.
    pub fn from_khz(khz: u32) -> Result<Self, SdrError> {
        Self::ALL
            .into_iter()
            .find(|bandwidth| bandwidth.khz() == khz)
            .ok_or_else(|| SdrError::SdrplaySetting {
                setting: "--bandwidth",
                detail: format!(
                    "{khz} kHz is not a tuner bandwidth; use one of \
                     200, 300, 600, 1536, 5000, 6000, 7000, 8000"
                ),
            })
    }

    /// The widest bandwidth that fits in [`BANDWIDTH_FILL_FRACTION`] of
    /// the sample rate (in hertz), or the narrowest one if none fits.
    pub fn default_for(sample_rate_hz: u32) -> Self {
        let limit_khz = sample_rate_hz as f64 * BANDWIDTH_FILL_FRACTION / 1000.0;
        Self::ALL
            .into_iter()
            .rev()
            .find(|bandwidth| bandwidth.khz() as f64 <= limit_khz)
            .unwrap_or(Self::Khz200)
    }
}

/// RSPdx antenna port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Antenna {
    /// Antenna A (`sdrplay_api_RspDx_ANTENNA_A`).
    A,
    /// Antenna B.
    B,
    /// Antenna C.
    C,
}

impl Antenna {
    /// Parse `A`, `B`, `C` or the SoapySDR-style `Antenna A`, ignoring case.
    pub fn parse(text: &str) -> Result<Self, SdrError> {
        let trimmed = text.trim();
        let port = trimmed
            .get(..8)
            .filter(|prefix| prefix.eq_ignore_ascii_case("antenna "))
            .map_or(trimmed, |_| trimmed[8..].trim());
        match port.to_ascii_uppercase().as_str() {
            "A" => Ok(Self::A),
            "B" => Ok(Self::B),
            "C" => Ok(Self::C),
            _ => Err(SdrError::SdrplaySetting {
                setting: "--antenna",
                detail: format!("'{text}' is not an RSPdx port; use A, B or C"),
            }),
        }
    }

    /// The `sdrplay_api_RspDx_AntennaSelectT` value.
    pub fn api_value(self) -> i32 {
        match self {
            Self::A => 0,
            Self::B => 1,
            Self::C => 2,
        }
    }
}

/// RSPdx LNA state: 0 is the most gain, higher states attenuate more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LnaState(u8);

impl LnaState {
    /// Validate an LNA state against the band that `frequency_hz` is in.
    pub fn new(state: u8, frequency_hz: u64) -> Result<Self, SdrError> {
        let count = lna_state_count(frequency_hz)?;
        if state < count {
            Ok(Self(state))
        } else {
            Err(SdrError::SdrplaySetting {
                setting: "--lna-state",
                detail: format!(
                    "{state} is out of range at {frequency_hz} Hz; the RSPdx allows 0 to {}",
                    count - 1
                ),
            })
        }
    }

    /// The raw state number.
    pub fn value(self) -> u8 {
        self.0
    }
}

/// Number of RSPdx LNA states at `frequency_hz`.
fn lna_state_count(frequency_hz: u64) -> Result<u8, SdrError> {
    if !(MIN_FREQUENCY_HZ..=MAX_FREQUENCY_HZ).contains(&frequency_hz) {
        return Err(SdrError::SdrplaySetting {
            setting: "frequency",
            detail: format!(
                "{frequency_hz} Hz is outside the RSPdx range \
                 {MIN_FREQUENCY_HZ} to {MAX_FREQUENCY_HZ} Hz"
            ),
        });
    }
    let (_, count) = RSPDX_LNA_STATES_BY_BAND
        .into_iter()
        .find(|&(upper_edge_hz, _)| frequency_hz < upper_edge_hz)
        .unwrap_or(RSPDX_LNA_STATES_BY_BAND[RSPDX_LNA_STATES_BY_BAND.len() - 1]);
    Ok(count)
}

/// IF (baseband) gain reduction in dB, 20 to 59.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IfGainReduction(u8);

impl IfGainReduction {
    /// Validate a gain reduction in dB.
    pub fn new(decibels: u8) -> Result<Self, SdrError> {
        if (MIN_IF_GAIN_REDUCTION_DB..=MAX_IF_GAIN_REDUCTION_DB).contains(&decibels) {
            Ok(Self(decibels))
        } else {
            Err(SdrError::SdrplaySetting {
                setting: "--if-gain-reduction",
                detail: format!(
                    "{decibels} dB is out of range; use {MIN_IF_GAIN_REDUCTION_DB} \
                     to {MAX_IF_GAIN_REDUCTION_DB}"
                ),
            })
        }
    }

    /// Gain reduction in dB.
    pub fn decibels(self) -> u8 {
        self.0
    }
}

/// Hardware AGC mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgcMode {
    /// AGC off: the LNA state and IF gain reduction stay fixed.
    Disabled,
    /// 5 Hz AGC loop with set point [`AGC_SET_POINT_DBFS`].
    FiveHz,
}

/// Validated settings for one SDRplay stream.
#[derive(Debug, Clone, PartialEq)]
pub struct SdrplayConfig {
    /// Serial number to open, or `None` for the first supported device.
    pub serial: Option<String>,
    /// Tuned centre frequency in hertz.
    pub center_frequency_hz: u64,
    /// Sample rate in hertz.
    pub sample_rate_hz: u32,
    /// Tuner filter bandwidth.
    pub bandwidth: TunerBandwidth,
    /// LNA state.
    pub lna_state: LnaState,
    /// IF gain reduction.
    pub if_gain_reduction: IfGainReduction,
    /// Hardware AGC mode.
    pub agc: AgcMode,
    /// Antenna port.
    pub antenna: Antenna,
    /// Reference oscillator correction in parts per million.
    pub ppm: f64,
    /// Sample ring depth in milliseconds.
    pub buffer_ms: u32,
}

impl SdrplayConfig {
    /// What the radio is set to, for an IQ recording's sidecar, with
    /// `model` from the device's `hwVer`. Leaves out the serial number.
    pub fn radio_description(&self, model: &str) -> RadioDescription {
        let antenna = match self.antenna {
            Antenna::A => "A",
            Antenna::B => "B",
            Antenna::C => "C",
        };
        RadioDescription {
            center_frequency_hz: self.center_frequency_hz,
            sample_rate_hz: self.sample_rate_hz,
            driver: SDRPLAY_DRIVER_NAME.into(),
            model: Some(model.into()),
            antenna: Some(antenna.into()),
            ppm: Some(self.ppm),
            gain: GainSettings::Sdrplay {
                lna_state: self.lna_state.value(),
                if_gain_reduction_db: self.if_gain_reduction.decibels(),
                agc: self.agc != AgcMode::Disabled,
                bandwidth_khz: self.bandwidth.khz(),
            },
            passband: self.bandwidth.passband(),
            device_center_frequency_hz: None,
            device_sample_rate_hz: None,
        }
    }
}

/// Driver name the native source puts in a recording's sidecar.
pub const SDRPLAY_DRIVER_NAME: &str = "sdrplay_api";

/// Unvalidated SDRplay settings, as they come from the CLI.
#[derive(Debug, Clone, Default)]
pub struct SdrplayOptions {
    /// Serial number from `--device driver=sdrplay,serial=X`.
    pub serial: Option<String>,
    /// Frequency to tune, in hertz.
    pub center_frequency_hz: u64,
    /// Sample rate in hertz.
    pub sample_rate_hz: u32,
    /// `--bandwidth` in kHz.
    pub bandwidth_khz: Option<u32>,
    /// `--lna-state`.
    pub lna_state: Option<u8>,
    /// `--if-gain-reduction` in dB.
    pub if_gain_reduction_db: Option<u8>,
    /// `--auto-gain`.
    pub auto_gain: bool,
    /// `--antenna`.
    pub antenna: Option<String>,
    /// `--ppm`.
    pub ppm: Option<f64>,
    /// `--buffer-ms`.
    pub buffer_ms: u32,
}

impl SdrplayOptions {
    /// Check every value and fill in the defaults.
    pub fn validate(self) -> Result<SdrplayConfig, SdrError> {
        let sample_rate_hz = validate_sample_rate(self.sample_rate_hz)?;
        let lna_state = LnaState::new(
            self.lna_state.unwrap_or(DEFAULT_LNA_STATE),
            self.center_frequency_hz,
        )?;
        let bandwidth = match self.bandwidth_khz {
            Some(khz) => TunerBandwidth::from_khz(khz)?,
            None => TunerBandwidth::default_for(sample_rate_hz),
        };
        let if_gain_reduction = IfGainReduction::new(
            self.if_gain_reduction_db
                .unwrap_or(DEFAULT_IF_GAIN_REDUCTION_DB),
        )?;
        let antenna = self
            .antenna
            .as_deref()
            .map_or(Ok(Antenna::A), Antenna::parse)?;
        let ppm = self.ppm.unwrap_or(0.0);
        if !ppm.is_finite() {
            return Err(SdrError::SdrplaySetting {
                setting: "--ppm",
                detail: format!("{ppm} is not a finite number"),
            });
        }
        Ok(SdrplayConfig {
            serial: self.serial,
            center_frequency_hz: self.center_frequency_hz,
            sample_rate_hz,
            bandwidth,
            lna_state,
            if_gain_reduction,
            agc: if self.auto_gain {
                AgcMode::FiveHz
            } else {
                AgcMode::Disabled
            },
            antenna,
            ppm,
            buffer_ms: self.buffer_ms.max(1),
        })
    }
}

/// Check the sample rate is within the native source's range.
fn validate_sample_rate(sample_rate_hz: u32) -> Result<u32, SdrError> {
    if (MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&sample_rate_hz) {
        Ok(sample_rate_hz)
    } else {
        Err(SdrError::SdrplaySetting {
            setting: "--sample-rate",
            detail: format!(
                "{sample_rate_hz} Hz is out of range; use {MIN_SAMPLE_RATE_HZ} \
                 to {MAX_SAMPLE_RATE_HZ} Hz (6000000 recommended)"
            ),
        })
    }
}

/// SDRplay-only CLI flags, shared by `p25 cc`, `p25 trunk` and `p25 find`.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct SdrplayArgs {
    /// SDRplay LNA state; 0 is the most gain (0-20 at 420-1000 MHz).
    /// Default 5. Only with --device sdrplay.
    #[arg(long, value_name = "N")]
    pub lna_state: Option<u8>,

    /// SDRplay IF gain reduction in dB, 20-59. Default 40. Only with
    /// --device sdrplay.
    #[arg(long, value_name = "DB")]
    pub if_gain_reduction: Option<u8>,

    /// SDRplay tuner filter bandwidth in kHz: 200, 300, 600, 1536, 5000,
    /// 6000, 7000 or 8000. Default: the widest within 85% of the sample
    /// rate. Only with --device sdrplay.
    #[arg(long, value_name = "KHZ")]
    pub bandwidth: Option<u32>,

    /// SDRplay frequency correction in parts per million. Default 0.
    /// Only with --device sdrplay.
    #[arg(long, value_name = "PPM", allow_negative_numbers = true)]
    pub ppm: Option<f64>,
}

impl SdrplayArgs {
    /// Every SDRplay-only flag with its value as given, `None` if it was
    /// not: the one list of them, in their order on the command line.
    fn flags(&self) -> [(&'static str, Option<String>); 4] {
        [
            ("--lna-state", self.lna_state.map(|v| v.to_string())),
            (
                "--if-gain-reduction",
                self.if_gain_reduction.map(|v| v.to_string()),
            ),
            ("--bandwidth", self.bandwidth.map(|v| v.to_string())),
            ("--ppm", self.ppm.map(|v| v.to_string())),
        ]
    }

    /// Name of the first SDRplay-only flag that was given, if any.
    pub fn first_flag_used(&self) -> Option<&'static str> {
        self.flags()
            .into_iter()
            .find_map(|(flag, value)| value.is_some().then_some(flag))
    }

    /// The SDRplay-only flags that were given, as command-line words
    /// (`--lna-state 4 --ppm -0.5`), to repeat them in another command.
    pub fn to_arguments(&self) -> Vec<String> {
        self.flags()
            .into_iter()
            .filter_map(|(flag, value)| value.map(|value| [flag.to_string(), value]))
            .flatten()
            .collect()
    }

    /// Fail if any SDRplay-only flag was given for another kind of input.
    ///
    /// `input` names what is in use instead, e.g. "file input".
    pub fn reject_for(&self, input: &str) -> Result<(), SdrError> {
        match self.first_flag_used() {
            None => Ok(()),
            Some(flag) => Err(SdrError::SdrplaySetting {
                setting: flag,
                detail: format!(
                    "only valid with the native SDRplay source (--device sdrplay), \
                     not with {input}"
                ),
            }),
        }
    }
}

/// Where a `--device` argument goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceRoute {
    /// The native SDRplay source, optionally a specific serial number.
    Sdrplay {
        /// Requested serial number.
        serial: Option<String>,
    },
    /// SoapySDR, with these device arguments.
    Soapy(String),
}

/// Decide which source handles a `--device` argument.
///
/// `sdrplay`, `driver=sdrplay` and `driver=sdrplay,serial=X` go to the
/// native source when `native_built` is true. Anything else, or any of
/// those without native support, goes to SoapySDR (a bare `sdrplay`
/// becomes `driver=sdrplay`).
pub fn route_device(device_args: &str, native_built: bool) -> DeviceRoute {
    let trimmed = device_args.trim();
    if trimmed.eq_ignore_ascii_case(SDRPLAY_DRIVER) {
        return if native_built {
            DeviceRoute::Sdrplay { serial: None }
        } else {
            DeviceRoute::Soapy(format!("driver={SDRPLAY_DRIVER}"))
        };
    }
    match parse_sdrplay_args(trimmed) {
        Some(serial) if native_built => DeviceRoute::Sdrplay { serial },
        _ => DeviceRoute::Soapy(trimmed.to_string()),
    }
}

/// Parse `driver=sdrplay[,serial=X]` in any order. Returns the serial
/// (or `None`) on a match, and `None` for anything else.
#[allow(clippy::option_option)]
fn parse_sdrplay_args(args: &str) -> Option<Option<String>> {
    let mut driver_is_sdrplay = false;
    let mut serial = None;
    for pair in args.split(',') {
        let (key, value) = pair.split_once('=')?;
        match key.trim() {
            "driver" if value.trim().eq_ignore_ascii_case(SDRPLAY_DRIVER) => {
                driver_is_sdrplay = true;
            }
            "serial" if !value.trim().is_empty() => serial = Some(value.trim().to_string()),
            _ => return None,
        }
    }
    driver_is_sdrplay.then_some(serial)
}

/// One SDRplay device as reported by `sdrplay_api_GetDevices`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Serial number.
    pub serial: String,
    /// Hardware version (`hwVer`).
    pub hardware_version: u8,
}

impl DeviceInfo {
    /// Whether trunker can drive this model.
    pub fn is_supported(&self) -> bool {
        matches!(
            self.hardware_version,
            HW_VERSION_RSPDX | HW_VERSION_RSPDX_R2
        )
    }

    /// One `p25 devices` line for this device.
    pub fn listing_line(&self) -> String {
        format!(
            "sdrplay  {} (hwVer {})  serial={}  --device driver=sdrplay,serial={}",
            model_name(self.hardware_version),
            self.hardware_version,
            self.serial,
            self.serial
        )
    }
}

/// Model name for an SDRplay `hwVer`.
pub fn model_name(hardware_version: u8) -> &'static str {
    match hardware_version {
        1 => "RSP1",
        2 => "RSP2",
        3 => "RSPduo",
        HW_VERSION_RSPDX => "RSPdx",
        6 => "RSP1B",
        HW_VERSION_RSPDX_R2 => "RSPdx-R2",
        255 => "RSP1A",
        _ => "unknown RSP",
    }
}

/// Pick the device to open: the one with `serial`, or the first device.
///
/// The chosen device must be a supported model.
pub fn choose_device(devices: &[DeviceInfo], serial: Option<&str>) -> Result<usize, SdrError> {
    let index = match serial {
        Some(wanted) => devices.iter().position(|device| device.serial == wanted),
        None => (!devices.is_empty()).then_some(0),
    };
    let Some(index) = index else {
        return Err(SdrError::SdrplayDeviceNotFound {
            wanted: serial.map_or_else(String::new, |s| format!(" with serial {s}")),
            available: devices
                .iter()
                .map(|device| device.serial.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        });
    };
    let device = &devices[index];
    if !device.is_supported() {
        return Err(SdrError::SdrplayUnsupportedModel {
            serial: device.serial.clone(),
            hardware_version: device.hardware_version,
        });
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRRCS_CENTER_HZ: u64 = 852_453_125;

    fn options() -> SdrplayOptions {
        SdrplayOptions {
            center_frequency_hz: SRRCS_CENTER_HZ,
            sample_rate_hz: 6_000_000,
            buffer_ms: 500,
            ..SdrplayOptions::default()
        }
    }

    #[test]
    fn defaults_follow_profile_a() {
        let config = options().validate().unwrap();
        assert_eq!(config.sample_rate_hz, 6_000_000);
        assert_eq!(config.bandwidth, TunerBandwidth::Khz5000);
        assert_eq!(config.lna_state.value(), DEFAULT_LNA_STATE);
        assert_eq!(
            config.if_gain_reduction.decibels(),
            DEFAULT_IF_GAIN_REDUCTION_DB
        );
        assert_eq!(config.agc, AgcMode::Disabled);
        assert_eq!(config.antenna, Antenna::A);
        assert_eq!(config.ppm, 0.0);
        assert_eq!(config.serial, None);
    }

    #[test]
    fn radio_description_has_the_resolved_settings_and_no_serial() {
        let config = SdrplayOptions {
            serial: Some("SECRET123".into()),
            antenna: Some("B".into()),
            ..options()
        }
        .validate()
        .unwrap();
        let radio = config.radio_description("RSPdx-R2");
        assert_eq!(radio.center_frequency_hz, SRRCS_CENTER_HZ);
        assert_eq!(radio.sample_rate_hz, 6_000_000);
        assert_eq!(radio.driver, SDRPLAY_DRIVER_NAME);
        assert_eq!(radio.model.as_deref(), Some("RSPdx-R2"));
        assert_eq!(radio.antenna.as_deref(), Some("B"));
        assert_eq!(radio.ppm, Some(0.0));
        assert_eq!(
            radio.gain,
            GainSettings::Sdrplay {
                lna_state: DEFAULT_LNA_STATE,
                if_gain_reduction_db: DEFAULT_IF_GAIN_REDUCTION_DB,
                agc: false,
                bandwidth_khz: 5000,
            }
        );
        assert_eq!(
            radio.passband,
            Passband::Analog {
                bandwidth_hz: 5_000_000
            }
        );
        let json = serde_json::to_string(&radio).unwrap();
        assert!(!json.contains("SECRET123"), "{json}");
    }

    #[test]
    fn auto_gain_selects_five_hz_agc() {
        let config = SdrplayOptions {
            auto_gain: true,
            ..options()
        }
        .validate()
        .unwrap();
        assert_eq!(config.agc, AgcMode::FiveHz);
    }

    #[test]
    fn explicit_values_are_kept() {
        let config = SdrplayOptions {
            serial: Some("ABC".into()),
            bandwidth_khz: Some(1536),
            lna_state: Some(9),
            if_gain_reduction_db: Some(30),
            antenna: Some("Antenna C".into()),
            ppm: Some(-1.5),
            ..options()
        }
        .validate()
        .unwrap();
        assert_eq!(config.serial.as_deref(), Some("ABC"));
        assert_eq!(config.bandwidth, TunerBandwidth::Khz1536);
        assert_eq!(config.lna_state.value(), 9);
        assert_eq!(config.if_gain_reduction.decibels(), 30);
        assert_eq!(config.antenna, Antenna::C);
        assert_eq!(config.ppm, -1.5);
    }

    #[test]
    fn sample_rate_limits() {
        for rate in [MIN_SAMPLE_RATE_HZ, 2_400_000, MAX_SAMPLE_RATE_HZ] {
            let options = SdrplayOptions {
                sample_rate_hz: rate,
                ..options()
            };
            assert!(options.validate().is_ok(), "{rate} should be accepted");
        }
        for rate in [1_999_999, 10_000_001, 0] {
            let options = SdrplayOptions {
                sample_rate_hz: rate,
                ..options()
            };
            let err = options.validate().unwrap_err().to_string();
            assert!(err.contains("--sample-rate") && err.contains(&rate.to_string()));
        }
    }

    #[test]
    fn default_bandwidth_tracks_sample_rate() {
        assert_eq!(
            TunerBandwidth::default_for(6_000_000),
            TunerBandwidth::Khz5000
        );
        assert_eq!(
            TunerBandwidth::default_for(2_400_000),
            TunerBandwidth::Khz1536
        );
        assert_eq!(
            TunerBandwidth::default_for(10_000_000),
            TunerBandwidth::Khz8000
        );
        assert_eq!(
            TunerBandwidth::default_for(8_000_000),
            TunerBandwidth::Khz6000
        );
        assert_eq!(TunerBandwidth::default_for(100_000), TunerBandwidth::Khz200);
    }

    #[test]
    fn bandwidth_from_khz() {
        for bandwidth in TunerBandwidth::ALL {
            assert_eq!(
                TunerBandwidth::from_khz(bandwidth.khz()).unwrap(),
                bandwidth
            );
        }
        let err = TunerBandwidth::from_khz(2000).unwrap_err().to_string();
        assert!(err.contains("2000 kHz") && err.contains("1536"));
    }

    #[test]
    fn lna_range_at_852_mhz_is_0_to_20() {
        assert!(LnaState::new(0, 852_350_000).is_ok());
        assert!(LnaState::new(20, 852_350_000).is_ok());
        let err = LnaState::new(21, 852_350_000).unwrap_err().to_string();
        assert!(err.contains("--lna-state") && err.contains("0 to 20"));
    }

    #[test]
    fn lna_range_per_band() {
        assert_eq!(lna_state_count(5_000_000).unwrap(), 19);
        assert_eq!(lna_state_count(30_000_000).unwrap(), 20);
        assert_eq!(lna_state_count(55_000_000).unwrap(), 25);
        assert_eq!(lna_state_count(155_000_000).unwrap(), 27);
        assert_eq!(lna_state_count(250_000_000).unwrap(), 28);
        assert_eq!(lna_state_count(419_999_999).unwrap(), 28);
        assert_eq!(lna_state_count(420_000_000).unwrap(), 21);
        assert_eq!(lna_state_count(1_000_000_000).unwrap(), 19);
        assert_eq!(lna_state_count(MAX_FREQUENCY_HZ).unwrap(), 19);
    }

    #[test]
    fn lna_rejects_frequency_out_of_range() {
        let err = LnaState::new(0, MAX_FREQUENCY_HZ + 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains("outside the RSPdx range"));
        assert!(LnaState::new(0, 0).is_err());
    }

    #[test]
    fn if_gain_reduction_limits() {
        assert!(IfGainReduction::new(20).is_ok());
        assert!(IfGainReduction::new(59).is_ok());
        for bad in [19, 60] {
            let err = IfGainReduction::new(bad).unwrap_err().to_string();
            assert!(err.contains(&format!("{bad} dB")) && err.contains("20 to 59"));
        }
    }

    #[test]
    fn antenna_parse() {
        assert_eq!(Antenna::parse("A").unwrap(), Antenna::A);
        assert_eq!(Antenna::parse("b").unwrap(), Antenna::B);
        assert_eq!(Antenna::parse("Antenna C").unwrap(), Antenna::C);
        assert_eq!(Antenna::parse(" antenna a ").unwrap(), Antenna::A);
        assert_eq!(Antenna::A.api_value(), 0);
        assert_eq!(Antenna::B.api_value(), 1);
        assert_eq!(Antenna::C.api_value(), 2);
        for bad in ["D", "", "Antenna", "Antenna AB", "Hi-Z"] {
            assert!(Antenna::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn ppm_must_be_finite() {
        let err = SdrplayOptions {
            ppm: Some(f64::NAN),
            ..options()
        }
        .validate()
        .unwrap_err();
        assert!(err.to_string().contains("--ppm"));
    }

    #[test]
    fn buffer_ms_is_at_least_one() {
        let config = SdrplayOptions {
            buffer_ms: 0,
            ..options()
        }
        .validate()
        .unwrap();
        assert_eq!(config.buffer_ms, 1);
    }

    #[test]
    fn routes_sdrplay_to_native_when_built() {
        let native = |args| route_device(args, true);
        assert_eq!(native("sdrplay"), DeviceRoute::Sdrplay { serial: None });
        assert_eq!(native(" SDRplay "), DeviceRoute::Sdrplay { serial: None });
        assert_eq!(
            native("driver=sdrplay"),
            DeviceRoute::Sdrplay { serial: None }
        );
        assert_eq!(
            native("driver=sdrplay,serial=2305ABCD"),
            DeviceRoute::Sdrplay {
                serial: Some("2305ABCD".into())
            }
        );
        assert_eq!(
            native("serial=X1, driver=sdrplay"),
            DeviceRoute::Sdrplay {
                serial: Some("X1".into())
            }
        );
    }

    #[test]
    fn routes_everything_else_to_soapy() {
        let native = |args| route_device(args, true);
        assert_eq!(
            native("driver=rtlsdr"),
            DeviceRoute::Soapy("driver=rtlsdr".into())
        );
        assert_eq!(
            native("driver=sdrplay,antenna=B"),
            DeviceRoute::Soapy("driver=sdrplay,antenna=B".into())
        );
        assert_eq!(native("serial=X1"), DeviceRoute::Soapy("serial=X1".into()));
        assert_eq!(
            native("driver=sdrplay,serial="),
            DeviceRoute::Soapy("driver=sdrplay,serial=".into())
        );
        assert_eq!(native(""), DeviceRoute::Soapy(String::new()));
    }

    #[test]
    fn routes_sdrplay_to_soapy_without_native_support() {
        assert_eq!(
            route_device("sdrplay", false),
            DeviceRoute::Soapy("driver=sdrplay".into())
        );
        assert_eq!(
            route_device("driver=sdrplay,serial=X", false),
            DeviceRoute::Soapy("driver=sdrplay,serial=X".into())
        );
    }

    #[test]
    fn sdrplay_args_reject_for_other_inputs() {
        assert!(SdrplayArgs::default().reject_for("file input").is_ok());
        let args = SdrplayArgs {
            ppm: Some(1.0),
            ..SdrplayArgs::default()
        };
        assert_eq!(args.first_flag_used(), Some("--ppm"));
        let err = args.reject_for("file input").unwrap_err().to_string();
        assert!(err.contains("--ppm") && err.contains("file input"));
        let args = SdrplayArgs {
            lna_state: Some(3),
            bandwidth: Some(5000),
            ..SdrplayArgs::default()
        };
        assert_eq!(args.first_flag_used(), Some("--lna-state"));
    }

    #[test]
    fn sdrplay_args_repeat_as_arguments() {
        assert!(SdrplayArgs::default().to_arguments().is_empty());
        let args = SdrplayArgs {
            lna_state: Some(4),
            if_gain_reduction: Some(40),
            bandwidth: Some(5000),
            ppm: Some(-0.5),
        };
        assert_eq!(
            args.to_arguments(),
            [
                "--lna-state",
                "4",
                "--if-gain-reduction",
                "40",
                "--bandwidth",
                "5000",
                "--ppm",
                "-0.5"
            ]
        );
    }

    fn device(serial: &str, hardware_version: u8) -> DeviceInfo {
        DeviceInfo {
            serial: serial.into(),
            hardware_version,
        }
    }

    #[test]
    fn choose_first_or_by_serial() {
        let devices = [device("AAA", 7), device("BBB", 4)];
        assert_eq!(choose_device(&devices, None).unwrap(), 0);
        assert_eq!(choose_device(&devices, Some("BBB")).unwrap(), 1);
    }

    #[test]
    fn choose_reports_missing_device() {
        let err = choose_device(&[device("AAA", 7)], Some("ZZZ"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("serial ZZZ") && err.contains("AAA") && err.contains("SDRconnect"));
        let err = choose_device(&[], None).unwrap_err().to_string();
        assert!(err.contains("no SDRplay device found"));
    }

    #[test]
    fn choose_rejects_unsupported_model() {
        let err = choose_device(&[device("DUO", 3)], None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("hwVer 3") && err.contains("DUO"));
    }

    #[test]
    fn listing_line_format() {
        assert_eq!(
            device("2305ABCD", 7).listing_line(),
            "sdrplay  RSPdx-R2 (hwVer 7)  serial=2305ABCD  --device driver=sdrplay,serial=2305ABCD"
        );
        assert_eq!(model_name(HW_VERSION_RSPDX), "RSPdx");
        assert_eq!(model_name(255), "RSP1A");
        assert_eq!(model_name(99), "unknown RSP");
    }
}
