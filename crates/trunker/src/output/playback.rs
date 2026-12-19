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
//! no step (no click). The substituted frame has no bit errors, so it
//! also draws the vocoder's error rate εR towards zero, where an invalid
//! `FC0` frame would leave it unchanged. The quality classifier instead
//! counts the `FC0` frame's 15 corrected bits until the run is proven to
//! be the end-of-transmission fill, so across an unproven run the two
//! error rates drift apart (by under one bit in the repeat threshold).
//!
//! Playback cannot look ahead, so it does this wherever a fill vector
//! arrives. A run in mid-transmission (on SRRCS rare, about 50 frames in
//! the 5-minute rush-hour capture) is the source sending no voice; it
//! plays as silence too, where BABA-A §7.7 would repeat the last frame.
//! The quality figures count such a run as repeated, as the BABA-A
//! vocoder would play it, not as trunker plays it (`decode/quality.rs`).

use crate::p25::voice::frame::VoiceFrame;
use crate::vocoder::ReceivedFrame;

/// The IMBE silence frame `040CFD7BFB7DF27B3D9E44`, as chunks u_0..u_7:
/// a valid voice frame (b0 = 6) at background level. Most SRRCS
/// transmissions that do not end with the fixed fill end with it.
const IMBE_SILENCE_FRAME: [u32; 8] = [0x040, 0xCFD, 0x7BF, 0xB7D, 0x793, 0x6CF, 0x33C, 0x44];

/// The frame to feed the vocoder for a received voice frame: the frame
/// itself, or the IMBE silence frame `040CFD7BFB7DF27B3D9E44` (with no
/// bit errors) for the transmitter's fill.
pub fn playback_frame(frame: &VoiceFrame) -> ReceivedFrame {
    if frame.is_transmitter_fill() {
        ReceivedFrame::new(IMBE_SILENCE_FRAME, [0; 7])
    } else {
        ReceivedFrame::from(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::voice::frame::{D80_FILL, FC0_FILL};
    use crate::vocoder::{AudioBuffer, ImbeDecoder, SAMPLES_PER_FRAME};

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

    /// Decode `frames` with a fresh vocoder, each through `feed`.
    fn render(frames: &[VoiceFrame], feed: fn(&VoiceFrame) -> ReceivedFrame) -> Vec<AudioBuffer> {
        let mut decoder = ImbeDecoder::new();
        frames
            .iter()
            .map(|frame| {
                let mut buffer = [0.0; SAMPLES_PER_FRAME];
                decoder.decode(feed(frame), &mut buffer);
                buffer
            })
            .collect()
    }

    /// The frame as received, as playback fed it before #221.
    fn as_received(frame: &VoiceFrame) -> ReceivedFrame {
        ReceivedFrame::from(frame)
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
    fn speech_plays_as_received() {
        let frame = playback_frame(&speech());
        assert_eq!(frame.chunks, speech().chunks);
        let frame = playback_frame(&fc0());
        assert_eq!((frame.chunks, frame.errors), (IMBE_SILENCE_FRAME, [0; 7]));
    }

    #[test]
    fn a_fill_run_after_speech_plays_silence_not_the_last_frame() {
        // Speech cut off mid-word, then D80 D80 FC0 x 4 to the LDU's end.
        let mut frames = vec![speech(); 5];
        frames.extend([d80(), d80()]);
        frames.extend(std::iter::repeat_n(fc0(), 4));
        let raw = render(&frames, as_received);
        let played = render(&frames, playback_frame);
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
