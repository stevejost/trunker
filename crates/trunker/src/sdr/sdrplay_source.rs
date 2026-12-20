//! Native SDRplay source through the SDRplay API 3.15 (feature `sdrplay`).
//!
//! Open sequence: `Open` → `ApiVersion` → `LockDeviceApi` → `GetDevices`
//! → `SelectDevice` → `UnlockDeviceApi` → `GetDeviceParams` → write the
//! settings → `Init`. Teardown runs in reverse through guard types:
//! `Uninit` → `ReleaseDevice` → `Close`. The callback context is freed
//! only after `Uninit` succeeds (callbacks have stopped by then); if
//! `Uninit` fails it is leaked, as callbacks may still be running.
//!
//! The callbacks run on an API thread. They only push into a lock-free
//! ring and set atomics (see [`super::sdrplay_stream`]); the decode
//! thread pulls CF32 samples through the [`Iterator`] impl.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use num_complex::Complex;

use super::error::SdrError;
use super::iq_recorder::IqTap;
use super::iq_sidecar::RadioDescription;
use super::passband::Passband;
use super::sdrplay_config::{
    AGC_SET_POINT_DBFS, AgcMode, DeviceInfo, SdrplayConfig, choose_device, model_name,
};
use super::sdrplay_ffi::*;
use super::sdrplay_stream::{
    DeviceEvent, SETTLE_DIVISOR, STALL_TIMEOUT, SampleConsumer, SharedState, StreamWriter,
    handle_event, ring_capacity, run_guarded, sample_ring,
};

/// Largest difference from [`API_VERSION`] still accepted as the same version.
const API_VERSION_TOLERANCE: f32 = 0.001;

/// Hint added when a device cannot be selected.
const EXCLUSIVE_HINT: &str = "close SDRconnect or any other SDRplay app (the device is exclusive)";

/// An empty `DeviceT` for `GetDevices` to fill.
const EMPTY_DEVICE: DeviceT = DeviceT {
    ser_no: [0; MAX_SER_NO_LEN],
    hw_ver: 0,
    tuner: 0,
    rsp_duo_mode: 0,
    valid: 0,
    rsp_duo_sample_freq: 0.0,
    dev: ptr::null_mut(),
};

/// Convert a NUL-terminated C char array to a `String` (lossy UTF-8).
fn chars_to_string(chars: &[c_char]) -> String {
    // c_char is i8 or u8 depending on the target; reinterpret as bytes.
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Build the error for a failed API call, with the API's own messages.
fn api_error(call: &'static str, code: ErrT, device: *mut DeviceT, hint: &str) -> SdrError {
    if code == SERVICE_NOT_RESPONDING {
        return SdrError::SdrplayServiceNotRunning;
    }
    // SAFETY: GetErrorString returns a static string or null.
    let name_ptr = unsafe { sdrplay_api_GetErrorString(code) };
    let name = if name_ptr.is_null() {
        String::from("unknown error")
    } else {
        // SAFETY: non-null and NUL-terminated per the API contract.
        unsafe { CStr::from_ptr(name_ptr) }
            .to_string_lossy()
            .into_owned()
    };
    // SAFETY: GetLastError accepts null or a device from GetDevices and
    // returns a pointer to API-owned memory, or null.
    let last = unsafe { sdrplay_api_GetLastError(device).as_ref() }
        .map(|info| chars_to_string(&info.message))
        .unwrap_or_default();
    let detail = [last.as_str(), hint]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    SdrError::SdrplayApi {
        call,
        code,
        name,
        detail,
    }
}

/// Turn an API return code into a `Result`.
fn check(call: &'static str, code: ErrT, device: *mut DeviceT) -> Result<(), SdrError> {
    if code == SUCCESS {
        Ok(())
    } else {
        Err(api_error(call, code, device, ""))
    }
}

/// An open API session; `Close` on drop.
struct ApiSession(());

impl ApiSession {
    /// `Open` the API and check its version.
    fn open() -> Result<Self, SdrError> {
        // SAFETY: no arguments; may be called at any time.
        check(
            "sdrplay_api_Open",
            unsafe { sdrplay_api_Open() },
            ptr::null_mut(),
        )?;
        let session = Self(());
        let mut version = 0.0_f32;
        // SAFETY: `version` is a valid f32 out-pointer.
        let code = unsafe { sdrplay_api_ApiVersion(&mut version) };
        check("sdrplay_api_ApiVersion", code, ptr::null_mut())?;
        if (version - API_VERSION).abs() >= API_VERSION_TOLERANCE {
            return Err(SdrError::SdrplayVersionMismatch {
                found: version,
                expected: API_VERSION,
            });
        }
        Ok(session)
    }
}

impl Drop for ApiSession {
    fn drop(&mut self) {
        // SAFETY: matched with the successful Open in `ApiSession::open`.
        unsafe { sdrplay_api_Close() };
    }
}

/// The device API lock; `UnlockDeviceApi` on drop.
struct DeviceApiLock(());

impl DeviceApiLock {
    /// `LockDeviceApi`.
    fn acquire(_api: &ApiSession) -> Result<Self, SdrError> {
        // SAFETY: the API is open (borrowed session).
        let code = unsafe { sdrplay_api_LockDeviceApi() };
        check("sdrplay_api_LockDeviceApi", code, ptr::null_mut())?;
        Ok(Self(()))
    }
}

impl Drop for DeviceApiLock {
    fn drop(&mut self) {
        // SAFETY: matched with the successful LockDeviceApi.
        unsafe { sdrplay_api_UnlockDeviceApi() };
    }
}

/// `GetDevices`, keeping only valid entries.
fn get_devices(_lock: &DeviceApiLock) -> Result<Vec<DeviceT>, SdrError> {
    let mut devices = [EMPTY_DEVICE; MAX_DEVICES];
    let mut count: c_uint = 0;
    // SAFETY: the array holds MAX_DEVICES entries and `count` is valid.
    let code =
        unsafe { sdrplay_api_GetDevices(devices.as_mut_ptr(), &mut count, MAX_DEVICES as c_uint) };
    check("sdrplay_api_GetDevices", code, ptr::null_mut())?;
    Ok(devices
        .into_iter()
        .take(count as usize)
        .filter(|device| device.valid != 0)
        .collect())
}

/// Serial and model of a device entry.
fn device_info(device: &DeviceT) -> DeviceInfo {
    DeviceInfo {
        serial: chars_to_string(&device.ser_no),
        hardware_version: device.hw_ver,
    }
}

/// List the SDRplay devices the API can see.
pub fn enumerate_devices() -> Result<Vec<DeviceInfo>, SdrError> {
    let api = ApiSession::open()?;
    let lock = DeviceApiLock::acquire(&api)?;
    let devices = get_devices(&lock)?;
    Ok(devices.iter().map(device_info).collect())
}

/// Print one line per SDRplay device for `p25 devices`.
pub fn list_devices() {
    match enumerate_devices() {
        Ok(devices) if devices.is_empty() => {
            eprintln!("sdrplay: no devices found; check the USB cable, and {EXCLUSIVE_HINT}");
        }
        Ok(devices) => {
            for device in &devices {
                println!("{}", device.listing_line());
            }
        }
        Err(err) => eprintln!("sdrplay: {err}"),
    }
}

/// A selected device; `ReleaseDevice` on drop, then the session closes.
struct SelectedDevice {
    device: DeviceT,
    info: DeviceInfo,
    _api: ApiSession,
}

impl SelectedDevice {
    /// Lock, list, pick by serial (or the first device), select, unlock.
    fn select(api: ApiSession, serial: Option<&str>) -> Result<Self, SdrError> {
        let lock = DeviceApiLock::acquire(&api)?;
        let devices = get_devices(&lock)?;
        let infos: Vec<DeviceInfo> = devices.iter().map(device_info).collect();
        let index = choose_device(&infos, serial)?;
        let mut device = devices[index];
        // SAFETY: `device` is an entry from GetDevices, under the lock.
        let code = unsafe { sdrplay_api_SelectDevice(&mut device) };
        if code != SUCCESS {
            return Err(api_error(
                "sdrplay_api_SelectDevice",
                code,
                &mut device,
                EXCLUSIVE_HINT,
            ));
        }
        drop(lock);
        Ok(Self {
            device,
            info: infos[index].clone(),
            _api: api,
        })
    }

    /// `GetDeviceParams`, null-checked.
    fn params(&mut self) -> Result<(&mut DevParamsT, &mut RxChannelParamsT), SdrError> {
        let mut params: *mut DeviceParamsT = ptr::null_mut();
        // SAFETY: the device is selected; `params` is a valid out-pointer.
        let code = unsafe { sdrplay_api_GetDeviceParams(self.device.dev, &mut params) };
        check("sdrplay_api_GetDeviceParams", code, &mut self.device)?;
        // SAFETY: the API owns these structs until ReleaseDevice; each
        // pointer is checked for null before it is dereferenced.
        let found = unsafe {
            params
                .as_ref()
                .and_then(|p| Some((p.dev_params.as_mut()?, p.rx_channel_a.as_mut()?)))
        };
        found.ok_or_else(|| SdrError::SdrplayApi {
            call: "sdrplay_api_GetDeviceParams",
            code: SUCCESS,
            name: String::from("null parameters"),
            detail: String::from("device or tuner A parameters missing"),
        })
    }
}

impl Drop for SelectedDevice {
    fn drop(&mut self) {
        // SAFETY: matched with the successful SelectDevice.
        unsafe { sdrplay_api_ReleaseDevice(&mut self.device) };
    }
}

/// Write the settings into the API's parameter structs.
fn apply_config(device: &mut DevParamsT, channel: &mut RxChannelParamsT, config: &SdrplayConfig) {
    device.fs_freq.fs_hz = f64::from(config.sample_rate_hz);
    device.ppm = config.ppm;
    let rsp_dx = &mut device.rsp_dx_params;
    rsp_dx.antenna_sel = config.antenna.api_value();
    rsp_dx.hdr_enable = 0;
    rsp_dx.bias_t_enable = 0;
    rsp_dx.rf_notch_enable = 0;
    rsp_dx.rf_dab_notch_enable = 0;

    let tuner = &mut channel.tuner_params;
    // Bandwidths are at most 8000 kHz, so the cast cannot truncate.
    tuner.bw_type = config.bandwidth.khz() as BwMhzT;
    tuner.if_type = IF_ZERO;
    tuner.lo_mode = LO_AUTO;
    tuner.gain.g_rdb = c_int::from(config.if_gain_reduction.decibels());
    tuner.gain.lna_state = config.lna_state.value();
    tuner.gain.min_gr = NORMAL_MIN_GR;
    tuner.rf_freq.rf_hz = config.center_frequency_hz as f64;

    let control = &mut channel.ctrl_params;
    control.dc_offset.dc_enable = 1;
    control.dc_offset.iq_enable = 1;
    control.decimation.enable = 0;
    control.agc.enable = match config.agc {
        AgcMode::Disabled => AGC_DISABLE,
        AgcMode::FiveHz => AGC_5HZ,
    };
    control.agc.set_point_dbfs = AGC_SET_POINT_DBFS;
}

/// A device handle the event callback may use from the API thread.
#[derive(Debug, Clone, Copy)]
struct DeviceHandle(Handle);

// SAFETY: the handle is an opaque token; the API allows Update from its
// own callback thread (as the official sample does).
unsafe impl Send for DeviceHandle {}
// SAFETY: as above; the handle is never dereferenced on the Rust side.
unsafe impl Sync for DeviceHandle {}

/// What the callbacks see through their context pointer.
struct CallbackContext {
    writer: Mutex<StreamWriter>,
    shared: Arc<SharedState>,
    /// Device for the overload ack; `None` skips the ack (tests).
    device: Option<DeviceHandle>,
}

// The API thread reads the context through a shared pointer while the
// decode thread owns it, so it must be `Sync`.
const _: () = {
    const fn assert_sync<T: Sync>() {}
    assert_sync::<CallbackContext>();
};

/// Decode an API event and its parameters.
fn decode_event(event_id: EventT, params: Option<&EventParamsT>) -> DeviceEvent {
    match (event_id, params) {
        (EVENT_GAIN_CHANGE, Some(params)) => {
            // SAFETY: GainChange carries gainParams; every bit pattern
            // is a valid u32/f64.
            let gain = unsafe { params.gain_params };
            DeviceEvent::GainChange {
                gain_reduction_db: gain.g_rdb,
                lna_gain_reduction_db: gain.lna_g_rdb,
            }
        }
        (EVENT_POWER_OVERLOAD_CHANGE, Some(params)) => {
            // SAFETY: PowerOverloadChange carries powerOverloadParams.
            let change = unsafe { params.power_overload_params.power_overload_change_type };
            if change == OVERLOAD_DETECTED {
                DeviceEvent::OverloadDetected
            } else {
                DeviceEvent::OverloadCorrected
            }
        }
        (EVENT_DEVICE_REMOVED, _) => DeviceEvent::DeviceRemoved,
        (EVENT_DEVICE_FAILURE, _) => DeviceEvent::DeviceFailure,
        (other, _) => DeviceEvent::Other(other),
    }
}

/// Stream callback for tuner A.
unsafe extern "C" fn stream_callback(
    xi: *mut i16,
    xq: *mut i16,
    params: *mut StreamCbParamsT,
    num_samples: c_uint,
    reset: c_uint,
    context: *mut c_void,
) {
    // SAFETY: `context` is the boxed CallbackContext passed to Init; it
    // outlives Uninit, after which no callbacks run.
    let Some(context) = (unsafe { context.cast::<CallbackContext>().as_ref() }) else {
        return;
    };
    run_guarded(&context.shared, || {
        if xi.is_null() || xq.is_null() {
            return;
        }
        let count = num_samples as usize;
        // SAFETY: the API passes `num_samples` samples in each array,
        // valid for the duration of the call.
        let (xi, xq) = unsafe {
            (
                slice::from_raw_parts(xi, count),
                slice::from_raw_parts(xq, count),
            )
        };
        // SAFETY: null-checked by as_ref; valid for the call.
        let first = unsafe { params.as_ref() }.map(|p| p.first_sample_num);
        StreamWriter::on_stream(&context.writer, &context.shared, xi, xq, first, reset != 0);
    });
}

/// Event callback: gain, overload, removal and failure.
unsafe extern "C" fn event_callback(
    event_id: EventT,
    tuner: TunerSelectT,
    params: *mut EventParamsT,
    context: *mut c_void,
) {
    // SAFETY: as in `stream_callback`.
    let Some(context) = (unsafe { context.cast::<CallbackContext>().as_ref() }) else {
        return;
    };
    run_guarded(&context.shared, || {
        // SAFETY: null-checked by as_ref; valid for the call.
        let event = decode_event(event_id, unsafe { params.as_ref() });
        if handle_event(&context.shared, event)
            && let Some(device) = context.device
        {
            // SAFETY: the device is initialised while callbacks run.
            unsafe {
                sdrplay_api_Update(
                    device.0,
                    tuner,
                    UPDATE_CTRL_OVERLOAD_MSG_ACK,
                    UPDATE_EXT1_NONE,
                )
            };
        }
    });
}

/// Everything the API reads through our pointers between `Init` and
/// `Uninit`, in one heap allocation.
struct ApiCallbacks {
    functions: CallbackFnsT,
    context: CallbackContext,
}

/// An initialised, streaming device; `Uninit` on drop, then release and
/// close.
struct StreamingDevice {
    selected: SelectedDevice,
    /// Owned through a raw pointer (from `Box::leak`), never through a
    /// `Box`: the API thread reads it until `Uninit` succeeds, and moving
    /// a `Box` would assert unique access while it does.
    callbacks: NonNull<ApiCallbacks>,
}

impl StreamingDevice {
    /// `Init` with our callbacks; samples start flowing.
    fn init(mut selected: SelectedDevice, context: CallbackContext) -> Result<Self, SdrError> {
        let callbacks = NonNull::from(Box::leak(Box::new(ApiCallbacks {
            functions: CallbackFnsT {
                stream_a: Some(stream_callback),
                stream_b: None,
                event: Some(event_callback),
            },
            context,
        })));
        let raw = callbacks.as_ptr();
        // SAFETY: `raw` is a live allocation; these only compute field
        // addresses, without creating references.
        let (functions, context) = unsafe { (&raw mut (*raw).functions, &raw mut (*raw).context) };
        // SAFETY: the device is selected and configured; both pointers
        // stay valid until Uninit succeeds (see Drop).
        let code = unsafe { sdrplay_api_Init(selected.device.dev, functions, context.cast()) };
        if let Err(error) = check("sdrplay_api_Init", code, &mut selected.device) {
            // SAFETY: from Box::leak above; Init failed, so the API keeps
            // no pointer into the allocation.
            drop(unsafe { Box::from_raw(raw) });
            return Err(error);
        }
        Ok(Self {
            selected,
            callbacks,
        })
    }
}

impl Drop for StreamingDevice {
    fn drop(&mut self) {
        // SAFETY: matched with the successful Init.
        let code = unsafe { sdrplay_api_Uninit(self.selected.device.dev) };
        if code == SUCCESS {
            // SAFETY: from Box::leak in `init`; callbacks have stopped
            // once Uninit succeeds, so nothing else uses the allocation.
            drop(unsafe { Box::from_raw(self.callbacks.as_ptr()) });
        } else {
            // Callbacks may still be running: leak the context rather
            // than free memory the API thread may read.
            tracing::warn!(
                code,
                "sdrplay_api_Uninit failed; leaking the callback context"
            );
        }
    }
}

/// A live IQ source backed by an SDRplay RSPdx or RSPdx-R2.
pub struct SdrplaySource {
    /// Boxed: the device structs are large and `SampleSource` holds this
    /// inline.
    stream: Box<StreamingDevice>,
    samples: SampleConsumer,
    shared: Arc<SharedState>,
    /// What the radio is set to, the tuner filter's passband included.
    /// Boxed to keep `SampleSource` small.
    radio: Box<RadioDescription>,
}

impl std::fmt::Debug for SdrplaySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SdrplaySource")
            .field("device", &self.stream.selected.info)
            .field("shared", &self.shared)
            .finish()
    }
}

impl SdrplaySource {
    /// Open, configure and start the device.
    ///
    /// `running` is checked by the iterator; set it to `false` to stop.
    pub fn open(config: &SdrplayConfig, running: Arc<AtomicBool>) -> Result<Self, SdrError> {
        let api = ApiSession::open()?;
        let mut selected = SelectedDevice::select(api, config.serial.as_deref())?;
        let (device_params, channel) = selected.params()?;
        apply_config(device_params, channel, config);
        let shared = Arc::new(SharedState::default());
        let (writer, consumer) =
            sample_ring(ring_capacity(config.buffer_ms, config.sample_rate_hz));
        let context = CallbackContext {
            writer,
            shared: shared.clone(),
            device: Some(DeviceHandle(selected.device.dev)),
        };
        let radio = Box::new(config.radio_description(model_name(selected.info.hardware_version)));
        let stream = Box::new(StreamingDevice::init(selected, context)?);
        tracing::info!(
            device = ?stream.selected.info,
            ?config,
            "SDRplay device streaming"
        );
        let settle_samples = (config.sample_rate_hz / SETTLE_DIVISOR) as usize;
        let samples = SampleConsumer::new(
            consumer,
            shared.clone(),
            running,
            settle_samples,
            STALL_TIMEOUT,
        );
        Ok(Self {
            stream,
            samples,
            shared,
            radio,
        })
    }

    /// Counters and flags shared with the callbacks.
    pub fn shared(&self) -> &SharedState {
        &self.shared
    }

    /// Shared handle to the stream-callback counter.
    pub fn chunk_count_handle(&self) -> Arc<AtomicU64> {
        self.shared.callbacks.clone()
    }

    /// Shared handle to the overflow counter (drops plus gaps).
    pub fn overflow_count_handle(&self) -> Arc<AtomicU64> {
        self.shared.overflow_events.clone()
    }

    /// Shared handle to the ADC power overload counter.
    pub fn overload_count_handle(&self) -> Arc<AtomicU64> {
        self.shared.overload_count.clone()
    }

    /// The error that ended the stream, if it did not end normally.
    pub fn device_error(&self) -> Option<&SdrError> {
        self.samples.device_error()
    }

    /// The tuner filter's passband.
    pub fn passband(&self) -> Passband {
        self.radio.passband
    }

    /// What the radio is set to (no serial number).
    pub fn radio_description(&self) -> &RadioDescription {
        &self.radio
    }

    /// Record every sample handed to the decoder from now on.
    pub fn record_to(&mut self, tap: IqTap) {
        self.samples.record_to(tap);
    }

    /// Stop recording and return the tap, if one was set.
    pub fn take_recorder(&mut self) -> Option<IqTap> {
        self.samples.take_recorder()
    }
}

impl Iterator for SdrplaySource {
    type Item = Complex<f32>;

    fn next(&mut self) -> Option<Self::Item> {
        self.samples.next()
    }
}

impl Drop for SdrplaySource {
    fn drop(&mut self) {
        let shared = &self.shared;
        tracing::info!(
            callbacks = shared.callbacks.load(Ordering::Relaxed),
            dropped_packets = shared.dropped_packets.load(Ordering::Relaxed),
            dropped_samples = shared.dropped_samples.load(Ordering::Relaxed),
            sample_gaps = shared.sample_gaps.load(Ordering::Relaxed),
            resets = shared.resets.load(Ordering::Relaxed),
            overloads = shared.overload_count.load(Ordering::Relaxed),
            "SDRplay stream stopped"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdr::sdrplay_config::{Antenna, SdrplayOptions, TunerBandwidth};
    use rtrb::Consumer;
    use std::io::Write;
    use std::time::{Duration, Instant};

    fn test_context(capacity: usize) -> (CallbackContext, Consumer<[i16; 2]>) {
        let (writer, consumer) = sample_ring(capacity);
        let context = CallbackContext {
            writer,
            shared: Arc::new(SharedState::default()),
            device: None,
        };
        (context, consumer)
    }

    fn context_ptr(context: &CallbackContext) -> *mut c_void {
        ptr::from_ref(context).cast_mut().cast()
    }

    fn stream_params(first_sample_num: u32, num_samples: u32) -> StreamCbParamsT {
        StreamCbParamsT {
            first_sample_num,
            gr_changed: 0,
            rf_changed: 0,
            fs_changed: 0,
            num_samples,
        }
    }

    #[test]
    fn stream_trampoline_pushes_interleaved_samples() {
        let (context, mut consumer) = test_context(64);
        let mut xi = [1_i16, 2, 3];
        let mut xq = [-1_i16, -2, -3];
        let mut params = stream_params(10, 3);
        // SAFETY: valid arrays of 3 samples, params and context.
        unsafe {
            stream_callback(
                xi.as_mut_ptr(),
                xq.as_mut_ptr(),
                &mut params,
                3,
                0,
                context_ptr(&context),
            );
        }
        assert_eq!(consumer.slots(), 3);
        assert_eq!(consumer.pop().unwrap(), [1, -1]);
        assert_eq!(consumer.pop().unwrap(), [2, -2]);
        assert_eq!(context.shared.callbacks.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn stream_trampoline_counts_reset_and_tolerates_null_params() {
        let (context, mut consumer) = test_context(64);
        let mut xi = [5_i16; 4];
        let mut xq = [6_i16; 4];
        // SAFETY: valid arrays of 4 samples; null params is allowed.
        unsafe {
            stream_callback(
                xi.as_mut_ptr(),
                xq.as_mut_ptr(),
                ptr::null_mut(),
                4,
                1,
                context_ptr(&context),
            );
        }
        assert_eq!(consumer.slots(), 4);
        assert_eq!(consumer.pop().unwrap(), [5, 6]);
        assert_eq!(context.shared.resets.load(Ordering::Relaxed), 1);
        assert_eq!(context.shared.sample_gaps.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn stream_trampoline_ignores_null_pointers() {
        let (context, consumer) = test_context(64);
        let mut xq = [0_i16; 2];
        let mut params = stream_params(0, 2);
        // SAFETY: null sample and context pointers must be ignored.
        unsafe {
            stream_callback(
                ptr::null_mut(),
                xq.as_mut_ptr(),
                &mut params,
                2,
                0,
                context_ptr(&context),
            );
            stream_callback(
                xq.as_mut_ptr(),
                xq.as_mut_ptr(),
                &mut params,
                2,
                0,
                ptr::null_mut(),
            );
        }
        assert_eq!(consumer.slots(), 0);
        assert!(!context.shared.callback_panicked.load(Ordering::Relaxed));
    }

    #[test]
    fn stream_trampoline_drops_when_full() {
        let (context, consumer) = test_context(MIN_TEST_RING);
        let mut xi = vec![0_i16; MIN_TEST_RING + 1];
        let mut xq = xi.clone();
        let count = xi.len() as c_uint;
        let mut params = stream_params(0, count);
        // SAFETY: arrays hold `count` samples.
        unsafe {
            stream_callback(
                xi.as_mut_ptr(),
                xq.as_mut_ptr(),
                &mut params,
                count,
                0,
                context_ptr(&context),
            );
        }
        assert_eq!(consumer.slots(), 0);
        assert_eq!(context.shared.dropped_packets.load(Ordering::Relaxed), 1);
        assert_eq!(context.shared.overflow_events.load(Ordering::Relaxed), 1);
    }

    /// Ring size used by the overflow test (the ring rounds nothing up).
    const MIN_TEST_RING: usize = 8;

    /// `sdrplay_api_Tuner_A`.
    const TUNER_A: TunerSelectT = 1;

    fn send_event(context: &CallbackContext, event_id: EventT, params: Option<EventParamsT>) {
        let mut params = params;
        let params_ptr = params.as_mut().map_or(ptr::null_mut(), ptr::from_mut);
        // SAFETY: params is null or valid; context is valid.
        unsafe { event_callback(event_id, TUNER_A, params_ptr, context_ptr(context)) };
    }

    #[test]
    fn event_trampoline_gain_change() {
        let (context, _consumer) = test_context(16);
        let params = EventParamsT {
            gain_params: GainCbParamT {
                g_rdb: 40,
                lna_g_rdb: 19,
                curr_gain: 0.0,
            },
        };
        send_event(&context, EVENT_GAIN_CHANGE, Some(params));
        assert_eq!(context.shared.gain_reduction_db.load(Ordering::Relaxed), 40);
        assert_eq!(
            context.shared.lna_gain_reduction_db.load(Ordering::Relaxed),
            19
        );
    }

    #[test]
    fn event_trampoline_overload_without_handle() {
        let (context, _consumer) = test_context(16);
        let overload = |change| EventParamsT {
            power_overload_params: PowerOverloadCbParamT {
                power_overload_change_type: change,
            },
        };
        send_event(
            &context,
            EVENT_POWER_OVERLOAD_CHANGE,
            Some(overload(OVERLOAD_DETECTED)),
        );
        assert!(context.shared.overload_active.load(Ordering::Relaxed));
        assert_eq!(context.shared.overload_count.load(Ordering::Relaxed), 1);
        send_event(&context, EVENT_POWER_OVERLOAD_CHANGE, Some(overload(1)));
        assert!(!context.shared.overload_active.load(Ordering::Relaxed));
    }

    #[test]
    fn event_trampoline_removed_failure_and_unknown() {
        let (context, _consumer) = test_context(16);
        send_event(&context, 3, None);
        assert!(!context.shared.device_removed.load(Ordering::Relaxed));
        send_event(&context, EVENT_DEVICE_REMOVED, None);
        assert!(context.shared.device_removed.load(Ordering::Relaxed));
        send_event(&context, EVENT_DEVICE_FAILURE, None);
        assert!(context.shared.device_failure.load(Ordering::Relaxed));
        // SAFETY: a null context must be ignored.
        unsafe {
            event_callback(
                EVENT_DEVICE_REMOVED,
                TUNER_A,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
    }

    #[test]
    fn decode_event_needs_params_for_gain_and_overload() {
        assert_eq!(
            decode_event(EVENT_GAIN_CHANGE, None),
            DeviceEvent::Other(EVENT_GAIN_CHANGE)
        );
        assert_eq!(
            decode_event(EVENT_POWER_OVERLOAD_CHANGE, None),
            DeviceEvent::Other(EVENT_POWER_OVERLOAD_CHANGE)
        );
        assert_eq!(decode_event(99, None), DeviceEvent::Other(99));
    }

    fn profile_a() -> SdrplayConfig {
        SdrplayOptions {
            center_frequency_hz: 852_453_125,
            sample_rate_hz: 6_000_000,
            buffer_ms: 500,
            ..SdrplayOptions::default()
        }
        .validate()
        .unwrap()
    }

    #[test]
    fn apply_config_writes_profile_a() {
        // SAFETY: these structs are plain C data; all-zero is valid.
        let (mut device, mut channel): (DevParamsT, RxChannelParamsT) =
            unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        channel.ctrl_params.agc.enable = 2; // API default: 50 Hz AGC.
        let config = SdrplayConfig {
            antenna: Antenna::B,
            ppm: 1.25,
            ..profile_a()
        };
        apply_config(&mut device, &mut channel, &config);
        assert_eq!(device.fs_freq.fs_hz, 6_000_000.0);
        assert_eq!(device.ppm, 1.25);
        assert_eq!(device.rsp_dx_params.antenna_sel, 1);
        let tuner = &channel.tuner_params;
        assert_eq!(tuner.bw_type, 5000);
        assert_eq!(tuner.if_type, IF_ZERO);
        assert_eq!(tuner.lo_mode, LO_AUTO);
        assert_eq!(tuner.gain.g_rdb, 40);
        assert_eq!(tuner.gain.lna_state, 5);
        assert_eq!(tuner.gain.min_gr, NORMAL_MIN_GR);
        assert_eq!(tuner.rf_freq.rf_hz, 852_453_125.0);
        let control = &channel.ctrl_params;
        assert_eq!(
            (control.dc_offset.dc_enable, control.dc_offset.iq_enable),
            (1, 1)
        );
        assert_eq!(control.decimation.enable, 0);
        assert_eq!(control.agc.enable, AGC_DISABLE);
    }

    #[test]
    fn apply_config_auto_gain() {
        // SAFETY: as above.
        let (mut device, mut channel): (DevParamsT, RxChannelParamsT) =
            unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        let config = SdrplayConfig {
            agc: AgcMode::FiveHz,
            bandwidth: TunerBandwidth::Khz1536,
            ..profile_a()
        };
        apply_config(&mut device, &mut channel, &config);
        assert_eq!(channel.ctrl_params.agc.enable, AGC_5HZ);
        assert_eq!(channel.ctrl_params.agc.set_point_dbfs, AGC_SET_POINT_DBFS);
        assert_eq!(channel.tuner_params.bw_type, 1536);
    }

    #[test]
    fn chars_to_string_stops_at_nul() {
        let mut chars = [0 as c_char; 8];
        for (slot, byte) in chars.iter_mut().zip(b"AB12") {
            *slot = *byte as c_char;
        }
        assert_eq!(chars_to_string(&chars), "AB12");
        assert_eq!(chars_to_string(&[0; 4]), "");
        assert_eq!(chars_to_string(&chars[..2]), "AB");
    }

    // ---- Hardware tests: run on the PC with the RSPdx-R2 attached ----
    // cargo test -p trunker --release --features sdrplay hardware_ -- --ignored --nocapture --test-threads=1

    /// Pull samples for `duration` after the first one arrives.
    fn stream_for(
        source: &mut SdrplaySource,
        duration: Duration,
        mut each: impl FnMut(Complex<f32>),
    ) -> u64 {
        let mut count = 0_u64;
        let mut started = None;
        for sample in source.by_ref() {
            let start = *started.get_or_insert_with(Instant::now);
            each(sample);
            count += 1;
            if count.is_multiple_of(65_536) && start.elapsed() >= duration {
                break;
            }
        }
        count
    }

    #[test]
    #[ignore = "needs an SDRplay device (H1)"]
    fn hardware_h1_lists_rspdx_r2() {
        let devices = enumerate_devices().unwrap();
        for device in &devices {
            println!("{}", device.listing_line());
        }
        assert!(
            devices
                .iter()
                .any(|d| d.hardware_version == 7 && !d.serial.is_empty())
        );
    }

    #[test]
    #[ignore = "needs an SDRplay device (H2); run with --release"]
    fn hardware_h2_streams_five_seconds_without_drops() {
        let running = Arc::new(AtomicBool::new(true));
        let mut source = SdrplaySource::open(&profile_a(), running).unwrap();
        let mut capture = std::env::var_os("TRUNKER_SDRPLAY_CAPTURE")
            .map(|path| std::io::BufWriter::new(std::fs::File::create(path).unwrap()));
        let count = stream_for(&mut source, Duration::from_secs(5), |sample| {
            if let Some(file) = capture.as_mut() {
                file.write_all(&sample.re.to_le_bytes()).unwrap();
                file.write_all(&sample.im.to_le_bytes()).unwrap();
            }
        });
        let shared = source.shared();
        let drops = shared.dropped_packets.load(Ordering::Relaxed);
        let gaps = shared.sample_gaps.load(Ordering::Relaxed);
        println!("samples={count} drops={drops} gaps={gaps}");
        assert!(
            source.device_error().is_none(),
            "{:?}",
            source.device_error()
        );
        assert!(
            (count as f64 - 30e6).abs() / 30e6 < 0.01,
            "got {count} samples"
        );
        assert_eq!((drops, gaps), (0, 0));
    }

    #[test]
    #[ignore = "needs an SDRplay device (H3); run with --release"]
    fn hardware_h3_no_clipping_at_default_gain() {
        let running = Arc::new(AtomicBool::new(true));
        let mut source = SdrplaySource::open(&profile_a(), running).unwrap();
        let full_scale = 32767.0 / 32768.0;
        let (mut clipped, mut power) = (0_u64, 0.0_f64);
        let count = stream_for(&mut source, Duration::from_secs(2), |sample| {
            if sample.re.abs() >= full_scale || sample.im.abs() >= full_scale {
                clipped += 1;
            }
            power += f64::from(sample.norm_sqr());
        });
        let average_dbfs = 10.0 * (power / count as f64).log10();
        let clipped_fraction = clipped as f64 / count as f64;
        println!("average {average_dbfs:.1} dBFS, clipped fraction {clipped_fraction:.2e}");
        assert!(clipped_fraction < 1e-4);
    }

    #[test]
    #[ignore = "needs an SDRplay device; unplug it when told (H7)"]
    fn hardware_h7_unplug_reports_device_removed() {
        let running = Arc::new(AtomicBool::new(true));
        let mut source = SdrplaySource::open(&profile_a(), running).unwrap();
        println!("streaming: unplug the RSP USB cable now");
        let count = source.by_ref().count();
        println!(
            "stream ended after {count} samples: {:?}",
            source.device_error()
        );
        assert!(matches!(
            source.device_error(),
            Some(SdrError::DeviceRemoved)
        ));
    }

    #[test]
    #[ignore = "needs an SDRplay device held open by SDRconnect (H8)"]
    fn hardware_h8_busy_device_gives_clear_error() {
        let running = Arc::new(AtomicBool::new(true));
        let err = SdrplaySource::open(&profile_a(), running)
            .unwrap_err()
            .to_string();
        println!("{err}");
        assert!(err.contains("SDRconnect"), "{err}");
    }

    #[test]
    #[ignore = "needs an SDRplay device (H9)"]
    fn hardware_h9_reopens_immediately() {
        for attempt in 0..2 {
            let running = Arc::new(AtomicBool::new(true));
            let mut source = SdrplaySource::open(&profile_a(), running).unwrap();
            let count = stream_for(&mut source, Duration::from_secs(1), |_| {});
            println!("attempt {attempt}: {count} samples");
            assert!(source.device_error().is_none());
        }
    }
}
