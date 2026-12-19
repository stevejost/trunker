//! Sweep plans: which parameter points to decode on which clips, and how
//! to judge them (#172). See docs/TUNING.md for the file format.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

use crate::debug::DebugModulation;
use crate::debug::clip_set::{ClipEntry, ClipRole, ClipSet, ClipSetError, ClipTag};
use crate::params::ReceiverParams;
use crate::params::registry::{self, ParamError};
use crate::pipeline::Modulation;

/// Prefix of the keys a sweep cannot vary: clips are cut after the
/// decimator.
const DECIMATION_PREFIX: &str = "decimation.";

/// A figure measured on a clip, or pooled over several.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    /// Repeated, muted and lost voice frames over frames expected, %.
    ImpairedPct,
    /// Voice frames decoded.
    VoiceFrames,
    /// TSBKs decoded (CRC good).
    Tsbks,
    /// LDUs missed within voice transmissions.
    LdusMissed,
    /// RMS phase error of symbols in data units, degrees (CQPSK).
    PhaseErrorRmsDeg,
    /// SNR (MER) estimate, dB (CQPSK).
    SnrEstDb,
    /// RMS error vector magnitude, %.
    EvmPct,
}

impl Metric {
    /// The metric's name, as in a plan.
    pub fn name(self) -> &'static str {
        match self {
            Self::ImpairedPct => "impaired_pct",
            Self::VoiceFrames => "voice_frames",
            Self::Tsbks => "tsbks",
            Self::LdusMissed => "ldus_missed",
            Self::PhaseErrorRmsDeg => "phase_error_rms_deg",
            Self::SnrEstDb => "snr_est_db",
            Self::EvmPct => "evm_pct",
        }
    }

    /// Whether a smaller value is better.
    pub fn lower_is_better(self) -> bool {
        match self {
            Self::ImpairedPct | Self::LdusMissed | Self::PhaseErrorRmsDeg | Self::EvmPct => true,
            Self::VoiceFrames | Self::Tsbks | Self::SnrEstDb => false,
        }
    }

    /// `value` signed so that smaller is better.
    pub fn cost(self, value: f64) -> f64 {
        if self.lower_is_better() {
            value
        } else {
            -value
        }
    }
}

/// Which clips a term or guard looks at, by role.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Roles {
    /// Every clip.
    #[default]
    Any,
    /// Voice clips only.
    Voice,
    /// Control clips only.
    Control,
}

impl Roles {
    /// Whether a clip of `role` is looked at.
    pub fn admits(self, role: ClipRole) -> bool {
        match self {
            Self::Any => true,
            Self::Voice => role == ClipRole::Voice,
            Self::Control => role == ClipRole::Control,
        }
    }

    /// The filter's name, as in a plan.
    pub fn name(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Voice => "voice",
            Self::Control => "control",
        }
    }
}

/// A metric over the clips of some roles.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selector {
    /// The metric.
    pub metric: Metric,
    /// The clips it is pooled over.
    #[serde(default)]
    pub role: Roles,
}

/// One term of the objective: a metric pooled over the tune clips of
/// some roles, weighted.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Term {
    /// The metric.
    pub metric: Metric,
    /// The clips it is pooled over.
    #[serde(default)]
    pub role: Roles,
    /// Its weight in the objective (> 0).
    #[serde(default = "unit_weight")]
    pub weight: f64,
}

/// The default weight of a term.
fn unit_weight() -> f64 {
    1.0
}

/// What a sweep minimises: the weighted sum of its terms, each signed so
/// that smaller is better; ties go to the smaller tie-break.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Objective {
    /// The terms (at least one).
    pub terms: Vec<Term>,
    /// Decides between points of equal objective.
    #[serde(default)]
    pub tie_break: Option<Selector>,
}

/// A holdout guard: on every holdout clip of the roles, the metric may
/// be worse than at the base point by at most `tolerance`.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Guard {
    /// The metric.
    pub metric: Metric,
    /// The holdout clips it checks.
    #[serde(default)]
    pub role: Roles,
    /// Largest regression allowed, in the metric's unit (>= 0).
    pub tolerance: f64,
}

/// A plan file as written.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanFile {
    /// The clip set; relative to the plan file.
    pub clip_set: PathBuf,
    /// Clips of the set to use, by name; all if empty.
    #[serde(default)]
    pub clips: Vec<String>,
    /// Modulation the clips are decoded with.
    #[serde(default)]
    pub modulation: DebugModulation,
    /// Parameters every point starts from (flat or nested keys).
    #[serde(default)]
    pub base: Option<serde_json::Map<String, serde_json::Value>>,
    /// Values per key; the points are every combination.
    #[serde(default)]
    pub grid: BTreeMap<String, Vec<f64>>,
    /// Points as key-value sets on top of the base.
    #[serde(default)]
    pub points: Vec<BTreeMap<String, f64>>,
    /// What is minimised over the tune clips.
    pub objective: Objective,
    /// What the holdout clips must not lose.
    pub guards: Vec<Guard>,
    /// Free text for the reader.
    #[serde(default)]
    pub note: Option<String>,
}

/// One parameter point of a sweep: the same changes on each role's
/// production parameters ([`ClipRole::production_params`]). In a plan
/// whose clips all have one role, both are that role's, so a point is
/// never split or labelled by a role the plan does not decode.
#[derive(Debug, Clone, PartialEq)]
pub struct Point {
    /// The parameters control clips are decoded with.
    pub control: ReceiverParams,
    /// The parameters voice clips are decoded with.
    pub voice: ReceiverParams,
    /// The swept keys and their values at this point, on control clips.
    pub values: Vec<(&'static str, f64)>,
}

impl Point {
    /// The point of `control` and `voice`, with the values of `keys` in
    /// `control`.
    fn new(control: ReceiverParams, voice: ReceiverParams, keys: &[&'static str]) -> Self {
        let values = keys
            .iter()
            .map(|&key| (key, value_of(&control, key)))
            .collect();
        Self {
            control,
            voice,
            values,
        }
    }

    /// The parameters clips of `role` are decoded with.
    pub fn params(&self, role: ClipRole) -> &ReceiverParams {
        match role {
            ClipRole::Control => &self.control,
            ClipRole::Voice => &self.voice,
        }
    }

    /// The value of every swept key as the registry prints it, and the
    /// voice clips' value too where it differs (only a key that the base
    /// point leaves at a role's production value can differ, #201).
    pub fn value_texts(&self) -> Vec<String> {
        self.values
            .iter()
            .map(|&(key, value)| {
                let text = format_value(key, value);
                let voice = value_of(&self.voice, key);
                if voice == value {
                    text
                } else {
                    format!("{text}(voice:{})", format_value(key, voice))
                }
            })
            .collect()
    }

    /// `key=value` of every swept key, space-separated; `base` if none.
    pub fn label(&self) -> String {
        if self.values.is_empty() {
            return "base".to_string();
        }
        self.values
            .iter()
            .zip(self.value_texts())
            .map(|((key, _), text)| format!("{key}={text}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// `value` of `key` as the registry prints it.
pub fn format_value(key: &str, value: f64) -> String {
    registry::lookup(key).map_or_else(|_| value.to_string(), |spec| spec.format(value))
}

/// Errors reading or checking a plan.
#[derive(Debug, Error)]
pub enum PlanError {
    /// The plan file could not be read.
    #[error("cannot read sweep plan {path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The I/O error.
        source: std::io::Error,
    },
    /// The plan is not valid JSON of the plan's shape.
    #[error("sweep plan {path} is not valid: {message}")]
    Json {
        /// The file.
        path: PathBuf,
        /// What serde reported.
        message: String,
    },
    /// A parameter key or value is refused by the registry.
    #[error("sweep plan: {0}")]
    Param(#[from] ParamError),
    /// The clip set could not be used.
    #[error(transparent)]
    ClipSet(#[from] ClipSetError),
    /// A decimation key is swept.
    #[error(
        "{0} cannot be swept: clips are cut after the decimator. Set it in `base` \
         (the clips are cut again with it) or tune it on full decodes"
    )]
    DecimationKey(String),
    /// Both `grid` and `points` are given.
    #[error("give `grid` or `points`, not both")]
    GridAndPoints,
    /// A grid key has no values.
    #[error("grid key {0} has no values")]
    NoValues(String),
    /// A plan rule is broken.
    #[error("sweep plan: {0}")]
    Rule(String),
}

impl PlanFile {
    /// Parse the text of the plan file at `path`.
    pub fn parse(text: &str, path: &Path) -> Result<Self, PlanError> {
        serde_json::from_str(text).map_err(|error| PlanError::Json {
            path: path.to_path_buf(),
            message: error.to_string(),
        })
    }

    /// The base parameters of `role`: its production parameters with
    /// `base` applied.
    pub fn base_params(&self, role: ClipRole) -> Result<ReceiverParams, PlanError> {
        let mut params = role.production_params();
        if let Some(base) = &self.base {
            registry::apply_json(&mut params, &serde_json::Value::Object(base.clone()))?;
        }
        registry::validate(&params)?;
        Ok(params)
    }

    /// The points: the base first (so never empty), then each grid
    /// combination or listed point that differs from every point before
    /// it, for a plan whose clips have `roles`.
    pub fn expand(&self, roles: &[ClipRole]) -> Result<Vec<Point>, PlanError> {
        if !self.grid.is_empty() && !self.points.is_empty() {
            return Err(PlanError::GridAndPoints);
        }
        let keys = self.swept_keys()?;
        let assignments = if self.points.is_empty() {
            grid_combinations(&self.grid)?
        } else {
            self.points.clone()
        };
        let base_role = |role| match roles {
            [only] => self.base_params(*only),
            _ => self.base_params(role),
        };
        let base_control = base_role(ClipRole::Control)?;
        let base_voice = base_role(ClipRole::Voice)?;
        let mut points = vec![Point::new(base_control, base_voice, &keys)];
        for assignment in &assignments {
            let (mut control, mut voice) = (base_control, base_voice);
            for (key, &value) in assignment {
                registry::set(&mut control, key, value)?;
                registry::set(&mut voice, key, value)?;
            }
            registry::validate(&control)?;
            registry::validate(&voice)?;
            let point = Point::new(control, voice, &keys);
            if !points.contains(&point) {
                points.push(point);
            }
        }
        Ok(points)
    }

    /// Every key the grid or points set, checked, in order.
    fn swept_keys(&self) -> Result<Vec<&'static str>, PlanError> {
        let mut keys: Vec<&'static str> = Vec::new();
        let named = self
            .grid
            .keys()
            .chain(self.points.iter().flat_map(|point| point.keys()));
        for key in named {
            let spec = registry::lookup(key)?;
            if spec.key.starts_with(DECIMATION_PREFIX) {
                return Err(PlanError::DecimationKey(spec.key.to_string()));
            }
            if !keys.contains(&spec.key) {
                keys.push(spec.key);
            }
        }
        Ok(keys)
    }

    /// The modulation the clips are decoded with.
    pub fn modulation(&self) -> Modulation {
        self.modulation.into()
    }
}

/// `key`'s value in `params` (a key [`PlanFile::swept_keys`] checked).
fn value_of(params: &ReceiverParams, key: &str) -> f64 {
    registry::lookup(key).map_or(f64::NAN, |spec| spec.get(params))
}

/// Every combination of the grid's values, the first key slowest.
fn grid_combinations(
    grid: &BTreeMap<String, Vec<f64>>,
) -> Result<Vec<BTreeMap<String, f64>>, PlanError> {
    let mut combinations = vec![BTreeMap::new()];
    for (key, values) in grid {
        if values.is_empty() {
            return Err(PlanError::NoValues(key.clone()));
        }
        combinations = combinations
            .into_iter()
            .flat_map(|combination| {
                values.iter().map(move |&value| {
                    let mut next = combination.clone();
                    next.insert(key.clone(), value);
                    next
                })
            })
            .collect();
    }
    Ok(combinations)
}

/// A plan ready to run.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The clip set.
    pub clip_set: ClipSet,
    /// The clips used, in plan order.
    pub clips: Vec<ClipEntry>,
    /// Modulation the clips are decoded with.
    pub modulation: Modulation,
    /// The base parameters of control clips (the clips are cut with
    /// their decimator, the same for both roles).
    pub base: ReceiverParams,
    /// The points; the first is the base.
    pub points: Vec<Point>,
    /// What is minimised.
    pub objective: Objective,
    /// What the holdout clips must not lose.
    pub guards: Vec<Guard>,
}

impl Plan {
    /// Read and check the plan at `path`.
    pub fn load(path: &Path) -> Result<Self, PlanError> {
        let text = std::fs::read_to_string(path).map_err(|source| PlanError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let file = PlanFile::parse(&text, path)?;
        let base_dir = path.parent().unwrap_or(Path::new(""));
        let clip_set = ClipSet::load(&base_dir.join(&file.clip_set))?;
        Self::new(&file, clip_set)
    }

    /// The plan `file` over `clip_set`, checked.
    pub fn new(file: &PlanFile, clip_set: ClipSet) -> Result<Self, PlanError> {
        let clips = clip_set.select(&file.clips)?;
        let roles: Vec<ClipRole> = [ClipRole::Control, ClipRole::Voice]
            .into_iter()
            .filter(|&role| clips.iter().any(|clip| clip.role == role))
            .collect();
        let points = file.expand(&roles)?;
        let plan = Self {
            base: points[0].control, // `expand` puts the base first.
            points,
            clips,
            clip_set,
            modulation: file.modulation(),
            objective: file.objective.clone(),
            guards: file.guards.clone(),
        };
        plan.check()?;
        Ok(plan)
    }

    /// The rules a plan must follow: terms on tune clips, guards on
    /// holdout clips, positive weights and tolerances.
    fn check(&self) -> Result<(), PlanError> {
        let rule = |text: String| Err(PlanError::Rule(text));
        if self.objective.terms.is_empty() {
            return rule("the objective needs at least one term".into());
        }
        if self.guards.is_empty() {
            return rule(
                "give at least one guard: a point is accepted only if no holdout clip regresses"
                    .into(),
            );
        }
        for term in &self.objective.terms {
            if !(term.weight.is_finite() && term.weight > 0.0) {
                return rule(format!(
                    "term {}: weight {} must be > 0",
                    term.metric.name(),
                    term.weight
                ));
            }
            if !self.covers(ClipTag::Tune, term.role) {
                return rule(format!(
                    "term {} ({}) has no tune clip to measure",
                    term.metric.name(),
                    term.role.name()
                ));
            }
        }
        for guard in &self.guards {
            if !(guard.tolerance.is_finite() && guard.tolerance >= 0.0) {
                return rule(format!(
                    "guard {}: tolerance {} must be >= 0",
                    guard.metric.name(),
                    guard.tolerance
                ));
            }
            if !self.covers(ClipTag::Holdout, guard.role) {
                return rule(format!(
                    "guard {} ({}) has no holdout clip to check",
                    guard.metric.name(),
                    guard.role.name()
                ));
            }
        }
        Ok(())
    }

    /// Whether some clip has `tag` and a role `roles` admits.
    fn covers(&self, tag: ClipTag, roles: Roles) -> bool {
        self.clips
            .iter()
            .any(|clip| clip.tag == tag && roles.admits(clip.role))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::agc;

    const CLIP_SET: &str = r#"{
        "clip_dir": "/clips",
        "recordings": {"r": {"path": "/r.wav"}},
        "clips": [
            {"name": "cc", "recording": "r", "frequency_hz": 853450000,
             "role": "control", "tag": "tune"},
            {"name": "weak", "recording": "r", "frequency_hz": 851625000,
             "role": "voice", "tag": "tune"},
            {"name": "held", "recording": "r", "frequency_hz": 853162500,
             "role": "voice", "tag": "holdout"}
        ]
    }"#;

    const PLAN: &str = r#"{
        "clip_set": "set.json",
        "base": {"costas": {"alpha": 0.01}},
        "grid": {"agc.alpha": [0.001, 0.002, 0.005, 0.05]},
        "objective": {
            "terms": [
                {"metric": "impaired_pct", "role": "voice"},
                {"metric": "tsbks", "role": "control", "weight": 0.01}
            ],
            "tie_break": {"metric": "phase_error_rms_deg"}
        },
        "guards": [{"metric": "impaired_pct", "role": "voice", "tolerance": 0.5}]
    }"#;

    fn plan_with(from: &str, to: &str) -> Result<Plan, PlanError> {
        assert!(PLAN.contains(from), "{from}");
        let file = PlanFile::parse(&PLAN.replacen(from, to, 1), Path::new("/plan.json"))?;
        Plan::new(
            &file,
            ClipSet::parse(CLIP_SET, Path::new("/set.json")).unwrap(),
        )
    }

    fn plan() -> Plan {
        plan_with("", "").unwrap()
    }

    #[test]
    fn a_grid_expands_after_the_base() {
        // The base is production for each role, and a voice channel's
        // agc.alpha is not the control channel's (#201), so the grid's
        // 0.005 is a new point for the voice clips.
        let plan = plan();
        let labels: Vec<String> = plan.points.iter().map(Point::label).collect();
        assert_eq!(
            labels,
            [
                "agc.alpha=0.005(voice:0.001)",
                "agc.alpha=0.001",
                "agc.alpha=0.002",
                "agc.alpha=0.005",
                "agc.alpha=0.05"
            ]
        );
        assert_eq!(plan.points[0].control, plan.base);
        let mut voice = ReceiverParams::production_voice();
        voice.costas.alpha = 0.01;
        assert_eq!(plan.points[0].voice, voice);
        assert!(plan.points.iter().all(|point| {
            point.control.costas.alpha == 0.01 && point.voice.costas.alpha == 0.01
        }));
        assert_eq!(plan.points[4].params(ClipRole::Control).agc.alpha, 0.05);
        assert_eq!(plan.points[4].params(ClipRole::Voice).agc.alpha, 0.05);
        assert_eq!(plan.modulation, Modulation::Cqpsk);
        assert_eq!(plan.clips.len(), 3);
    }

    #[test]
    fn a_plan_of_one_role_starts_from_that_role_alone() {
        let file = PlanFile::parse(PLAN, Path::new("/plan.json")).unwrap();
        let labels = |role| -> Vec<String> {
            let points = file.expand(&[role]).unwrap();
            assert!(points.iter().all(|point| point.control == point.voice));
            points.iter().map(Point::label).collect()
        };
        // The grid's production value is the base, and not run twice.
        assert_eq!(
            labels(ClipRole::Control),
            [
                "agc.alpha=0.005",
                "agc.alpha=0.001",
                "agc.alpha=0.002",
                "agc.alpha=0.05"
            ]
        );
        assert_eq!(
            labels(ClipRole::Voice),
            [
                "agc.alpha=0.001",
                "agc.alpha=0.002",
                "agc.alpha=0.005",
                "agc.alpha=0.05"
            ]
        );
    }

    #[test]
    fn a_grid_point_equal_to_the_base_is_not_run_twice() {
        let plan = plan_with(
            "\"agc.alpha\": [0.001, 0.002, 0.005, 0.05]",
            "\"costas.alpha\": [0.008, 0.01]",
        )
        .unwrap();
        let labels: Vec<String> = plan.points.iter().map(Point::label).collect();
        assert_eq!(labels, ["costas.alpha=0.01", "costas.alpha=0.008"]);
    }

    #[test]
    fn a_two_key_grid_is_every_combination() {
        let plan = plan_with(
            "\"agc.alpha\": [0.001, 0.002, 0.005, 0.05]",
            "\"agc.alpha\": [0.002, 0.004], \"costas.alpha\": [0.004, 0.008]",
        )
        .unwrap();
        // The base (costas.alpha 0.01 from `base`) and four new points.
        assert_eq!(plan.points.len(), 5);
        assert_eq!(plan.points[1].label(), "agc.alpha=0.002 costas.alpha=0.004");
        assert_eq!(plan.points[4].label(), "agc.alpha=0.004 costas.alpha=0.008");
    }

    #[test]
    fn a_list_of_points_is_taken_as_given() {
        let plan = plan_with(
            "\"grid\": {\"agc.alpha\": [0.001, 0.002, 0.005, 0.05]}",
            "\"points\": [{\"agc.alpha\": 0.002}, {\"gardner.gain_mu\": 0.02}]",
        )
        .unwrap();
        assert_eq!(plan.points.len(), 3);
        // A point changes its keys for both roles; the rest stays each
        // role's production value.
        let (control, voice) = (plan.points[2].control, plan.points[2].voice);
        assert_eq!(
            (control.gardner.gain_mu, voice.gardner.gain_mu),
            (0.02, 0.02)
        );
        assert_eq!(
            (control.agc.alpha, voice.agc.alpha),
            (agc::DEFAULT_ALPHA, agc::VOICE_ALPHA)
        );
    }

    #[test]
    fn unknown_keys_and_bad_values_are_refused() {
        let cases = [
            (
                "\"agc.alpha\": [",
                "\"agc.alpah\": [",
                "did you mean agc.alpha",
            ),
            ("0.05]", "5.0]", "out of range"),
            (
                "{\"costas\": {\"alpha\": 0.01}}",
                "{\"costas\": {\"alpah\": 0.01}}",
                "costas.alpah",
            ),
            (
                "\"agc.alpha\": [",
                "\"decimation.cutoff_hz\": [5000], \"agc.alpha\": [",
                "cannot be swept",
            ),
            ("[0.001, 0.002, 0.005, 0.05]", "[]", "no values"),
            ("\"guards\"", "\"points\": [{}], \"guards\"", "not both"),
            ("\"clip_set\"", "\"clip_sets\"", "unknown field"),
            (
                "\"phase_error_rms_deg\"",
                "\"phase_error\"",
                "unknown variant",
            ),
        ];
        for (from, to, expected) in cases {
            let error = plan_with(from, to).unwrap_err().to_string();
            assert!(error.contains(expected), "{to}: {error}");
        }
    }

    #[test]
    fn terms_and_guards_must_have_clips_to_judge() {
        let cases = [
            ("\"tolerance\": 0.5", "\"tolerance\": -1", "must be >= 0"),
            ("\"weight\": 0.01", "\"weight\": 0", "must be > 0"),
            (
                "{\"metric\": \"impaired_pct\", \"role\": \"voice\", \"tolerance\"",
                "{\"metric\": \"tsbks\", \"role\": \"control\", \"tolerance\"",
                "no holdout clip",
            ),
            (
                "[{\"metric\": \"impaired_pct\", \"role\": \"voice\", \"tolerance\": 0.5}]",
                "[]",
                "at least one guard",
            ),
            (
                "\"clip_set\": \"set.json\"",
                "\"clip_set\": \"set.json\", \"clips\": [\"cc\", \"held\"]",
                "no tune clip",
            ),
            (
                "\"clip_set\": \"set.json\"",
                "\"clip_set\": \"set.json\", \"clips\": [\"cx\"]",
                "no clip 'cx'",
            ),
        ];
        for (from, to, expected) in cases {
            let error = plan_with(from, to).unwrap_err().to_string();
            assert!(error.contains(expected), "{to}: {error}");
        }
    }

    #[test]
    fn invalid_json_names_the_plan_file() {
        let error = PlanFile::parse("{", Path::new("/plans/p.json")).unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("sweep plan /plans/p.json is not valid"),
            "{error}"
        );
    }

    #[test]
    fn a_bad_base_value_names_the_key_not_a_file() {
        let error = plan_with("{\"alpha\": 0.01}", "{\"alpha\": \"x\"}")
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "sweep plan: costas.alpha: expected a number or a boolean, got \"x\""
        );
    }

    #[test]
    fn metric_and_role_names_are_the_plan_names() {
        let metrics = [
            Metric::ImpairedPct,
            Metric::VoiceFrames,
            Metric::Tsbks,
            Metric::LdusMissed,
            Metric::PhaseErrorRmsDeg,
            Metric::SnrEstDb,
            Metric::EvmPct,
        ];
        for metric in metrics {
            let parsed: Metric = serde_json::from_value(serde_json::json!(metric.name())).unwrap();
            assert_eq!(parsed, metric);
        }
        for roles in [Roles::Any, Roles::Voice, Roles::Control] {
            let parsed: Roles = serde_json::from_value(serde_json::json!(roles.name())).unwrap();
            assert_eq!(parsed, roles);
        }
    }

    #[test]
    fn metrics_know_which_way_is_better() {
        assert_eq!(Metric::ImpairedPct.cost(2.0), 2.0);
        assert_eq!(Metric::Tsbks.cost(2.0), -2.0);
        assert!(Roles::Voice.admits(ClipRole::Voice) && !Roles::Voice.admits(ClipRole::Control));
        assert!(Roles::Any.admits(ClipRole::Control));
    }
}
