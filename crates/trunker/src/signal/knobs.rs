//! The shadow receiver's knobs (shadow receiver design §3): an allowlist
//! over the receiver parameter registry, with the safe range of each.
//!
//! The registry supplies each knob's doc, kind, accessors and outer
//! range; this table narrows the range to what the RF review found safe
//! to run inline beside a live receiver, and says how a slider maps it.
//! A tune is refused unless the parameters it makes are sound for both
//! loop profiles (§3's checks): the session has no profile, so its
//! overrides apply over whichever receiver runs on the channel.

use trunker_wire::{Knob, KnobKind, KnobScale, KnobSet, KnobValue, SignalRefusal};

use crate::dsp::cqpsk_rx_filter::CqpskRxFilter;
use crate::dsp::gardner::DETECTOR_SLOPE;
use crate::params::ReceiverParams;
use crate::params::registry::{self, ParamError, ParamSpec, ValueKind};
use crate::pipeline::Modulation;

/// Narrowest gap a session may set between the spec receive filter's
/// passband and stopband edges (RF review §7): a sanity floor on the
/// designed raised cosine taper, not the realised transition. The
/// Blackman window that truncates the design widens that to about
/// 5.5 × IF / taps (2.6 kHz at 51 taps), so below that width the edge
/// knobs mostly move the filter's centre, (passband + stopband) / 2.
pub(crate) const MIN_TRANSITION_HZ: f64 = 500.0;

/// Lowest damping of the Gardner loop with an integral gain: below it
/// the timing loop rings (RF review §7; live 3.5 control, 0.87 voice).
/// Computed with the detector slope through the default receive filter,
/// so only approximate when a session also moves the filter.
pub(crate) const MIN_GARDNER_DAMPING: f64 = 0.3;

/// The receive filter edge keys: no-ops under the RRC.
const FILTER_EDGES: [&str; 2] = ["rx_filter.passband_edge_hz", "rx_filter.stopband_edge_hz"];

/// The keys of the receive filter's knobs, whose overrides change the
/// CQPSK MER's calibration.
const FILTER_PREFIX: &str = "rx_filter.";

/// The receive filter taps: odd only, so the filter has a centre tap.
const TAPS: &str = "rx_filter.taps";

/// Which receivers a knob applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applies {
    /// CQPSK, both profiles.
    Cqpsk,
    /// CQPSK voice channels only.
    CqpskVoice,
    /// C4FM, both profiles.
    C4fm,
}

/// One knob: a registry key and how far a session may move it.
#[derive(Debug, Clone, Copy)]
struct ShadowKnob {
    key: &'static str,
    min: f64,
    max: f64,
    scale: KnobScale,
    applies: Applies,
    /// It acts only while the receiver acquires.
    acquisition: bool,
}

/// A knob of `applies` over `min..=max`.
const fn knob(key: &'static str, min: f64, max: f64, scale: KnobScale) -> ShadowKnob {
    ShadowKnob {
        key,
        min,
        max,
        scale,
        applies: Applies::Cqpsk,
        acquisition: false,
    }
}

/// The knobs, in registry order. Ranges from the RF review of the shadow
/// receiver design (§7).
static SHADOW_KNOBS: &[ShadowKnob] = &[
    knob("agc.alpha", 1e-4, 0.02, KnobScale::Log),
    knob("rx_filter.rrc", 0.0, 1.0, KnobScale::Linear),
    knob(
        "rx_filter.passband_edge_hz",
        2_500.0,
        5_500.0,
        KnobScale::Linear,
    ),
    knob(
        "rx_filter.stopband_edge_hz",
        4_500.0,
        7_000.0,
        KnobScale::Linear,
    ),
    knob(TAPS, 21.0, 101.0, KnobScale::Linear),
    knob("gardner.gain_mu", 0.0015, 0.05, KnobScale::Log),
    knob("gardner.gain_omega", 0.0, 1e-5, KnobScale::Linear),
    ShadowKnob {
        acquisition: true,
        ..knob("gardner.acquisition_gain_mu", 0.01, 0.3, KnobScale::Log)
    },
    knob("costas.alpha", 0.001, 0.05, KnobScale::Log),
    knob("costas.normalize_detector", 0.0, 1.0, KnobScale::Linear),
    knob("costas.error_clip", 0.25, 4.0, KnobScale::Linear),
    knob("afc.tracking_gain", 0.0, 0.004, KnobScale::Linear),
    ShadowKnob {
        applies: Applies::CqpskVoice,
        ..knob("afc.costas_hold_symbols", 0.0, 4_800.0, KnobScale::Linear)
    },
    ShadowKnob {
        applies: Applies::C4fm,
        acquisition: true,
        ..knob(
            "c4fm.initial_outer_deviation_hz",
            1_200.0,
            2_400.0,
            KnobScale::Linear,
        )
    },
];

impl ShadowKnob {
    /// Whether the knob applies to a `modulation` receiver, and to a
    /// control channel's if `control`.
    fn applies_to(&self, modulation: Modulation, control: bool) -> bool {
        match (self.applies, modulation) {
            (Applies::Cqpsk, Modulation::Cqpsk) | (Applies::C4fm, Modulation::C4fm) => true,
            (Applies::CqpskVoice, Modulation::Cqpsk) => !control,
            _ => false,
        }
    }

    /// The registry entry. Every key here is in the registry (tested), so
    /// the lookup fails only if a key is renamed there.
    fn spec(&self) -> Result<&'static ParamSpec, ParamError> {
        registry::lookup(self.key)
    }

    /// The knob as the wire shows it, live at `params`'s value.
    fn wire(&self, params: &ReceiverParams) -> Option<Knob> {
        let spec = self.spec().ok()?;
        Some(Knob {
            param: self.key.to_owned(),
            doc: spec.doc.to_owned(),
            kind: match spec.kind {
                ValueKind::Real => KnobKind::Real,
                ValueKind::Integer => KnobKind::Integer,
                ValueKind::Flag => KnobKind::Flag,
            },
            live: shortest(spec.get(params)),
            min: self.min,
            max: self.max,
            scale: self.scale,
            acquisition: self.acquisition,
        })
    }
}

/// `value` as the shortest decimal that reads back as the same `f32`,
/// if it is one: the parameters are single precision, and a client shows
/// 0.008, not 0.00800000037997961. The `f32` of the result is the
/// parameter's, so tuning a knob to its live value changes nothing.
fn shortest(value: f64) -> f64 {
    let single = value as f32;
    if f64::from(single) != value {
        return value;
    }
    single.to_string().parse().unwrap_or(value)
}

/// A knob a session set.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Override {
    /// The registry key.
    pub key: &'static str,
    /// The value.
    pub value: f64,
}

impl Override {
    /// As the wire shows it.
    pub(crate) fn wire(&self) -> KnobValue {
        KnobValue {
            param: self.key.to_owned(),
            value: self.value,
        }
    }
}

/// The knobs of a `modulation` decode, per profile, with their live
/// values.
pub(crate) fn knob_set(modulation: Modulation) -> KnobSet {
    let list = |control: bool, params: ReceiverParams| {
        SHADOW_KNOBS
            .iter()
            .filter(|knob| knob.applies_to(modulation, control))
            .filter_map(|knob| knob.wire(&params))
            .collect()
    };
    KnobSet {
        control: list(true, ReceiverParams::production()),
        voice: list(false, ReceiverParams::production_voice()),
    }
}

/// `overrides` with `key` set to `value`, in registry order, if the tune
/// is allowed for a `modulation` decode; else why not.
pub(crate) fn tune(
    modulation: Modulation,
    overrides: &[Override],
    key: &str,
    value: f64,
) -> Result<Vec<Override>, SignalRefusal> {
    let knob = SHADOW_KNOBS
        .iter()
        .find(|knob| knob.key == key && knob.applies_to(modulation, false))
        .ok_or(SignalRefusal::UnknownParam)?;
    let spec = knob.spec().map_err(|_| SignalRefusal::UnknownParam)?;
    let whole = spec.kind == ValueKind::Real || value.fract() == 0.0;
    let odd = key != TAPS || value % 2.0 == 1.0;
    if !(value.is_finite() && (knob.min..=knob.max).contains(&value) && whole && odd) {
        return Err(SignalRefusal::OutOfRange);
    }
    let mut tuned: Vec<Override> = overrides
        .iter()
        .filter(|set| set.key != key)
        .copied()
        .collect();
    tuned.push(Override {
        key: knob.key,
        value,
    });
    tuned.sort_by_key(|set| SHADOW_KNOBS.iter().position(|knob| knob.key == set.key));
    for base in [
        ReceiverParams::production(),
        ReceiverParams::production_voice(),
    ] {
        check(
            &apply(base, &tuned).map_err(|_| SignalRefusal::OutOfRange)?,
            &tuned,
        )?;
    }
    Ok(tuned)
}

/// `base` with `overrides` applied.
pub(crate) fn apply(
    mut base: ReceiverParams,
    overrides: &[Override],
) -> Result<ReceiverParams, ParamError> {
    for set in overrides {
        registry::set(&mut base, set.key, set.value)?;
    }
    Ok(base)
}

/// Whether `overrides` touch the receive filter.
pub(crate) fn touches_filter(overrides: &[Override]) -> bool {
    overrides
        .iter()
        .any(|set| set.key.starts_with(FILTER_PREFIX))
}

/// The checks a single range cannot make (design §3), on `params` that
/// `overrides` made.
fn check(params: &ReceiverParams, overrides: &[Override]) -> Result<(), SignalRefusal> {
    registry::validate(params).map_err(|_| SignalRefusal::OutOfRange)?;
    let filter = &params.rx_filter;
    let sets_edges = overrides.iter().any(|set| FILTER_EDGES.contains(&set.key));
    let sound_filter = match filter.kind {
        CqpskRxFilter::Rrc => !sets_edges,
        CqpskRxFilter::Spec => {
            f64::from(filter.stopband_edge_hz - filter.passband_edge_hz) >= MIN_TRANSITION_HZ
        }
    };
    if !sound_filter || gardner_damping(params) < MIN_GARDNER_DAMPING {
        return Err(SignalRefusal::OutOfRange);
    }
    Ok(())
}

/// The damping of the Gardner loop after the first sync:
/// ζ = μ·S / (2·√(ω·S)), S the detector slope; infinite (a first-order
/// loop) with no integral gain.
pub(crate) fn gardner_damping(params: &ReceiverParams) -> f64 {
    let mu = f64::from(params.gardner.gain_mu);
    let omega = f64::from(params.gardner.gain_omega);
    if omega <= 0.0 {
        return f64::INFINITY;
    }
    mu * DETECTOR_SLOPE / (2.0 * (omega * DETECTOR_SLOPE).sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tuned(key: &str, value: f64) -> Result<Vec<Override>, SignalRefusal> {
        tune(Modulation::Cqpsk, &[], key, value)
    }

    /// Every knob is a registry parameter whose range holds the knob's,
    /// and the knob's range holds the live value of every profile it
    /// applies to.
    #[test]
    fn every_knob_lies_inside_the_registry_and_holds_the_live_values() {
        for knob in SHADOW_KNOBS {
            let spec = knob.spec().unwrap();
            assert!(spec.min <= knob.min && knob.max <= spec.max, "{}", knob.key);
            assert!(knob.min < knob.max, "{}", knob.key);
            if knob.scale == KnobScale::Log {
                assert!(knob.min > 0.0, "{}", knob.key);
            }
            for (params, control) in [
                (ReceiverParams::production(), true),
                (ReceiverParams::production_voice(), false),
            ] {
                if !knob.applies_to(Modulation::Cqpsk, control)
                    && !knob.applies_to(Modulation::C4fm, control)
                {
                    continue;
                }
                let live = spec.get(&params);
                assert!((knob.min..=knob.max).contains(&live), "{} {live}", knob.key);
            }
        }
        let order: Vec<usize> = SHADOW_KNOBS
            .iter()
            .map(|knob| {
                registry::list()
                    .iter()
                    .position(|spec| spec.key == knob.key)
                    .unwrap()
            })
            .collect();
        assert!(order.is_sorted(), "registry order");
    }

    #[test]
    fn the_knob_set_follows_the_modulation_and_profile() {
        let set = knob_set(Modulation::Cqpsk);
        let keys = |knobs: &[Knob]| knobs.iter().map(|k| k.param.clone()).collect::<Vec<_>>();
        assert_eq!(set.voice.len(), 13);
        assert_eq!(set.control.len(), 12);
        assert!(!keys(&set.control).contains(&"afc.costas_hold_symbols".to_owned()));
        let gain = |knobs: &[Knob]| {
            knobs
                .iter()
                .find(|knob| knob.param == "gardner.gain_mu")
                .unwrap()
                .live
        };
        assert_eq!(gain(&set.control) as f32, crate::dsp::gardner::GAIN_MU);
        assert_eq!(gain(&set.voice) as f32, crate::dsp::gardner::VOICE_GAIN_MU);
        assert_eq!(gain(&set.control), 0.012, "the shortest decimal of the f32");
        let c4fm = knob_set(Modulation::C4fm);
        assert_eq!(keys(&c4fm.control), ["c4fm.initial_outer_deviation_hz"]);
        assert!(c4fm.voice[0].acquisition);
    }

    #[test]
    fn a_tune_replaces_its_knob_and_keeps_registry_order() {
        let first = tuned("costas.alpha", 0.02).unwrap();
        let both = tune(Modulation::Cqpsk, &first, "agc.alpha", 0.002).unwrap();
        let again = tune(Modulation::Cqpsk, &both, "costas.alpha", 0.004).unwrap();
        let keys: Vec<(&str, f64)> = again.iter().map(|set| (set.key, set.value)).collect();
        assert_eq!(keys, [("agc.alpha", 0.002), ("costas.alpha", 0.004)]);
    }

    #[test]
    fn tunes_outside_the_knobs_are_unknown() {
        for key in [
            "decimation.cutoff_hz",
            "costas.beta",
            "afc.coarse_blocks",
            "agc.reference",
            "no.such",
        ] {
            assert_eq!(tuned(key, 0.0), Err(SignalRefusal::UnknownParam), "{key}");
        }
        assert_eq!(
            tuned("c4fm.initial_outer_deviation_hz", 1_800.0),
            Err(SignalRefusal::UnknownParam),
            "a C4FM knob on a CQPSK decode"
        );
        assert_eq!(
            tune(Modulation::C4fm, &[], "costas.alpha", 0.01),
            Err(SignalRefusal::UnknownParam)
        );
    }

    #[test]
    fn tunes_out_of_range_are_refused() {
        let refused = [
            ("costas.alpha", f64::NAN),
            ("costas.alpha", f64::INFINITY),
            ("costas.alpha", 0.06),
            ("agc.alpha", 0.05),
            ("rx_filter.taps", 50.0),
            ("rx_filter.taps", 51.5),
            ("rx_filter.taps", 103.0),
            ("costas.normalize_detector", 0.5),
            // 5,500 Hz is above 6,000 − 500.
            ("rx_filter.passband_edge_hz", 5_550.0),
            ("rx_filter.stopband_edge_hz", 4_400.0),
        ];
        for (key, value) in refused {
            assert_eq!(
                tuned(key, value),
                Err(SignalRefusal::OutOfRange),
                "{key}={value}"
            );
        }
        assert!(tuned("rx_filter.taps", 101.0).is_ok());
        assert!(tuned("rx_filter.passband_edge_hz", 5_500.0).is_ok());
    }

    #[test]
    fn inconsistent_filters_are_refused() {
        let narrow = tuned("rx_filter.stopband_edge_hz", 4_500.0).unwrap();
        assert_eq!(
            tune(
                Modulation::Cqpsk,
                &narrow,
                "rx_filter.passband_edge_hz",
                4_200.0
            ),
            Err(SignalRefusal::OutOfRange),
            "a 300 Hz transition"
        );
        let rrc = tuned("rx_filter.rrc", 1.0).unwrap();
        assert_eq!(
            tune(
                Modulation::Cqpsk,
                &rrc,
                "rx_filter.passband_edge_hz",
                3_000.0
            ),
            Err(SignalRefusal::OutOfRange),
            "an edge under the RRC"
        );
        assert!(tune(Modulation::Cqpsk, &rrc, TAPS, 61.0).is_ok());
    }

    /// The damping floor holds for both profiles: an integral gain that
    /// the control channel's fast loop carries can ring the voice loop.
    #[test]
    fn a_ringing_timing_loop_is_refused() {
        let live = ReceiverParams::production();
        assert!((gardner_damping(&live) - 3.5).abs() < 0.05);
        let voice = ReceiverParams::production_voice();
        assert!((gardner_damping(&voice) - 0.87).abs() < 0.01);
        assert!(tuned("gardner.gain_mu", 0.0015).is_ok(), "ζ 0.44 at 2e-6");
        let slow = tuned("gardner.gain_mu", 0.0015).unwrap();
        assert_eq!(
            tune(Modulation::Cqpsk, &slow, "gardner.gain_omega", 1e-5),
            Err(SignalRefusal::OutOfRange),
            "ζ 0.20"
        );
        assert!(tuned("gardner.gain_omega", 1e-5).is_ok(), "ζ 0.39 on voice");
        assert!(tuned("gardner.gain_omega", 0.0).is_ok(), "first order");
    }

    #[test]
    fn only_filter_knobs_touch_the_filter() {
        assert!(touches_filter(&tuned(TAPS, 61.0).unwrap()));
        assert!(!touches_filter(&tuned("costas.alpha", 0.01).unwrap()));
    }
}
