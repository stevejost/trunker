//! Audio level for decoded voice: one fixed gain and a smooth peak limiter.
//!
//! The IMBE vocoder's raw speech peaks at about 1600 to 3200 per 20 ms
//! frame (median, #239), about -26 to -20 dBFS of i16 full scale, which is
//! far too quiet to listen to. Every place that turns
//! vocoder output into 16-bit PCM (`p25 trunk --serve` and `--web`, call
//! recordings, `p25 cc --audio-file`) uses a [`Leveler`] per audio stream,
//! so they all play at the same level. A stream is one call on the servers
//! and in call recordings, and a whole output file otherwise.
//!
//! The limiter looks one block (one 20 ms vocoder frame) ahead: the gain
//! ramps down before a loud block so its peak lands at [`LIMIT_PEAK`], and
//! recovers at [`RELEASE_PER_BLOCK`] after it, with no step at any block
//! edge. Nothing clips, and the final clamp in [`to_i16`] is only a safety
//! net. A fixed gain with this limiter was chosen over an AGC: it never
//! pumps on silence and keeps the relative loudness of talkers.

/// Fixed linear gain applied to raw vocoder output (+18 dB).
///
/// Puts typical speech peaks (1600 to 3200) at 12800 to 25600, -8 to -2
/// dBFS, so the limiter acts on the loudest syllables only. The +24 dB used
/// before #239 limited 75% of loud voiced frames by 4.3 dB on average, a
/// syllable-rate compression heard most on men's voices (87% of frames at
/// 100 to 150 Hz). At +18 dB 35% are limited, by 0.8 dB on average, and the
/// active level is only 2 dB lower (-16.1 against -14.1 dBFS), measured on
/// 31,193 speech frames of RUSH and RUSH1M. The maintainer chose it by ear
/// over +24 dB and over +18 dB with dispersed voiced phase.
pub const VOCODER_GAIN: f32 = 8.0;

/// Highest absolute sample value the limiter lets through, in i16 units
/// (-0.9 dBFS of i16 full scale).
pub const LIMIT_PEAK: f32 = 29_490.0;

/// Smallest block peak the limiter divides by, so silence cannot produce
/// an unbounded gain.
const MIN_PEAK: f32 = 1.0;

/// Gain for one block: `gain`, lowered so the block's peak lands at
/// [`LIMIT_PEAK`] at most.
///
/// `gain` is a linear factor. Non-finite samples (NaN, infinities) are
/// ignored when finding the peak: they are decoder faults, not signal,
/// and [`to_i16`] writes them as silence. So the gain is never zero, and
/// one bad sample cannot mute what follows it.
pub fn limited_gain(samples: &[f32], gain: f32) -> f32 {
    let peak = samples
        .iter()
        .filter(|sample| sample.is_finite())
        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
    gain.min(LIMIT_PEAK / peak.max(MIN_PEAK))
}

/// Round a sample to i16, saturating at the i16 limits. Non-finite
/// samples (NaN, infinities) become 0, silence.
pub fn to_i16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    // The clamp keeps the value in range, so the cast cannot wrap.
    sample
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

/// Most the gain may rise from one block's end to the next: 2^(1/5), or
/// +1.2 dB per 20 ms block, so a limited talker recovers 6 dB per 100 ms.
///
/// This is the limiter's release. 100 ms per 6 dB is a common speech
/// limiter release: shorter than a syllable (about 200 ms), so the quiet
/// syllable after a loud one is not left ducked, yet long enough that the
/// gain does not follow the waveform within a pitch period, which would be
/// heard as distortion. The attack needs no constant: the look-ahead ramp
/// reaches each block's limit by the block's first sample.
pub const RELEASE_PER_BLOCK: f32 = 1.148_698_4;

/// A smooth peak limiter for one stream of vocoder output, one block
/// behind.
///
/// Every block `k` gets a target gain `t_k`: [`VOCODER_GAIN`], lowered by
/// [`limited_gain`] so the block's peak lands at [`LIMIT_PEAK`] at most.
/// A block is held until the next one arrives, then written with a gain
/// that ramps linearly, sample by sample, from the previous block's end
/// gain to `e_k = min(t_k, t_(k+1), e_(k-1) * RELEASE_PER_BLOCK)`. Both
/// ends of the ramp are at most `t_k`, so no sample passes the limit, and
/// the gain is continuous across block edges: unlike one gain per block,
/// it never steps at a 20 ms boundary, which is heard as a click. Normal
/// talkers, whose blocks never reach the limit, get exactly
/// [`VOCODER_GAIN`].
///
/// Use one leveler per audio stream: per call where calls are kept apart
/// (the servers, call recordings), or per output file, where the gain
/// carries from one call into the next (`p25 cc --audio-file`). Feed
/// blocks with [`push`](Leveler::push), then [`flush`](Leveler::flush) at
/// the stream's end for its last block; [`discard`](Leveler::discard)
/// drops the held block instead. The output lags the input by one block
/// (20 ms) and has one block per input block. Non-finite samples are
/// written as silence and do not lower the gain.
#[derive(Debug, Clone, Default)]
pub struct Leveler {
    /// Raw samples of the held block.
    held: Vec<f32>,
    /// Target gain of the held block; `None` when no block is held.
    held_target: Option<f32>,
    /// Gain at the last sample of the block written last; `None` before
    /// the first block of a call.
    end_gain: Option<f32>,
}

impl Leveler {
    /// A leveler holding nothing, at the start of a call.
    pub fn new() -> Self {
        Self::default()
    }

    /// Take the next block of raw vocoder output and write the held block,
    /// if any, as 16-bit PCM into `out` (replacing its contents).
    ///
    /// Returns whether a block was written; `false` for a call's first
    /// block, which is held until the next one or [`flush`](Leveler::flush).
    /// Pass one vocoder frame (160 samples, 20 ms) at a time.
    pub fn push(&mut self, samples: &[f32], out: &mut Vec<i16>) -> bool {
        let target = limited_gain(samples, VOCODER_GAIN);
        let written = self.write_held(target, out);
        self.held.clear();
        self.held.extend_from_slice(samples);
        self.held_target = Some(target);
        written
    }

    /// Write the held block into `out`, at the end of a call. Returns
    /// whether there was one. The leveler is then ready for a new call.
    pub fn flush(&mut self, out: &mut Vec<i16>) -> bool {
        self.flush_with_gain(out).is_some()
    }

    /// [`flush`](Leveler::flush), returning the gain at the last sample
    /// of the block written (what [`end_gain`](Leveler::end_gain) gave
    /// before the reset), or `None` when no block was held.
    pub fn flush_with_gain(&mut self, out: &mut Vec<i16>) -> Option<f32> {
        // No block follows, so the look-ahead sees the block's own target.
        let written = self
            .held_target
            .is_some_and(|target| self.write_held(target, out));
        let gain = if written { self.end_gain } else { None };
        self.discard();
        gain
    }

    /// The linear gain at the last sample of the block written last
    /// (1.0 is unity; [`VOCODER_GAIN`] when the limiter is not acting);
    /// `None` before a block is written.
    pub fn end_gain(&self) -> Option<f32> {
        self.end_gain
    }

    /// Drop the held block unwritten, for a call cut off (for example once
    /// it is labelled encrypted). The leveler is then ready for a new call.
    pub fn discard(&mut self) {
        self.held_target = None;
        self.end_gain = None;
    }

    /// Write the held block with its gain ramp, given the next block's
    /// target. Returns `false`, leaving `out` empty, if none is held.
    fn write_held(&mut self, next_target: f32, out: &mut Vec<i16>) -> bool {
        out.clear();
        let Some(target) = self.held_target else {
            return false;
        };
        // The previous end gain was capped by this block's target, so the
        // ramp starts at or below it.
        let start = self.end_gain.unwrap_or(target);
        let end = target.min(next_target).min(start * RELEASE_PER_BLOCK);
        // Precision loss is irrelevant: a block is 160 samples.
        let steps = self.held.len() as f32;
        out.extend(self.held.iter().zip(1..).map(|(&sample, step)| {
            let gain = start + (end - start) * (step as f32 / steps);
            to_i16(sample * gain)
        }));
        self.end_gain = Some(end);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Samples in one vocoder block (20 ms at 8 kHz).
    const BLOCK: usize = 160;

    /// Largest raw peak that still gets the full fixed gain.
    const QUIET_PEAK: f32 = LIMIT_PEAK / VOCODER_GAIN;

    /// Level a whole call: every block pushed, then a flush.
    fn level_call(blocks: &[Vec<f32>]) -> Vec<Vec<i16>> {
        let mut leveler = Leveler::new();
        let mut out = Vec::new();
        let mut written = Vec::new();
        for block in blocks {
            if leveler.push(block, &mut out) {
                written.push(out.clone());
            }
        }
        if leveler.flush(&mut out) {
            written.push(out.clone());
        }
        written
    }

    /// A block of one constant value, so output / input is the gain.
    fn constant(value: f32) -> Vec<f32> {
        vec![value; BLOCK]
    }

    /// Per-sample gain of a call of constant blocks.
    fn gains(levels: &[f32]) -> Vec<f32> {
        let blocks: Vec<_> = levels.iter().map(|&level| constant(level)).collect();
        level_call(&blocks)
            .iter()
            .zip(levels)
            .flat_map(|(block, &level)| block.iter().map(move |&s| f32::from(s) / level))
            .collect()
    }

    /// Deterministic xorshift generator of values in [0, 1).
    struct Noise(u64);

    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 40) as f32 / (1u64 << 24) as f32
        }
    }

    #[test]
    fn quiet_talker_gets_exactly_the_fixed_gain() {
        let blocks: Vec<Vec<f32>> = (0..20)
            .map(|k| {
                (0..BLOCK)
                    .map(|i| ((i + k) as f32 * 0.3).sin() * QUIET_PEAK)
                    .collect()
            })
            .collect();
        for (block, out) in blocks.iter().zip(level_call(&blocks)) {
            let expected: Vec<i16> = block.iter().map(|&s| to_i16(s * VOCODER_GAIN)).collect();
            assert_eq!(out, expected);
        }
    }

    #[test]
    fn a_peak_under_the_limit_gets_the_fixed_gain() {
        let out = level_call(&[vec![1000.0, -1000.0]]);
        assert_eq!(out, [[8_000, -8_000]]);
    }

    #[test]
    fn first_block_is_held_until_the_next_or_flush() {
        let mut leveler = Leveler::new();
        let mut out = vec![7];
        assert!(!leveler.push(&constant(100.0), &mut out), "held");
        assert!(out.is_empty(), "previous contents are replaced");
        assert!(leveler.flush(&mut out), "flush writes the held block");
        assert_eq!(
            out,
            constant(100.0 * VOCODER_GAIN)
                .iter()
                .map(|&s| s as i16)
                .collect::<Vec<_>>()
        );
        assert!(!leveler.flush(&mut out), "nothing left after a flush");
    }

    #[test]
    fn one_output_block_per_input_block() {
        for count in [1, 2, 7] {
            let blocks = vec![constant(500.0); count];
            let out = level_call(&blocks);
            assert_eq!(out.len(), count);
            assert!(out.iter().all(|block| block.len() == BLOCK));
        }
    }

    #[test]
    fn discard_drops_the_held_block() {
        let mut leveler = Leveler::new();
        let mut out = Vec::new();
        leveler.push(&constant(100.0), &mut out);
        leveler.discard();
        assert!(!leveler.flush(&mut out));
        assert!(!leveler.push(&constant(100.0), &mut out), "a new call");
    }

    #[test]
    fn no_sample_exceeds_the_limit_on_random_loud_input() {
        let mut noise = Noise(0x9E37_79B9_7F4A_7C15);
        // Block peaks from 10 to 10^6, far past where the limit engages.
        let blocks: Vec<Vec<f32>> = (0..500)
            .map(|_| {
                let peak = 10f32.powf(1.0 + 5.0 * noise.next());
                (0..BLOCK)
                    .map(|_| (2.0 * noise.next() - 1.0) * peak)
                    .collect()
            })
            .collect();
        let out = level_call(&blocks);
        assert_eq!(out.len(), blocks.len());
        let loudest = out.iter().flatten().map(|s| s.unsigned_abs()).max();
        assert!(loudest <= Some(LIMIT_PEAK as u16), "peak {loudest:?}");
    }

    #[test]
    fn gain_never_steps_at_a_block_edge() {
        let mut noise = Noise(42);
        // Constant blocks with levels from quiet to 12x over the limit.
        let mut levels: Vec<f32> = (0..300).map(|_| 500.0 + 21_500.0 * noise.next()).collect();
        // The worst case: full gain straight into a block 12x too loud.
        levels.extend([500.0, 22_000.0, 500.0]);
        let gains = gains(&levels);
        let samples = BLOCK as f32;
        // Output rounding makes each gain reading off by up to 0.5 / 500.
        let tolerance = 2.0 * 0.5 / 500.0;
        let max_fall = VOCODER_GAIN / samples + tolerance;
        let max_rise = VOCODER_GAIN * (RELEASE_PER_BLOCK - 1.0) / samples + tolerance;
        for (n, pair) in gains.windows(2).enumerate() {
            let change = pair[1] - pair[0];
            assert!(
                (-max_fall..=max_rise).contains(&change),
                "gain jumps {change} at sample {}",
                n + 1
            );
        }
    }

    #[test]
    fn gain_ramps_down_before_a_loud_block() {
        let loud = 4.0 * QUIET_PEAK;
        let gains = gains(&[1000.0, loud, loud]);
        // The loud block is 12 dB over the limit, so its gain is a quarter.
        let limited = VOCODER_GAIN / 4.0;
        let first_step = VOCODER_GAIN - (VOCODER_GAIN - limited) / BLOCK as f32;
        assert!((gains[0] - first_step).abs() < 1e-3, "{}", gains[0]);
        let quiet_end = gains[BLOCK - 1];
        assert!((quiet_end - limited).abs() < 1e-3, "{quiet_end}");
        // Already at the limit from the loud block's first sample.
        assert!(
            gains[BLOCK..]
                .iter()
                .all(|&gain| (gain - limited).abs() < 1e-3)
        );
    }

    #[test]
    fn release_recovers_6_db_per_100_ms() {
        // One block 12 dB over the limit, then quiet blocks.
        let mut levels = vec![4.0 * QUIET_PEAK];
        levels.extend([1000.0; 14]);
        let gains = gains(&levels);
        let block_end = |k: usize| gains[(k + 1) * BLOCK - 1];
        assert!((block_end(0) - VOCODER_GAIN / 4.0).abs() < 1e-3);
        // 6 dB (twice the gain) per 5 blocks, until the fixed gain.
        let after_5 = block_end(5);
        assert!((after_5 - VOCODER_GAIN / 2.0).abs() < 1e-2, "{after_5}");
        assert!((block_end(9) - VOCODER_GAIN / RELEASE_PER_BLOCK).abs() < 1e-2);
        for k in 10..15 {
            assert_eq!(block_end(k), VOCODER_GAIN, "block {k}");
        }
    }

    #[test]
    fn non_finite_samples_are_silent_and_leave_the_gain_alone() {
        let mut bad = constant(500.0);
        bad[0] = f32::NAN;
        bad[1] = f32::INFINITY;
        bad[2] = f32::NEG_INFINITY;
        let mut blocks = vec![constant(500.0), bad];
        blocks.extend(vec![constant(500.0); 50]);
        let out = level_call(&blocks);
        assert_eq!(out.len(), blocks.len());
        assert_eq!(out[1][..3], [0, 0, 0], "non-finite becomes silence");
        // The rest of the bad block, and every block after it, keep the
        // fixed gain: one bad sample must not mute the stream.
        let fixed = to_i16(500.0 * VOCODER_GAIN);
        assert!(out[1][3..].iter().all(|&sample| sample == fixed));
        for (k, block) in out.iter().enumerate().skip(2) {
            assert_eq!(block, &vec![fixed; BLOCK], "block {k}");
        }
    }

    #[test]
    fn empty_block_is_written_empty_and_keeps_the_limit() {
        let quiet = constant(500.0);
        let loud = constant(4.0 * QUIET_PEAK);
        let out = level_call(&[quiet.clone(), Vec::new(), quiet.clone()]);
        let lengths: Vec<usize> = out.iter().map(Vec::len).collect();
        assert_eq!(lengths, [BLOCK, 0, BLOCK], "one output per input block");
        let fixed = vec![to_i16(500.0 * VOCODER_GAIN); BLOCK];
        assert_eq!((&out[0], &out[2]), (&fixed, &fixed), "fixed gain kept");
        // An empty block hides the next one from the look-ahead, but the
        // block after it still ramps from at most its own limit.
        let out = level_call(&[quiet, Vec::new(), loud]);
        let loudest = out.iter().flatten().map(|s| s.unsigned_abs()).max();
        assert!(loudest <= Some(LIMIT_PEAK as u16), "peak {loudest:?}");
    }

    #[test]
    fn limited_gain_is_unchanged_below_the_limit() {
        assert_eq!(limited_gain(&[1000.0, -2000.0], 1.0), 1.0);
        let non_finite = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
        assert_eq!(limited_gain(&non_finite, VOCODER_GAIN), VOCODER_GAIN);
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
        assert_eq!(to_i16(f32::INFINITY), 0);
        assert_eq!(to_i16(f32::NEG_INFINITY), 0);
    }
}
