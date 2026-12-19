//! Top-level IMBE frame decoder.
//!
//! Decodes a stream of IMBE voice frames into 8 kHz PCM audio samples.
//! The decoder maintains inter-frame state for spectral prediction,
//! phase continuity, and error rate tracking.
//!
//! Each frame is decided by a [`FrameClassifier`], the one the quality
//! figures use (#150): it updates the error rate εR on every received
//! frame, repeated, muted, invalid and silence frames included, as
//! TIA-102.BABA-A Eq 96 specifies, and applies the §7.7 repeat and §7.8
//! mute rules in the same order the quality figures count them.

use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

use super::coefs::Coefficients;
use super::descramble::{Bootstrap, descramble};
use super::enhance::{self, EnhanceErrors, EnhancedSpectrals, FrameEnergy};
use super::frame::{AudioBuffer, ReceivedFrame};
use super::gain::Gains;
use super::params::BaseParams;
use super::prev::PrevFrame;
use super::quality::{FrameClass, FrameClassifier};
use super::spectral::Spectrals;
use super::unvoiced::{Unvoiced, UnvoicedDft};
use super::voiced::{Phase, PhaseBase, Voiced};

/// Seed for the decoder's noise generator.
///
/// The unvoiced spectrum, the phase perturbation (Eq 140) and comfort
/// noise all need random numbers. Seeding with a fixed value makes the
/// output a pure function of the input frames: the same frames always
/// give the same PCM. The value itself has no meaning.
const NOISE_SEED: u64 = 0x1D3B_0025_5EED_0001;

/// Peak amplitude of the uniform comfort noise output for muted frames
/// (TIA-102.BABA Section 7.8, p47).
const COMFORT_NOISE_PEAK: f32 = 5.0;

/// Create the noise generator a fresh decoder starts with.
///
/// `SmallRng` is fast and seedable. Its algorithm is not guaranteed to
/// stay the same across `rand` releases, so PCM is reproducible for a
/// given `Cargo.lock`, not across dependency upgrades.
pub(crate) fn noise_rng() -> SmallRng {
    SmallRng::seed_from_u64(NOISE_SEED)
}

/// Decodes a stream of IMBE frames into PCM audio.
///
/// Call [`decode`](ImbeDecoder::decode) once per received voice frame.
/// The decoder tracks inter-frame state (spectral prediction, phase
/// accumulation, error rate) internally. Its noise generator is seeded
/// with a fixed value, so two fresh decoders given the same frames
/// produce bit-identical PCM.
pub struct ImbeDecoder {
    /// Saved parameters from the previous frame.
    prev: PrevFrame,
    /// Decides each frame, holding the error rate εR (Eq 96).
    classifier: FrameClassifier,
    /// Source of randomness for unvoiced noise, phase and comfort noise.
    rng: SmallRng,
}

impl Default for ImbeDecoder {
    /// Create a decoder with first-frame state [p64] and a freshly
    /// seeded noise generator.
    fn default() -> Self {
        Self {
            prev: PrevFrame::default(),
            classifier: FrameClassifier::new(),
            rng: noise_rng(),
        }
    }
}

impl ImbeDecoder {
    /// Create a new `ImbeDecoder` in the default state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Decode the given frame into the given audio sample buffer.
    ///
    /// Fills `buffer` with 160 PCM samples and returns what was done with
    /// the frame: synthesized (clean or corrected), repeated (invalid b0
    /// or too many errors, TIA-102.BABA-A §7.7), or comfort noise (muted,
    /// §7.8, or the encoder's silence). The error rate εR is updated
    /// whatever the outcome (Eq 96).
    pub fn decode(&mut self, frame: ReceivedFrame, buffer: &mut AudioBuffer) -> FrameClass {
        // Encryption is the caller's concern: an encrypted frame's b0 is
        // ciphertext, and its audio is never played.
        let (class, errors, bootstrap) = self.classifier.classify_with_errors(&frame, false);
        match class {
            FrameClass::Repeated => self.repeat(buffer),
            FrameClass::Muted | FrameClass::Silence => self.silence(buffer),
            FrameClass::Clean | FrameClass::Corrected => {
                // A clear frame classed as speech has a pitch period, and
                // descrambling it fails only on a logic bug. This guard
                // repeats the previous frame, which the classifier does
                // not count.
                let synthesized = match bootstrap {
                    Bootstrap::Period(period) => self.synthesize(&frame, period, &errors, buffer),
                    Bootstrap::Silence | Bootstrap::Invalid => false,
                };
                if !synthesized {
                    self.repeat(buffer);
                    return FrameClass::Repeated;
                }
            }
        }
        class
    }

    /// Decode `frame` in place of a received frame that is not speech:
    /// playback's stand-in for the transmitter's fill (#221).
    ///
    /// The frame is decoded as [`decode`](Self::decode) does, but it was
    /// not received, so it leaves the error rate εR as it was. The quality
    /// classifier does the same once the fill is proven: it restores εR to
    /// its value before the fill (`decode/quality.rs`).
    pub fn decode_substitute(
        &mut self,
        frame: ReceivedFrame,
        buffer: &mut AudioBuffer,
    ) -> FrameClass {
        let classifier = self.classifier;
        let class = self.decode(frame, buffer);
        self.classifier = classifier;
        class
    }

    /// The error rate εR after the last frame (Eq 96).
    #[cfg(test)]
    pub(crate) fn error_rate(&self) -> f32 {
        self.classifier.error_rate()
    }

    /// Synthesize a frame the classifier passed as speech, with pitch
    /// period b0 `period` (Sections 8–11), and save its parameters for the
    /// next frame. Returns `false`, with nothing changed, if descrambling
    /// ran out of bits (a logic bug, not an RF condition); the caller then
    /// repeats the previous frame instead.
    fn synthesize(
        &mut self,
        frame: &ReceivedFrame,
        period: u8,
        errors: &EnhanceErrors,
        buffer: &mut AudioBuffer,
    ) -> bool {
        let params = BaseParams::new(period);
        // Descramble chunks into quantized amplitudes, voice decisions, and gain index.
        let Ok((amplitudes, mut voice, gain_index)) = descramble(&frame.chunks, &params) else {
            return false;
        };

        let gains = Gains::new(gain_index, &amplitudes, &params);
        let coefficients = Coefficients::new(&gains, &amplitudes, &params);
        let spectrals = Spectrals::new(&coefficients, &params, &self.prev);
        let energy = FrameEnergy::new(&spectrals, &self.prev.energy, &params);

        let mut enhanced = EnhancedSpectrals::new(&spectrals, &energy, &params);
        let threshold = enhance::amplitude_threshold(errors, self.prev.amplitude_threshold);
        enhance::smooth(&mut enhanced, &mut voice, errors, &energy, threshold);

        let unvoiced_dft = UnvoicedDft::new(&params, &voice, &enhanced, &mut self.rng);
        let phase_base = PhaseBase::new(&params, &self.prev);
        let phase = Phase::new(&phase_base, &params, &self.prev, &voice, &mut self.rng);

        // Synthesize audio samples (Eq 142): s(n) = s_v(n) + s_uv(n).
        let unvoiced = Unvoiced::new(&unvoiced_dft, &self.prev.unvoiced);
        let voiced = Voiced::new(&params, &self.prev, &phase, &enhanced, &voice);

        for (n, sample) in buffer.iter_mut().enumerate() {
            *sample = unvoiced.get(n) + voiced.get(n);
        }

        // Save current parameters for next frame.
        self.prev = PrevFrame {
            params,
            spectrals,
            enhanced,
            voice,
            energy,
            amplitude_threshold: threshold,
            unvoiced: unvoiced_dft,
            phase_base,
            phase,
        };
        true
    }

    /// Fill the given audio buffer with comfort noise.
    ///
    /// Performs a repeat-style state update (phase base accumulation) then
    /// overwrites the buffer with uniform random noise on [-5, 5] per
    /// TIA-102.BABA Section 7.8 (p47).
    fn silence(&mut self, buffer: &mut AudioBuffer) {
        self.repeat(buffer);
        for sample in buffer.iter_mut() {
            *sample = self
                .rng
                .random_range(-COMFORT_NOISE_PEAK..=COMFORT_NOISE_PEAK);
        }
    }

    /// Repeat the previous frame into the given audio buffer.
    ///
    /// Reuses the previous frame's parameters, voice decisions, and enhanced
    /// spectrals, but draws fresh randomness for the unvoiced DFT and
    /// phase terms (Eqs 99-104). Updates phase base, phase, and unvoiced DFT
    /// state so that phase accumulation (Eq 139) remains continuous.
    fn repeat(&mut self, buffer: &mut AudioBuffer) {
        let unvoiced_dft = UnvoicedDft::new(
            &self.prev.params,
            &self.prev.voice,
            &self.prev.enhanced,
            &mut self.rng,
        );
        let phase_base = PhaseBase::new(&self.prev.params, &self.prev);
        let phase = Phase::new(
            &phase_base,
            &self.prev.params,
            &self.prev,
            &self.prev.voice,
            &mut self.rng,
        );

        let unvoiced = Unvoiced::new(&unvoiced_dft, &self.prev.unvoiced);
        let voiced = Voiced::new(
            &self.prev.params,
            &self.prev,
            &phase,
            &self.prev.enhanced,
            &self.prev.voice,
        );

        for (n, sample) in buffer.iter_mut().enumerate() {
            *sample = unvoiced.get(n) + voiced.get(n);
        }

        // Update state so phase base accumulates across repeated frames.
        self.prev.phase_base = phase_base;
        self.prev.phase = phase;
        self.prev.unvoiced = unvoiced_dft;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vocoder::consts::SAMPLES_PER_FRAME;

    /// Standard test chunks that produce L=16, valid voice frame.
    fn test_frame() -> ReceivedFrame {
        ReceivedFrame::new(
            [
                0b001000010010,
                0b110011001100,
                0b111000111000,
                0b111111111111,
                0b10100110101,
                0b00101111010,
                0b01110111011,
                0b00001000,
            ],
            [0; 7],
        )
    }

    #[test]
    fn single_frame_produces_valid_audio() {
        let mut decoder = ImbeDecoder::new();
        let mut buffer = [0.0f32; SAMPLES_PER_FRAME];

        decoder.decode(test_frame(), &mut buffer);

        // All samples should be finite (no NaN or infinity).
        for (n, &sample) in buffer.iter().enumerate() {
            assert!(sample.is_finite(), "sample {n} is not finite: {sample}");
        }

        // At least some samples should be non-zero.
        let has_nonzero = buffer.iter().any(|&s| s != 0.0);
        assert!(has_nonzero, "expected non-zero audio output");
    }

    #[test]
    fn two_frames_differ() {
        let mut decoder = ImbeDecoder::new();
        let mut buffer1 = [0.0f32; SAMPLES_PER_FRAME];
        let mut buffer2 = [0.0f32; SAMPLES_PER_FRAME];

        decoder.decode(test_frame(), &mut buffer1);
        decoder.decode(test_frame(), &mut buffer2);

        // Second frame should differ from first due to inter-frame
        // prediction and phase accumulation.
        let differs = buffer1
            .iter()
            .zip(buffer2.iter())
            .any(|(&a, &b)| (a - b).abs() > 1e-6);
        assert!(differs, "second frame should differ from first");
    }

    #[test]
    fn invalid_period_triggers_repeat() {
        let mut decoder = ImbeDecoder::new();
        let mut buffer = [0.0f32; SAMPLES_PER_FRAME];

        // First decode a valid frame to populate state.
        decoder.decode(test_frame(), &mut buffer);

        // Invalid period value (b_0 = 208..=215 is invalid).
        // u_0 MSBs = 110100 (0xD0 >> 2 = 52), u_7 bits = 00 -> period = 0b11010000 = 208
        let invalid_frame =
            ReceivedFrame::new([0b110100000000, 0, 0, 0, 0, 0, 0, 0b0000000], [0; 7]);

        decoder.decode(invalid_frame, &mut buffer);

        // Should not panic and should produce finite output.
        for (n, &sample) in buffer.iter().enumerate() {
            assert!(sample.is_finite(), "sample {n} is not finite: {sample}");
        }
    }

    #[test]
    fn silence_frame_produces_comfort_noise() {
        let mut decoder = ImbeDecoder::new();
        let mut buffer = [0.0f32; SAMPLES_PER_FRAME];

        // Silence period: b_0 = 216..=219.
        // u_0 MSBs = 110110 (0xD8 >> 2 = 54), u_7 bits = 00 -> period = 0b11011000 = 216
        let silence_frame =
            ReceivedFrame::new([0b110110000000, 0, 0, 0, 0, 0, 0, 0b0000000], [0; 7]);

        decoder.decode(silence_frame, &mut buffer);

        // All samples should be finite and within [-5, 5].
        for (n, &sample) in buffer.iter().enumerate() {
            assert!(sample.is_finite(), "sample {n} is not finite: {sample}");
            assert!(
                (-5.0..=5.0).contains(&sample),
                "sample {n} out of comfort noise range: {sample}"
            );
        }
    }

    #[test]
    fn silence_updates_state_for_next_frame() {
        let mut decoder = ImbeDecoder::new();
        let mut buffer1 = [0.0f32; SAMPLES_PER_FRAME];
        let mut buffer2 = [0.0f32; SAMPLES_PER_FRAME];
        let mut buffer3 = [0.0f32; SAMPLES_PER_FRAME];

        // Decode a valid frame.
        decoder.decode(test_frame(), &mut buffer1);

        // Decode silence — updates phase state, outputs comfort noise.
        let silence_frame =
            ReceivedFrame::new([0b110110000000, 0, 0, 0, 0, 0, 0, 0b0000000], [0; 7]);
        decoder.decode(silence_frame, &mut buffer2);
        assert!(
            buffer2.iter().any(|&s| s != 0.0),
            "comfort noise should produce non-zero samples"
        );

        // Decode another valid frame — should still work with updated state.
        decoder.decode(test_frame(), &mut buffer3);

        for (n, &sample) in buffer3.iter().enumerate() {
            assert!(sample.is_finite(), "sample {n} is not finite after silence");
        }
        let has_nonzero = buffer3.iter().any(|&s| s != 0.0);
        assert!(has_nonzero, "expected non-zero output after silence");
    }

    #[test]
    fn consecutive_repeats_advance_phase() {
        let mut decoder = ImbeDecoder::new();
        let mut buf_valid = [0.0f32; SAMPLES_PER_FRAME];
        let mut buf_repeat1 = [0.0f32; SAMPLES_PER_FRAME];
        let mut buf_repeat2 = [0.0f32; SAMPLES_PER_FRAME];

        // Decode a valid frame to populate state.
        decoder.decode(test_frame(), &mut buf_valid);

        // Two consecutive invalid frames trigger two repeats.
        let invalid = ReceivedFrame::new([0b110100000000, 0, 0, 0, 0, 0, 0, 0b0000000], [0; 7]);
        decoder.decode(invalid.clone(), &mut buf_repeat1);
        decoder.decode(invalid, &mut buf_repeat2);

        // All samples should be finite.
        for (n, &s) in buf_repeat1.iter().enumerate() {
            assert!(s.is_finite(), "repeat1 sample {n} not finite: {s}");
        }
        for (n, &s) in buf_repeat2.iter().enumerate() {
            assert!(s.is_finite(), "repeat2 sample {n} not finite: {s}");
        }

        // The two repeat outputs must differ because phase_base accumulated
        // between them (Fix 1: repeat updates state).
        let differs = buf_repeat1
            .iter()
            .zip(buf_repeat2.iter())
            .any(|(&a, &b)| (a - b).abs() > 1e-6);
        assert!(
            differs,
            "second repeat should differ from first (phase_base must accumulate)"
        );
    }

    #[test]
    fn repeat_state_affects_next_frame() {
        // Path A: valid -> repeat -> valid
        let mut decoder_a = ImbeDecoder::new();
        let mut buf = [0.0f32; SAMPLES_PER_FRAME];
        decoder_a.decode(test_frame(), &mut buf);

        let invalid = ReceivedFrame::new([0b110100000000, 0, 0, 0, 0, 0, 0, 0b0000000], [0; 7]);
        decoder_a.decode(invalid, &mut buf);
        let mut buf_a_final = [0.0f32; SAMPLES_PER_FRAME];
        decoder_a.decode(test_frame(), &mut buf_a_final);

        // Path B: valid -> valid (no repeat in between)
        let mut decoder_b = ImbeDecoder::new();
        decoder_b.decode(test_frame(), &mut buf);
        let mut buf_b_final = [0.0f32; SAMPLES_PER_FRAME];
        decoder_b.decode(test_frame(), &mut buf_b_final);

        // Both final frames should be finite.
        for (n, &s) in buf_a_final.iter().enumerate() {
            assert!(s.is_finite(), "path A final sample {n} not finite: {s}");
        }
        for (n, &s) in buf_b_final.iter().enumerate() {
            assert!(s.is_finite(), "path B final sample {n} not finite: {s}");
        }

        // The final frames must differ because the repeat in path A
        // advanced phase_base, changing inter-frame state.
        let differs = buf_a_final
            .iter()
            .zip(buf_b_final.iter())
            .any(|(&a, &b)| (a - b).abs() > 1e-6);
        assert!(
            differs,
            "repeat's state update should affect subsequent frame output"
        );
    }

    #[test]
    fn consecutive_mutes_differ() {
        let mut decoder = ImbeDecoder::new();
        let mut buf_valid = [0.0f32; SAMPLES_PER_FRAME];
        let mut buf_mute1 = [0.0f32; SAMPLES_PER_FRAME];
        let mut buf_mute2 = [0.0f32; SAMPLES_PER_FRAME];

        // Populate state with a valid frame.
        decoder.decode(test_frame(), &mut buf_valid);

        // Two consecutive silence/mute frames.
        let silence = ReceivedFrame::new([0b110110000000, 0, 0, 0, 0, 0, 0, 0b0000000], [0; 7]);
        decoder.decode(silence.clone(), &mut buf_mute1);
        decoder.decode(silence, &mut buf_mute2);

        // All samples should be finite and in comfort noise range.
        for (n, &s) in buf_mute1.iter().enumerate() {
            assert!(s.is_finite(), "mute1 sample {n} not finite: {s}");
            assert!(
                (-5.0..=5.0).contains(&s),
                "mute1 sample {n} out of range: {s}"
            );
        }
        for (n, &s) in buf_mute2.iter().enumerate() {
            assert!(s.is_finite(), "mute2 sample {n} not finite: {s}");
            assert!(
                (-5.0..=5.0).contains(&s),
                "mute2 sample {n} out of range: {s}"
            );
        }

        // Two mute frames should produce different comfort noise (fresh RNG).
        let differs = buf_mute1
            .iter()
            .zip(buf_mute2.iter())
            .any(|(&a, &b)| (a - b).abs() > 1e-6);
        assert!(
            differs,
            "consecutive mute frames should produce different comfort noise"
        );
    }

    #[test]
    fn muted_frame_advances_state() {
        // Path A: valid -> mute -> valid
        let mut decoder_a = ImbeDecoder::new();
        let mut buf = [0.0f32; SAMPLES_PER_FRAME];
        decoder_a.decode(test_frame(), &mut buf);

        let silence = ReceivedFrame::new([0b110110000000, 0, 0, 0, 0, 0, 0, 0b0000000], [0; 7]);
        decoder_a.decode(silence, &mut buf);
        let mut buf_a_final = [0.0f32; SAMPLES_PER_FRAME];
        decoder_a.decode(test_frame(), &mut buf_a_final);

        // Path B: valid -> valid (no mute in between)
        let mut decoder_b = ImbeDecoder::new();
        decoder_b.decode(test_frame(), &mut buf);
        let mut buf_b_final = [0.0f32; SAMPLES_PER_FRAME];
        decoder_b.decode(test_frame(), &mut buf_b_final);

        // Both final frames should be finite.
        for (n, &s) in buf_a_final.iter().enumerate() {
            assert!(s.is_finite(), "path A final sample {n} not finite: {s}");
        }
        for (n, &s) in buf_b_final.iter().enumerate() {
            assert!(s.is_finite(), "path B final sample {n} not finite: {s}");
        }

        // Mute frame advances state (calls repeat internally), so the
        // subsequent valid frame differs from path without mute.
        let differs = buf_a_final
            .iter()
            .zip(buf_b_final.iter())
            .any(|(&a, &b)| (a - b).abs() > 1e-6);
        assert!(
            differs,
            "mute frame should advance state, affecting next frame"
        );
    }

    /// Silence frame (b_0 = 216), decoded as comfort noise.
    fn silence_frame() -> ReceivedFrame {
        ReceivedFrame::new([0b110110000000, 0, 0, 0, 0, 0, 0, 0b0000000], [0; 7])
    }

    /// Invalid-period frame (b_0 = 208), decoded as a repeat.
    fn invalid_frame() -> ReceivedFrame {
        ReceivedFrame::new([0b110100000000, 0, 0, 0, 0, 0, 0, 0b0000000], [0; 7])
    }

    /// Decode `frames` with a fresh decoder and return all PCM samples.
    fn decode_all(frames: &[ReceivedFrame]) -> Vec<f32> {
        let mut decoder = ImbeDecoder::new();
        let mut pcm = Vec::with_capacity(frames.len() * SAMPLES_PER_FRAME);
        for frame in frames {
            let mut buffer = [0.0f32; SAMPLES_PER_FRAME];
            decoder.decode(frame.clone(), &mut buffer);
            pcm.extend_from_slice(&buffer);
        }
        pcm
    }

    /// A sequence that exercises every random path: voice synthesis,
    /// repeat and comfort noise.
    fn mixed_frames() -> Vec<ReceivedFrame> {
        let pattern = [test_frame(), invalid_frame(), silence_frame(), test_frame()];
        pattern.iter().cycle().take(40).cloned().collect()
    }

    /// `test_frame` with `errors` corrected bits per word.
    fn test_frame_with_errors(errors: [usize; 7]) -> ReceivedFrame {
        ReceivedFrame {
            errors,
            ..test_frame()
        }
    }

    #[test]
    fn error_rate_updates_on_every_frame() {
        // TIA-102.BABA-A Eq 96 applies to every received frame (#150):
        // repeated, invalid and silence frames move εR too.
        let mut decoder = ImbeDecoder::new();
        let mut buffer = [0.0f32; SAMPLES_PER_FRAME];
        let repeated = test_frame_with_errors([3, 3, 3, 3, 0, 0, 0]);
        assert_eq!(decoder.decode(repeated, &mut buffer), FrameClass::Repeated);
        let after_repeat = 0.000365 * 12.0;
        assert!((decoder.error_rate() - after_repeat).abs() < 1e-9);

        let invalid = ReceivedFrame {
            errors: [0, 0, 0, 0, 1, 0, 0],
            ..invalid_frame()
        };
        assert_eq!(decoder.decode(invalid, &mut buffer), FrameClass::Repeated);
        let after_invalid = 0.95 * after_repeat + 0.000365;
        assert!((decoder.error_rate() - after_invalid).abs() < 1e-9);

        assert_eq!(
            decoder.decode(silence_frame(), &mut buffer),
            FrameClass::Silence
        );
        assert!((decoder.error_rate() - 0.95 * after_invalid).abs() < 1e-9);
    }

    #[test]
    fn silence_with_errors_in_u0_is_repeated_like_any_frame() {
        // The repeat rule comes first (§7.7): a damaged u_0 makes b0, and
        // so the silence code, unreliable.
        let mut decoder = ImbeDecoder::new();
        let mut buffer = [0.0f32; SAMPLES_PER_FRAME];
        let damaged = ReceivedFrame {
            errors: [3, 3, 3, 3, 0, 0, 0],
            ..silence_frame()
        };
        assert_eq!(decoder.decode(damaged, &mut buffer), FrameClass::Repeated);
    }

    #[test]
    fn decoder_plays_what_the_quality_classifier_counts() {
        // Errors cycling through clean, corrected, repeat-level and
        // mute-level, over valid, invalid and silence frames.
        let errors = [
            [0, 0, 0, 0, 0, 0, 0],
            [1, 3, 3, 3, 3, 3, 3],
            [3, 3, 3, 3, 0, 0, 0],
            [0, 1, 0, 2, 0, 1, 0],
            [1, 3, 3, 3, 3, 3, 3],
            [1, 3, 3, 3, 3, 3, 3],
        ];
        let frames = [test_frame(), invalid_frame(), silence_frame()];
        let mut decoder = ImbeDecoder::new();
        let mut classifier = FrameClassifier::new();
        let mut buffer = [0.0f32; SAMPLES_PER_FRAME];
        let mut seen = Vec::new();
        for n in 0..400 {
            let frame = ReceivedFrame {
                errors: errors[n % errors.len()],
                ..frames[(n / 7) % frames.len()].clone()
            };
            let expected = classifier.classify(&frame, false);
            assert_eq!(decoder.decode(frame, &mut buffer), expected, "frame {n}");
            assert_eq!(decoder.error_rate(), classifier.error_rate(), "frame {n}");
            seen.push(expected);
        }
        for class in [
            FrameClass::Clean,
            FrameClass::Corrected,
            FrameClass::Repeated,
            FrameClass::Muted,
            FrameClass::Silence,
        ] {
            assert!(seen.contains(&class), "{class:?} not exercised");
        }
    }

    #[test]
    fn a_substitute_leaves_the_error_rate_as_it_was() {
        let mut decoder = ImbeDecoder::new();
        let mut buffer = [0.0f32; SAMPLES_PER_FRAME];
        decoder.decode(test_frame_with_errors([0, 2, 0, 0, 0, 0, 0]), &mut buffer);
        let before = decoder.error_rate();
        let class = decoder.decode_substitute(test_frame(), &mut buffer);
        assert_eq!(class, FrameClass::Clean);
        assert_eq!(decoder.error_rate(), before);
        assert!(
            buffer.iter().any(|&sample| sample != 0.0),
            "not synthesized"
        );
    }

    #[test]
    fn fresh_decoders_give_bit_identical_pcm() {
        let first = decode_all(&mixed_frames());
        let second = decode_all(&mixed_frames());

        assert_eq!(first.len(), 40 * SAMPLES_PER_FRAME);
        for (n, (a, b)) in first.iter().zip(&second).enumerate() {
            assert_eq!(a.to_bits(), b.to_bits(), "sample {n} differs: {a} vs {b}");
        }
    }

    #[test]
    fn different_history_gives_different_noise() {
        // The RNG is seeded once per decoder, not once per frame: a
        // decoder that has already produced noise must not replay it.
        let silence_only = decode_all(&[silence_frame()]);
        let after_noise = decode_all(&[silence_frame(), silence_frame()]);

        assert_ne!(
            silence_only[..],
            after_noise[SAMPLES_PER_FRAME..],
            "second comfort noise frame repeated the first"
        );
    }

    #[test]
    fn comfort_noise_statistics_match_uniform_distribution() {
        // Uniform noise on [-A, A] has mean 0 and RMS A / sqrt(3).
        let frames = vec![silence_frame(); 1000];
        let pcm = decode_all(&frames);

        let count = pcm.len() as f64;
        let mean = pcm.iter().map(|&s| f64::from(s)).sum::<f64>() / count;
        let rms = (pcm.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / count).sqrt();
        let expected_rms = f64::from(COMFORT_NOISE_PEAK) / 3.0f64.sqrt();

        assert!(mean.abs() < 0.05, "comfort noise mean {mean} not near 0");
        assert!(
            (rms - expected_rms).abs() / expected_rms < 0.01,
            "comfort noise RMS {rms}, expected {expected_rms}"
        );
    }
}
