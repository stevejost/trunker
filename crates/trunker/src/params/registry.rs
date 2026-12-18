//! The receiver parameter registry: a dotted key for every field of
//! [`ReceiverParams`], with its documentation, range and accessors (#172).
//!
//! Used by `p25 debug` only (`--set key=value`, `--params file.json`).

use std::path::Path;

use super::ReceiverParams;
use crate::dsp::cqpsk_rx_filter::CqpskRxFilter;

/// What values a parameter takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    /// Any number in range.
    Real,
    /// A whole number in range.
    Integer,
    /// 0 (off) or 1 (on).
    Flag,
}

/// One registry entry.
#[derive(Debug, Clone, Copy)]
pub struct ParamSpec {
    /// Dotted key, `<stage>.<field>`.
    pub key: &'static str,
    /// What the parameter does, with its unit.
    pub doc: &'static str,
    /// Smallest value accepted.
    pub min: f64,
    /// Largest value accepted.
    pub max: f64,
    /// Real, integer or flag.
    pub kind: ValueKind,
    get: fn(&ReceiverParams) -> f64,
    set: fn(&mut ReceiverParams, f64),
}

impl ParamSpec {
    /// The parameter's value in `params`.
    pub fn get(&self, params: &ReceiverParams) -> f64 {
        (self.get)(params)
    }

    /// The parameter's default value.
    pub fn default_value(&self) -> f64 {
        self.get(&ReceiverParams::default())
    }

    /// `value` as text: the shortest form that reads back to the same
    /// stored value (real parameters are stored as f32).
    pub fn format(&self, value: f64) -> String {
        match self.kind {
            ValueKind::Real => (value as f32).to_string(),
            ValueKind::Integer | ValueKind::Flag => format!("{value}"),
        }
    }
}

/// Error setting a receiver parameter. Every message names the key and
/// the value, and what would be accepted.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ParamError {
    /// No parameter has this key.
    #[error("unknown receiver parameter '{key}'{}", suggestion_text(suggestions))]
    UnknownKey {
        /// The key given.
        key: String,
        /// Keys close to it.
        suggestions: Vec<&'static str>,
    },
    /// The value is outside the parameter's range.
    #[error("{key} = {value} is out of range: it must be within [{min}, {max}]")]
    OutOfRange {
        /// The key.
        key: &'static str,
        /// The value given.
        value: f64,
        /// Smallest value accepted.
        min: f64,
        /// Largest value accepted.
        max: f64,
    },
    /// An integer or flag parameter was given a fraction.
    #[error("{key} = {value} must be a whole number")]
    NotWhole {
        /// The key.
        key: &'static str,
        /// The value given.
        value: f64,
    },
    /// The value text is not a number.
    #[error("{key}: cannot read '{text}' as a number")]
    NotANumber {
        /// The key.
        key: String,
        /// The text given.
        text: String,
    },
    /// A JSON parameter value is neither a number nor a boolean.
    #[error("{key}: expected a number or a boolean, got {value}")]
    NotANumberValue {
        /// The dotted key.
        key: String,
        /// The JSON value given.
        value: String,
    },
    /// A `--set` argument without `=`.
    #[error("expected key=value (such as agc.alpha=0.01), got '{0}'")]
    NotAnAssignment(String),
    /// Two parameters contradict each other.
    #[error("{0}")]
    Inconsistent(String),
    /// A parameter file could not be read or parsed.
    #[error("parameter file {path}: {message}")]
    File {
        /// The file.
        path: String,
        /// What went wrong.
        message: String,
    },
}

/// The ` (did you mean ...?)` part of an unknown-key message.
fn suggestion_text(suggestions: &[&str]) -> String {
    if suggestions.is_empty() {
        "; `p25 debug params` lists them all".to_string()
    } else {
        format!("; did you mean {}?", suggestions.join(" or "))
    }
}

/// A real-valued (f32) parameter at `field` of [`ReceiverParams`].
macro_rules! real {
    ($key:literal, $($field:ident).+, $min:expr, $max:expr, $doc:literal) => {
        ParamSpec {
            key: $key,
            doc: $doc,
            min: $min,
            max: $max,
            kind: ValueKind::Real,
            get: |p| f64::from(p.$($field).+),
            set: |p, v| p.$($field).+ = v as f32,
        }
    };
}

/// An optional real-valued (`Option<f32>`) parameter at `field`: the
/// value 0 stands for `None`.
macro_rules! optional {
    ($key:literal, $($field:ident).+, $min:expr, $max:expr, $doc:literal) => {
        ParamSpec {
            key: $key,
            doc: $doc,
            min: $min,
            max: $max,
            kind: ValueKind::Real,
            get: |p| p.$($field).+.map_or(0.0, f64::from),
            set: |p, v| p.$($field).+ = (v != 0.0).then_some(v as f32),
        }
    };
}

/// A whole-number (usize or u32) parameter at `field`.
macro_rules! integer {
    ($key:literal, $($field:ident).+, $min:expr, $max:expr, $doc:literal) => {
        ParamSpec {
            key: $key,
            doc: $doc,
            min: $min,
            max: $max,
            kind: ValueKind::Integer,
            get: |p| p.$($field).+ as f64,
            set: |p, v| p.$($field).+ = v as _,
        }
    };
}

/// An on/off (bool) parameter at `field`.
macro_rules! flag {
    ($key:literal, $($field:ident).+, $doc:literal) => {
        ParamSpec {
            key: $key,
            doc: $doc,
            min: 0.0,
            max: 1.0,
            kind: ValueKind::Flag,
            get: |p| f64::from(u8::from(p.$($field).+)),
            set: |p, v| p.$($field).+ = v != 0.0,
        }
    };
}

/// Every receiver parameter, by stage in signal order.
static REGISTRY: &[ParamSpec] = &[
    real!(
        "decimation.cutoff_hz",
        decimation.cutoff_hz,
        1_000.0,
        12_000.0,
        "Cutoff (-6 dB) of every decimation stage, Hz"
    ),
    integer!(
        "decimation.max_stage_factor",
        decimation.max_stage_factor,
        2.0,
        25.0,
        "Largest decimation factor of one stage"
    ),
    real!(
        "decimation.primary_ref_taps",
        decimation.primary_ref_taps,
        11.0,
        4_001.0,
        "Taps of the first and final stages at 2.4 MS/s input (scaled with the rate)"
    ),
    real!(
        "decimation.intermediate_ref_taps",
        decimation.intermediate_ref_taps,
        11.0,
        1_001.0,
        "Taps of intermediate stages at 240 kS/s input (scaled with the rate)"
    ),
    integer!(
        "decimation.min_taps",
        decimation.min_taps,
        3.0,
        1_001.0,
        "Fewest taps of any decimation stage"
    ),
    real!(
        "agc.alpha",
        agc.alpha,
        1e-6,
        1.0,
        "AGC power smoothing factor, per 24 kHz IF sample"
    ),
    real!(
        "agc.reference",
        agc.reference,
        0.01,
        10.0,
        "AGC target RMS amplitude (full scale 1.0)"
    ),
    ParamSpec {
        key: "rx_filter.rrc",
        doc: "CQPSK receive filter: 0 the #155 spec filter, 1 the old RRC (alpha 0.2)",
        min: 0.0,
        max: 1.0,
        kind: ValueKind::Flag,
        get: |p| f64::from(u8::from(p.rx_filter.kind == CqpskRxFilter::Rrc)),
        set: |p, v| {
            p.rx_filter.kind = if v != 0.0 {
                CqpskRxFilter::Rrc
            } else {
                CqpskRxFilter::Spec
            }
        },
    },
    real!(
        "rx_filter.passband_edge_hz",
        rx_filter.passband_edge_hz,
        500.0,
        6_000.0,
        "Spec receive filter: end of the flat passband, Hz"
    ),
    real!(
        "rx_filter.stopband_edge_hz",
        rx_filter.stopband_edge_hz,
        600.0,
        12_000.0,
        "Spec receive filter: where the cosine taper reaches zero, Hz"
    ),
    integer!(
        "rx_filter.taps",
        rx_filter.taps,
        5.0,
        255.0,
        "Receive filter taps at the 24 kHz IF (spec or RRC)"
    ),
    real!(
        "gardner.gain_mu",
        gardner.gain_mu,
        0.0,
        1.0,
        "Timing loop proportional gain, samples per unit of error"
    ),
    real!(
        "gardner.gain_omega",
        gardner.gain_omega,
        0.0,
        0.01,
        "Timing loop integral gain, samples/symbol per unit of error x abs(symbol)"
    ),
    real!(
        "gardner.omega_limit",
        gardner.omega_limit,
        0.0,
        1.0,
        "Largest deviation of samples per symbol from 5, samples (absolute)"
    ),
    real!(
        "gardner.error_clip",
        gardner.error_clip,
        0.01,
        100.0,
        "Timing error clipped to +/- this"
    ),
    optional!(
        "gardner.acquisition_gain_mu",
        gardner.acquisition_gain_mu,
        0.0,
        1.0,
        "Proportional gain until the first frame sync; 0 = gain_mu throughout (off)"
    ),
    optional!(
        "gardner.ted_power_alpha",
        gardner.ted_power_alpha,
        0.0,
        1.0,
        "Timing error normalisation: symbol power smoothing per symbol; 0 = off"
    ),
    optional!(
        "gardner.ted_power_reference",
        gardner.ted_power_reference,
        0.0,
        100.0,
        "Timing error normalisation: symbol power the error is scaled to; 0 = nominal (gain-neutral)"
    ),
    real!(
        "costas.alpha",
        costas.alpha,
        0.0,
        1.0,
        "Costas proportional gain, rad per unit of detector output"
    ),
    real!(
        "costas.beta",
        costas.beta,
        0.0,
        0.1,
        "Costas integral gain, rad/symbol per unit of detector output"
    ),
    real!(
        "costas.max_phase",
        costas.max_phase,
        0.01,
        std::f64::consts::PI,
        "Costas phase limit around its reference (seed or last sync), +/- rad"
    ),
    real!(
        "costas.max_frequency",
        costas.max_frequency,
        1e-6,
        1.0,
        "Costas frequency clamp, +/- rad/symbol"
    ),
    integer!(
        "costas.clamp_wall_symbols",
        costas.clamp_wall_symbols,
        1.0,
        1e6,
        "Symbols at the frequency clamp before the loop resets"
    ),
    flag!(
        "costas.normalize_detector",
        costas.normalize_detector,
        "Costas detector over abs(product), times the nominal abs(product) (gain-neutral)"
    ),
    integer!(
        "afc.coarse_block_samples",
        afc.coarse_block_samples,
        24.0,
        24_000.0,
        "AFC coarse acquisition: IF samples per block"
    ),
    integer!(
        "afc.coarse_blocks",
        afc.coarse_blocks,
        0.0,
        100.0,
        "AFC coarse acquisition blocks of a cold pipeline; 0 = none"
    ),
    real!(
        "afc.tracking_gain",
        afc.tracking_gain,
        0.0,
        1.0,
        "AFC: share of the Costas phase moved into the rotator per symbol in a data unit; 0 = off"
    ),
    integer!(
        "afc.costas_hold_symbols",
        afc.costas_hold_symbols,
        0.0,
        1e6,
        "Consecutive symbols outside a data unit before a confirmed Costas loop is held; 0 = never"
    ),
    integer!(
        "sync.cqpsk_max_bit_errors",
        sync.cqpsk_max_bit_errors,
        0.0,
        24.0,
        "Most bit errors (of 48) in a CQPSK frame sync"
    ),
    integer!(
        "sync.c4fm_max_bit_errors",
        sync.c4fm_max_bit_errors,
        0.0,
        24.0,
        "Most bit errors (of 48) in a C4FM frame sync"
    ),
    integer!(
        "sync.calibration_max_bit_errors",
        sync.calibration_max_bit_errors,
        0.0,
        48.0,
        "Most bit errors of a CQPSK sync that recalibrates the slicer"
    ),
    flag!(
        "sync.calibrate_slicer",
        sync.calibrate_slicer,
        "Recalibrate the CQPSK slicer from sync symbols (0 = fixed +/-2, 0)"
    ),
    integer!(
        "framing.sync_tolerance_symbols",
        framing.sync_tolerance_symbols,
        0.0,
        100.0,
        "Symbols a voice frame sync may be late before the flywheel coasts"
    ),
    integer!(
        "framing.max_coasted_syncs",
        framing.max_coasted_syncs,
        0.0,
        100.0,
        "Most consecutive frame syncs the flywheel coasts through"
    ),
    integer!(
        "framing.cc_sync_timeout_samples",
        framing.cc_sync_timeout_samples,
        240.0,
        2_400_000.0,
        "Bench only: control channel IF samples without frame sync before a restart"
    ),
    integer!(
        "framing.voice_sync_timeout_samples",
        framing.voice_sync_timeout_samples,
        240.0,
        2_400_000.0,
        "Bench only: voice channel IF samples without frame sync before a restart"
    ),
    real!(
        "c4fm.dc_block_alpha",
        c4fm.dc_block_alpha,
        0.9,
        0.99999,
        "C4FM DC blocker pole"
    ),
    real!(
        "c4fm.rrc_rolloff",
        c4fm.rrc_rolloff,
        0.05,
        1.0,
        "C4FM RRC receive filter roll-off"
    ),
    integer!(
        "c4fm.rrc_span_symbols",
        c4fm.rrc_span_symbols,
        1.0,
        20.0,
        "C4FM RRC receive filter span each side, symbols"
    ),
    real!(
        "c4fm.initial_outer_deviation_hz",
        c4fm.initial_outer_deviation_hz,
        100.0,
        5_000.0,
        "C4FM slicer's starting outer-symbol deviation, Hz"
    ),
    integer!(
        "c4fm.search_window_symbols",
        c4fm.search_window_symbols,
        24.0,
        10_000.0,
        "C4FM symbols tried at one sampling phase before the next"
    ),
];

/// Every receiver parameter, by stage in signal order.
pub fn list() -> &'static [ParamSpec] {
    REGISTRY
}

/// The registry entry for `key`.
pub fn lookup(key: &str) -> Result<&'static ParamSpec, ParamError> {
    REGISTRY
        .iter()
        .find(|spec| spec.key == key)
        .ok_or_else(|| ParamError::UnknownKey {
            key: key.to_string(),
            suggestions: suggestions(key),
        })
}

/// Set the parameter `key` of `params` to `value`, checking its range.
pub fn set(params: &mut ReceiverParams, key: &str, value: f64) -> Result<(), ParamError> {
    let spec = lookup(key)?;
    if !(spec.min..=spec.max).contains(&value) {
        return Err(ParamError::OutOfRange {
            key: spec.key,
            value,
            min: spec.min,
            max: spec.max,
        });
    }
    if spec.kind != ValueKind::Real && value.fract() != 0.0 {
        return Err(ParamError::NotWhole {
            key: spec.key,
            value,
        });
    }
    (spec.set)(params, value);
    Ok(())
}

/// Apply one `key=value` assignment (a `--set` argument) to `params`.
pub fn apply_assignment(params: &mut ReceiverParams, assignment: &str) -> Result<(), ParamError> {
    let (key, text) = assignment
        .split_once('=')
        .ok_or_else(|| ParamError::NotAnAssignment(assignment.to_string()))?;
    let (key, text) = (key.trim(), text.trim());
    let value: f64 = text.parse().map_err(|_| ParamError::NotANumber {
        key: key.to_string(),
        text: text.to_string(),
    })?;
    set(params, key, value)
}

/// Apply a JSON parameter file to `params`: an object of keys to numbers
/// (or booleans for flags), flat (`{"agc.alpha": 0.01}`) or nested by
/// stage (`{"agc": {"alpha": 0.01}}`).
pub fn apply_file(params: &mut ReceiverParams, path: &Path) -> Result<(), ParamError> {
    let file_error = |message: String| ParamError::File {
        path: path.display().to_string(),
        message,
    };
    let text = std::fs::read_to_string(path).map_err(|e| file_error(e.to_string()))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| file_error(e.to_string()))?;
    apply_json(params, &value)
}

/// Apply a parsed JSON parameter object to `params` (see [`apply_file`]).
pub fn apply_json(
    params: &mut ReceiverParams,
    value: &serde_json::Value,
) -> Result<(), ParamError> {
    let mut entries = Vec::new();
    flatten("", value, &mut entries)?;
    for (key, value) in entries {
        set(params, &key, value)?;
    }
    Ok(())
}

/// Collect the `(dotted key, number)` leaves of a JSON object.
fn flatten(
    prefix: &str,
    value: &serde_json::Value,
    out: &mut Vec<(String, f64)>,
) -> Result<(), ParamError> {
    let not_number = |key: &str| ParamError::NotANumberValue {
        key: key.to_string(),
        value: value.to_string(),
    };
    match value {
        serde_json::Value::Object(map) => {
            for (name, inner) in map {
                let key = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}.{name}")
                };
                flatten(&key, inner, out)?;
            }
        }
        serde_json::Value::Number(number) => {
            out.push((
                prefix.to_string(),
                number.as_f64().ok_or_else(|| not_number(prefix))?,
            ));
        }
        serde_json::Value::Bool(flag) => out.push((prefix.to_string(), f64::from(u8::from(*flag)))),
        _ => return Err(not_number(prefix)),
    }
    Ok(())
}

/// Every parameter of `params` as a flat JSON object of key to number.
pub fn to_json(params: &ReceiverParams) -> serde_json::Value {
    let map = REGISTRY
        .iter()
        .map(|spec| {
            let text = spec.format(spec.get(params));
            let number = text
                .parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map_or(serde_json::Value::Null, serde_json::Value::Number);
            (spec.key.to_string(), number)
        })
        .collect();
    serde_json::Value::Object(map)
}

/// The keys whose value in `params` differs from the default, as
/// `key=value` text.
pub fn changed(params: &ReceiverParams) -> Vec<String> {
    let defaults = ReceiverParams::default();
    REGISTRY
        .iter()
        .filter(|spec| spec.get(params) != spec.get(&defaults))
        .map(|spec| format!("{}={}", spec.key, spec.format(spec.get(params))))
        .collect()
}

/// Check the cross-parameter rules a single range cannot express.
pub fn validate(params: &ReceiverParams) -> Result<(), ParamError> {
    let filter = &params.rx_filter;
    if filter.stopband_edge_hz <= filter.passband_edge_hz {
        return Err(ParamError::Inconsistent(format!(
            "rx_filter.stopband_edge_hz ({}) must be above rx_filter.passband_edge_hz ({})",
            filter.stopband_edge_hz, filter.passband_edge_hz
        )));
    }
    Ok(())
}

/// The registry as a Markdown table (key, default, range, meaning), as
/// docs/TUNING.md shows it.
pub fn markdown_table() -> String {
    let mut table =
        String::from("| Key | Default | Range | Meaning |\n|-----|---------|-------|---------|\n");
    for spec in REGISTRY {
        let range = match spec.kind {
            ValueKind::Flag => "0 or 1".to_string(),
            _ => format!("{} to {}", spec.format(spec.min), spec.format(spec.max)),
        };
        table.push_str(&format!(
            "| `{}` | {} | {} | {} |\n",
            spec.key,
            spec.format(spec.default_value()),
            range,
            spec.doc
        ));
    }
    table
}

/// Up to three keys within edit distance 3 of `key`, or with the same
/// field name, closest first.
fn suggestions(key: &str) -> Vec<&'static str> {
    let field = key.rsplit('.').next().unwrap_or(key);
    let mut scored: Vec<(usize, &'static str)> = REGISTRY
        .iter()
        .filter_map(|spec| {
            let distance = edit_distance(key, spec.key);
            let same_field = spec.key.rsplit('.').next() == Some(field);
            (distance <= 3 || same_field).then_some((distance, spec.key))
        })
        .collect();
    scored.sort();
    scored.into_iter().take(3).map(|(_, key)| key).collect()
}

/// Levenshtein distance between `a` and `b`, in characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut current = vec![i + 1];
        for (j, &cb) in b.iter().enumerate() {
            let substitution = previous[j] + usize::from(ca != cb);
            current.push(substitution.min(previous[j + 1] + 1).min(current[j] + 1));
        }
        previous = current;
    }
    previous[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_unique_and_dotted_by_stage() {
        let mut keys: Vec<&str> = list().iter().map(|spec| spec.key).collect();
        let count = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), count, "duplicate keys");
        for key in keys {
            assert_eq!(key.split('.').count(), 2, "{key}");
        }
    }

    #[test]
    fn every_default_is_within_its_range() {
        for spec in list() {
            let value = spec.default_value();
            assert!(
                (spec.min..=spec.max).contains(&value),
                "{} default {value} outside [{}, {}]",
                spec.key,
                spec.min,
                spec.max
            );
        }
    }

    #[test]
    fn every_setter_writes_what_its_getter_reads() {
        for spec in list() {
            let mut params = ReceiverParams::default();
            let value = match spec.kind {
                ValueKind::Real => (spec.min + spec.max) / 2.0,
                ValueKind::Integer => spec.max,
                ValueKind::Flag => 1.0 - spec.default_value(),
            };
            set(&mut params, spec.key, value).unwrap();
            let read = spec.get(&params);
            assert!(
                (read - value).abs() <= value.abs() * 1e-6,
                "{}: set {value}, read {read}",
                spec.key
            );
            assert_ne!(
                params,
                ReceiverParams::default(),
                "{} changed nothing",
                spec.key
            );
        }
    }

    #[test]
    fn setting_a_default_back_changes_nothing() {
        let mut params = ReceiverParams::default();
        for spec in list() {
            let text = spec.format(spec.default_value());
            apply_assignment(&mut params, &format!("{}={text}", spec.key)).unwrap();
        }
        assert_eq!(params, ReceiverParams::default());
        assert!(changed(&params).is_empty());
    }

    #[test]
    fn set_changes_one_field() {
        let mut params = ReceiverParams::default();
        apply_assignment(&mut params, "agc.alpha=0.05").unwrap();
        assert_eq!(params.agc.alpha, 0.05);
        assert_eq!(changed(&params), vec!["agc.alpha=0.05".to_string()]);
    }

    #[test]
    fn unknown_key_suggests_near_keys() {
        let error = set(&mut ReceiverParams::default(), "agc.alpah", 0.1).unwrap_err();
        let ParamError::UnknownKey { suggestions, .. } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(suggestions.first(), Some(&"agc.alpha"));
        assert!(
            error.to_string().contains("did you mean agc.alpha"),
            "{error}"
        );
    }

    #[test]
    fn unknown_key_with_known_field_suggests_that_field() {
        let error = set(&mut ReceiverParams::default(), "loop.gain_mu", 0.1).unwrap_err();
        assert!(error.to_string().contains("gardner.gain_mu"), "{error}");
    }

    #[test]
    fn unknown_key_far_from_all_points_to_the_list() {
        let error = set(&mut ReceiverParams::default(), "zzzzzzzzzz", 0.1).unwrap_err();
        assert!(error.to_string().contains("p25 debug params"), "{error}");
    }

    #[test]
    fn out_of_range_names_the_range() {
        let error = set(&mut ReceiverParams::default(), "agc.alpha", 2.0).unwrap_err();
        assert_eq!(
            error.to_string(),
            "agc.alpha = 2 is out of range: it must be within [0.000001, 1]"
        );
    }

    #[test]
    fn integers_and_flags_reject_fractions() {
        let mut params = ReceiverParams::default();
        let error = set(&mut params, "rx_filter.taps", 51.5).unwrap_err();
        assert!(matches!(error, ParamError::NotWhole { .. }), "{error:?}");
        let error = set(&mut params, "rx_filter.rrc", 0.5).unwrap_err();
        assert!(matches!(error, ParamError::NotWhole { .. }), "{error:?}");
    }

    #[test]
    fn assignment_errors_are_reported() {
        let mut params = ReceiverParams::default();
        assert_eq!(
            apply_assignment(&mut params, "agc.alpha").unwrap_err(),
            ParamError::NotAnAssignment("agc.alpha".to_string())
        );
        let error = apply_assignment(&mut params, "agc.alpha=fast").unwrap_err();
        assert!(error.to_string().contains("'fast'"), "{error}");
    }

    #[test]
    fn zero_turns_an_optional_parameter_off() {
        let mut params = ReceiverParams::default();
        apply_assignment(&mut params, "gardner.ted_power_alpha=0.05").unwrap();
        assert_eq!(params.gardner.ted_power_alpha, Some(0.05));
        assert_eq!(
            changed(&params),
            vec!["gardner.ted_power_alpha=0.05".to_string()]
        );
        apply_assignment(&mut params, "gardner.ted_power_alpha=0").unwrap();
        assert_eq!(params.gardner.ted_power_alpha, None);
        assert_eq!(params, ReceiverParams::default());
    }

    #[test]
    fn flag_selects_the_rrc_receive_filter() {
        let mut params = ReceiverParams::default();
        apply_assignment(&mut params, "rx_filter.rrc=1").unwrap();
        assert_eq!(params.rx_filter.kind, CqpskRxFilter::Rrc);
    }

    #[test]
    fn json_flat_and_nested_both_apply() {
        let mut flat = ReceiverParams::default();
        let value = serde_json::json!({"agc.alpha": 0.01, "costas.normalize_detector": true});
        apply_json(&mut flat, &value).unwrap();
        let mut nested = ReceiverParams::default();
        let value =
            serde_json::json!({"agc": {"alpha": 0.01}, "costas": {"normalize_detector": 1}});
        apply_json(&mut nested, &value).unwrap();
        assert_eq!(flat, nested);
        assert_eq!(flat.agc.alpha, 0.01);
        assert!(flat.costas.normalize_detector);
    }

    #[test]
    fn json_rejects_strings_and_bad_keys() {
        let mut params = ReceiverParams::default();
        let error = apply_json(&mut params, &serde_json::json!({"agc.alpha": "x"})).unwrap_err();
        assert_eq!(
            error.to_string(),
            "agc.alpha: expected a number or a boolean, got \"x\""
        );
        let error = apply_json(&mut params, &serde_json::json!({"agc.beta": 1})).unwrap_err();
        assert!(matches!(error, ParamError::UnknownKey { .. }), "{error:?}");
    }

    #[test]
    fn file_errors_name_the_file() {
        let error = apply_file(
            &mut ReceiverParams::default(),
            Path::new("/nonexistent/p.json"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("/nonexistent/p.json"), "{error}");
    }

    #[test]
    fn dumped_defaults_load_back_unchanged() {
        let dump = to_json(&ReceiverParams::default());
        let mut params = ReceiverParams::default();
        apply_json(&mut params, &dump).unwrap();
        assert_eq!(params, ReceiverParams::default());
        assert_eq!(dump["agc.alpha"], serde_json::json!(0.005));
    }

    #[test]
    fn validate_rejects_a_stopband_below_the_passband() {
        let mut params = ReceiverParams::default();
        assert!(validate(&params).is_ok());
        set(&mut params, "rx_filter.stopband_edge_hz", 2000.0).unwrap();
        let error = validate(&params).unwrap_err();
        assert!(error.to_string().contains("2000"), "{error}");
    }

    #[test]
    fn tuning_doc_shows_the_current_registry() {
        let doc = include_str!("../../../../docs/TUNING.md");
        assert!(
            doc.contains(&markdown_table()),
            "docs/TUNING.md's parameter table is out of date: regenerate it with \
             `p25 debug params --format markdown`"
        );
    }
}
