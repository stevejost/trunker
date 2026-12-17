//! Hand-written bindings for the parts of the SDRplay API 3.15 that
//! trunker uses (`sdrplay_api.h` and the headers it includes).
//!
//! Every C enum is a type alias plus named constants, never a Rust enum:
//! the library can hand back values these bindings do not know, and an
//! unknown discriminant in a Rust enum is undefined behaviour.
//!
//! The structs are defined in full, nested types included, because the
//! API writes whole structs through our pointers. Their layout is the
//! same on x86_64 Linux and Windows x64 (no `long` fields); the
//! compile-time asserts at the bottom pin the sizes and offsets measured
//! with clang for both targets.

use std::ffi::{c_char, c_int, c_uchar, c_uint, c_ushort, c_void};

/// `HANDLE`: an opaque device handle.
pub type Handle = *mut c_void;

/// `sdrplay_api_ErrT`.
pub type ErrT = c_int;
/// `sdrplay_api_Success`.
pub const SUCCESS: ErrT = 0;
/// `sdrplay_api_ServiceNotResponding`.
pub const SERVICE_NOT_RESPONDING: ErrT = 14;

/// `sdrplay_api_TunerSelectT`.
pub type TunerSelectT = c_int;
/// `sdrplay_api_Tuner_A`. For retune and gain updates; no CLI yet.
#[allow(dead_code)]
pub const TUNER_A: TunerSelectT = 1;

/// `sdrplay_api_ReasonForUpdateT` (holds 0x80000000, so unsigned).
pub type ReasonForUpdateT = c_uint;
/// `sdrplay_api_Update_Tuner_Gr`. Bound for gain changes; no CLI yet.
#[allow(dead_code)]
pub const UPDATE_TUNER_GR: ReasonForUpdateT = 0x0000_8000;
/// `sdrplay_api_Update_Tuner_Frf`. Bound for retuning; no CLI yet.
#[allow(dead_code)]
pub const UPDATE_TUNER_FRF: ReasonForUpdateT = 0x0002_0000;
/// `sdrplay_api_Update_Ctrl_OverloadMsgAck`.
pub const UPDATE_CTRL_OVERLOAD_MSG_ACK: ReasonForUpdateT = 0x0400_0000;

/// `sdrplay_api_ReasonForUpdateExtension1T`.
pub type ReasonForUpdateExt1T = c_uint;
/// `sdrplay_api_Update_Ext1_None`.
pub const UPDATE_EXT1_NONE: ReasonForUpdateExt1T = 0;

/// `sdrplay_api_Bw_MHzT` (values are kHz).
pub type BwMhzT = c_int;
/// `sdrplay_api_If_kHzT`.
pub type IfKhzT = c_int;
/// `sdrplay_api_IF_Zero`.
pub const IF_ZERO: IfKhzT = 0;
/// `sdrplay_api_LoModeT`.
pub type LoModeT = c_int;
/// `sdrplay_api_LO_Auto`.
pub const LO_AUTO: LoModeT = 1;
/// `sdrplay_api_AgcControlT`.
pub type AgcControlT = c_int;
/// `sdrplay_api_AGC_DISABLE`.
pub const AGC_DISABLE: AgcControlT = 0;
/// `sdrplay_api_AGC_5HZ`.
pub const AGC_5HZ: AgcControlT = 3;
/// `sdrplay_api_MinGainReductionT`.
pub type MinGainReductionT = c_int;
/// `sdrplay_api_NORMAL_MIN_GR`.
pub const NORMAL_MIN_GR: MinGainReductionT = 20;
/// `sdrplay_api_TransferModeT`.
pub type TransferModeT = c_int;
/// `sdrplay_api_RspDuoModeT`.
pub type RspDuoModeT = c_int;
/// `sdrplay_api_RspDx_AntennaSelectT`.
pub type RspDxAntennaSelectT = c_int;
/// `sdrplay_api_AdsbModeT`.
pub type AdsbModeT = c_int;

/// `sdrplay_api_EventT`.
pub type EventT = c_int;
/// `sdrplay_api_GainChange`.
pub const EVENT_GAIN_CHANGE: EventT = 0;
/// `sdrplay_api_PowerOverloadChange`.
pub const EVENT_POWER_OVERLOAD_CHANGE: EventT = 1;
/// `sdrplay_api_DeviceRemoved`.
pub const EVENT_DEVICE_REMOVED: EventT = 2;
/// `sdrplay_api_DeviceFailure`.
pub const EVENT_DEVICE_FAILURE: EventT = 4;
/// `sdrplay_api_Overload_Detected`.
pub const OVERLOAD_DETECTED: c_int = 0;

/// `SDRPLAY_API_VERSION`.
pub const API_VERSION: f32 = 3.15;
/// `SDRPLAY_MAX_DEVICES`.
pub const MAX_DEVICES: usize = 16;
/// `SDRPLAY_MAX_SER_NO_LEN`.
pub const MAX_SER_NO_LEN: usize = 64;

/// `sdrplay_api_DeviceT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DeviceT {
    /// Serial number, NUL-terminated.
    pub ser_no: [c_char; MAX_SER_NO_LEN],
    /// Hardware version (`SDRPLAY_*_ID`).
    pub hw_ver: c_uchar,
    /// Tuner (RSPduo only).
    pub tuner: TunerSelectT,
    /// RSPduo mode.
    pub rsp_duo_mode: RspDuoModeT,
    /// Non-zero when the entry is valid.
    pub valid: c_uchar,
    /// RSPduo sample rate.
    pub rsp_duo_sample_freq: f64,
    /// Device handle, set by `SelectDevice`.
    pub dev: Handle,
}

/// `sdrplay_api_DeviceParamsT`.
#[repr(C)]
#[derive(Debug)]
pub struct DeviceParamsT {
    /// Device-wide parameters.
    pub dev_params: *mut DevParamsT,
    /// Tuner A parameters.
    pub rx_channel_a: *mut RxChannelParamsT,
    /// Tuner B parameters (RSPduo only).
    pub rx_channel_b: *mut RxChannelParamsT,
}

/// `sdrplay_api_FsFreqT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FsFreqT {
    /// Sample rate in hertz.
    pub fs_hz: f64,
    /// Apply at the next sync point.
    pub sync_update: c_uchar,
    /// Force recalibration.
    pub re_cal: c_uchar,
}

/// `sdrplay_api_SyncUpdateT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SyncUpdateT {
    /// Sample number to apply updates at.
    pub sample_num: c_uint,
    /// Period of sync updates.
    pub period: c_uint,
}

/// `sdrplay_api_ResetFlagsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ResetFlagsT {
    /// Reset a pending gain update.
    pub reset_gain_update: c_uchar,
    /// Reset a pending RF update.
    pub reset_rf_update: c_uchar,
    /// Reset a pending sample-rate update.
    pub reset_fs_update: c_uchar,
}

/// `sdrplay_api_Rsp1aParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Rsp1aParamsT {
    /// RF notch.
    pub rf_notch_enable: c_uchar,
    /// DAB notch.
    pub rf_dab_notch_enable: c_uchar,
}

/// `sdrplay_api_Rsp2ParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Rsp2ParamsT {
    /// Reference clock output.
    pub ext_ref_output_en: c_uchar,
}

/// `sdrplay_api_RspDuoParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RspDuoParamsT {
    /// Reference clock output.
    pub ext_ref_output_en: c_int,
}

/// `sdrplay_api_RspDxParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RspDxParamsT {
    /// HDR mode.
    pub hdr_enable: c_uchar,
    /// Bias-T.
    pub bias_t_enable: c_uchar,
    /// Antenna port (A=0, B=1, C=2).
    pub antenna_sel: RspDxAntennaSelectT,
    /// RF notch.
    pub rf_notch_enable: c_uchar,
    /// DAB notch.
    pub rf_dab_notch_enable: c_uchar,
}

/// `sdrplay_api_DevParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DevParamsT {
    /// Frequency correction in parts per million.
    pub ppm: f64,
    /// Sample rate.
    pub fs_freq: FsFreqT,
    /// Sync update settings.
    pub sync_update: SyncUpdateT,
    /// Reset flags.
    pub reset_flags: ResetFlagsT,
    /// USB transfer mode (ISOCH or BULK).
    pub mode: TransferModeT,
    /// Samples per packet (output).
    pub samples_per_pkt: c_uint,
    /// RSP1A settings.
    pub rsp1a_params: Rsp1aParamsT,
    /// RSP2 settings.
    pub rsp2_params: Rsp2ParamsT,
    /// RSPduo settings.
    pub rsp_duo_params: RspDuoParamsT,
    /// RSPdx settings.
    pub rsp_dx_params: RspDxParamsT,
}

/// `sdrplay_api_GainValuesT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GainValuesT {
    /// Current gain.
    pub curr: f32,
    /// Maximum gain.
    pub max: f32,
    /// Minimum gain.
    pub min: f32,
}

/// `sdrplay_api_GainT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GainT {
    /// IF gain reduction in dB.
    pub g_rdb: c_int,
    /// LNA state.
    pub lna_state: c_uchar,
    /// Apply at the next sync point.
    pub sync_update: c_uchar,
    /// Minimum gain reduction mode.
    pub min_gr: MinGainReductionT,
    /// Gain values (output).
    pub gain_vals: GainValuesT,
}

/// `sdrplay_api_RfFreqT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RfFreqT {
    /// Tuned frequency in hertz.
    pub rf_hz: f64,
    /// Apply at the next sync point.
    pub sync_update: c_uchar,
}

/// `sdrplay_api_DcOffsetTunerT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DcOffsetTunerT {
    /// DC calibration mode.
    pub dc_cal: c_uchar,
    /// Speed-up.
    pub speed_up: c_uchar,
    /// Track time.
    pub track_time: c_int,
    /// Refresh rate time.
    pub refresh_rate_time: c_int,
}

/// `sdrplay_api_TunerParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TunerParamsT {
    /// IF filter bandwidth.
    pub bw_type: BwMhzT,
    /// IF frequency.
    pub if_type: IfKhzT,
    /// LO mode.
    pub lo_mode: LoModeT,
    /// Gain.
    pub gain: GainT,
    /// RF frequency.
    pub rf_freq: RfFreqT,
    /// Tuner DC offset settings.
    pub dc_offset_tuner: DcOffsetTunerT,
}

/// `sdrplay_api_DcOffsetT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DcOffsetT {
    /// DC offset correction.
    pub dc_enable: c_uchar,
    /// IQ imbalance correction.
    pub iq_enable: c_uchar,
}

/// `sdrplay_api_DecimationT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DecimationT {
    /// Hardware decimation on/off.
    pub enable: c_uchar,
    /// Decimation factor.
    pub decimation_factor: c_uchar,
    /// Wide-band signal mode.
    pub wide_band_signal: c_uchar,
}

/// `sdrplay_api_AgcT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AgcT {
    /// AGC mode.
    pub enable: AgcControlT,
    /// Set point in dBFS.
    pub set_point_dbfs: c_int,
    /// Attack time in ms.
    pub attack_ms: c_ushort,
    /// Decay time in ms.
    pub decay_ms: c_ushort,
    /// Decay delay in ms.
    pub decay_delay_ms: c_ushort,
    /// Decay threshold in dB.
    pub decay_threshold_db: c_ushort,
    /// Apply at the next sync point.
    pub sync_update: c_int,
}

/// `sdrplay_api_ControlParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ControlParamsT {
    /// DC and IQ correction.
    pub dc_offset: DcOffsetT,
    /// Hardware decimation.
    pub decimation: DecimationT,
    /// AGC.
    pub agc: AgcT,
    /// ADS-B mode.
    pub adsb_mode: AdsbModeT,
}

/// `sdrplay_api_Rsp1aTunerParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Rsp1aTunerParamsT {
    /// Bias-T.
    pub bias_t_enable: c_uchar,
}

/// `sdrplay_api_Rsp2TunerParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Rsp2TunerParamsT {
    /// Bias-T.
    pub bias_t_enable: c_uchar,
    /// AM port.
    pub am_port_sel: c_int,
    /// Antenna.
    pub antenna_sel: c_int,
    /// RF notch.
    pub rf_notch_enable: c_uchar,
}

/// `sdrplay_api_RspDuoTunerParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RspDuoTunerParamsT {
    /// Bias-T.
    pub bias_t_enable: c_uchar,
    /// Tuner 1 AM port.
    pub tuner1_am_port_sel: c_int,
    /// Tuner 1 AM notch.
    pub tuner1_am_notch_enable: c_uchar,
    /// RF notch.
    pub rf_notch_enable: c_uchar,
    /// DAB notch.
    pub rf_dab_notch_enable: c_uchar,
    /// Slave reset flags (`ResetSlaveFlagsT`: two bytes).
    pub reset_slave_flags: [c_uchar; 2],
}

/// `sdrplay_api_RspDxTunerParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RspDxTunerParamsT {
    /// HDR mode bandwidth.
    pub hdr_bw: c_int,
}

/// `sdrplay_api_RxChannelParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RxChannelParamsT {
    /// Tuner settings.
    pub tuner_params: TunerParamsT,
    /// Control settings.
    pub ctrl_params: ControlParamsT,
    /// RSP1A tuner settings.
    pub rsp1a_tuner_params: Rsp1aTunerParamsT,
    /// RSP2 tuner settings.
    pub rsp2_tuner_params: Rsp2TunerParamsT,
    /// RSPduo tuner settings.
    pub rsp_duo_tuner_params: RspDuoTunerParamsT,
    /// RSPdx tuner settings.
    pub rsp_dx_tuner_params: RspDxTunerParamsT,
}

/// `sdrplay_api_StreamCbParamsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct StreamCbParamsT {
    /// Number of the first sample in this packet.
    pub first_sample_num: c_uint,
    /// Gain changed.
    pub gr_changed: c_int,
    /// RF frequency changed.
    pub rf_changed: c_int,
    /// Sample rate changed.
    pub fs_changed: c_int,
    /// Samples in this packet.
    pub num_samples: c_uint,
}

/// `sdrplay_api_GainCbParamT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct GainCbParamT {
    /// IF gain reduction in dB.
    pub g_rdb: c_uint,
    /// LNA gain reduction in dB.
    pub lna_g_rdb: c_uint,
    /// Current overall gain.
    pub curr_gain: f64,
}

/// `sdrplay_api_PowerOverloadCbParamT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct PowerOverloadCbParamT {
    /// `sdrplay_api_PowerOverloadCbEventIdT`.
    pub power_overload_change_type: c_int,
}

/// `sdrplay_api_EventParamsT`.
#[repr(C)]
#[derive(Clone, Copy)]
pub union EventParamsT {
    /// For `GainChange`.
    pub gain_params: GainCbParamT,
    /// For `PowerOverloadChange`.
    pub power_overload_params: PowerOverloadCbParamT,
    /// For `RspDuoModeChange` (`sdrplay_api_RspDuoModeCbEventIdT`).
    pub rsp_duo_mode_params: c_int,
}

/// `sdrplay_api_StreamCallback_t`.
pub type StreamCallback = unsafe extern "C" fn(
    xi: *mut i16,
    xq: *mut i16,
    params: *mut StreamCbParamsT,
    num_samples: c_uint,
    reset: c_uint,
    context: *mut c_void,
);

/// `sdrplay_api_EventCallback_t`.
pub type EventCallback = unsafe extern "C" fn(
    event_id: EventT,
    tuner: TunerSelectT,
    params: *mut EventParamsT,
    context: *mut c_void,
);

/// `sdrplay_api_CallbackFnsT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CallbackFnsT {
    /// Tuner A stream callback.
    pub stream_a: Option<StreamCallback>,
    /// Tuner B stream callback.
    pub stream_b: Option<StreamCallback>,
    /// Event callback.
    pub event: Option<EventCallback>,
}

/// `sdrplay_api_ErrorInfoT`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ErrorInfoT {
    /// Source file.
    pub file: [c_char; 256],
    /// Function.
    pub function: [c_char; 256],
    /// Line number.
    pub line: c_int,
    /// Message.
    pub message: [c_char; 1024],
}

// Linked by build.rs (`sdrplay_api`, from SDRPLAY_API_DIR or the system).
unsafe extern "C" {
    /// `sdrplay_api_Open`.
    pub fn sdrplay_api_Open() -> ErrT;
    /// `sdrplay_api_Close`.
    pub fn sdrplay_api_Close() -> ErrT;
    /// `sdrplay_api_ApiVersion`.
    pub fn sdrplay_api_ApiVersion(api_version: *mut f32) -> ErrT;
    /// `sdrplay_api_LockDeviceApi`.
    pub fn sdrplay_api_LockDeviceApi() -> ErrT;
    /// `sdrplay_api_UnlockDeviceApi`.
    pub fn sdrplay_api_UnlockDeviceApi() -> ErrT;
    /// `sdrplay_api_GetDevices`.
    pub fn sdrplay_api_GetDevices(
        devices: *mut DeviceT,
        num_devs: *mut c_uint,
        max_devs: c_uint,
    ) -> ErrT;
    /// `sdrplay_api_SelectDevice`.
    pub fn sdrplay_api_SelectDevice(device: *mut DeviceT) -> ErrT;
    /// `sdrplay_api_ReleaseDevice`.
    pub fn sdrplay_api_ReleaseDevice(device: *mut DeviceT) -> ErrT;
    /// `sdrplay_api_GetErrorString`.
    pub fn sdrplay_api_GetErrorString(error: ErrT) -> *const c_char;
    /// `sdrplay_api_GetLastError`.
    pub fn sdrplay_api_GetLastError(device: *mut DeviceT) -> *mut ErrorInfoT;
    /// `sdrplay_api_GetDeviceParams`.
    pub fn sdrplay_api_GetDeviceParams(dev: Handle, params: *mut *mut DeviceParamsT) -> ErrT;
    /// `sdrplay_api_Init`.
    pub fn sdrplay_api_Init(
        dev: Handle,
        callbacks: *mut CallbackFnsT,
        context: *mut c_void,
    ) -> ErrT;
    /// `sdrplay_api_Uninit`.
    pub fn sdrplay_api_Uninit(dev: Handle) -> ErrT;
    /// `sdrplay_api_Update`.
    pub fn sdrplay_api_Update(
        dev: Handle,
        tuner: TunerSelectT,
        reason: ReasonForUpdateT,
        reason_ext1: ReasonForUpdateExt1T,
    ) -> ErrT;
}

// Layout checks against the C headers (clang, x86_64 Linux and Windows).
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<DeviceT>() == 96);
    assert!(offset_of!(DeviceT, hw_ver) == 64);
    assert!(offset_of!(DeviceT, tuner) == 68);
    assert!(offset_of!(DeviceT, rsp_duo_mode) == 72);
    assert!(offset_of!(DeviceT, valid) == 76);
    assert!(offset_of!(DeviceT, rsp_duo_sample_freq) == 80);
    assert!(offset_of!(DeviceT, dev) == 88);
    assert!(size_of::<DeviceParamsT>() == 24);
    assert!(size_of::<DevParamsT>() == 64);
    assert!(size_of::<FsFreqT>() == 16);
    assert!(offset_of!(DevParamsT, fs_freq) == 8);
    assert!(offset_of!(DevParamsT, sync_update) == 24);
    assert!(offset_of!(DevParamsT, reset_flags) == 32);
    assert!(offset_of!(DevParamsT, mode) == 36);
    assert!(offset_of!(DevParamsT, samples_per_pkt) == 40);
    assert!(offset_of!(DevParamsT, rsp1a_params) == 44);
    assert!(offset_of!(DevParamsT, rsp2_params) == 46);
    assert!(offset_of!(DevParamsT, rsp_duo_params) == 48);
    assert!(offset_of!(DevParamsT, rsp_dx_params) == 52);
    assert!(offset_of!(RspDxParamsT, antenna_sel) == 4);
    assert!(offset_of!(RspDxParamsT, rf_notch_enable) == 8);
    assert!(size_of::<RxChannelParamsT>() == 144);
    assert!(offset_of!(RxChannelParamsT, ctrl_params) == 72);
    assert!(offset_of!(RxChannelParamsT, rsp1a_tuner_params) == 104);
    assert!(offset_of!(RxChannelParamsT, rsp2_tuner_params) == 108);
    assert!(size_of::<Rsp2TunerParamsT>() == 16);
    assert!(offset_of!(RxChannelParamsT, rsp_duo_tuner_params) == 124);
    assert!(size_of::<RspDuoTunerParamsT>() == 16);
    assert!(offset_of!(RxChannelParamsT, rsp_dx_tuner_params) == 140);
    assert!(size_of::<TunerParamsT>() == 72);
    assert!(offset_of!(TunerParamsT, gain) == 12);
    assert!(size_of::<GainT>() == 24);
    assert!(offset_of!(GainT, lna_state) == 4);
    assert!(offset_of!(GainT, sync_update) == 5);
    assert!(offset_of!(GainT, min_gr) == 8);
    assert!(offset_of!(GainT, gain_vals) == 12);
    assert!(offset_of!(TunerParamsT, rf_freq) == 40);
    assert!(offset_of!(TunerParamsT, dc_offset_tuner) == 56);
    assert!(size_of::<DcOffsetTunerT>() == 12);
    assert!(size_of::<ControlParamsT>() == 32);
    assert!(offset_of!(ControlParamsT, decimation) == 2);
    assert!(offset_of!(ControlParamsT, agc) == 8);
    assert!(size_of::<AgcT>() == 20);
    assert!(offset_of!(AgcT, set_point_dbfs) == 4);
    assert!(offset_of!(AgcT, attack_ms) == 8);
    assert!(offset_of!(AgcT, sync_update) == 16);
    assert!(offset_of!(ControlParamsT, adsb_mode) == 28);
    assert!(size_of::<StreamCbParamsT>() == 20);
    assert!(size_of::<EventParamsT>() == 16);
    assert!(size_of::<CallbackFnsT>() == 24);
    assert!(size_of::<ErrorInfoT>() == 1540);
};
