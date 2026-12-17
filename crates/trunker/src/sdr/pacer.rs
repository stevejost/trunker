//! Real-time pacing for file input.
//!
//! A recorded IQ file can be read far faster than real time. To stream a
//! file to live listeners, [`Pacer`] holds sample processing to the wall
//! clock: sample `n` is not processed before `n / sample_rate` seconds
//! have passed since the start.
//!
//! Deadlines are computed from the start time (an absolute schedule), so
//! sleep overshoot never accumulates into drift. When processing falls
//! behind, the pacer never skips samples to catch up; it logs one warning
//! and lets the decoder run flat out until it is ahead again.

use std::time::{Duration, Instant};

/// Samples between wall-clock checks (3.4 ms at 2.4 MS/s).
///
/// Matches the CF32 reader chunk size. Any interval up to 20 ms of samples
/// is fine for voice streaming; checking more often only costs clock reads.
pub const CHECK_INTERVAL_SAMPLES: u64 = 8192;

/// Shortest sleep worth taking; smaller leads are ignored.
pub const MIN_SLEEP: Duration = Duration::from_millis(1);

/// Lag behind real time that triggers the one-time "falling behind" warning.
pub const BEHIND_WARNING: Duration = Duration::from_millis(500);

/// Nanoseconds per second.
const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// Errors from creating a [`Pacer`].
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PacerError {
    /// A zero sample rate gives no schedule to pace against.
    #[error("cannot pace at a sample rate of 0 Hz: pass the capture's sample rate")]
    ZeroSampleRate,
}

/// Source of elapsed time and sleeping, injectable for tests.
pub trait Clock {
    /// Time elapsed since the clock started.
    fn elapsed(&self) -> Duration;
    /// Block the current thread for `duration`.
    fn sleep(&mut self, duration: Duration);
}

/// The real monotonic clock, started when created.
pub struct SystemClock {
    start: Instant,
}

impl SystemClock {
    /// Start a clock at the current instant.
    pub fn start() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Holds sample processing to wall-clock real time.
///
/// Call [`Pacer::tick`] once per sample.
pub struct Pacer<C: Clock = SystemClock> {
    clock: C,
    /// Sample rate in hertz.
    sample_rate: u32,
    /// Samples ticked so far.
    samples: u64,
    /// Whether the "falling behind" warning was already logged.
    warned_behind: bool,
}

impl Pacer {
    /// Create a pacer on the system clock, starting now.
    pub fn new(sample_rate: u32) -> Result<Self, PacerError> {
        Self::with_clock(sample_rate, SystemClock::start())
    }
}

impl<C: Clock> Pacer<C> {
    /// Create a pacer on the given clock.
    pub fn with_clock(sample_rate: u32, clock: C) -> Result<Self, PacerError> {
        if sample_rate == 0 {
            return Err(PacerError::ZeroSampleRate);
        }
        Ok(Self {
            clock,
            sample_rate,
            samples: 0,
            warned_behind: false,
        })
    }

    /// Count one sample, sleeping if processing is ahead of real time.
    ///
    /// The clock is checked every [`CHECK_INTERVAL_SAMPLES`] samples.
    pub fn tick(&mut self) {
        self.samples += 1;
        if self.samples.is_multiple_of(CHECK_INTERVAL_SAMPLES) {
            self.pace();
        }
    }

    /// Sleep until the current sample is due, or warn once if far behind.
    fn pace(&mut self) {
        let elapsed = self.clock.elapsed();
        if let Some(duration) = sleep_needed(self.samples, self.sample_rate, elapsed) {
            self.clock.sleep(duration);
            return;
        }
        let lag = elapsed.saturating_sub(sample_time(self.samples, self.sample_rate));
        if lag > BEHIND_WARNING && !self.warned_behind {
            self.warned_behind = true;
            tracing::warn!(
                lag_ms = lag.as_millis(),
                "realtime pacing: decoder is falling behind real time"
            );
        }
    }
}

/// How long to sleep so `samples` are not processed before they are due.
///
/// Returns `None` when on time, behind, or less than [`MIN_SLEEP`] ahead.
/// `sample_rate` is in hertz and must be non-zero; `elapsed` is the wall
/// time since pacing started.
pub fn sleep_needed(samples: u64, sample_rate: u32, elapsed: Duration) -> Option<Duration> {
    let ahead = sample_time(samples, sample_rate).checked_sub(elapsed)?;
    (ahead > MIN_SLEEP).then_some(ahead)
}

/// Wall time at which `samples` samples are due at `sample_rate` hertz.
fn sample_time(samples: u64, sample_rate: u32) -> Duration {
    let nanos = u128::from(samples) * NANOS_PER_SECOND / u128::from(sample_rate.max(1));
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_RATE: u32 = 2_400_000;

    /// A clock that only moves when told to: by sleeping, or by a fixed
    /// amount of simulated work and oversleep per call.
    #[derive(Default)]
    struct FakeClock {
        now: Duration,
        slept: Duration,
        sleeps: u32,
        /// Added on every `sleep`, like OS scheduler overshoot.
        oversleep: Duration,
        /// Added on every `elapsed` read, like processing time.
        work_per_check: Duration,
    }

    impl Clock for FakeClock {
        fn elapsed(&self) -> Duration {
            self.now
        }

        fn sleep(&mut self, duration: Duration) {
            self.now += duration + self.oversleep;
            self.slept += duration;
            self.sleeps += 1;
        }
    }

    fn run(pacer: &mut Pacer<FakeClock>, samples: u64) {
        for _ in 0..samples {
            pacer.clock.now += pacer.clock.work_per_check / CHECK_INTERVAL_SAMPLES as u32;
            pacer.tick();
        }
    }

    #[test]
    fn sleep_needed_when_ahead() {
        // 240k samples at 2.4 MS/s are due at 100 ms.
        let sleep = sleep_needed(240_000, SAMPLE_RATE, Duration::from_millis(40));
        assert_eq!(sleep, Some(Duration::from_millis(60)));
    }

    #[test]
    fn sleep_needed_none_when_behind() {
        assert_eq!(
            sleep_needed(240_000, SAMPLE_RATE, Duration::from_secs(5)),
            None
        );
    }

    #[test]
    fn sleep_needed_ignores_lead_under_minimum() {
        let elapsed = Duration::from_micros(99_500);
        assert_eq!(sleep_needed(240_000, SAMPLE_RATE, elapsed), None);
    }

    #[test]
    fn sample_time_is_exact_for_large_counts() {
        // 10^10 samples would overflow u64 nanoseconds if multiplied first.
        let due = sample_time(10_000_000_000, SAMPLE_RATE);
        assert_eq!(due, Duration::from_nanos(4_166_666_666_666));
    }

    #[test]
    fn pacer_sleeps_until_sample_due() {
        let mut pacer = Pacer::with_clock(SAMPLE_RATE, FakeClock::default()).unwrap();
        run(&mut pacer, 240_000);

        // The last check is at 237,568 samples (29 x 8192) = 98.99 ms.
        let slept = pacer.clock.slept;
        assert!(
            slept > Duration::from_millis(96) && slept <= Duration::from_millis(100),
            "expected ~100 ms of sleep, got {slept:?}"
        );
        assert_eq!(pacer.clock.sleeps, 29);
    }

    #[test]
    fn pacer_no_sleep_when_behind() {
        let clock = FakeClock {
            now: Duration::from_secs(10),
            ..FakeClock::default()
        };
        let mut pacer = Pacer::with_clock(SAMPLE_RATE, clock).unwrap();
        run(&mut pacer, 240_000);

        assert_eq!(pacer.clock.sleeps, 0, "no catch-up sleeps when behind");
        assert!(pacer.warned_behind, "lag over 500 ms should warn");
    }

    #[test]
    fn pacer_rejects_zero_sample_rate() {
        let result = Pacer::with_clock(0, FakeClock::default());
        assert_eq!(result.err(), Some(PacerError::ZeroSampleRate));
    }

    #[test]
    fn pacer_drift_bounded() {
        let clock = FakeClock {
            oversleep: Duration::from_micros(200),
            work_per_check: Duration::from_micros(500),
            ..FakeClock::default()
        };
        let mut pacer = Pacer::with_clock(SAMPLE_RATE, clock).unwrap();
        let samples = 10_000_000;
        run(&mut pacer, samples);

        let last_check = samples - samples % CHECK_INTERVAL_SAMPLES;
        let due = sample_time(last_check, SAMPLE_RATE);
        let drift = pacer.clock.now.abs_diff(due);
        assert!(
            drift < Duration::from_millis(1),
            "drift {drift:?} after {samples} samples (due {due:?})"
        );
        assert!(!pacer.warned_behind);
    }
}
