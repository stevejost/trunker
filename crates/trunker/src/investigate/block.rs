//! One channelizer block of a channel's 24 kHz IF, stored as complex
//! 16-bit integers with one power-of-two scale for the block (block
//! floating point).
//!
//! A sample is `(i, q) × 2^exponent`. The exponent is the smallest that
//! fits the block's largest component in an i16, so a quiet block keeps
//! its full 16-bit resolution and a loud one never clips: the
//! quantization noise sits about 96 dB below the block's peak.

use num_complex::Complex;

/// Largest i16 magnitude a block's peak component is scaled to.
const FULL_SCALE: f32 = i16::MAX as f32;

/// Smallest exponent a block takes: 2^-64 keeps IF far below any
/// receiver's noise floor representable.
const MIN_EXPONENT: i8 = -64;

/// Largest exponent a block takes: 2^48 holds any finite IF the
/// channelizer produces.
const MAX_EXPONENT: i8 = 48;

/// Bytes of one stored IF sample: an i16 each for I and Q.
pub const BYTES_PER_SAMPLE: usize = 4;

/// One block of a channel's IF in block floating point.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IfBlock {
    /// Wideband sample index (the decoder's sample count) of the block's
    /// first IF sample.
    pub first_sample: u64,
    /// The receiver run (voice thread or control channel tuning) that
    /// produced the block; see [`Epoch`](super::ring::Epoch).
    pub epoch: u32,
    /// Power-of-two scale: a stored sample is `value × 2^exponent`.
    pub exponent: i8,
    /// The samples as (I, Q) pairs.
    pub samples: Vec<[i16; 2]>,
}

impl IfBlock {
    /// An empty block with room for `samples` IF samples.
    pub fn with_capacity(samples: usize) -> Self {
        Self {
            samples: Vec::with_capacity(samples),
            ..Self::default()
        }
    }

    /// Replace the block's contents with `samples`, starting at wideband
    /// sample `first_sample`, from receiver run `epoch`. Does not allocate
    /// when the block already has room.
    pub fn fill(&mut self, first_sample: u64, epoch: u32, samples: &[Complex<f32>]) {
        let peak = samples
            .iter()
            .flat_map(|sample| [sample.re, sample.im])
            .filter(|value| value.is_finite())
            .fold(0.0_f32, |peak, value| peak.max(value.abs()));
        self.first_sample = first_sample;
        self.epoch = epoch;
        self.exponent = exponent_for(peak);
        let scale = 2.0_f32.powi(-i32::from(self.exponent));
        self.samples.clear();
        self.samples.extend(
            samples
                .iter()
                .map(|sample| [quantize(sample.re * scale), quantize(sample.im * scale)]),
        );
    }

    /// Append the block's samples, rescaled to floating point, to `out`.
    pub fn decode_into(&self, out: &mut Vec<Complex<f32>>) {
        decode_samples(&self.samples, self.exponent, out);
    }

    /// Bytes of memory the block holds: its header and its sample
    /// storage.
    pub fn memory_bytes(&self) -> usize {
        block_memory_bytes(self.samples.capacity())
    }
}

/// Bytes of memory a block with room for `samples` IF samples holds,
/// its shared-pointer header included.
pub fn block_memory_bytes(samples: usize) -> usize {
    std::mem::size_of::<IfBlock>() + 2 * std::mem::size_of::<usize>() + samples * BYTES_PER_SAMPLE
}

/// Append `samples`, stored with scale `2^exponent`, to `out` as floating
/// point.
pub fn decode_samples(samples: &[[i16; 2]], exponent: i8, out: &mut Vec<Complex<f32>>) {
    let scale = 2.0_f32.powi(i32::from(exponent));
    out.extend(
        samples
            .iter()
            .map(|&[i, q]| Complex::new(f32::from(i) * scale, f32::from(q) * scale)),
    );
}

/// The smallest exponent `e` that puts `peak × 2^-e` at or below
/// [`FULL_SCALE`]; 0 for a silent block.
fn exponent_for(peak: f32) -> i8 {
    if peak <= 0.0 || !peak.is_finite() {
        return 0;
    }
    let exponent = (peak / FULL_SCALE).log2().ceil();
    // The clamp bounds the value, so the cast cannot wrap.
    exponent.clamp(f32::from(MIN_EXPONENT), f32::from(MAX_EXPONENT)) as i8
}

/// Round a scaled component to i16, saturating; non-finite values
/// become 0.
fn quantize(value: f32) -> i16 {
    if !value.is_finite() {
        return 0;
    }
    // The clamp keeps the value in range, so the cast cannot wrap.
    value
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(len: usize, amplitude: f32) -> Vec<Complex<f32>> {
        (0..len)
            .map(|n| Complex::from_polar(amplitude, n as f32 * 0.3))
            .collect()
    }

    #[test]
    fn a_block_round_trips_within_its_quantization_step() {
        for amplitude in [1e-6, 0.01, 1.0, 300.0] {
            let input = tone(109, amplitude);
            let mut block = IfBlock::with_capacity(input.len());
            block.fill(1234, 7, &input);
            let mut output = Vec::new();
            block.decode_into(&mut output);
            assert_eq!(output.len(), input.len());
            let step = 2.0_f32.powi(i32::from(block.exponent));
            for (a, b) in input.iter().zip(&output) {
                assert!((a - b).norm() <= step, "{a} vs {b}, step {step}");
            }
            // The peak uses the top of the i16 range: full resolution.
            let peak = block
                .samples
                .iter()
                .flat_map(|pair| pair.iter().map(|v| v.unsigned_abs()))
                .max()
                .unwrap();
            assert!(peak >= 16_384, "peak {peak} at amplitude {amplitude}");
            assert_eq!((block.first_sample, block.epoch), (1234, 7));
        }
    }

    #[test]
    fn silence_and_faults_store_as_zero() {
        let input = vec![
            Complex::new(0.0, 0.0),
            Complex::new(f32::NAN, f32::INFINITY),
        ];
        let mut block = IfBlock::default();
        block.fill(0, 0, &input);
        assert_eq!(block.exponent, 0);
        assert_eq!(block.samples, vec![[0, 0], [0, 0]]);
    }

    #[test]
    fn refilling_a_block_does_not_grow_it() {
        let input = tone(109, 0.5);
        let mut block = IfBlock::with_capacity(input.len());
        let capacity = block.samples.capacity();
        for start in 0..10 {
            block.fill(start, 0, &input);
        }
        assert_eq!(block.samples.capacity(), capacity);
        assert_eq!(block.memory_bytes(), block_memory_bytes(capacity));
    }
}
