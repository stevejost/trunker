//! `p25 debug sweep`: decode IF clips at many parameter points and pick
//! the best point that no holdout clip vetoes (#172).
//!
//! The plan (see [`plan`]) names a clip set, a base parameter set, a grid
//! or list of points, an objective over the tune clips and guards over the
//! holdout clips. Missing or stale clips are cut first. Every (point,
//! clip) pair is decoded on a pool of threads; the results do not depend
//! on how many. One JSON line per pair and one per point go to the output;
//! a summary table goes to the report. Developer tooling only: sweeps end
//! as compiled-in defaults, never as user settings. See docs/TUNING.md.

pub mod plan;
pub mod score;

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::Args;
use num_complex::Complex;
use serde_json::json;

use self::plan::Plan;
use self::score::{ClipOutcome, PointScore, Violation};
use super::clip_set::{self, ClipRole};
use crate::output::json::QualityFiguresJson;
use crate::p25::types::Frequency;
use crate::params::registry;
use crate::pipeline::{CHANNEL_RATE, DecimationError};
use crate::sdr::cf32_reader::Cf32Reader;

/// Arguments of `p25 debug sweep`.
#[derive(Debug, Args)]
pub struct SweepArgs {
    /// The sweep plan (JSON; see docs/TUNING.md).
    #[arg(long, value_name = "FILE")]
    pub plan: PathBuf,

    /// Decodes run at once (default: half the cores).
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u16).range(1..))]
    pub jobs: Option<u16>,
}

/// Half the cores, at least one.
fn default_jobs() -> usize {
    std::thread::available_parallelism().map_or(1, |cores| (cores.get() / 2).max(1))
}

/// Run `p25 debug sweep`: JSON lines to `output`, the table to `report`.
pub fn run(args: &SweepArgs, output: &mut impl Write, report: &mut impl Write) -> Result<()> {
    let plan = Plan::load(&args.plan)?;
    clip_set::ensure(&plan.clip_set, &plan.clips, &plan.base, false, report)?;
    let clips = load_clips(&plan)?;
    let jobs = args.jobs.map_or_else(default_jobs, usize::from);
    let started = Instant::now();
    let outcomes = decode_all(&plan, &clips, jobs)?;
    let seconds = started.elapsed().as_secs_f64();
    let scores = score::evaluate(&plan, &outcomes);
    write_lines(output, &plan, &outcomes, &scores)?;
    writeln!(
        report,
        "\nsweep: {} points x {} clips = {} decodes on {jobs} threads in {seconds:.1} s",
        plan.points.len(),
        plan.clips.len(),
        plan.points.len() * plan.clips.len(),
    )?;
    write!(report, "{}", table(&plan, &outcomes, &scores))?;
    Ok(())
}

/// Read every clip of the plan into memory.
fn load_clips(plan: &Plan) -> Result<Vec<Vec<Complex<f32>>>> {
    plan.clips
        .iter()
        .map(|clip| {
            let path = plan.clip_set.clip_path(clip);
            let reader = Cf32Reader::open(&path, CHANNEL_RATE)
                .with_context(|| format!("cannot read clip {}", path.display()))?;
            Ok(reader.collect())
        })
        .collect()
}

/// Decode every (point, clip) pair on `jobs` threads; `[point][clip]`.
fn decode_all(
    plan: &Plan,
    clips: &[Vec<Complex<f32>>],
    jobs: usize,
) -> Result<Vec<Vec<ClipOutcome>>> {
    let pairs = plan.points.len() * clips.len();
    let next = AtomicUsize::new(0);
    let results = Mutex::new((0..pairs).map(|_| None).collect::<Vec<_>>());
    std::thread::scope(|scope| {
        for _ in 0..jobs.min(pairs) {
            scope.spawn(|| {
                loop {
                    let pair = next.fetch_add(1, Ordering::Relaxed);
                    if pair >= pairs {
                        break;
                    }
                    let outcome = decode_pair(plan, clips, pair);
                    if let Ok(mut results) = results.lock() {
                        results[pair] = Some(outcome);
                    }
                }
            });
        }
    });
    let results = results
        .into_inner()
        .map_err(|_| anyhow::anyhow!("a decode thread panicked"))?;
    let mut flat = Vec::with_capacity(pairs);
    for result in results {
        match result {
            Some(outcome) => flat.push(outcome?),
            None => bail!("a decode thread panicked"),
        }
    }
    Ok(flat
        .chunks(clips.len().max(1))
        .map(<[ClipOutcome]>::to_vec)
        .collect())
}

/// Decode pair number `pair`: point `pair / clips`, clip `pair % clips`.
fn decode_pair(
    plan: &Plan,
    clips: &[Vec<Complex<f32>>],
    pair: usize,
) -> Result<ClipOutcome, DecimationError> {
    let point = &plan.points[pair / clips.len()];
    let clip = &plan.clips[pair % clips.len()];
    let voice = (clip.role == ClipRole::Voice).then(|| Frequency::from_hz(clip.frequency_hz));
    score::decode_clip(
        &clips[pair % clips.len()],
        plan.modulation,
        &point.params,
        voice,
    )
}

/// One `sweep_result` line per (point, clip), then one `sweep_point`
/// line per point.
fn write_lines(
    output: &mut impl Write,
    plan: &Plan,
    outcomes: &[Vec<ClipOutcome>],
    scores: &[PointScore],
) -> Result<()> {
    for (index, row) in outcomes.iter().enumerate() {
        let label = plan.points[index].label();
        for (clip, outcome) in plan.clips.iter().zip(row) {
            let line = json!({
                "type": "sweep_result",
                "point": index,
                "label": label,
                "clip": clip.name,
                "tag": clip.tag.name(),
                "role": clip.role.name(),
                "frequency_hz": clip.frequency_hz,
                "tsbks": outcome.tsbks,
                "voice_frames": outcome.voice_frames,
                "calls": outcome.calls,
                "quality": QualityFiguresJson::new(&outcome.quality, plan.modulation),
            });
            writeln!(output, "{line}")?;
        }
    }
    for (index, score) in scores.iter().enumerate() {
        writeln!(output, "{}", point_line(plan, index, score))?;
    }
    Ok(())
}

/// The `sweep_point` line of point `index`.
fn point_line(plan: &Plan, index: usize, score: &PointScore) -> serde_json::Value {
    let point = &plan.points[index];
    let terms: Vec<serde_json::Value> = plan
        .objective
        .terms
        .iter()
        .zip(&score.terms)
        .map(|(term, value)| {
            json!({"metric": term.metric.name(), "role": term.role.name(),
                   "weight": term.weight, "value": value})
        })
        .collect();
    let violations: Vec<serde_json::Value> = score
        .violations
        .iter()
        .map(|v| {
            json!({"clip": v.clip, "metric": v.metric.name(), "base": v.base,
                   "value": v.value, "tolerance": v.tolerance})
        })
        .collect();
    json!({
        "type": "sweep_point",
        "point": index,
        "label": point.label(),
        "changed": registry::changed(&point.params),
        "objective": score.objective,
        "terms": terms,
        "tie_break": score.tie_break,
        "rejected": !score.violations.is_empty(),
        "violations": violations,
        "rank": score.rank,
    })
}

/// `value` with `decimals`, or `-`.
fn figure(value: Option<f64>, decimals: usize) -> String {
    value.map_or_else(|| "-".to_string(), |v| format!("{v:.decimals$}"))
}

/// The summary: one row per point (rank, swept values, objective, terms,
/// tie-break, guard verdict), then each clip's main figure per point.
fn table(plan: &Plan, outcomes: &[Vec<ClipOutcome>], scores: &[PointScore]) -> String {
    let mut text = String::new();
    let mut header = vec!["point".to_string(), "rank".to_string()];
    header.extend(plan.points[0].values.iter().map(|(key, _)| key.to_string()));
    header.push("objective".to_string());
    header.extend(
        plan.objective
            .terms
            .iter()
            .map(|t| format!("{}({})", t.metric.name(), t.role.name())),
    );
    if let Some(selector) = plan.objective.tie_break {
        header.push(format!("tie:{}", selector.metric.name()));
    }
    header.push("holdout".to_string());
    let mut rows = vec![header];
    for (index, (point, score)) in plan.points.iter().zip(scores).enumerate() {
        let mut row = vec![
            index.to_string(),
            score.rank.map_or("-".to_string(), |r| r.to_string()),
        ];
        row.extend(
            point
                .values
                .iter()
                .map(|(key, value)| plan::format_value(key, *value)),
        );
        row.push(figure(score.objective, 3));
        row.extend(score.terms.iter().map(|value| figure(*value, 2)));
        if plan.objective.tie_break.is_some() {
            row.push(figure(score.tie_break, 2));
        }
        row.push(verdict(&score.violations));
        rows.push(row);
    }
    text.push_str(&align(&rows));
    text.push_str(
        "\nper clip: voice impaired_pct / phase error deg, control TSBKs / phase error deg\n",
    );
    text.push_str(&align(&clip_rows(plan, outcomes)));
    text
}

/// `ok`, or what each violation lost.
fn verdict(violations: &[Violation]) -> String {
    if violations.is_empty() {
        return "ok".to_string();
    }
    let lost: Vec<String> = violations
        .iter()
        .map(|v| {
            format!(
                "{} {} {:.2}->{} (tol {})",
                v.clip,
                v.metric.name(),
                v.base,
                figure(v.value, 2),
                v.tolerance
            )
        })
        .collect();
    format!("REJECTED: {}", lost.join("; "))
}

/// One row per point of each clip's main figure and phase error.
fn clip_rows(plan: &Plan, outcomes: &[Vec<ClipOutcome>]) -> Vec<Vec<String>> {
    use plan::Metric;
    let mut header = vec!["point".to_string()];
    header.extend(
        plan.clips
            .iter()
            .map(|clip| format!("{}[{}]", clip.name, clip.tag.name())),
    );
    let mut rows = vec![header];
    for (index, row) in outcomes.iter().enumerate() {
        let mut cells = vec![index.to_string()];
        for (clip, outcome) in plan.clips.iter().zip(row) {
            let main = match clip.role {
                ClipRole::Voice => figure(outcome.value(Metric::ImpairedPct, plan.modulation), 2),
                ClipRole::Control => outcome.tsbks.to_string(),
            };
            let phase = figure(outcome.value(Metric::PhaseErrorRmsDeg, plan.modulation), 1);
            cells.push(format!("{main} / {phase}"));
        }
        rows.push(cells);
    }
    rows
}

/// `rows` as text, each column as wide as its widest cell.
fn align(rows: &[Vec<String>]) -> String {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|c| {
            rows.iter()
                .filter_map(|row| row.get(c))
                .map(String::len)
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut text = String::new();
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, &width)| format!("{cell:<width$}"))
            .collect();
        text.push_str(cells.join("  ").trim_end());
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug::probe::tests::{signal, write_cf32};
    use crate::debug::probe::{self, ProbeArgs};
    use crate::debug::{DebugModulation, IqFormat};
    use serde_json::Value;
    use std::path::Path;

    /// Centre of the synthetic recording, in hertz; the control channel
    /// is 5 kHz above it.
    const CENTER_HZ: u64 = 851_000_000;
    const CHANNEL_HZ: u64 = 851_005_000;

    /// A synthetic 48 kHz recording, a clip set of two clips of it (the
    /// first half tune, the second holdout) and a plan sweeping
    /// `grid`; the plan's path.
    fn bench(dir: &Path, grid: &str) -> PathBuf {
        write_cf32(&dir.join("wide.cf32"), &signal(30, 10, 0.2, 5_000.0));
        let set = format!(
            r#"{{"clip_dir": "clips",
                "recordings": {{"wide": {{"path": "wide.cf32", "sample_rate_hz": 48000,
                                         "center_frequency_hz": {CENTER_HZ}}}}},
                "clips": [
                  {{"name": "first", "recording": "wide", "frequency_hz": {CHANNEL_HZ},
                    "role": "control", "tag": "tune", "seconds": 0.75}},
                  {{"name": "second", "recording": "wide", "frequency_hz": {CHANNEL_HZ},
                    "role": "control", "tag": "holdout", "start_seconds": 0.75}}
                ]}}"#
        );
        std::fs::write(dir.join("set.json"), set).unwrap();
        let plan = format!(
            r#"{{"clip_set": "set.json", "grid": {grid},
                "objective": {{"terms": [{{"metric": "tsbks"}}],
                               "tie_break": {{"metric": "phase_error_rms_deg"}}}},
                "guards": [{{"metric": "tsbks", "tolerance": 0}}]}}"#
        );
        std::fs::write(dir.join("plan.json"), plan).unwrap();
        dir.join("plan.json")
    }

    /// Run the sweep; its output lines and report.
    fn sweep(plan: &Path, jobs: u16) -> (Vec<Value>, String) {
        let args = SweepArgs {
            plan: plan.to_path_buf(),
            jobs: Some(jobs),
        };
        let (mut output, mut report) = (Vec::new(), Vec::new());
        run(&args, &mut output, &mut report).unwrap();
        let lines = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (lines, String::from_utf8(report).unwrap())
    }

    #[test]
    fn a_sweep_is_the_same_whatever_the_number_of_threads() {
        let dir = tempfile::tempdir().unwrap();
        let plan = bench(
            dir.path(),
            r#"{"agc.alpha": [0.001, 0.005, 0.02], "costas.alpha": [0.004, 0.008]}"#,
        );
        let (one, first_report) = sweep(&plan, 1);
        assert!(first_report.contains("cutting 2 clip(s)"), "{first_report}");
        let (four, report) = sweep(&plan, 4);
        assert!(
            report.contains("clip fresh") && !report.contains("cutting"),
            "{report}"
        );
        assert_eq!(one, four);
        // Six points (the base is one of them) by two clips, then six points.
        assert_eq!(one.len(), 6 * 2 + 6);
        let tsbks: Vec<u64> = one
            .iter()
            .filter(|line| line["type"] == "sweep_result" && line["point"] == 0)
            .map(|line| line["tsbks"].as_u64().unwrap())
            .collect();
        assert!(tsbks.iter().all(|&count| count >= 8), "{tsbks:?}");
        let best = one.iter().find(|line| line["rank"] == 1).unwrap();
        assert_eq!(best["type"], "sweep_point");
        assert!(
            report.contains("objective") && report.contains("first[tune]"),
            "{report}"
        );
    }

    #[test]
    fn the_base_point_decodes_a_clip_as_the_probe_does() {
        let dir = tempfile::tempdir().unwrap();
        let plan = bench(dir.path(), r#"{"agc.alpha": [0.5]}"#);
        let (lines, _) = sweep(&plan, 2);
        let probe = ProbeArgs {
            input: None,
            format: IqFormat::Cf32,
            sample_rate: None,
            center_freq: None,
            frequency: None,
            clip: Some(dir.path().join("clips/first.cf32")),
            modulation: DebugModulation::Cqpsk,
            set: Vec::new(),
            params: None,
            tap: Vec::new(),
            tap_dir: None,
            stats: true,
            seconds: None,
        };
        let mut output = Vec::new();
        probe::run(&probe, &mut output).unwrap();
        let probe_lines: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let probe_tsbks = probe_lines
            .iter()
            .filter(|l| l.get("opcode").is_some())
            .count();
        let quality = probe_lines
            .iter()
            .find(|l| l["type"] == "channel_quality")
            .unwrap();
        let base = &lines[0];
        assert_eq!(
            (base["point"].as_u64(), base["clip"].as_str()),
            (Some(0), Some("first"))
        );
        assert_eq!(base["tsbks"].as_u64(), Some(probe_tsbks as u64));
        assert_eq!(
            base["quality"]["phase_error_rms_deg"],
            quality["phase_error_rms_deg"]
        );
        assert_eq!(base["quality"]["symbols"], quality["symbols"]);
    }

    #[test]
    fn a_missing_plan_is_reported_with_its_path() {
        let args = SweepArgs {
            plan: PathBuf::from("/nonexistent/plan.json"),
            jobs: None,
        };
        let error = run(&args, &mut Vec::new(), &mut Vec::new()).unwrap_err();
        assert!(
            error.to_string().contains("/nonexistent/plan.json"),
            "{error}"
        );
    }

    #[test]
    fn the_committed_clip_set_and_plan_are_valid() {
        let bench = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/bench");
        let plan = Plan::load(&bench.join("agc_alpha_plan.json")).unwrap();
        assert_eq!(plan.points.len(), 4);
        assert_eq!(plan.clips.len(), 4);
        let set = clip_set::ClipSet::load(&bench.join("srrcs_clips.json")).unwrap();
        for recording in set.recordings.keys() {
            let holdout = set
                .clips
                .iter()
                .any(|clip| &clip.recording == recording && clip.tag == clip_set::ClipTag::Holdout);
            assert!(holdout, "recording {recording} has no holdout clip");
        }
    }

    #[test]
    fn the_table_lines_up_its_columns() {
        let rows = vec![
            vec!["a".to_string(), "long cell".to_string()],
            vec!["wider".to_string(), "b".to_string()],
        ];
        assert_eq!(align(&rows), "a      long cell\nwider  b\n");
        assert_eq!(figure(None, 2), "-");
        assert_eq!(figure(Some(1.234), 2), "1.23");
    }
}
