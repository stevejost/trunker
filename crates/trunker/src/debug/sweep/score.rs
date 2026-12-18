//! Decoding a clip at one point, and judging the points (#172).

use num_complex::Complex;

use super::plan::{Metric, Plan, Roles};
use crate::debug::clip_set::{ClipEntry, ClipTag};
use crate::debug::probe::ChannelTally;
use crate::decode::quality::CallQuality;
use crate::p25::nid::NidIntegrityPolicy;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::Frequency;
use crate::params::ReceiverParams;
use crate::pipeline::{CHANNEL_RATE, ChannelPipeline, DecimationError, Modulation, PipelineConfig};

/// What decoding one clip at one point gave.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ClipOutcome {
    /// TSBKs decoded (CRC good): the TSBK lines a decode prints.
    pub tsbks: u64,
    /// Voice frames decoded.
    pub voice_frames: u64,
    /// Voice transmissions seen.
    pub calls: u64,
    /// Frame and symbol quality sums, as `--quality` counts them.
    pub quality: CallQuality,
}

impl ClipOutcome {
    /// Add another outcome's counts and sums.
    pub fn merge(&mut self, other: &Self) {
        self.tsbks += other.tsbks;
        self.voice_frames += other.voice_frames;
        self.calls += other.calls;
        self.quality.merge(&other.quality);
    }

    /// The outcome's value of `metric`; `None` with nothing to measure.
    pub fn value(&self, metric: Metric, modulation: Modulation) -> Option<f64> {
        let symbols = || self.quality.symbols.metrics(modulation);
        match metric {
            Metric::ImpairedPct => self.quality.impaired_pct(),
            Metric::VoiceFrames => Some(self.voice_frames as f64),
            Metric::Tsbks => Some(self.tsbks as f64),
            Metric::LdusMissed => Some(self.quality.ldus_missed as f64),
            Metric::PhaseErrorRmsDeg => symbols().phase_error_rms_deg,
            Metric::SnrEstDb => symbols().snr_est_db,
            Metric::EvmPct => symbols().evm_pct,
        }
    }
}

/// Decode an IF clip with `params` as the probe does: control-channel
/// framing (strict NID, the `framing.sync_timeout_samples` timeout), no
/// decimator. A voice clip's pipeline is labelled with `voice`, its
/// frequency, so its idle resets log at debug level as in `p25 trunk`.
pub fn decode_clip(
    samples: &[Complex<f32>],
    modulation: Modulation,
    params: &ReceiverParams,
    voice: Option<Frequency>,
) -> Result<ClipOutcome, DecimationError> {
    let config = PipelineConfig {
        sample_rate: CHANNEL_RATE,
        modulation,
        nid_integrity: NidIntegrityPolicy::Strict,
        sync_timeout_samples: Some(params.framing.sync_timeout_samples),
    };
    let mut pipeline = ChannelPipeline::with_params_at_if(config, params)?;
    if let Some(frequency) = voice {
        pipeline.set_voice_frequency(frequency);
    }
    let mut tally = ChannelTally::new(CHANNEL_RATE);
    let mut outcome = ClipOutcome::default();
    for &sample in samples {
        let Some(event) = pipeline.process_sample(sample) else {
            continue;
        };
        tally.observe(&event, &mut pipeline);
        match event {
            ReceiverEvent::Tsbk(_) => outcome.tsbks += 1,
            ReceiverEvent::VoiceFrame(_) => outcome.voice_frames += 1,
            _ => {}
        }
    }
    outcome.calls = tally.calls();
    outcome.quality = tally.quality(&mut pipeline);
    Ok(outcome)
}

/// A holdout clip a point made worse than the base by more than a
/// guard allows.
#[derive(Debug, Clone, PartialEq)]
pub struct Violation {
    /// The clip.
    pub clip: String,
    /// The guarded metric.
    pub metric: Metric,
    /// Its value at the base point.
    pub base: f64,
    /// Its value at the point; `None` if nothing was left to measure.
    pub value: Option<f64>,
    /// The regression allowed.
    pub tolerance: f64,
}

/// How a point did.
#[derive(Debug, Clone, PartialEq)]
pub struct PointScore {
    /// Each objective term's value, pooled over the tune clips.
    pub terms: Vec<Option<f64>>,
    /// The weighted sum of the terms' costs (smaller is better); `None`
    /// if a term had nothing to measure.
    pub objective: Option<f64>,
    /// The tie-break's value, pooled over the tune clips.
    pub tie_break: Option<f64>,
    /// Holdout clips it regressed beyond a guard; empty if accepted.
    pub violations: Vec<Violation>,
    /// 1 for the best accepted point; `None` if rejected or unscored.
    pub rank: Option<usize>,
}

/// The outcomes of `clips` (one row: one point) pooled over the clips
/// with `tag` whose role `roles` admits.
fn pooled(row: &[ClipOutcome], clips: &[ClipEntry], tag: ClipTag, roles: Roles) -> ClipOutcome {
    let mut total = ClipOutcome::default();
    for (outcome, clip) in row.iter().zip(clips) {
        if clip.tag == tag && roles.admits(clip.role) {
            total.merge(outcome);
        }
    }
    total
}

/// Score one point's row against the base point's row.
fn score_point(plan: &Plan, row: &[ClipOutcome], base: &[ClipOutcome]) -> PointScore {
    let tune = |roles| pooled(row, &plan.clips, ClipTag::Tune, roles);
    let terms: Vec<Option<f64>> = plan
        .objective
        .terms
        .iter()
        .map(|term| tune(term.role).value(term.metric, plan.modulation))
        .collect();
    let objective = plan
        .objective
        .terms
        .iter()
        .zip(&terms)
        .map(|(term, value)| value.map(|v| term.weight * term.metric.cost(v)))
        .sum::<Option<f64>>();
    let tie_break = plan
        .objective
        .tie_break
        .and_then(|selector| tune(selector.role).value(selector.metric, plan.modulation));
    PointScore {
        terms,
        objective,
        tie_break,
        violations: violations(plan, row, base),
        rank: None,
    }
}

/// The guards `row` breaks on the holdout clips.
fn violations(plan: &Plan, row: &[ClipOutcome], base: &[ClipOutcome]) -> Vec<Violation> {
    let mut found = Vec::new();
    for guard in &plan.guards {
        for ((clip, outcome), base_outcome) in plan.clips.iter().zip(row).zip(base) {
            if clip.tag != ClipTag::Holdout || !guard.role.admits(clip.role) {
                continue;
            }
            let Some(base_value) = base_outcome.value(guard.metric, plan.modulation) else {
                continue;
            };
            let value = outcome.value(guard.metric, plan.modulation);
            let regressed = value.is_none_or(|v| {
                guard.metric.cost(v) - guard.metric.cost(base_value) > guard.tolerance
            });
            if regressed {
                found.push(Violation {
                    clip: clip.name.clone(),
                    metric: guard.metric,
                    base: base_value,
                    value,
                    tolerance: guard.tolerance,
                });
            }
        }
    }
    found
}

/// Score every point (`outcomes[point][clip]`; point 0 is the base) and
/// rank the accepted ones: smaller objective first, then smaller
/// tie-break cost, then the earlier point.
pub fn evaluate(plan: &Plan, outcomes: &[Vec<ClipOutcome>]) -> Vec<PointScore> {
    let Some(base) = outcomes.first() else {
        return Vec::new();
    };
    let mut scores: Vec<PointScore> = outcomes
        .iter()
        .map(|row| score_point(plan, row, base))
        .collect();
    let tie_cost = |score: &PointScore| match (plan.objective.tie_break, score.tie_break) {
        (Some(selector), Some(value)) => selector.metric.cost(value),
        _ => f64::INFINITY,
    };
    let mut ranked: Vec<(usize, f64, f64)> = scores
        .iter()
        .enumerate()
        .filter(|(_, score)| score.violations.is_empty())
        .filter_map(|(index, score)| Some((index, score.objective?, tie_cost(score))))
        .collect();
    ranked.sort_by(|a, b| {
        a.1.total_cmp(&b.1)
            .then(a.2.total_cmp(&b.2))
            .then(a.0.cmp(&b.0))
    });
    for (rank, (index, _, _)) in ranked.into_iter().enumerate() {
        scores[index].rank = Some(rank + 1);
    }
    scores
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug::clip_set::ClipSet;
    use crate::debug::sweep::plan::PlanFile;
    use std::path::Path;

    const CLIP_SET: &str = r#"{
        "clip_dir": "/clips",
        "recordings": {"r": {"path": "/r.wav"}},
        "clips": [
            {"name": "cc", "recording": "r", "frequency_hz": 1, "role": "control", "tag": "tune"},
            {"name": "weak", "recording": "r", "frequency_hz": 2, "role": "voice", "tag": "tune"},
            {"name": "held", "recording": "r", "frequency_hz": 3, "role": "voice", "tag": "holdout"}
        ]
    }"#;

    const PLAN: &str = r#"{
        "clip_set": "set.json",
        "grid": {"agc.alpha": [0.002, 0.005, 0.05]},
        "objective": {
            "terms": [
                {"metric": "impaired_pct", "role": "voice"},
                {"metric": "tsbks", "role": "control", "weight": 0.01}
            ]
        },
        "guards": [{"metric": "impaired_pct", "role": "voice", "tolerance": 0.5}]
    }"#;

    fn plan() -> Plan {
        let file = PlanFile::parse(PLAN).unwrap();
        Plan::new(&file, ClipSet::parse(CLIP_SET, Path::new("/")).unwrap()).unwrap()
    }

    /// An outcome of `tsbks` TSBKs, or of voice with `lost` of 100 frames
    /// lost.
    fn outcome(tsbks: u64, lost: Option<u64>) -> ClipOutcome {
        let mut quality = CallQuality::default();
        if let Some(lost) = lost {
            quality.clean = 100 - lost;
            quality.lost = lost;
        }
        ClipOutcome {
            tsbks,
            voice_frames: lost.map_or(0, |lost| 100 - lost),
            calls: 0,
            quality,
        }
    }

    /// Rows for base (0.005), 0.002 and 0.05: (cc TSBKs, weak lost, held lost).
    fn rows(cases: [(u64, u64, u64); 3]) -> Vec<Vec<ClipOutcome>> {
        cases
            .iter()
            .map(|&(tsbks, weak, held)| {
                vec![
                    outcome(tsbks, None),
                    outcome(0, Some(weak)),
                    outcome(0, Some(held)),
                ]
            })
            .collect()
    }

    #[test]
    fn the_objective_weighs_its_terms_over_the_tune_clips_only() {
        let scores = evaluate(&plan(), &rows([(1000, 10, 4), (1000, 8, 4), (900, 10, 4)]));
        assert_eq!(scores[0].terms, [Some(10.0), Some(1000.0)]);
        assert_eq!(scores[0].objective, Some(10.0 - 10.0));
        assert_eq!(scores[1].objective, Some(8.0 - 10.0));
        assert_eq!(scores[2].objective, Some(10.0 - 9.0));
        let ranks: Vec<Option<usize>> = scores.iter().map(|score| score.rank).collect();
        assert_eq!(ranks, [Some(2), Some(1), Some(3)]);
    }

    #[test]
    fn the_holdout_guard_rejects_a_point_that_regresses_a_holdout_clip() {
        // 0.002 is best on the tune clips but loses 1 point on the holdout.
        let scores = evaluate(&plan(), &rows([(1000, 10, 4), (1000, 5, 5), (1000, 9, 4)]));
        assert_eq!(scores[1].rank, None);
        assert_eq!(
            scores[1].violations,
            [Violation {
                clip: "held".to_string(),
                metric: Metric::ImpairedPct,
                base: 4.0,
                value: Some(5.0),
                tolerance: 0.5,
            }]
        );
        assert_eq!(scores[2].rank, Some(1), "the best accepted point wins");
        assert_eq!(scores[0].rank, Some(2));
    }

    #[test]
    fn a_regression_within_tolerance_or_an_improvement_is_accepted() {
        let mut data = rows([(1000, 10, 4), (1000, 9, 4), (1000, 9, 2)]);
        // 4.4 % against 4 %: within 0.5.
        data[1][2].quality = CallQuality {
            clean: 956,
            lost: 44,
            ..CallQuality::default()
        };
        let scores = evaluate(&plan(), &data);
        assert!(
            scores.iter().all(|score| score.violations.is_empty()),
            "{scores:?}"
        );
    }

    #[test]
    fn a_holdout_with_nothing_left_to_measure_is_a_violation() {
        let mut data = rows([(1000, 10, 4), (1000, 5, 4), (1000, 9, 4)]);
        data[1][2] = ClipOutcome::default();
        let scores = evaluate(&plan(), &data);
        assert_eq!(scores[1].violations.len(), 1);
        assert_eq!(scores[1].violations[0].value, None);
    }

    #[test]
    fn pooling_weights_impaired_by_frames_and_counts_by_sum() {
        let mut short = outcome(3, Some(50));
        short.quality.clean = 0; // 50 frames, all lost
        let long = outcome(4, Some(0)); // 100 frames, none lost
        let mut total = short;
        total.merge(&long);
        assert_eq!(
            total.value(Metric::ImpairedPct, Modulation::Cqpsk),
            Some(100.0 * 50.0 / 150.0)
        );
        assert_eq!(total.value(Metric::Tsbks, Modulation::Cqpsk), Some(7.0));
        assert_eq!(
            ClipOutcome::default().value(Metric::ImpairedPct, Modulation::Cqpsk),
            None
        );
        assert_eq!(
            ClipOutcome::default().value(Metric::PhaseErrorRmsDeg, Modulation::Cqpsk),
            None
        );
    }
}
