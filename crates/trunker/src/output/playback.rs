//! The frames playback feeds the IMBE vocoder (#221).
//!
//! A transmitter completes the last LDU of a transmission with silence
//! (TIA-102.BAAA-B §7.2.3), and SRRCS often does it with fixed vectors
//! that are not speech
//! ([`TRANSMITTER_FILL_VECTORS`](crate::p25::voice::frame::TRANSMITTER_FILL_VECTORS)).
//! Fed to the vocoder as they are, the `FC0` vector's invalid b0 makes
//! it repeat the previous frame (TIA-102.BABA-A §7.7): a talker cut off
//! mid-word buzzes on for up to 160 ms. The `D80` vector (b0 = 216)
//! gives comfort noise, but leaves the last speech frame to be repeated
//! by an `FC0` after it.
//!
//! So playback decodes every fill frame as the IMBE silence frame
//! `040CFD7BFB7DF27B3D9E44`, the one SRRCS ends most of its
//! transmissions with. The vocoder then synthesizes the change from the
//! last speech frame to silence itself, overlapping the two frames as it
//! does between any two, so the speech fades out within the frame with
//! no step (no click).
//!
//! The substituted frame was not received, so it does not count towards
//! the vocoder's error rate εR ([`ImbeDecoder::decode_substitute`]): εR
//! stays at its value before the fill. The quality classifier counts the
//! fill as received (the `FC0` frame's 15 corrected bits included) until
//! the run is proven to be the end-of-transmission fill, then restores εR
//! to its value before the run (`decode/quality.rs`). So a proven fill
//! leaves the two error rates as they were before it (#150). After a run
//! the proof does not reach, the classifier's εR stays above the
//! vocoder's, by a gap that decays by Eq 96's 0.95 per frame. Voice
//! frames before a channel's carrier acquisition (its first good NID),
//! which the vocoder never decodes, also move only the classifier's εR.
//!
//! Playback cannot look ahead, so it does this wherever a fill vector
//! arrives. A run in mid-transmission (on SRRCS rare, 50 frames in the
//! 5-minute rush-hour capture) is the transmitter sending no voice in
//! place of speech; it plays as silence too, where BABA-A §7.7 would
//! repeat the last frame. The quality figures count an `FC0` run that a
//! clean voice frame follows as a source erasure, loss for the listener
//! but not for the receiver (#224); a run the rule does not reach stays
//! counted as repeated, as the BABA-A vocoder would play it
//! (`decode/quality.rs`).

use crate::p25::voice::frame::VoiceFrame;
use crate::vocoder::{AudioBuffer, FrameClass, ImbeDecoder, ReceivedFrame};

/// The IMBE silence frame `040CFD7BFB7DF27B3D9E44`, as chunks u_0..u_7:
/// a valid voice frame (b0 = 6) at background level. Most SRRCS
/// transmissions that do not end with the fixed fill end with it.
const IMBE_SILENCE_FRAME: [u32; 8] = [0x040, 0xCFD, 0x7BF, 0xB7D, 0x793, 0x6CF, 0x33C, 0x44];

/// Decode a received voice frame into `buffer`: the frame itself, or for
/// the transmitter's fill the IMBE silence frame `040CFD7BFB7DF27B3D9E44`
/// (with no bit errors), which leaves the error rate εR as it was.
/// Returns what the vocoder did with the frame.
pub fn play(decoder: &mut ImbeDecoder, frame: &VoiceFrame, buffer: &mut AudioBuffer) -> FrameClass {
    if frame.is_transmitter_fill() {
        decoder.decode_substitute(ReceivedFrame::new(IMBE_SILENCE_FRAME, [0; 7]), buffer)
    } else {
        decoder.decode(ReceivedFrame::from(frame), buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::voice::frame::{D80_FILL, FC0_FILL};
    use crate::vocoder::SAMPLES_PER_FRAME;

    /// A voiced frame (b0 = 32, L = 16), as the vocoder's own tests use.
    fn speech() -> VoiceFrame {
        VoiceFrame {
            chunks: [
                0b0010_0001_0010,
                0b1100_1100_1100,
                0b1110_0011_1000,
                0b1111_1111_1111,
                0b101_0011_0101,
                0b001_0111_1010,
                0b011_1011_1011,
                0b000_1000,
            ],
            errors: [0; 7],
        }
    }

    /// The `D80` fill as received: no bit errors.
    fn d80() -> VoiceFrame {
        VoiceFrame {
            chunks: D80_FILL,
            errors: [0; 7],
        }
    }

    /// The `FC0` fill as received: every word at its correction limit.
    fn fc0() -> VoiceFrame {
        VoiceFrame {
            chunks: FC0_FILL,
            errors: [3, 3, 3, 3, 1, 1, 1],
        }
    }

    /// A way to feed a frame to the vocoder.
    type Feed = fn(&mut ImbeDecoder, &VoiceFrame, &mut AudioBuffer) -> FrameClass;

    /// Decode `frames` with a fresh vocoder, each through `feed`.
    fn render(frames: &[VoiceFrame], feed: Feed) -> Vec<AudioBuffer> {
        let mut decoder = ImbeDecoder::new();
        frames
            .iter()
            .map(|frame| {
                let mut buffer = [0.0; SAMPLES_PER_FRAME];
                feed(&mut decoder, frame, &mut buffer);
                buffer
            })
            .collect()
    }

    /// The frame as received, as playback fed it before #221.
    fn as_received(
        decoder: &mut ImbeDecoder,
        frame: &VoiceFrame,
        buffer: &mut AudioBuffer,
    ) -> FrameClass {
        decoder.decode(ReceivedFrame::from(frame), buffer)
    }

    /// `speech` received with `errors` corrected bits in u_1 (never a
    /// repeat: the repeat rule needs errors in u_0).
    fn speech_with_errors(errors: usize) -> VoiceFrame {
        let mut frame = speech();
        frame.errors[1] = errors;
        frame
    }

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    #[test]
    fn the_silence_frame_is_the_one_srrcs_sends() {
        let mut bits: u128 = 0;
        for (chunk, width) in IMBE_SILENCE_FRAME
            .iter()
            .zip([12, 12, 12, 12, 11, 11, 11, 7])
        {
            bits = (bits << width) | u128::from(*chunk);
        }
        assert_eq!(format!("{bits:022X}"), "040CFD7BFB7DF27B3D9E44");
    }

    #[test]
    fn speech_plays_as_received_and_fill_as_the_silence_frame() {
        let frames = [speech(), speech_with_errors(2), fc0(), d80(), speech()];
        let silence = VoiceFrame {
            chunks: IMBE_SILENCE_FRAME,
            errors: [0; 7],
        };
        let substituted = frames.clone().map(|frame| {
            if frame.is_transmitter_fill() {
                silence.clone()
            } else {
                frame
            }
        });
        assert_eq!(render(&frames, play), render(&substituted, as_received));
    }

    #[test]
    fn fill_leaves_the_error_rate_as_it_was() {
        // Speech with errors raises εR; the fill run that follows neither
        // adds the FC0 frames' 15 bits nor decays it as clean frames would.
        let mut decoder = ImbeDecoder::new();
        let mut buffer = [0.0; SAMPLES_PER_FRAME];
        for _ in 0..5 {
            play(&mut decoder, &speech_with_errors(3), &mut buffer);
        }
        let before = decoder.error_rate();
        assert!(before > 0.0);
        for fill in [d80(), d80(), fc0(), fc0()] {
            assert_eq!(play(&mut decoder, &fill, &mut buffer), FrameClass::Clean);
            assert_eq!(decoder.error_rate(), before);
        }
        // Received speech counts again.
        play(&mut decoder, &speech(), &mut buffer);
        assert_eq!(decoder.error_rate(), 0.95 * before);
    }

    #[test]
    fn a_fill_run_after_speech_plays_silence_not_the_last_frame() {
        // Speech cut off mid-word, then D80 D80 FC0 x 4 to the LDU's end.
        let mut frames = vec![speech(); 5];
        frames.extend([d80(), d80()]);
        frames.extend(std::iter::repeat_n(fc0(), 4));
        let raw = render(&frames, as_received);
        let played = render(&frames, play);
        let speech_rms = rms(&played[4]);
        assert!(speech_rms > 100.0, "speech at {speech_rms}");

        // As received, the FC0 frames repeat the last speech frame.
        assert!(
            rms(&raw[8]) > speech_rms / 2.0,
            "raw repeat {}",
            rms(&raw[8])
        );

        // Played, the first fill frame is the vocoder's fade from the last
        // speech frame: it starts where speech left off, with no step
        // larger than speech's own sample-to-sample swing ...
        let last = &played[4];
        let swing = last
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0, f32::max);
        assert!((played[5][0] - last[SAMPLES_PER_FRAME - 1]).abs() <= swing);
        // ... and dies away within it.
        assert!(rms(&played[5][120..]) < speech_rms / 50.0);
        // The rest is silence: below the vocoder's comfort noise (±5).
        for (index, block) in played[6..].iter().enumerate() {
            let peak = block.iter().fold(0.0_f32, |peak, s| peak.max(s.abs()));
            assert!(peak < 5.0, "fill frame {} peaks at {peak}", index + 1);
        }
    }
}
