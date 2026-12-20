//! The safe half of the SDRplay source: sample ring, shared counters,
//! callback bodies and the decode-thread consumer.
//!
//! The SDRplay API calls the stream and event callbacks on its own
//! thread. The `extern "C"` trampolines (feature `sdrplay`) turn the raw
//! pointers into slices and Rust values and call [`StreamWriter::on_stream`]
//! and [`handle_event`] here. Nothing in the callback path blocks,
//! allocates or logs: the writer is taken with `try_lock`, a full ring
//! drops the whole packet, and state changes go into atomics that the
//! decode thread reads and logs.

use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use num_complex::Complex;
use rtrb::{Consumer, Producer, RingBuffer};

use super::error::SdrError;
use super::iq_recorder::IqTap;

/// Scale from a signed 16-bit sample to a float in [-1, 1).
///
/// The same scale SoapySDRPlay uses for CF32 output.
pub const I16_TO_F32_SCALE: f32 = 1.0 / 32768.0;

/// Samples converted per refill on the decode thread.
pub const CONSUMER_CHUNK_SAMPLES: usize = 8192;

/// Smallest ring, in samples, whatever `buffer_ms` says.
pub const MIN_RING_SAMPLES: usize = 16_384;

/// How long the decode thread sleeps when the ring is empty.
pub const IDLE_SLEEP: Duration = Duration::from_millis(1);

/// How long without samples before the stream counts as stalled.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(2);

/// Fraction of a second discarded after start-up while the radio settles
/// (one fifth = 200 ms, as `SoapySource` does).
pub const SETTLE_DIVISOR: u32 = 5;

/// Counters and flags shared between the callbacks and the decode thread.
#[derive(Debug, Default)]
pub struct SharedState {
    /// Stream callbacks received.
    pub callbacks: Arc<AtomicU64>,
    /// Overflow events: dropped packets plus sample-number gaps.
    pub overflow_events: Arc<AtomicU64>,
    /// Packets dropped because the ring was full or busy.
    pub dropped_packets: AtomicU64,
    /// Samples lost in dropped packets.
    pub dropped_samples: AtomicU64,
    /// Packets whose first sample number did not follow the previous one.
    pub sample_gaps: AtomicU64,
    /// Callbacks with the `reset` flag set.
    pub resets: AtomicU64,
    /// Power overload events detected.
    pub overload_count: Arc<AtomicU64>,
    /// Whether the radio is currently in power overload.
    pub overload_active: AtomicBool,
    /// The API reported the device as removed.
    pub device_removed: AtomicBool,
    /// The API reported a device failure.
    pub device_failure: AtomicBool,
    /// A callback panicked (the panic was caught).
    pub callback_panicked: AtomicBool,
    /// Last reported IF gain reduction in dB.
    pub gain_reduction_db: AtomicU32,
    /// Last reported LNA gain reduction in dB.
    pub lna_gain_reduction_db: AtomicU32,
}

impl SharedState {
    /// Count a dropped packet of `samples` samples.
    fn record_drop(&self, samples: usize) {
        self.dropped_packets.fetch_add(1, Ordering::Relaxed);
        self.dropped_samples
            .fetch_add(samples as u64, Ordering::Relaxed);
        self.overflow_events.fetch_add(1, Ordering::Relaxed);
    }
}

/// Run a callback body, catching any panic so it never unwinds into C.
///
/// A caught panic sets [`SharedState::callback_panicked`].
pub fn run_guarded(shared: &SharedState, body: impl FnOnce()) {
    if panic::catch_unwind(AssertUnwindSafe(body)).is_err() {
        shared.callback_panicked.store(true, Ordering::Relaxed);
    }
}

/// Number of ring slots for `buffer_ms` milliseconds at `sample_rate_hz`.
pub fn ring_capacity(buffer_ms: u32, sample_rate_hz: u32) -> usize {
    let samples = u64::from(buffer_ms) * u64::from(sample_rate_hz) / 1000;
    usize::try_from(samples)
        .unwrap_or(usize::MAX)
        .max(MIN_RING_SAMPLES)
}

/// Create the ring: the writer for the callback, the raw consumer for the
/// decode thread.
pub fn sample_ring(capacity: usize) -> (Mutex<StreamWriter>, Consumer<[i16; 2]>) {
    let (producer, consumer) = RingBuffer::new(capacity);
    let writer = StreamWriter {
        producer,
        next_sample_number: None,
    };
    (Mutex::new(writer), consumer)
}

/// Producer side of the ring, owned by the stream callback.
pub struct StreamWriter {
    producer: Producer<[i16; 2]>,
    /// `firstSampleNum` expected in the next packet.
    next_sample_number: Option<u32>,
}

impl StreamWriter {
    /// Handle one stream callback: push the packet or drop it whole.
    ///
    /// `xi` and `xq` must have the same length; the shorter one wins.
    /// `first_sample_number` is `firstSampleNum`, or `None` if the API
    /// gave no parameters (the gap check is then skipped).
    /// Called through `try_lock`, so a busy writer also counts as a drop.
    pub fn on_stream(
        writer: &Mutex<StreamWriter>,
        shared: &SharedState,
        xi: &[i16],
        xq: &[i16],
        first_sample_number: Option<u32>,
        reset: bool,
    ) {
        shared.callbacks.fetch_add(1, Ordering::Relaxed);
        if reset {
            shared.resets.fetch_add(1, Ordering::Relaxed);
        }
        let samples = xi.len().min(xq.len());
        let Ok(mut writer) = writer.try_lock() else {
            shared.record_drop(samples);
            return;
        };
        if let Some(first) = first_sample_number {
            writer.check_gap(shared, first, samples, reset);
        }
        if writer.producer.slots() < samples {
            shared.record_drop(samples);
            return;
        }
        if let Ok(chunk) = writer.producer.write_chunk_uninit(samples) {
            chunk.fill_from_iter(xi.iter().zip(xq).map(|(&i, &q)| [i, q]));
        }
    }

    /// Count a gap when the packet does not start where the last ended.
    fn check_gap(&mut self, shared: &SharedState, first: u32, samples: usize, reset: bool) {
        if let Some(expected) = self.next_sample_number
            && !reset
            && expected != first
        {
            shared.sample_gaps.fetch_add(1, Ordering::Relaxed);
            shared.overflow_events.fetch_add(1, Ordering::Relaxed);
        }
        // Sample numbers are a wrapping 32-bit counter; truncation is intended.
        self.next_sample_number = Some(first.wrapping_add(samples as u32));
    }
}

/// An event from the SDRplay API, decoded from `sdrplay_api_EventT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceEvent {
    /// Gain changed; values in dB of reduction.
    GainChange {
        /// IF gain reduction.
        gain_reduction_db: u32,
        /// LNA gain reduction.
        lna_gain_reduction_db: u32,
    },
    /// Power overload detected.
    OverloadDetected,
    /// Power overload cleared.
    OverloadCorrected,
    /// The device was unplugged.
    DeviceRemoved,
    /// The device failed.
    DeviceFailure,
    /// Any other event (e.g. RSPduo mode changes), by raw id.
    Other(i32),
}

/// Handle one API event.
///
/// Returns whether the event must be acknowledged: overload events need
/// a `sdrplay_api_Update` with `OverloadMsgAck`, which the caller sends.
#[must_use]
pub fn handle_event(shared: &SharedState, event: DeviceEvent) -> bool {
    match event {
        DeviceEvent::GainChange {
            gain_reduction_db,
            lna_gain_reduction_db,
        } => {
            shared
                .gain_reduction_db
                .store(gain_reduction_db, Ordering::Relaxed);
            shared
                .lna_gain_reduction_db
                .store(lna_gain_reduction_db, Ordering::Relaxed);
            false
        }
        DeviceEvent::OverloadDetected => {
            shared.overload_count.fetch_add(1, Ordering::Relaxed);
            shared.overload_active.store(true, Ordering::Relaxed);
            true
        }
        DeviceEvent::OverloadCorrected => {
            shared.overload_active.store(false, Ordering::Relaxed);
            true
        }
        DeviceEvent::DeviceRemoved => {
            shared.device_removed.store(true, Ordering::Relaxed);
            false
        }
        DeviceEvent::DeviceFailure => {
            shared.device_failure.store(true, Ordering::Relaxed);
            false
        }
        DeviceEvent::Other(_) => false,
    }
}

/// Convert one interleaved i16 I/Q pair to CF32.
pub fn i16_to_cf32([i, q]: [i16; 2]) -> Complex<f32> {
    Complex::new(
        f32::from(i) * I16_TO_F32_SCALE,
        f32::from(q) * I16_TO_F32_SCALE,
    )
}

/// Flag states the consumer last logged, to log only transitions.
#[derive(Debug, Default)]
struct LoggedFlags {
    overload_active: bool,
    callback_panicked: bool,
}

/// Decode-thread side: drains the ring and yields CF32 samples.
pub struct SampleConsumer {
    consumer: Consumer<[i16; 2]>,
    shared: Arc<SharedState>,
    running: Arc<AtomicBool>,
    chunk: Vec<Complex<f32>>,
    position: usize,
    settle_remaining: usize,
    stall_timeout: Duration,
    last_data: Instant,
    logged: LoggedFlags,
    error: Option<SdrError>,
    /// Records every chunk handed to the decoder (`--record-iq`).
    recorder: Option<IqTap>,
}

impl SampleConsumer {
    /// Wrap a ring consumer. The first `settle_samples` samples are
    /// discarded; `stall_timeout` without data ends the stream with
    /// [`SdrError::StreamStalled`].
    pub fn new(
        consumer: Consumer<[i16; 2]>,
        shared: Arc<SharedState>,
        running: Arc<AtomicBool>,
        settle_samples: usize,
        stall_timeout: Duration,
    ) -> Self {
        Self {
            consumer,
            shared,
            running,
            chunk: Vec::with_capacity(CONSUMER_CHUNK_SAMPLES),
            position: 0,
            settle_remaining: settle_samples,
            stall_timeout,
            last_data: Instant::now(),
            logged: LoggedFlags::default(),
            error: None,
            recorder: None,
        }
    }

    /// Record every sample from now on through `tap`.
    pub fn record_to(&mut self, tap: IqTap) {
        self.recorder = Some(tap);
    }

    /// Stop recording and return the tap, if one was set.
    pub fn take_recorder(&mut self) -> Option<IqTap> {
        self.recorder.take()
    }

    /// The error that ended the stream, if it did not end normally.
    pub fn device_error(&self) -> Option<&SdrError> {
        self.error.as_ref()
    }

    /// Move up to one chunk from the ring into `self.chunk`, skipping
    /// settling samples. Returns whether any samples were taken.
    fn refill(&mut self) -> bool {
        let available = self.consumer.slots().min(CONSUMER_CHUNK_SAMPLES);
        if available == 0 {
            return false;
        }
        let Ok(read) = self.consumer.read_chunk(available) else {
            return false;
        };
        let skip = self.settle_remaining.min(available);
        self.settle_remaining -= skip;
        let (first, second) = read.as_slices();
        self.chunk.clear();
        self.chunk.extend(
            first
                .iter()
                .chain(second)
                .skip(skip)
                .map(|&pair| i16_to_cf32(pair)),
        );
        read.commit_all();
        if let Some(tap) = &mut self.recorder {
            tap.record(&self.chunk);
        }
        self.position = 0;
        self.last_data = Instant::now();
        true
    }

    /// Why the stream must end now, if it must: device removed or
    /// failed, stopped, or stalled. `Some(None)` is a normal stop.
    #[allow(clippy::option_option)]
    fn end_reason(&self) -> Option<Option<SdrError>> {
        if self.shared.device_removed.load(Ordering::Relaxed) {
            return Some(Some(SdrError::DeviceRemoved));
        }
        if self.shared.device_failure.load(Ordering::Relaxed) {
            return Some(Some(SdrError::DeviceFailure));
        }
        if !self.running.load(Ordering::Relaxed) {
            return Some(None);
        }
        let silent = self.last_data.elapsed();
        (silent >= self.stall_timeout).then_some(Some(SdrError::StreamStalled {
            milliseconds: silent.as_millis(),
        }))
    }

    /// Log overload and panic flag changes made by the callbacks.
    fn log_flag_changes(&mut self) {
        let overload = self.shared.overload_active.load(Ordering::Relaxed);
        if overload != self.logged.overload_active {
            self.logged.overload_active = overload;
            if overload {
                tracing::warn!(
                    count = self.shared.overload_count.load(Ordering::Relaxed),
                    "SDRplay power overload: raise --lna-state or --if-gain-reduction"
                );
            } else {
                tracing::info!("SDRplay power overload cleared");
            }
        }
        let panicked = self.shared.callback_panicked.load(Ordering::Relaxed);
        if panicked && !self.logged.callback_panicked {
            self.logged.callback_panicked = true;
            tracing::error!("SDRplay callback panicked; samples may be missing");
        }
    }
}

impl Iterator for SampleConsumer {
    type Item = Complex<f32>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(&sample) = self.chunk.get(self.position) {
                self.position += 1;
                return Some(sample);
            }
            if self.error.is_some() {
                return None;
            }
            if self.refill() {
                continue;
            }
            self.log_flag_changes();
            if let Some(reason) = self.end_reason() {
                self.error = reason;
                return None;
            }
            thread::sleep(IDLE_SLEEP);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(capacity: usize) -> (Mutex<StreamWriter>, Consumer<[i16; 2]>, Arc<SharedState>) {
        let (writer, consumer) = sample_ring(capacity);
        (writer, consumer, Arc::new(SharedState::default()))
    }

    fn consumer_for(
        consumer: Consumer<[i16; 2]>,
        shared: &Arc<SharedState>,
        running: bool,
        settle: usize,
    ) -> SampleConsumer {
        SampleConsumer::new(
            consumer,
            shared.clone(),
            Arc::new(AtomicBool::new(running)),
            settle,
            Duration::from_millis(50),
        )
    }

    fn load(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }

    #[test]
    fn delivers_samples_in_order() {
        let (writer, consumer, shared) = setup(64);
        StreamWriter::on_stream(&writer, &shared, &[1, 2, 3], &[-1, -2, -3], Some(0), false);
        StreamWriter::on_stream(&writer, &shared, &[4], &[-4], Some(3), false);
        let samples: Vec<_> = consumer_for(consumer, &shared, false, 0).collect();
        let expected: Vec<_> = (1..=4).map(|n| i16_to_cf32([n, -n])).collect();
        assert_eq!(samples, expected);
        assert_eq!(load(&shared.callbacks), 2);
        assert_eq!(load(&shared.overflow_events), 0);
    }

    /// A live-like stream through the recorder reads back, through the
    /// WAV reader, as exactly the samples the decoder was given: after
    /// the settling discard, bit for bit, across several refills.
    #[test]
    fn recording_reads_back_as_exactly_what_the_decoder_got() {
        use crate::sdr::iq_recorder::{IqRecorder, SourceCounts};
        use crate::sdr::iq_sidecar::{BuildInfo, GainSettings, RadioDescription};
        use crate::sdr::wav_reader::WavIqReader;

        const SETTLE: usize = 1000;
        const TOTAL: usize = 3 * CONSUMER_CHUNK_SAMPLES + 123;
        let (writer, consumer, shared) = setup(TOTAL);
        let value = |n: usize| (n as i32 * 7919 % 65_536 - 32_768) as i16;
        let xi: Vec<i16> = (0..TOTAL).map(value).collect();
        let xq: Vec<i16> = (0..TOTAL).map(|n| value(n + 17)).collect();
        for (number, (i, q)) in xi.chunks(1000).zip(xq.chunks(1000)).enumerate() {
            let first = Some((number * 1000) as u32);
            StreamWriter::on_stream(&writer, &shared, i, q, first, false);
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.wav");
        let radio = RadioDescription {
            center_frequency_hz: 852_453_125,
            sample_rate_hz: 6_000_000,
            driver: "sdrplay_api".into(),
            model: Some("RSPdx-R2".into()),
            antenna: Some("A".into()),
            ppm: Some(0.0),
            gain: GainSettings::Sdrplay {
                lna_state: 5,
                if_gain_reduction_db: 40,
                agc: false,
                bandwidth_khz: 5000,
            },
            passband: crate::sdr::passband::Passband::Analog {
                bandwidth_hz: 5_000_000,
            },
            device_center_frequency_hz: None,
            device_sample_rate_hz: None,
        };
        let build = BuildInfo {
            trunker_version: "test".into(),
            git_sha: None,
        };
        let (recorder, tap) = IqRecorder::start(&path, radio, build).unwrap();
        let mut source = consumer_for(consumer, &shared, false, SETTLE);
        source.record_to(tap);
        let decoded: Vec<_> = source.by_ref().collect();
        let sidecar = recorder
            .finish(source.take_recorder(), SourceCounts::default())
            .unwrap();

        assert_eq!(decoded.len(), TOTAL - SETTLE);
        assert_eq!(sidecar.samples_written, decoded.len() as u64);
        assert_eq!(sidecar.clipped_samples, 0);
        let recorded: Vec<_> = WavIqReader::open(&path).unwrap().collect();
        assert_eq!(recorded, decoded);
    }

    #[test]
    fn full_ring_drops_whole_packet() {
        let (writer, mut consumer, shared) = setup(4);
        StreamWriter::on_stream(&writer, &shared, &[1, 2, 3], &[0; 3], Some(0), false);
        StreamWriter::on_stream(&writer, &shared, &[4, 5], &[0; 2], Some(3), false);
        assert_eq!(consumer.slots(), 3, "second packet must not be split");
        assert_eq!(load(&shared.dropped_packets), 1);
        assert_eq!(load(&shared.dropped_samples), 2);
        assert_eq!(load(&shared.overflow_events), 1);
        assert_eq!(consumer.pop().unwrap(), [1, 0]);
    }

    #[test]
    fn busy_writer_counts_as_drop() {
        let (writer, _consumer, shared) = setup(16);
        let _held = writer.lock().unwrap();
        StreamWriter::on_stream(&writer, &shared, &[1, 2], &[3, 4], Some(0), false);
        assert_eq!(load(&shared.dropped_packets), 1);
        assert_eq!(load(&shared.dropped_samples), 2);
    }

    #[test]
    fn counts_resets_and_gaps() {
        let (writer, _consumer, shared) = setup(64);
        StreamWriter::on_stream(&writer, &shared, &[0; 4], &[0; 4], Some(100), false);
        StreamWriter::on_stream(&writer, &shared, &[0; 4], &[0; 4], Some(104), false);
        assert_eq!(load(&shared.sample_gaps), 0);
        StreamWriter::on_stream(&writer, &shared, &[0; 4], &[0; 4], Some(200), false);
        assert_eq!(load(&shared.sample_gaps), 1);
        assert_eq!(load(&shared.overflow_events), 1);
        // A reset restarts numbering: no gap, but the reset is counted.
        StreamWriter::on_stream(&writer, &shared, &[0; 4], &[0; 4], Some(0), true);
        assert_eq!(load(&shared.sample_gaps), 1);
        assert_eq!(load(&shared.resets), 1);
    }

    #[test]
    fn missing_sample_number_skips_gap_check() {
        let (writer, _consumer, shared) = setup(64);
        StreamWriter::on_stream(&writer, &shared, &[0; 4], &[0; 4], Some(100), false);
        StreamWriter::on_stream(&writer, &shared, &[0; 4], &[0; 4], None, false);
        assert_eq!(load(&shared.sample_gaps), 0);
        assert_eq!(load(&shared.callbacks), 2);
    }

    #[test]
    fn sample_numbers_wrap() {
        let (writer, _consumer, shared) = setup(64);
        StreamWriter::on_stream(
            &writer,
            &shared,
            &[0; 4],
            &[0; 4],
            Some(u32::MAX - 1),
            false,
        );
        StreamWriter::on_stream(&writer, &shared, &[0; 4], &[0; 4], Some(2), false);
        assert_eq!(load(&shared.sample_gaps), 0);
    }

    #[test]
    fn mismatched_lengths_use_shorter() {
        let (writer, mut consumer, shared) = setup(16);
        StreamWriter::on_stream(&writer, &shared, &[1, 2, 3], &[4], Some(0), false);
        assert_eq!(consumer.slots(), 1);
        assert_eq!(consumer.pop().unwrap(), [1, 4]);
    }

    #[test]
    fn run_guarded_catches_panic() {
        let shared = SharedState::default();
        run_guarded(&shared, || {});
        assert!(!shared.callback_panicked.load(Ordering::Relaxed));
        let hook = panic::take_hook();
        panic::set_hook(Box::new(|_| {}));
        run_guarded(&shared, || panic!("boom"));
        panic::set_hook(hook);
        assert!(shared.callback_panicked.load(Ordering::Relaxed));
    }

    #[test]
    fn conversion_scale() {
        let max = i16_to_cf32([i16::MAX, i16::MIN]);
        assert!((max.re - 0.999_969_5).abs() < 1e-6);
        assert_eq!(max.im, -1.0);
        assert_eq!(i16_to_cf32([0, 16384]), Complex::new(0.0, 0.5));
    }

    #[test]
    fn ring_capacity_from_buffer_ms() {
        assert_eq!(ring_capacity(500, 6_000_000), 3_000_000);
        assert_eq!(ring_capacity(1, 2_400_000), MIN_RING_SAMPLES);
    }

    #[test]
    fn settle_samples_are_discarded() {
        let (writer, consumer, shared) = setup(64);
        StreamWriter::on_stream(&writer, &shared, &[1, 2, 3], &[0; 3], Some(0), false);
        StreamWriter::on_stream(&writer, &shared, &[4, 5], &[0; 2], Some(3), false);
        let first: Vec<f32> = consumer_for(consumer, &shared, false, 4)
            .map(|s| s.re * 32768.0)
            .collect();
        assert_eq!(first, vec![5.0]);
    }

    #[test]
    fn stops_when_not_running_and_empty() {
        let (_writer, consumer, shared) = setup(16);
        let mut source = consumer_for(consumer, &shared, false, 0);
        assert_eq!(source.next(), None);
        assert!(source.device_error().is_none());
    }

    #[test]
    fn stall_timeout_ends_stream_with_error() {
        let (_writer, consumer, shared) = setup(16);
        let mut source = consumer_for(consumer, &shared, true, 0);
        let started = Instant::now();
        assert_eq!(source.next(), None);
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(matches!(
            source.device_error(),
            Some(SdrError::StreamStalled { milliseconds }) if *milliseconds >= 50
        ));
        assert_eq!(source.next(), None, "stays ended");
    }

    #[test]
    fn removed_and_failure_flags_end_stream() {
        for (event, expected) in [
            (DeviceEvent::DeviceRemoved, "removed"),
            (DeviceEvent::DeviceFailure, "failure"),
        ] {
            let (_writer, consumer, shared) = setup(16);
            assert!(!handle_event(&shared, event), "no ack");
            let mut source = consumer_for(consumer, &shared, true, 0);
            assert_eq!(source.next(), None);
            let message = source.device_error().unwrap().to_string();
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn buffered_samples_drain_before_device_error() {
        let (writer, consumer, shared) = setup(16);
        StreamWriter::on_stream(&writer, &shared, &[7], &[7], Some(0), false);
        assert!(!handle_event(&shared, DeviceEvent::DeviceRemoved));
        let mut source = consumer_for(consumer, &shared, true, 0);
        assert!(source.next().is_some());
        assert_eq!(source.next(), None);
        assert!(matches!(
            source.device_error(),
            Some(SdrError::DeviceRemoved)
        ));
    }

    #[test]
    fn overload_events_update_state_and_need_an_ack() {
        let shared = SharedState::default();
        assert!(handle_event(&shared, DeviceEvent::OverloadDetected));
        assert!(shared.overload_active.load(Ordering::Relaxed));
        assert_eq!(load(&shared.overload_count), 1);
        assert!(handle_event(&shared, DeviceEvent::OverloadCorrected));
        assert!(!shared.overload_active.load(Ordering::Relaxed));
        assert_eq!(load(&shared.overload_count), 1);
    }

    #[test]
    fn gain_change_and_other_events() {
        let shared = SharedState::default();
        let gain = DeviceEvent::GainChange {
            gain_reduction_db: 40,
            lna_gain_reduction_db: 19,
        };
        assert!(!handle_event(&shared, gain), "no ack");
        assert!(!handle_event(&shared, DeviceEvent::Other(3)), "no ack");
        assert_eq!(shared.gain_reduction_db.load(Ordering::Relaxed), 40);
        assert_eq!(shared.lna_gain_reduction_db.load(Ordering::Relaxed), 19);
        assert!(!shared.device_removed.load(Ordering::Relaxed));
    }
}
