//! Audio level for decoded voice: one fixed gain and a per-block peak limiter.
//!
//! The IMBE vocoder's raw output peaks near 1000, about -30 dBFS of i16
//! full scale, which is far too quiet to listen to. Every place that turns
//! vocoder output into 16-bit PCM (`p25 trunk --serve`, call recordings)
//! uses [`level_vocoder_block`], so they all play at the same level.
//!
//! The limiter sees a whole block (one 20 ms vocoder frame) before any of
//! it is written, so it looks ahead: the block's gain is lowered just enough
//! that its peak lands at [`LIMIT_PEAK`]. Nothing clips, and the final
//! clamp in [`to_i16`] is only a safety net. A fixed gain with this limiter
//! was chosen over an AGC: it never pumps on silence and keeps the relative
//! loudness of talkers.

/// Fixed linear gain applied to raw vocoder output (+24 dB).
///
/// Puts typical vocoder peaks (about 1000) near 16000, or -6 dBFS.
pub const VOCODER_GAIN: f32 = 16.0;

/// Highest absolute sample value the limiter lets through, in i16 units
/// (-0.9 dBFS of i16 full scale).
pub const LIMIT_PEAK: f32 = 29_490.0;

/// Smallest block peak the limiter divides by, so silence cannot produce
/// an unbounded gain.
const MIN_PEAK: f32 = 1.0;

/// Gain for one block: `gain`, lowered so the block's peak lands at
/// [`LIMIT_PEAK`] at most.
///
/// `gain` is a linear factor. NaN samples are ignored when finding the
/// peak; an infinite sample gives a gain of zero.
pub fn limited_gain(samples: &[f32], gain: f32) -> f32 {
    let peak = samples
        .iter()
        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
    gain.min(LIMIT_PEAK / peak.max(MIN_PEAK))
}

/// Round a sample to i16, saturating at the i16 limits. NaN becomes 0.
pub fn to_i16(sample: f32) -> i16 {
    // The clamp keeps the value in range, so the cast cannot wrap; a NaN
    // survives the clamp and the saturating cast turns it into 0.
    sample
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

/// Level one block of raw vocoder output into 16-bit PCM.
///
/// Applies [`VOCODER_GAIN`], limited per block by [`limited_gain`], and
/// replaces the contents of `out` with the result (one sample per input
/// sample). Pass one vocoder frame (160 samples, 20 ms) at a time.
pub fn level_vocoder_block(samples: &[f32], out: &mut Vec<i16>) {
    let gain = limited_gain(samples, VOCODER_GAIN);
    out.clear();
    out.extend(samples.iter().map(|&sample| to_i16(sample * gain)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(samples: &[f32]) -> Vec<i16> {
        let mut out = Vec::new();
        level_vocoder_block(samples, &mut out);
        out
    }

    #[test]
    fn quiet_block_gets_the_full_fixed_gain() {
        assert_eq!(level(&[100.0, -50.0, 0.0]), [1600, -800, 0]);
    }

    #[test]
    fn typical_vocoder_peak_lands_near_minus_6_dbfs() {
        let out = level(&[1000.0, -1000.0]);
        assert_eq!(out, [16_000, -16_000]);
    }

    #[test]
    fn loud_block_is_limited_to_the_peak_not_clipped() {
        let loud = 1000.0 * VOCODER_GAIN;
        let out = level(&[loud, -loud, loud / 2.0]);
        assert_eq!(out, [29_490, -29_490, 14_745]);
    }

    #[test]
    fn limiting_keeps_the_waveform_shape() {
        // One gain for the whole block: ratios between samples survive.
        let out = level(&[4000.0, 2000.0, -1000.0]);
        assert_eq!(out[0], LIMIT_PEAK as i16);
        assert_eq!(out[1], (LIMIT_PEAK / 2.0) as i16);
        assert_eq!(out[2], (-LIMIT_PEAK / 4.0).round() as i16);
    }

    #[test]
    fn no_block_ever_exceeds_the_limit() {
        for peak in [1.0, 999.0, 1843.0, 2500.0, 1.0e6, f32::MAX] {
            let out = level(&[peak, -peak, peak / 3.0]);
            assert!(
                out.iter().all(|&s| f32::from(s).abs() <= LIMIT_PEAK),
                "peak {peak}: {out:?}"
            );
        }
    }

    #[test]
    fn empty_block_gives_empty_output() {
        let mut out = vec![7];
        level_vocoder_block(&[], &mut out);
        assert!(out.is_empty(), "previous contents are replaced");
    }

    #[test]
    fn non_finite_samples_stay_in_range() {
        let out = level(&[f32::NAN, f32::INFINITY, 10.0]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], 0, "NaN becomes silence");
    }

    #[test]
    fn limited_gain_is_unchanged_below_the_limit() {
        assert_eq!(limited_gain(&[1000.0, -2000.0], 1.0), 1.0);
        assert_eq!(limited_gain(&[], VOCODER_GAIN), VOCODER_GAIN);
        assert_eq!(limited_gain(&[0.0; 4], VOCODER_GAIN), VOCODER_GAIN);
    }

    #[test]
    fn limited_gain_brings_the_peak_to_the_limit() {
        let gain = limited_gain(&[-2.0 * LIMIT_PEAK, 100.0], 1.0);
        assert_eq!(gain, 0.5);
    }

    #[test]
    fn to_i16_rounds_and_saturates() {
        assert_eq!(to_i16(1.5), 2);
        assert_eq!(to_i16(-1.4), -1);
        assert_eq!(to_i16(40_000.0), i16::MAX);
        assert_eq!(to_i16(-40_000.0), i16::MIN);
        assert_eq!(to_i16(f32::NAN), 0);
        assert_eq!(to_i16(f32::NEG_INFINITY), i16::MIN);
    }
}
