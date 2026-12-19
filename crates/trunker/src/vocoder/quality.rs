//! What the listener hears of each voice frame (#135).
//!
//! [`FrameClassifier`] applies the TIA-102.BABA §7.6–7.8 frame repeat and
//! mute rules, with the bootstrap (b0) checks, to every received frame
//! without synthesizing audio. It updates the error rate εR on every
//! frame, as Eq 96 specifies. [`ImbeDecoder`](super::ImbeDecoder) decides
//! each frame with one (#150), so what the quality figures count is what
//! the vocoder plays.

use super::descramble::Bootstrap;
use super::enhance::{EnhanceErrors, should_mute, should_repeat};
use super::frame::ReceivedFrame;

/// What the vocoder does with a received frame. Serialized in lower
/// case (`clean`, `corrected`, ...) for investigation bundles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FrameClass {
    /// No bit errors corrected.
    Clean,
    /// Bit errors corrected; the frame is synthesized normally.
    Corrected,
    /// Discarded and the previous frame repeated: b0 is invalid, or too
    /// many errors (Eqs 97–98). The listener hears a stutter.
    Repeated,
    /// Replaced by comfort noise: the error rate εR exceeds 0.0875 (§7.8).
    Muted,
    /// The encoder sent silence (b0 216–219, TIA-102.BAAA-B §3); not an
    /// error.
    Silence,
}

/// Classifies received frames with the BABA repeat and mute rules.
///
/// Holds the error rate εR across frames; use one classifier per voice
/// channel, as the vocoder would.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameClassifier {
    /// Error rate tracking term εR (Eq 96), updated on every frame.
    error_rate: f32,
}

impl FrameClassifier {
    /// A classifier with the first-frame error rate of 0.
    pub fn new() -> Self {
        Self::default()
    }

    /// Classify a frame and update the error rate.
    ///
    /// The rules apply in this order: repeat, mute, silence, then clean or
    /// corrected. For an `encrypted` call, b0 is ciphertext, so the b0
    /// rules (invalid and silence) are skipped; the FEC-based rules still
    /// apply because the FEC protects the ciphertext.
    pub fn classify(&mut self, frame: &ReceivedFrame, encrypted: bool) -> FrameClass {
        self.classify_with_errors(frame, encrypted).0
    }

    /// [`classify`](Self::classify), also returning what the vocoder needs
    /// to synthesize the frame: its error parameters (Eqs 95–96), for the
    /// smoothing, and its bootstrap b0, a pitch period whenever the class
    /// is clean or corrected and the call is not `encrypted`.
    pub(crate) fn classify_with_errors(
        &mut self,
        frame: &ReceivedFrame,
        encrypted: bool,
    ) -> (FrameClass, EnhanceErrors, Bootstrap) {
        let errors = EnhanceErrors::new(&frame.errors, self.error_rate);
        self.error_rate = errors.rate;
        let bootstrap = Bootstrap::new(&frame.chunks);
        let invalid = !encrypted && matches!(bootstrap, Bootstrap::Invalid);
        let silence = !encrypted && matches!(bootstrap, Bootstrap::Silence);
        let class = if invalid || should_repeat(&errors) {
            FrameClass::Repeated
        } else if should_mute(&errors) {
            FrameClass::Muted
        } else if silence {
            FrameClass::Silence
        } else if errors.total == 0 {
            FrameClass::Clean
        } else {
            FrameClass::Corrected
        };
        (class, errors, bootstrap)
    }

    /// The current error rate εR.
    pub fn error_rate(&self) -> f32 {
        self.error_rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vocoder::frame::{Chunks, Errors};

    /// Chunks with pitch period b0 = `period`: its 6 MSBs in u_0 bits
    /// 11..6 and its 2 LSBs in u_7 bits 2..1.
    fn chunks_with_period(period: u8) -> Chunks {
        let high = u32::from(period >> 2) << 6;
        let low = u32::from(period & 0b11) << 1;
        [high, 0, 0, 0, 0, 0, 0, low]
    }

    fn frame(period: u8, errors: Errors) -> ReceivedFrame {
        ReceivedFrame::new(chunks_with_period(period), errors)
    }

    /// A valid voice period.
    const VOICE: u8 = 100;

    #[test]
    fn helper_sets_the_period() {
        for period in [0, 100, 207, 216, 219, 255] {
            match Bootstrap::new(&chunks_with_period(period)) {
                Bootstrap::Period(p) => assert_eq!(p, period),
                Bootstrap::Silence => assert!((216..=219).contains(&period)),
                Bootstrap::Invalid => assert!(period > 207),
            }
        }
    }

    #[test]
    fn error_free_voice_is_clean_and_any_error_is_corrected() {
        let mut classifier = FrameClassifier::new();
        assert_eq!(
            classifier.classify(&frame(VOICE, [0; 7]), false),
            FrameClass::Clean
        );
        let one_error = [0, 0, 0, 0, 0, 0, 1];
        assert_eq!(
            classifier.classify(&frame(VOICE, one_error), false),
            FrameClass::Corrected
        );
    }

    #[test]
    fn b0_edges_classify_as_voice_invalid_or_silence() {
        let cases = [
            (207, FrameClass::Clean),
            (208, FrameClass::Repeated),
            (215, FrameClass::Repeated),
            (216, FrameClass::Silence),
            (219, FrameClass::Silence),
            (220, FrameClass::Repeated),
            (255, FrameClass::Repeated),
        ];
        for (period, expected) in cases {
            let mut classifier = FrameClassifier::new();
            let class = classifier.classify(&frame(period, [0; 7]), false);
            assert_eq!(class, expected, "b0 = {period}");
        }
    }

    #[test]
    fn encrypted_calls_skip_the_b0_rules() {
        for period in [208, 216, 255] {
            let mut classifier = FrameClassifier::new();
            let class = classifier.classify(&frame(period, [0; 7]), true);
            assert_eq!(class, FrameClass::Clean, "b0 = {period}");
        }
    }

    #[test]
    fn repeat_needs_two_errors_in_u0_and_ten_in_total() {
        // e0 = 2, eT = 10 at εR = 0: 10 >= 10 + 40 * 0.00365, so not yet.
        let mut classifier = FrameClassifier::new();
        let errors = [2, 3, 3, 2, 0, 0, 0];
        assert_eq!(
            classifier.classify(&frame(VOICE, errors), false),
            FrameClass::Corrected
        );

        // eT = 11 clears 10 + 40 * εR with εR = 0.000365 * 11.
        let mut classifier = FrameClassifier::new();
        let errors = [2, 3, 3, 3, 0, 0, 0];
        assert_eq!(
            classifier.classify(&frame(VOICE, errors), false),
            FrameClass::Repeated
        );

        // e0 = 1 never repeats, however many errors.
        let mut classifier = FrameClassifier::new();
        let errors = [1, 3, 3, 3, 3, 3, 3];
        assert_eq!(
            classifier.classify(&frame(VOICE, errors), false),
            FrameClass::Corrected
        );
    }

    #[test]
    fn repeat_applies_to_encrypted_calls() {
        let mut classifier = FrameClassifier::new();
        let errors = [3, 3, 3, 3, 0, 0, 0];
        assert_eq!(
            classifier.classify(&frame(VOICE, errors), true),
            FrameClass::Repeated
        );
    }

    #[test]
    fn mute_once_the_error_rate_exceeds_0_0875() {
        // Errors with e0 < 2 never repeat, so a long run of them raises εR
        // until the mute rule fires.
        let errors = [1, 3, 3, 3, 3, 3, 3];
        let mut classifier = FrameClassifier::new();
        let mut classes = Vec::new();
        while classes.len() < 200 {
            classes.push(classifier.classify(&frame(VOICE, errors), false));
        }
        let first_mute = classes
            .iter()
            .position(|&class| class == FrameClass::Muted)
            .expect("mute fires");
        assert!(
            classes[..first_mute]
                .iter()
                .all(|&c| c == FrameClass::Corrected)
        );
        assert!(
            classes[first_mute..]
                .iter()
                .all(|&c| c == FrameClass::Muted)
        );
        assert!(classifier.error_rate() > 0.0875);
    }

    #[test]
    fn error_rate_updates_on_every_frame() {
        let mut classifier = FrameClassifier::new();
        // A repeated frame still updates εR (Eq 96).
        let errors = [3, 3, 3, 3, 0, 0, 0];
        assert_eq!(
            classifier.classify(&frame(VOICE, errors), false),
            FrameClass::Repeated
        );
        assert!((classifier.error_rate() - 0.000365 * 12.0).abs() < 1e-9);
        // So does a silence frame.
        classifier.classify(&frame(216, [0; 7]), false);
        assert!((classifier.error_rate() - 0.95 * 0.000365 * 12.0).abs() < 1e-9);
    }

    #[test]
    fn silence_with_many_errors_is_repeated() {
        let mut classifier = FrameClassifier::new();
        let errors = [3, 3, 3, 3, 0, 0, 0];
        assert_eq!(
            classifier.classify(&frame(216, errors), false),
            FrameClass::Repeated
        );
    }
}
