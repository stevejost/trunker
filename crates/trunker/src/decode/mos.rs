//! Estimated MOS of a call from the ITU-T G.107 E-model (#136).
//!
//! The E-model rates a connection with a transmission rating factor R,
//! from which it estimates a conversational mean opinion score
//! (MOS_CQE, G.107 Annex B). trunker sets every E-model parameter to its
//! G.107 default except the codec's: the equipment impairment Ie and
//! packet-loss robustness Bpl of IMBE, and the call's frame loss Ppl.
//!
//! This is an estimate from frame counts, not a listener MOS. G.113 lists
//! no Ie or Bpl for IMBE, so both are engineering estimates by analogy
//! with codecs it does list; see docs/QUALITY.md for their derivation.
//! They are meant to be calibrated against listeners' ratings.

use crate::decode::quality::CallQuality;

/// Rating factor with every G.107 parameter at its Table 3 default
/// (Ie = 0, no loss, A = 0). ITU-T G.107 (06/2015) §7.7.
const DEFAULT_R_FACTOR: f64 = 93.2;

/// Equipment impairment factor of full-rate IMBE (4.4 kbit/s voice) with
/// no frame loss. Engineering estimate: G.113 (09/2024) Table I.1 lists
/// no IMBE value. Its low-rate codecs nearest in bit rate span 19 to 24
/// (G.723.1 ACELP 5.3 kbit/s 19, GSM half-rate VSELP 5.6 kbit/s 23, PDC
/// VSELP 6.7 kbit/s 24). IMBE is below all three in rate, so it is
/// unlikely to beat the best of them; this takes GSM half-rate's 23,
/// toward the conservative end of the span, until calibration.
const IMBE_EQUIPMENT_IMPAIRMENT: f64 = 23.0;

/// Packet-loss robustness factor of IMBE's frame repeat and mute rules.
/// Engineering estimate: G.113 (09/2024) Table I.4 lists no IMBE value.
/// Its codec with the closest concealment is GSM-EFR, Bpl = 10.0: 20 ms
/// frames, and concealment per GSM 06.61 that substitutes the last good
/// frame's parameters. GSM 06.61 attenuates step by step and mutes after
/// consecutive bad frames; full-rate IMBE (TIA-102.BABA-A §7.7, §7.8)
/// repeats without attenuation and mutes only when its error rate
/// average exceeds 0.0875. IMBE hides long bursts worse, so this
/// probably errs high for burst loss.
const IMBE_PACKET_LOSS_ROBUSTNESS: f64 = 10.0;

/// Burst ratio: random loss. G.113 (09/2024) Appendix I recommends the
/// BurstR term of G.107 Eq 7-29 only for codecs with Bpl ≥ 16, which
/// IMBE's estimate is not.
const BURST_RATIO: f64 = 1.0;

/// The value Ie-eff tends to as loss grows (G.107 Eq 7-29).
const IMPAIRMENT_CEILING: f64 = 95.0;

/// Ends of the R scale that G.107 Eq B-4 maps from.
const R_MIN: f64 = 0.0;
/// See [`R_MIN`].
const R_MAX: f64 = 100.0;

/// MOS of the worst and the best connection (G.107 Eq B-4).
const MOS_MIN: f64 = 1.0;
/// See [`MOS_MIN`].
const MOS_MAX: f64 = 4.5;

/// Linear and cubic coefficients of G.107 Eq B-4.
const MOS_LINEAR: f64 = 0.035;
/// See [`MOS_LINEAR`].
const MOS_CUBIC: f64 = 7.0e-6;
/// R at the inflection of the cubic term of G.107 Eq B-4.
const MOS_CUBIC_INFLECTION: f64 = 60.0;

/// Effective equipment impairment Ie-eff of IMBE with `loss_pct` percent
/// of its frames lost (G.107 Eq 7-29).
fn effective_impairment(loss_pct: f64) -> f64 {
    let ie = IMBE_EQUIPMENT_IMPAIRMENT;
    ie + (IMPAIRMENT_CEILING - ie) * loss_pct
        / (loss_pct / BURST_RATIO + IMBE_PACKET_LOSS_ROBUSTNESS)
}

/// Rating factor R of an IMBE call with `loss_pct` percent of its frames
/// lost, every other parameter at its G.107 default (G.107 Eq 7-1).
fn r_factor(loss_pct: f64) -> f64 {
    DEFAULT_R_FACTOR - effective_impairment(loss_pct)
}

/// MOS_CQE of rating factor `r` (G.107 Eq B-4), held to 1.0 to 4.5.
///
/// Eq B-4 dips just below 1 for 0 < R < 6.5, where it is not monotonic;
/// holding it at 1 keeps the MOS on its scale and non-decreasing in R.
fn mos_from_r_factor(r: f64) -> f64 {
    if r <= R_MIN {
        return MOS_MIN;
    }
    if r >= R_MAX {
        return MOS_MAX;
    }
    let mos = MOS_MIN + MOS_LINEAR * r + r * (r - MOS_CUBIC_INFLECTION) * (R_MAX - r) * MOS_CUBIC;
    mos.clamp(MOS_MIN, MOS_MAX)
}

/// Estimated MOS of a call, or `None` with no frames expected, or when
/// the call was encrypted (no one hears it).
///
/// The loss is the speech loss share: repeated, muted and lost frames,
/// and source erasures. A repeated frame is one the decoder discarded and
/// concealed, a muted one is replaced by comfort noise, a lost one never
/// arrived, and a source erasure (#224) arrived carrying no speech; all
/// four are the listener not hearing the speech. Clean, corrected and
/// silence frames are received.
pub fn mos_estimate(quality: &CallQuality) -> Option<f64> {
    if quality.is_encrypted() {
        return None;
    }
    let loss_pct = quality.speech_loss_pct()?;
    Some(mos_from_r_factor(r_factor(loss_pct)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::quality::{EventQuality, FrameQuality};
    use crate::vocoder::FrameClass;

    fn assert_near(actual: f64, expected: f64, tolerance: f64) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "expected {expected} ± {tolerance}, got {actual}"
        );
    }

    #[test]
    fn default_r_factor_maps_to_4_41() {
        // G.107 §7.7: all defaults give R = 93.2, "very high quality".
        assert_near(mos_from_r_factor(DEFAULT_R_FACTOR), 4.41, 0.005);
    }

    #[test]
    fn mos_matches_g107_table_b1() {
        // G.107 Table B.1: R lower limits and their MOS_CQE.
        for (r, mos) in [
            (90.0, 4.34),
            (80.0, 4.03),
            (70.0, 3.60),
            (60.0, 3.10),
            (50.0, 2.58),
        ] {
            assert_near(mos_from_r_factor(r), mos, 0.01);
        }
    }

    #[test]
    fn mos_is_held_to_its_scale() {
        assert_eq!(mos_from_r_factor(-5.0), 1.0);
        assert_eq!(mos_from_r_factor(0.0), 1.0);
        assert_eq!(mos_from_r_factor(3.0), 1.0, "Eq B-4 dips below 1 here");
        assert_eq!(mos_from_r_factor(100.0), 4.5);
        assert_eq!(mos_from_r_factor(120.0), 4.5);
    }

    #[test]
    fn no_loss_leaves_the_codec_impairment() {
        assert_eq!(effective_impairment(0.0), IMBE_EQUIPMENT_IMPAIRMENT);
        assert_near(r_factor(0.0), 70.2, 1e-9);
    }

    #[test]
    fn loss_follows_g107_eq_7_29() {
        // Worked by hand: Ie-eff = 23 + 72 p / (p + 10), R = 93.2 - Ie-eff.
        for (loss_pct, impairment, mos) in [
            (1.0, 29.545_454_5, 3.287_094),
            (5.0, 47.0, 2.376_895),
            (10.0, 59.0, 1.790_585),
            (20.0, 71.0, 1.319_993),
        ] {
            assert_near(effective_impairment(loss_pct), impairment, 1e-6);
            assert_near(mos_from_r_factor(r_factor(loss_pct)), mos, 1e-6);
        }
    }

    #[test]
    fn mos_falls_with_loss() {
        let mut previous = mos_from_r_factor(r_factor(0.0));
        for step in 1..=1000 {
            let mos = mos_from_r_factor(r_factor(f64::from(step) * 0.1));
            assert!(mos <= previous, "MOS rose at {}%", f64::from(step) * 0.1);
            previous = mos;
        }
        assert!(mos_from_r_factor(r_factor(1.0)) < mos_from_r_factor(r_factor(0.0)));
        assert!(mos_from_r_factor(r_factor(5.0)) < mos_from_r_factor(r_factor(1.0)));
    }

    fn call(class: FrameClass, frames: usize, encrypted: bool) -> CallQuality {
        let mut quality = CallQuality::default();
        for _ in 0..frames {
            quality.add(&EventQuality {
                frame: Some(FrameQuality {
                    class,
                    corrected_bits: 0,
                    encrypted,
                }),
                ..EventQuality::default()
            });
        }
        quality
    }

    #[test]
    fn a_clean_call_scores_the_codec_alone() {
        let mos = mos_estimate(&call(FrameClass::Clean, 90, false));
        assert_near(mos.unwrap(), 3.606, 0.001);
        let corrected = mos_estimate(&call(FrameClass::Corrected, 90, false));
        assert_eq!(corrected, mos, "corrected frames are received");
        let silence = mos_estimate(&call(FrameClass::Silence, 90, false));
        assert_eq!(silence, mos, "silence frames are received");
    }

    #[test]
    fn an_all_muted_or_lost_call_scores_1() {
        assert_eq!(mos_estimate(&call(FrameClass::Muted, 90, false)), Some(1.0));
        assert_eq!(
            mos_estimate(&call(FrameClass::Repeated, 90, false)),
            Some(1.0)
        );
        let lost = CallQuality {
            lost: 90,
            ..CallQuality::default()
        };
        assert_eq!(mos_estimate(&lost), Some(1.0));
    }

    #[test]
    fn repeated_muted_lost_and_erased_frames_count_alike() {
        let mut repeated = call(FrameClass::Clean, 85, false);
        repeated.merge(&call(FrameClass::Repeated, 5, false));
        let mut muted = call(FrameClass::Clean, 85, false);
        muted.merge(&call(FrameClass::Muted, 5, false));
        let mut lost = call(FrameClass::Clean, 85, false);
        lost.lost = 5;
        let mut erased = call(FrameClass::Clean, 85, false);
        erased.source_erasure = 5;
        let mos = mos_estimate(&repeated);
        assert!(mos.unwrap() < 3.0, "{mos:?}");
        assert_eq!(mos_estimate(&muted), mos);
        assert_eq!(mos_estimate(&lost), mos);
        assert_eq!(mos_estimate(&erased), mos, "no speech for the listener");
        assert_eq!(erased.impaired_pct(), Some(0.0), "but no RF loss");
    }

    #[test]
    fn empty_or_encrypted_calls_have_no_estimate() {
        assert_eq!(mos_estimate(&CallQuality::default()), None);
        assert_eq!(mos_estimate(&call(FrameClass::Clean, 90, true)), None);
    }
}
