//! Minimal WAV file writer for 8 kHz, 16-bit signed PCM, mono audio.
//!
//! Writes a placeholder header on creation, appends samples incrementally,
//! and patches the RIFF/data chunk sizes on [`WavWriter::finalize`]. The
//! file is one call (or one `p25 cc` run): its audio is leveled by one
//! [`Leveler`], one block behind, and the last block is written on
//! finalize.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use super::level::Leveler;

/// WAV file writer that streams 16-bit PCM samples incrementally.
pub struct WavWriter {
    writer: BufWriter<File>,
    /// Number of audio data bytes written (excluding header).
    data_bytes: u32,
    /// Levels the file's audio, holding one block back.
    leveler: Leveler,
    /// Reused buffer for one leveled block of samples.
    pcm: Vec<i16>,
}

/// Sample rate for IMBE decoded audio (8 kHz).
const SAMPLE_RATE: u32 = 8000;
/// Mono channel count.
const CHANNELS: u16 = 1;
/// Bits per sample (16-bit signed PCM).
const BITS_PER_SAMPLE: u16 = 16;
/// Size of the WAV header in bytes.
pub const HEADER_SIZE: u32 = 44;

impl WavWriter {
    /// Create a new WAV file at the given path.
    ///
    /// Writes a placeholder 44-byte header. Call [`finalize`](WavWriter::finalize)
    /// when done to patch the data sizes.
    pub fn create(path: &Path) -> std::io::Result<Self> {
        let file = File::create(path)?;
        let mut writer = BufWriter::new(file);
        write_header(&mut writer, 0)?;
        Ok(Self {
            writer,
            data_bytes: 0,
            leveler: Leveler::new(),
            pcm: Vec::new(),
        })
    }

    /// Write one block of raw vocoder output as 16-bit signed PCM.
    ///
    /// The block is leveled by the file's [`Leveler`] (fixed gain and a
    /// smooth look-ahead limiter), the same level `p25 trunk --serve`
    /// streams. It is written once the next block arrives, or on
    /// [`finalize`](WavWriter::finalize). Pass one vocoder frame (160
    /// samples, 20 ms) per call.
    pub fn write_samples(&mut self, samples: &[f32]) -> std::io::Result<()> {
        if self.leveler.push(samples, &mut self.pcm) {
            self.write_pcm()?;
        }
        Ok(())
    }

    /// Drop the block held for leveling, unwritten: for a call cut off
    /// when it is labelled encrypted.
    pub fn discard_held(&mut self) {
        self.leveler.discard();
    }

    /// Write the held block, then patch the header with the final sizes.
    pub fn finalize(mut self) -> std::io::Result<()> {
        if self.leveler.flush(&mut self.pcm) {
            self.write_pcm()?;
        }
        self.writer.flush()?;
        self.writer.seek(SeekFrom::Start(0))?;
        write_header(&mut self.writer, self.data_bytes)?;
        self.writer.flush()?;
        Ok(())
    }

    /// Append the leveled block in `pcm`.
    fn write_pcm(&mut self) -> std::io::Result<()> {
        for sample in &self.pcm {
            self.writer.write_all(&sample.to_le_bytes())?;
        }
        self.data_bytes += (self.pcm.len() as u32) * 2;
        Ok(())
    }
}

/// Write the 44-byte WAV header of an 8 kHz mono 16-bit file with the
/// given data size in bytes.
pub(crate) fn write_header(w: &mut impl Write, data_bytes: u32) -> std::io::Result<()> {
    let byte_rate = SAMPLE_RATE * u32::from(CHANNELS) * u32::from(BITS_PER_SAMPLE) / 8;
    let block_align = CHANNELS * BITS_PER_SAMPLE / 8;

    // RIFF chunk
    w.write_all(b"RIFF")?;
    w.write_all(&(data_bytes + HEADER_SIZE - 8).to_le_bytes())?;
    w.write_all(b"WAVE")?;

    // fmt sub-chunk
    w.write_all(b"fmt ")?;
    w.write_all(&16_u32.to_le_bytes())?; // PCM format chunk size
    w.write_all(&1_u16.to_le_bytes())?; // PCM format tag
    w.write_all(&CHANNELS.to_le_bytes())?;
    w.write_all(&SAMPLE_RATE.to_le_bytes())?;
    w.write_all(&byte_rate.to_le_bytes())?;
    w.write_all(&block_align.to_le_bytes())?;
    w.write_all(&BITS_PER_SAMPLE.to_le_bytes())?;

    // data sub-chunk
    w.write_all(b"data")?;
    w.write_all(&data_bytes.to_le_bytes())?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn creates_valid_wav_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wav");

        let writer = WavWriter::create(&path).unwrap();
        writer.finalize().unwrap();

        let mut data = Vec::new();
        File::open(&path).unwrap().read_to_end(&mut data).unwrap();

        assert_eq!(data.len(), 44, "empty WAV should be 44 bytes");
        assert_eq!(&data[0..4], b"RIFF");
        assert_eq!(&data[8..12], b"WAVE");
        assert_eq!(&data[12..16], b"fmt ");
        assert_eq!(&data[36..40], b"data");

        // Data size should be 0.
        let data_size = u32::from_le_bytes([data[40], data[41], data[42], data[43]]);
        assert_eq!(data_size, 0);

        // RIFF size should be 36 (44 - 8).
        let riff_size = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        assert_eq!(riff_size, 36);
    }

    #[test]
    fn writes_samples_and_patches_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wav");

        let mut writer = WavWriter::create(&path).unwrap();
        // Write 160 samples (one IMBE frame) with typical vocoder-range values.
        let samples: Vec<f32> = (0..160).map(|i| (i as f32 - 80.0) * 5.0).collect();
        writer.write_samples(&samples).unwrap();
        writer.finalize().unwrap();

        let mut data = Vec::new();
        File::open(&path).unwrap().read_to_end(&mut data).unwrap();

        // 44 header + 160 samples * 2 bytes = 364 bytes.
        assert_eq!(data.len(), 364);

        // Data chunk size = 320.
        let data_size = u32::from_le_bytes([data[40], data[41], data[42], data[43]]);
        assert_eq!(data_size, 320);

        // RIFF size = 364 - 8 = 356.
        let riff_size = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        assert_eq!(riff_size, 356);

        // Sample rate = 8000.
        let sample_rate = u32::from_le_bytes([data[24], data[25], data[26], data[27]]);
        assert_eq!(sample_rate, 8000);

        // Channels = 1.
        let channels = u16::from_le_bytes([data[22], data[23]]);
        assert_eq!(channels, 1);

        // Bits per sample = 16.
        let bits = u16::from_le_bytes([data[34], data[35]]);
        assert_eq!(bits, 16);
    }

    /// Write one block and read back its samples.
    fn round_trip(samples: &[f32]) -> Vec<i16> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wav");

        let mut writer = WavWriter::create(&path).unwrap();
        writer.write_samples(samples).unwrap();
        writer.finalize().unwrap();

        let mut data = Vec::new();
        File::open(&path).unwrap().read_to_end(&mut data).unwrap();
        data[HEADER_SIZE as usize..]
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
            .collect()
    }

    #[test]
    fn applies_the_shared_vocoder_level() {
        // Typical vocoder output (peak ~1000) gets the fixed +24 dB gain.
        assert_eq!(round_trip(&[1000.0, -500.0, 0.0]), [16_000, -8_000, 0]);
    }

    #[test]
    fn limits_loud_blocks_instead_of_clipping() {
        let samples = round_trip(&[50000.0, -50000.0, 25000.0]);
        let limit = crate::output::level::LIMIT_PEAK as i16;
        assert_eq!(samples, [limit, -limit, limit / 2]);
    }

    #[test]
    fn finalize_writes_the_held_block_and_discard_drops_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.wav");
        let mut writer = WavWriter::create(&path).unwrap();
        writer.write_samples(&[100.0; 160]).unwrap();
        writer.write_samples(&[100.0; 160]).unwrap();
        writer.discard_held();
        writer.finalize().unwrap();

        let size = std::fs::metadata(&path).unwrap().len();
        assert_eq!(size, u64::from(HEADER_SIZE) + 160 * 2, "first block only");
    }
}
