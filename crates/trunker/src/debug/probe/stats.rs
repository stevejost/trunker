//! `--stats`: per-stage figures for every second of IF, and for the run.

use serde_json::{Value, json};

use super::pulse::{PulseFit, REPORT_FREQUENCIES_HZ};
use crate::p25::consts::SYMBOL_RATE;

/// P25 symbol rate, for converting the Costas rotation to hertz.
const SYMBOL_RATE_HZ: f64 = SYMBOL_RATE as f64;

/// Degrees of phase per level of the CQPSK slicer (±1 and ±3 are ±45°
/// and ±135°).
const DEGREES_PER_LEVEL: f64 = 45.0;

/// Count, sum and sum of squares of a quantity.
#[derive(Debug, Clone, Copy, Default)]
pub struct Moments {
    count: u64,
    sum: f64,
    sum_squares: f64,
}

impl Moments {
    /// Add one value.
    pub fn add(&mut self, value: f64) {
        self.count += 1;
        self.sum += value;
        self.sum_squares += value * value;
    }

    /// Add another set's values.
    pub fn merge(&mut self, other: &Self) {
        self.count += other.count;
        self.sum += other.sum;
        self.sum_squares += other.sum_squares;
    }

    /// Values added.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Mean, or `None` with no values.
    pub fn mean(&self) -> Option<f64> {
        (self.count > 0).then(|| self.sum / self.count as f64)
    }

    /// Root mean square, or `None` with no values.
    pub fn rms(&self) -> Option<f64> {
        (self.count > 0).then(|| (self.sum_squares / self.count as f64).sqrt())
    }

    /// Standard deviation, or `None` with no values.
    pub fn std(&self) -> Option<f64> {
        let mean = self.mean()?;
        let variance = self.sum_squares / self.count as f64 - mean * mean;
        Some(variance.max(0.0).sqrt())
    }
}

/// `power` (|x|², full scale 1) in dBFS, or `None` for no power.
fn dbfs(power: Option<f64>) -> Option<f64> {
    power.filter(|p| *p > 0.0).map(|p| 10.0 * p.log10())
}

/// One interval's figures for every stage.
#[derive(Debug, Clone, Default)]
pub struct Interval {
    /// TP1: IF power, |x|² (full scale 1).
    pub(super) if_power: Moments,
    /// TP2: AGC gain, in dB.
    pub(super) agc_gain_db: Moments,
    /// TP2: AGC output power.
    pub(super) agc_output_power: Moments,
    /// TP4: timing error as the loop used it.
    pub(super) gardner_error: Moments,
    /// TP4: symbols whose timing error hit the clip.
    pub(super) gardner_clipped: u64,
    /// TP4: samples per symbol minus 5.
    pub(super) omega_deviation: Moments,
    /// TP6: carrier rotation (AFC offset plus Costas phase), radians per
    /// symbol.
    pub(super) costas_phase: Moments,
    /// TP6: Costas detector output.
    pub(super) costas_detector: Moments,
    /// TP7: level error of each decision, in levels.
    pub(super) level_error: Moments,
    /// TP8: bit errors of each frame sync.
    pub(super) sync_bit_errors: Moments,
    /// TP8: frame syncs taken as data inside an open data unit.
    pub(super) syncs_ignored: u64,
    /// TP9: NIDs decoded.
    pub(super) nids: u64,
    /// TP9: NIDs rejected.
    pub(super) nid_failures: u64,
    /// TP9: frame syncs the flywheel coasted through.
    pub(super) coasts: u64,
    /// TP9: coasted data units dropped.
    pub(super) coasts_rejected: u64,
    /// TP9: demodulator restarts after the sync timeout.
    pub(super) sync_timeout_resets: u64,
    /// TP9: TSBKs decoded.
    pub(super) tsbks: u64,
    /// TP9: FEC bit errors corrected per voice frame.
    pub(super) voice_frame_errors: Moments,
    /// TP5: pulse fits of the units completed.
    pub(super) pulses: Vec<PulseFit>,
}

impl Interval {
    /// Add another interval's figures.
    pub fn merge(&mut self, other: &Self) {
        for (into, from) in [
            (&mut self.if_power, &other.if_power),
            (&mut self.agc_gain_db, &other.agc_gain_db),
            (&mut self.agc_output_power, &other.agc_output_power),
            (&mut self.gardner_error, &other.gardner_error),
            (&mut self.omega_deviation, &other.omega_deviation),
            (&mut self.costas_phase, &other.costas_phase),
            (&mut self.costas_detector, &other.costas_detector),
            (&mut self.level_error, &other.level_error),
            (&mut self.sync_bit_errors, &other.sync_bit_errors),
            (&mut self.voice_frame_errors, &other.voice_frame_errors),
        ] {
            into.merge(from);
        }
        self.gardner_clipped += other.gardner_clipped;
        self.syncs_ignored += other.syncs_ignored;
        self.nids += other.nids;
        self.nid_failures += other.nid_failures;
        self.coasts += other.coasts;
        self.coasts_rejected += other.coasts_rejected;
        self.sync_timeout_resets += other.sync_timeout_resets;
        self.tsbks += other.tsbks;
        self.pulses.extend(other.pulses.iter().cloned());
    }

    /// One JSON object per stage that saw data, each with `stage` set.
    pub fn stage_lines(&self) -> Vec<Value> {
        [
            self.if_line(),
            self.agc_line(),
            self.gardner_line(),
            self.carrier_line(),
            self.slicer_line(),
            self.sync_line(),
            self.framing_line(),
            self.pulse_line(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    fn if_line(&self) -> Option<Value> {
        (self.if_power.count() > 0).then(|| {
            json!({"stage": "if", "samples": self.if_power.count(),
                   "power_dbfs": dbfs(self.if_power.mean())})
        })
    }

    fn agc_line(&self) -> Option<Value> {
        (self.agc_gain_db.count() > 0).then(|| {
            json!({"stage": "agc", "gain_db": self.agc_gain_db.mean(),
                   "gain_db_std": self.agc_gain_db.std(),
                   "output_rms": self.agc_output_power.mean().map(f64::sqrt)})
        })
    }

    fn gardner_line(&self) -> Option<Value> {
        let symbols = self.gardner_error.count();
        (symbols > 0).then(|| {
            json!({"stage": "gardner", "symbols": symbols,
                   "error_mean": self.gardner_error.mean(), "error_rms": self.gardner_error.rms(),
                   "clipped_pct": 100.0 * self.gardner_clipped as f64 / symbols as f64,
                   "omega_deviation_mean": self.omega_deviation.mean(),
                   "omega_deviation_std": self.omega_deviation.std()})
        })
    }

    fn carrier_line(&self) -> Option<Value> {
        (self.costas_phase.count() > 0).then(|| {
            let cfo_hz = self
                .costas_phase
                .mean()
                .map(|phase| phase * SYMBOL_RATE_HZ / std::f64::consts::TAU);
            json!({"stage": "carrier", "phase_mean_rad": self.costas_phase.mean(),
                   "phase_std_rad": self.costas_phase.std(), "cfo_hz": cfo_hz,
                   "detector_rms": self.costas_detector.rms()})
        })
    }

    fn slicer_line(&self) -> Option<Value> {
        (self.level_error.count() > 0).then(|| {
            json!({"stage": "slicer", "symbols": self.level_error.count(),
                   "level_error_rms": self.level_error.rms(),
                   "phase_error_rms_deg": self.level_error.rms().map(|e| e * DEGREES_PER_LEVEL)})
        })
    }

    fn sync_line(&self) -> Option<Value> {
        (self.sync_bit_errors.count() > 0).then(|| {
            json!({"stage": "sync", "syncs": self.sync_bit_errors.count(),
                   "ignored": self.syncs_ignored,
                   "bit_errors_mean": self.sync_bit_errors.mean()})
        })
    }

    fn framing_line(&self) -> Option<Value> {
        let any = self.nids
            + self.nid_failures
            + self.coasts
            + self.sync_timeout_resets
            + self.tsbks
            + self.voice_frame_errors.count();
        (any > 0).then(|| {
            json!({"stage": "framing", "nids": self.nids, "nid_failures": self.nid_failures,
                   "coasts": self.coasts, "coasts_rejected": self.coasts_rejected,
                   "sync_timeout_resets": self.sync_timeout_resets, "tsbks": self.tsbks,
                   "voice_frames": self.voice_frame_errors.count(),
                   "voice_frame_errors_mean": self.voice_frame_errors.mean()})
        })
    }

    /// Median fitted |P(f)| and EVM over the interval's pulse units.
    fn pulse_line(&self) -> Option<Value> {
        if self.pulses.is_empty() {
            return None;
        }
        let magnitude: Vec<Value> = REPORT_FREQUENCIES_HZ
            .iter()
            .map(|&hz| {
                json!([
                    hz,
                    median(self.pulses.iter().map(|fit| fit.magnitude_db(hz)))
                ])
            })
            .collect();
        Some(json!({"stage": "pulse", "units": self.pulses.len(),
                    "evm_db_median": median(self.pulses.iter().map(|fit| fit.evm_db)),
                    "magnitude_db_median": magnitude}))
    }
}

/// The median of `values` (the upper one of an even count).
fn median(values: impl Iterator<Item = f64>) -> Option<f64> {
    let mut values: Vec<f64> = values.filter(|v| v.is_finite()).collect();
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied()
}

/// The per-second and whole-run figures.
#[derive(Debug, Default)]
pub struct Stats {
    /// The second being accumulated.
    pub(super) current: Interval,
    /// Every finished second.
    total: Interval,
    /// Seconds finished.
    seconds: u64,
}

impl Stats {
    /// End the current second: its `probe_stats` lines.
    pub fn end_second(&mut self) -> Vec<Value> {
        let interval = std::mem::take(&mut self.current);
        let lines = labelled(&interval, "probe_stats", Some(self.seconds));
        self.total.merge(&interval);
        self.seconds += 1;
        lines
    }

    /// End the run: the `probe_summary` lines over all of it.
    pub fn summary(&mut self) -> Vec<Value> {
        let interval = std::mem::take(&mut self.current);
        self.total.merge(&interval);
        labelled(&self.total, "probe_summary", None)
    }
}

/// `interval`'s stage lines with `type` and `second` set.
fn labelled(interval: &Interval, kind: &str, second: Option<u64>) -> Vec<Value> {
    interval
        .stage_lines()
        .into_iter()
        .map(|mut line| {
            if let Some(object) = line.as_object_mut() {
                object.insert("type".to_string(), json!(kind));
                if let Some(second) = second {
                    object.insert("second".to_string(), json!(second));
                }
            }
            line
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moments_give_mean_rms_and_std() {
        let mut moments = Moments::default();
        assert_eq!(moments.mean(), None);
        for value in [1.0, 3.0] {
            moments.add(value);
        }
        assert_eq!(moments.mean(), Some(2.0));
        assert_eq!(moments.rms(), Some(5f64.sqrt()));
        assert_eq!(moments.std(), Some(1.0));
    }

    #[test]
    fn an_empty_interval_has_no_lines() {
        assert!(Interval::default().stage_lines().is_empty());
    }

    #[test]
    fn seconds_are_labelled_and_summed_into_the_summary() {
        let mut stats = Stats::default();
        stats.current.if_power.add(0.01);
        let first = stats.end_second();
        assert_eq!(first[0]["type"], "probe_stats");
        assert_eq!(first[0]["second"], 0);
        assert_eq!(first[0]["power_dbfs"], -20.0);
        stats.current.if_power.add(0.01);
        let summary = stats.summary();
        assert_eq!(summary[0]["type"], "probe_summary");
        assert_eq!(summary[0]["samples"], 2);
        assert!(summary[0].get("second").is_none());
    }

    #[test]
    fn median_ignores_non_finite_values() {
        let values = [3.0, f64::NAN, 1.0, 2.0];
        assert_eq!(median(values.into_iter()), Some(2.0));
        assert_eq!(median(std::iter::empty()), None);
    }
}
