//! Record a live radio's IQ while it is decoded (`--record-iq`, #144).
//!
//! The source hands every chunk it gives the decoder to an [`IqTap`],
//! after the driver and the settling discard and before the DC blocker
//! and channelizer. The tap converts the samples to 16-bit pairs, packs
//! them into batches, and passes each full batch to a writer thread
//! through a bounded queue. It never blocks: when the queue is full the
//! batch is dropped and counted, with a warning at most every
//! [`DROP_WARNING_INTERVAL`]. The writer thread appends the batches to a
//! WAV file ([`IqWavWriter`]); a write error (a full disk) stops the
//! recording with a warning, never the decode.
//!
//! [`IqRecorder::finish`] sends the last partial batch, waits for the
//! writer, finalises the header and writes the sidecar
//! ([`super::iq_sidecar`]) with the totals.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use num_complex::Complex;

use super::error::RecordError;
use super::iq_sidecar::{BuildInfo, IqSidecar, RadioDescription, sidecar_path};
use super::wav_reader::{BYTES_PER_SAMPLE, I16_FULL_SCALE};
use super::wav_writer::{IqWavWriter, RIFF_MAX_BYTES};
use crate::output::time::format_utc_timestamp;

/// Complex samples per batch: 256 KiB of WAV data, 11 ms at 6 MS/s.
pub const BATCH_SAMPLES: usize = 65_536;

/// Seconds of samples the queue holds while the disk stalls (46 MiB at
/// 6 MS/s).
pub const QUEUE_SECONDS: u64 = 2;

/// Fewest batches in the queue, whatever the sample rate.
const MIN_QUEUE_BATCHES: usize = 2;

/// Shortest time between two warnings about dropped batches.
pub const DROP_WARNING_INTERVAL: Duration = Duration::from_secs(10);

/// Sizes of a recorder's batches and queue, and its RF64 switch point;
/// tests make them small.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecorderLimits {
    /// Complex samples per batch.
    batch_samples: usize,
    /// Batches the queue holds.
    queue_batches: usize,
    /// Largest RIFF size, in bytes, before the file switches to RF64.
    rf64_threshold_bytes: u64,
}

impl RecorderLimits {
    /// The limits for a radio at `sample_rate_hz`: [`BATCH_SAMPLES`] per
    /// batch, [`QUEUE_SECONDS`] of queue, RF64 past 4 GiB.
    fn for_sample_rate(sample_rate_hz: u32) -> Self {
        let queued = QUEUE_SECONDS * u64::from(sample_rate_hz);
        let batches = usize::try_from(queued.div_ceil(BATCH_SAMPLES as u64)).unwrap_or(usize::MAX);
        Self {
            batch_samples: BATCH_SAMPLES,
            queue_batches: batches.max(MIN_QUEUE_BATCHES),
            rf64_threshold_bytes: RIFF_MAX_BYTES,
        }
    }
}

/// Convert one component from the readers' scale (a 16-bit value over
/// 32768) back to 16 bits, rounding half away from zero. Returns the
/// value and whether it was clipped to the 16-bit range.
///
/// A value that came from 16 bits converts back exactly. A NaN becomes 0.
fn quantize(value: f32) -> (i16, bool) {
    let scaled = value * I16_FULL_SCALE;
    // `as` truncates toward zero and saturates; NaN gives 0.
    let rounded = (scaled + 0.5f32.copysign(scaled)) as i32;
    let clamped = rounded.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
    // In range after the clamp, so the cast is exact.
    (clamped as i16, clamped != rounded)
}

/// Counts the tap keeps, reported when it closes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TapCounts {
    /// Batches dropped because the queue was full.
    pub dropped_batches: u64,
    /// Complex samples in the dropped batches.
    pub dropped_samples: u64,
    /// Complex samples with a component clipped to the 16-bit range.
    pub clipped_samples: u64,
}

/// The decode-thread end of a recording: takes the samples the decoder
/// is given and queues them for the writer thread without blocking.
#[derive(Debug)]
pub struct IqTap {
    /// `None` once the writer has stopped on an error.
    sender: Option<SyncSender<Vec<u8>>>,
    /// The batch being filled: interleaved little-endian 16-bit I/Q.
    batch: Vec<u8>,
    /// Bytes in a full batch.
    batch_bytes: usize,
    counts: TapCounts,
    /// When the last drop warning was logged.
    last_drop_warning: Option<Instant>,
}

impl IqTap {
    /// Record `samples`, the scale the decoder sees (16-bit value over
    /// 32768). Never blocks; a batch the queue cannot take is dropped.
    pub fn record(&mut self, samples: &[Complex<f32>]) {
        if self.sender.is_none() {
            return;
        }
        let mut rest = samples;
        while !rest.is_empty() {
            let room = (self.batch_bytes - self.batch.len()) / BYTES_PER_SAMPLE;
            let (now, later) = rest.split_at(room.min(rest.len()));
            self.append(now);
            rest = later;
            if self.batch.len() >= self.batch_bytes {
                self.send_batch();
            }
        }
    }

    /// Convert `samples` onto the end of the batch, counting clips.
    fn append(&mut self, samples: &[Complex<f32>]) {
        let start = self.batch.len();
        self.batch
            .resize(start + samples.len() * BYTES_PER_SAMPLE, 0);
        let mut clipped = 0;
        let out = self.batch[start..].chunks_exact_mut(BYTES_PER_SAMPLE);
        for (bytes, sample) in out.zip(samples) {
            let (i, i_clipped) = quantize(sample.re);
            let (q, q_clipped) = quantize(sample.im);
            bytes[..2].copy_from_slice(&i.to_le_bytes());
            bytes[2..].copy_from_slice(&q.to_le_bytes());
            clipped += u64::from(i_clipped || q_clipped);
        }
        self.counts.clipped_samples += clipped;
    }

    /// Queue the batch for the writer, or drop it if the queue is full.
    fn send_batch(&mut self) {
        let Some(sender) = &self.sender else {
            return;
        };
        let batch = std::mem::replace(&mut self.batch, Vec::with_capacity(self.batch_bytes));
        match sender.try_send(batch) {
            Ok(()) => {}
            Err(TrySendError::Full(mut batch)) => {
                self.note_drop(batch.len() / BYTES_PER_SAMPLE);
                batch.clear();
                self.batch = batch;
            }
            // The writer stopped on an error and has said so.
            Err(TrySendError::Disconnected(_)) => self.sender = None,
        }
    }

    /// Count a dropped batch of `samples`, and warn if the last warning
    /// was long enough ago.
    fn note_drop(&mut self, samples: usize) {
        self.counts.dropped_batches += 1;
        self.counts.dropped_samples += samples as u64;
        if self
            .last_drop_warning
            .is_some_and(|at| at.elapsed() < DROP_WARNING_INTERVAL)
        {
            return;
        }
        self.last_drop_warning = Some(Instant::now());
        tracing::warn!(
            dropped_batches = self.counts.dropped_batches,
            dropped_samples = self.counts.dropped_samples,
            "IQ recording: the disk is not keeping up, samples dropped from the recording \
             (the decode is unaffected; totals go in the sidecar)"
        );
    }

    /// Send the last partial batch, waiting for room (decoding is over),
    /// and close the queue. Returns the tap's counts.
    pub fn close(mut self) -> TapCounts {
        if let Some(sender) = self.sender.take()
            && !self.batch.is_empty()
        {
            // An error means the writer has stopped; it has warned.
            let _ = sender.send(std::mem::take(&mut self.batch));
        }
        self.counts
    }
}

/// What the writer thread reports when it ends.
#[derive(Debug)]
struct WriterReport<W> {
    /// The output, when the header was finalised.
    out: Option<W>,
    /// Complex samples written.
    samples_written: u64,
    /// The write error that stopped the recording, if any.
    error: Option<String>,
}

/// Write the batches from `receiver` until it closes or a write fails,
/// then finalise the header.
fn write_batches<W: Write + Seek>(
    mut wav: IqWavWriter<W>,
    receiver: Receiver<Vec<u8>>,
) -> WriterReport<W> {
    let mut error = None;
    while let Ok(batch) = receiver.recv() {
        if let Err(write_error) = wav.write_iq(&batch) {
            tracing::warn!(
                error = %write_error,
                "IQ recording stopped: write failed; the decode continues"
            );
            error = Some(write_error.to_string());
            break;
        }
    }
    // Closing the queue tells the tap to stop.
    drop(receiver);
    let samples_written = wav.data_bytes() / BYTES_PER_SAMPLE as u64;
    let out = wav
        .finish()
        .inspect_err(|finish_error| {
            tracing::warn!(error = %finish_error, "IQ recording header not finalised");
        })
        .ok();
    WriterReport {
        out,
        samples_written,
        error,
    }
}

/// Start a writer thread on `out` (header written before it starts),
/// and the tap that feeds it.
fn spawn_writer<W: Write + Seek + Send + 'static>(
    out: W,
    sample_rate_hz: u32,
    limits: RecorderLimits,
) -> io::Result<(JoinHandle<WriterReport<W>>, IqTap)> {
    let wav = IqWavWriter::with_rf64_threshold(out, sample_rate_hz, limits.rf64_threshold_bytes)?;
    let (sender, receiver) = mpsc::sync_channel(limits.queue_batches);
    let handle = thread::Builder::new()
        .name("iq-recorder".into())
        .spawn(move || write_batches(wav, receiver))?;
    let batch_bytes = limits.batch_samples.max(1) * BYTES_PER_SAMPLE;
    let tap = IqTap {
        sender: Some(sender),
        batch: Vec::with_capacity(batch_bytes),
        batch_bytes,
        counts: TapCounts::default(),
        last_drop_warning: None,
    };
    Ok((handle, tap))
}

/// A running recording: the writer thread, the file and its sidecar.
#[derive(Debug)]
pub struct IqRecorder {
    path: PathBuf,
    sidecar: IqSidecar,
    writer: JoinHandle<WriterReport<File>>,
}

impl IqRecorder {
    /// Create the WAV file at `path` (never overwriting one) and its
    /// sidecar, and start the writer thread. Give the returned tap to
    /// the source ([`super::sample_source::SampleSource::record_to`]).
    pub fn start(
        path: &Path,
        radio: RadioDescription,
        build: BuildInfo,
    ) -> Result<(Self, IqTap), RecordError> {
        let io_error = |path: &Path| {
            let path = path.to_path_buf();
            move |source| RecordError::Io { path, source }
        };
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|source| match source.kind() {
                ErrorKind::AlreadyExists => RecordError::Exists {
                    path: path.to_path_buf(),
                },
                _ => io_error(path)(source),
            })?;
        let limits = RecorderLimits::for_sample_rate(radio.sample_rate_hz);
        let sample_rate_hz = radio.sample_rate_hz;
        let sidecar = IqSidecar::started(radio, build, format_utc_timestamp(SystemTime::now()));
        let sidecar_file = sidecar_path(path);
        sidecar
            .write(&sidecar_file)
            .map_err(io_error(&sidecar_file))?;
        let (writer, tap) = spawn_writer(file, sample_rate_hz, limits).map_err(io_error(path))?;
        tracing::info!(
            path = %path.display(),
            sidecar = %sidecar_file.display(),
            queue_batches = limits.queue_batches,
            "recording IQ"
        );
        let recorder = Self {
            path: path.to_path_buf(),
            sidecar,
            writer,
        };
        Ok((recorder, tap))
    }

    /// End the recording: close `tap` (sending its last samples), wait
    /// for the writer, and write the final sidecar. `source_overflow_events`
    /// is the radio's own count of lost samples, if it keeps one.
    ///
    /// Returns the final sidecar.
    pub fn finish(
        self,
        tap: Option<IqTap>,
        source_overflow_events: Option<u64>,
    ) -> Result<IqSidecar, RecordError> {
        let counts = tap.map(IqTap::close).unwrap_or_default();
        let report = self
            .writer
            .join()
            .map_err(|_| RecordError::WriterPanicked)?;
        let mut sidecar = self.sidecar;
        sidecar.end_time_utc = Some(format_utc_timestamp(SystemTime::now()));
        sidecar.complete = report.out.is_some();
        sidecar.samples_written = report.samples_written;
        sidecar.dropped_batches = counts.dropped_batches;
        sidecar.dropped_samples = counts.dropped_samples;
        sidecar.clipped_samples = counts.clipped_samples;
        sidecar.source_overflow_events = source_overflow_events;
        sidecar.write_error = report.error;
        let sidecar_file = sidecar_path(&self.path);
        sidecar
            .write(&sidecar_file)
            .map_err(|source| RecordError::Io {
                path: sidecar_file,
                source,
            })?;
        log_summary(&self.path, &sidecar);
        Ok(sidecar)
    }
}

/// Log how a recording went.
fn log_summary(path: &Path, sidecar: &IqSidecar) {
    let seconds = sidecar.samples_written as f64 / f64::from(sidecar.radio.sample_rate_hz.max(1));
    tracing::info!(
        path = %path.display(),
        samples = sidecar.samples_written,
        seconds = format!("{seconds:.1}"),
        dropped_batches = sidecar.dropped_batches,
        dropped_samples = sidecar.dropped_samples,
        clipped_samples = sidecar.clipped_samples,
        source_overflow_events = sidecar.source_overflow_events,
        complete = sidecar.complete,
        "IQ recording finished"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdr::iq_sidecar::GainSettings;
    use crate::sdr::wav_reader::WavIqReader;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    /// Sample rate of the test recordings, in hertz.
    const RATE: u32 = 48_000;

    fn limits(batch_samples: usize, queue_batches: usize) -> RecorderLimits {
        RecorderLimits {
            batch_samples,
            queue_batches,
            rf64_threshold_bytes: RIFF_MAX_BYTES,
        }
    }

    /// `count` distinct 16-bit samples starting at `first`, at the
    /// readers' scale.
    fn samples(first: i32, count: usize) -> Vec<Complex<f32>> {
        (0..count as i32)
            .map(|n| {
                let i = (first + n) as i16;
                Complex::new(
                    f32::from(i) / 32768.0,
                    f32::from(i.wrapping_neg()) / 32768.0,
                )
            })
            .collect()
    }

    fn read_wav(bytes: &[u8]) -> Vec<Complex<f32>> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.wav");
        std::fs::write(&path, bytes).unwrap();
        WavIqReader::open(&path).unwrap().collect()
    }

    #[test]
    fn quantize_inverts_the_readers_scale_and_counts_clips() {
        for value in [i16::MIN, -12345, -1, 0, 1, 12345, i16::MAX] {
            assert_eq!(quantize(f32::from(value) / 32768.0), (value, false));
        }
        assert_eq!(quantize(1.0), (i16::MAX, true));
        assert_eq!(quantize(-1.5), (i16::MIN, true));
        assert_eq!(quantize(f32::INFINITY), (i16::MAX, true));
        assert_eq!(quantize(f32::NAN), (0, false));
        // Off the 16-bit grid: rounded to the nearest step.
        assert_eq!(quantize(0.4 / 32768.0), (0, false));
        assert_eq!(quantize(0.6 / 32768.0), (1, false));
        assert_eq!(quantize(-0.6 / 32768.0), (-1, false));
    }

    #[test]
    fn limits_scale_the_queue_with_the_rate() {
        let at_6m = RecorderLimits::for_sample_rate(6_000_000);
        assert_eq!(at_6m.batch_samples, BATCH_SAMPLES);
        assert_eq!(at_6m.queue_batches, 184, "2 s at 6 MS/s");
        assert_eq!(at_6m.rf64_threshold_bytes, u64::from(u32::MAX));
        assert_eq!(RecorderLimits::for_sample_rate(1).queue_batches, 2);
    }

    #[test]
    fn tap_and_writer_round_trip_with_a_partial_last_batch() {
        let (writer, mut tap) = spawn_writer(Cursor::new(Vec::new()), RATE, limits(5, 4)).unwrap();
        let sent = samples(-7, 23);
        // Uneven chunks, as a radio delivers them.
        for chunk in sent.chunks(6) {
            tap.record(chunk);
        }
        assert_eq!(tap.close(), TapCounts::default());
        let report = writer.join().unwrap();
        assert_eq!(report.samples_written, 23);
        assert!(report.error.is_none());
        let bytes = report.out.unwrap().into_inner();
        assert_eq!(read_wav(&bytes), sent);
    }

    #[test]
    fn clipped_samples_are_counted_once_per_sample() {
        let (writer, mut tap) = spawn_writer(Cursor::new(Vec::new()), RATE, limits(4, 4)).unwrap();
        tap.record(&[
            Complex::new(1.0, 0.0),
            Complex::new(1.5, -1.5),
            Complex::new(0.5, -0.5),
        ]);
        assert_eq!(tap.close().clipped_samples, 2);
        let bytes = writer.join().unwrap().out.unwrap().into_inner();
        let back = read_wav(&bytes);
        assert_eq!(back[0], Complex::new(32767.0 / 32768.0, 0.0));
        assert_eq!(back[1], Complex::new(32767.0 / 32768.0, -1.0));
        assert_eq!(back[2], Complex::new(0.5, -0.5));
    }

    /// A writer that blocks while the test holds `gate`, and says on
    /// `entered` each time it is about to wait for it.
    struct GatedWriter {
        inner: Cursor<Vec<u8>>,
        gate: Arc<Mutex<()>>,
        entered: SyncSender<()>,
    }

    impl Write for GatedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let _ = self.entered.try_send(());
            let _open = self.gate.lock().unwrap();
            self.inner.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for GatedWriter {
        fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
            self.inner.seek(to)
        }
    }

    #[test]
    fn a_full_queue_drops_whole_batches_and_counts_them() {
        const BATCH: usize = 8;
        let gate = Arc::new(Mutex::new(()));
        let (entered, entered_rx) = mpsc::sync_channel(16);
        let out = GatedWriter {
            inner: Cursor::new(Vec::new()),
            gate: gate.clone(),
            entered,
        };
        let (writer, mut tap) = spawn_writer(out, RATE, limits(BATCH, 1)).unwrap();
        while entered_rx.try_recv().is_ok() {} // the header's writes
        let held = gate.lock().unwrap();

        // Batch 1 goes to the writer, which then waits at the gate.
        tap.record(&samples(0, BATCH));
        entered_rx.recv().unwrap();
        // Batch 2 fills the one-batch queue; batches 3 to 5 are dropped.
        tap.record(&samples(100, BATCH));
        tap.record(&samples(200, 3 * BATCH));
        let counts = tap.counts;
        assert_eq!(counts.dropped_batches, 3);
        assert_eq!(counts.dropped_samples, 3 * BATCH as u64);

        drop(held);
        // The partial batch 6 is sent at close.
        tap.record(&samples(300, 2));
        assert_eq!(tap.close(), counts);
        let report = writer.join().unwrap();
        assert_eq!(report.samples_written, 2 * BATCH as u64 + 2);
        let bytes = report.out.unwrap().inner.into_inner();
        let mut want = samples(0, BATCH);
        want.extend(samples(100, BATCH));
        want.extend(samples(300, 2));
        assert_eq!(read_wav(&bytes), want);
    }

    /// Fails every write once `allowed` bytes are in the file.
    struct FullDisk {
        inner: Cursor<Vec<u8>>,
        allowed: u64,
    }

    impl Write for FullDisk {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.inner.position() + buf.len() as u64 > self.allowed {
                return Err(io::Error::new(ErrorKind::StorageFull, "No space left"));
            }
            self.inner.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for FullDisk {
        fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
            self.inner.seek(to)
        }
    }

    #[test]
    fn a_write_error_stops_the_recording_but_not_the_tap_caller() {
        let out = FullDisk {
            inner: Cursor::new(Vec::new()),
            allowed: 80 + 4 * 4,
        };
        let (writer, mut tap) = spawn_writer(out, RATE, limits(4, 1)).unwrap();
        tap.record(&samples(0, 4));
        tap.record(&samples(10, 4)); // fails on the writer thread
        // Keep recording until the tap sees the writer has gone.
        for n in 0..1000 {
            if tap.sender.is_none() {
                break;
            }
            tap.record(&samples(n, 4));
            thread::sleep(Duration::from_millis(1));
        }
        assert!(tap.sender.is_none(), "the tap stops once the writer has");
        tap.close();
        let report = writer.join().unwrap();
        assert_eq!(report.samples_written, 4);
        assert!(report.error.unwrap().contains("No space left"));
        let bytes = report.out.unwrap().inner.into_inner();
        assert_eq!(read_wav(&bytes), samples(0, 4));
    }

    #[test]
    fn the_writer_switches_to_rf64_at_an_injected_threshold() {
        let small = RecorderLimits {
            rf64_threshold_bytes: 72 + 40,
            ..limits(4, 8)
        };
        let (writer, mut tap) = spawn_writer(Cursor::new(Vec::new()), RATE, small).unwrap();
        let sent = samples(1, 30);
        tap.record(&sent);
        tap.close();
        let bytes = writer.join().unwrap().out.unwrap().into_inner();
        assert_eq!(&bytes[..4], b"RF64");
        assert_eq!(read_wav(&bytes), sent);
    }

    fn radio(sample_rate_hz: u32) -> RadioDescription {
        RadioDescription {
            center_frequency_hz: 852_453_125,
            sample_rate_hz,
            driver: "soapysdr/test".into(),
            model: None,
            antenna: None,
            ppm: None,
            gain: GainSettings::Soapy {
                gain_db: Some(30.0),
                settings: vec!["rfgain_sel=24".into()],
            },
            passband: crate::sdr::passband::Passband::Flat,
        }
    }

    fn build() -> BuildInfo {
        BuildInfo {
            trunker_version: "9.9.9".into(),
            git_sha: Some("abc123".into()),
        }
    }

    #[test]
    fn recorder_writes_the_file_and_both_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.wav");
        let (recorder, mut tap) = IqRecorder::start(&path, radio(RATE), build()).unwrap();

        let started: IqSidecar =
            serde_json::from_str(&std::fs::read_to_string(sidecar_path(&path)).unwrap()).unwrap();
        assert!(!started.complete);
        assert_eq!(started.end_time_utc, None);
        assert_eq!(started.radio, radio(RATE));

        let sent = samples(5, 1000);
        tap.record(&sent);
        tap.record(&[Complex::new(2.0, 0.0)]);
        let finished = recorder.finish(Some(tap), Some(3)).unwrap();

        let on_disk: IqSidecar =
            serde_json::from_str(&std::fs::read_to_string(sidecar_path(&path)).unwrap()).unwrap();
        assert_eq!(on_disk, finished);
        assert!(finished.complete);
        assert_eq!(finished.samples_written, 1001);
        assert_eq!(finished.clipped_samples, 1);
        assert_eq!((finished.dropped_batches, finished.dropped_samples), (0, 0));
        assert_eq!(finished.source_overflow_events, Some(3));
        assert_eq!(finished.write_error, None);
        assert_eq!(finished.build, build());
        assert_eq!(finished.start_time_utc, started.start_time_utc);
        assert!(finished.end_time_utc.unwrap().ends_with('Z'));

        let back: Vec<_> = WavIqReader::open(&path).unwrap().collect();
        assert_eq!(&back[..1000], &sent[..]);
    }

    /// CPU seconds of `clock` (a `CLOCK_*_CPUTIME_ID`).
    #[cfg(target_os = "linux")]
    fn cpu_seconds(clock: libc::clockid_t) -> f64 {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `now` is a valid out-pointer for the call.
        assert_eq!(unsafe { libc::clock_gettime(clock, &mut now) }, 0);
        now.tv_sec as f64 + now.tv_nsec as f64 * 1e-9
    }

    /// The recorder's CPU cost at 6 MS/s: ten seconds of synthetic IQ in
    /// 8192-sample chunks (the SDRplay consumer's), paced at real time,
    /// into a file under `TRUNKER_RECORD_BENCH_DIR` (deleted after).
    /// Prints the decode thread's cost (the tap) and the writer's.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "benchmark: needs TRUNKER_RECORD_BENCH_DIR and --release"]
    fn recorder_cpu_cost_at_6_msps() {
        const RATE_6M: u32 = 6_000_000;
        const SECONDS: usize = 10;
        const CHUNK: usize = 8192;
        let dir = std::env::var("TRUNKER_RECORD_BENCH_DIR").expect("TRUNKER_RECORD_BENCH_DIR");
        let dir = tempfile::tempdir_in(dir).unwrap();
        let path = dir.path().join("bench.wav");
        let chunk: Vec<_> = (0..CHUNK)
            .map(|n| {
                let phase = n as f32 * 0.01;
                Complex::new(phase.cos() * 0.3, phase.sin() * 0.3)
            })
            .collect();
        let chunks = SECONDS * RATE_6M as usize / CHUNK;
        let (recorder, mut tap) = IqRecorder::start(&path, radio(RATE_6M), build()).unwrap();
        let process_start = cpu_seconds(libc::CLOCK_PROCESS_CPUTIME_ID);
        let thread_start = cpu_seconds(libc::CLOCK_THREAD_CPUTIME_ID);
        let wall = Instant::now();
        let chunk_period = Duration::from_secs_f64(CHUNK as f64 / f64::from(RATE_6M));
        for n in 0..chunks {
            tap.record(&chunk);
            if let Some(wait) = (chunk_period * (n as u32 + 1)).checked_sub(wall.elapsed()) {
                thread::sleep(wait);
            }
        }
        let tap_cpu = cpu_seconds(libc::CLOCK_THREAD_CPUTIME_ID) - thread_start;
        let sidecar = recorder.finish(Some(tap), None).unwrap();
        let total_cpu = cpu_seconds(libc::CLOCK_PROCESS_CPUTIME_ID) - process_start;
        let seconds = wall.elapsed().as_secs_f64();
        println!(
            "recorded {:.1} s of 6 MS/s in {seconds:.2} s wall: tap (decode thread) {:.3} s CPU \
             = {:.2}% of a core; writer + rest {:.3} s CPU = {:.2}% of a core; \
             dropped {} batches; {} bytes",
            sidecar.samples_written as f64 / f64::from(RATE_6M),
            tap_cpu,
            100.0 * tap_cpu / seconds,
            total_cpu - tap_cpu,
            100.0 * (total_cpu - tap_cpu) / seconds,
            sidecar.dropped_batches,
            std::fs::metadata(&path).unwrap().len(),
        );
        assert_eq!(sidecar.samples_written, (chunks * CHUNK) as u64);
    }

    #[test]
    fn recorder_never_overwrites_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exists.wav");
        std::fs::write(&path, b"keep me").unwrap();
        let err = IqRecorder::start(&path, radio(RATE), build()).unwrap_err();
        assert!(matches!(err, RecordError::Exists { .. }), "{err}");
        assert!(err.to_string().contains("exists.wav"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"keep me");
        assert!(!sidecar_path(&path).exists());
    }
}
