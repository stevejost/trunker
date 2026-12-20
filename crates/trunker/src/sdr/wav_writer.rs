//! Writer for 16-bit stereo IQ WAV files, the format [`super::wav_reader`]
//! reads and SDRconnect writes: I in the left channel, Q in the right.
//!
//! The file starts as plain RIFF with a 28-byte `JUNK` chunk reserved
//! where RF64 (EBU Tech 3306) puts its `ds64` chunk. When the RIFF size
//! would pass 4 GiB, the writer rewrites the header in place as RF64:
//! the magic becomes `RF64`, the `JUNK` chunk becomes `ds64` with the
//! 64-bit sizes, and the 32-bit sizes become `0xFFFFFFFF`. Either way the
//! samples start at byte 80, as in an SDRconnect RF64 file.
//!
//! The header is rewritten with the current sizes about once a second of
//! samples, so a file left unfinished by a crash is still readable up to
//! the last rewrite. Before the first one its data size is 0, which
//! [`super::wav_reader`] reads as "to the end of the file".

use std::io::{self, Seek, SeekFrom, Write};

use super::wav_reader::{
    BYTES_PER_SAMPLE, CHUNK_DATA, CHUNK_DS64, CHUNK_FMT, FMT_MIN_BYTES, FORM_WAVE, FORMAT_TAG_PCM,
    IQ_BITS_PER_SAMPLE, IQ_BLOCK_ALIGN, IQ_CHANNELS, MAGIC_RF64, MAGIC_RIFF, SIZE_IN_DS64,
};

/// Bytes of the header: RIFF header (12), `JUNK`/`ds64` (8 + 28),
/// `fmt ` (8 + 16) and the `data` chunk header (8).
pub const HEADER_BYTES: u64 = 80;

/// Largest RIFF size (file length less 8 bytes) a plain RIFF file can
/// declare; past it the file switches to RF64 (EBU Tech 3306 §2).
pub const RIFF_MAX_BYTES: u64 = u32::MAX as u64;

/// Chunk id of the reserved space that becomes `ds64` (EBU Tech 3306 §3.1).
const CHUNK_JUNK: &[u8; 4] = b"JUNK";
/// Body bytes of the `ds64` chunk: riffSize, dataSize and sampleCount
/// (u64 each) and a table length of 0 (u32) (EBU Tech 3306 §3.1).
const DS64_BODY_BYTES: u32 = 28;
/// Offset of the `ds64`/`JUNK` chunk body.
const DS64_BODY_OFFSET: usize = 20;
/// Offset of the `fmt ` chunk header.
const FMT_OFFSET: usize = 48;
/// Bytes of the `fmt ` chunk, its 8-byte header included.
const FMT_CHUNK_BYTES: usize = 8 + FMT_MIN_BYTES as usize;
/// Offset of the `data` chunk header.
const DATA_OFFSET: usize = 72;
/// The RIFF size counts every byte after its own 8-byte header.
const RIFF_SIZE_EXCLUDES: u64 = 8;

/// Seconds of samples between header rewrites, so that a file left by a
/// crash loses at most this much.
const HEADER_UPDATE_SECONDS: u64 = 1;

/// Writes 16-bit stereo IQ samples to a WAV file.
#[derive(Debug)]
pub struct IqWavWriter<W: Write + Seek> {
    out: W,
    sample_rate_hz: u32,
    /// Sample data bytes written.
    data_bytes: u64,
    /// Whether the header is RF64.
    rf64: bool,
    /// Largest RIFF size kept in plain RIFF, in bytes.
    rf64_threshold_bytes: u64,
    /// Data bytes between header rewrites.
    header_interval_bytes: u64,
    /// Data bytes written since the last header rewrite.
    bytes_since_header: u64,
}

impl<W: Write + Seek> IqWavWriter<W> {
    /// Start a WAV file at `sample_rate_hz` (complex samples per second)
    /// on `out`, writing its header. It switches to RF64 once the RIFF
    /// size would pass `rf64_threshold_bytes`: [`RIFF_MAX_BYTES`], or a
    /// small value in tests.
    pub fn with_rf64_threshold(
        out: W,
        sample_rate_hz: u32,
        rf64_threshold_bytes: u64,
    ) -> io::Result<Self> {
        let mut writer = Self {
            out,
            sample_rate_hz,
            data_bytes: 0,
            rf64: false,
            rf64_threshold_bytes,
            header_interval_bytes: HEADER_UPDATE_SECONDS
                * u64::from(sample_rate_hz)
                * BYTES_PER_SAMPLE as u64,
            bytes_since_header: 0,
        };
        writer.out.seek(SeekFrom::Start(0))?;
        writer.out.write_all(&header(sample_rate_hz, 0, false))?;
        Ok(writer)
    }

    /// Append interleaved little-endian 16-bit I/Q pairs.
    ///
    /// `data` must hold whole samples (4 bytes each). On an error the
    /// samples are not counted, and [`IqWavWriter::finish`] still writes
    /// a header for the ones before.
    pub fn write_iq(&mut self, data: &[u8]) -> io::Result<()> {
        if !data.len().is_multiple_of(BYTES_PER_SAMPLE) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "IQ data of {} bytes is not whole {BYTES_PER_SAMPLE}-byte samples",
                    data.len()
                ),
            ));
        }
        let len = data.len() as u64;
        if !self.rf64 && riff_size(self.data_bytes + len) > self.rf64_threshold_bytes {
            self.rf64 = true;
            self.rewrite_header()?;
        }
        self.out.write_all(data)?;
        self.data_bytes += len;
        self.bytes_since_header += len;
        if self.bytes_since_header >= self.header_interval_bytes {
            self.rewrite_header()?;
        }
        Ok(())
    }

    /// Sample data bytes written so far.
    pub fn data_bytes(&self) -> u64 {
        self.data_bytes
    }

    /// Write the final sizes into the header, flush, and return the output.
    pub fn finish(mut self) -> io::Result<W> {
        self.rewrite_header()?;
        self.out.flush()?;
        Ok(self.out)
    }

    /// Write the header with the current sizes, then return to the end
    /// of the samples.
    fn rewrite_header(&mut self) -> io::Result<()> {
        self.out.seek(SeekFrom::Start(0))?;
        self.out
            .write_all(&header(self.sample_rate_hz, self.data_bytes, self.rf64))?;
        self.out
            .seek(SeekFrom::Start(HEADER_BYTES + self.data_bytes))?;
        self.bytes_since_header = 0;
        Ok(())
    }
}

/// The RIFF size of a file holding `data_bytes` of samples.
fn riff_size(data_bytes: u64) -> u64 {
    HEADER_BYTES - RIFF_SIZE_EXCLUDES + data_bytes
}

/// The 80-byte header for `data_bytes` of samples at `sample_rate_hz`,
/// plain RIFF or `rf64`.
fn header(sample_rate_hz: u32, data_bytes: u64, rf64: bool) -> [u8; HEADER_BYTES as usize] {
    let mut out = [0u8; HEADER_BYTES as usize];
    let riff = riff_size(data_bytes);
    // In RIFF mode both sizes fit: the writer switches to RF64 before
    // the RIFF size passes u32::MAX.
    let (magic, riff32, data32, reserved_id) = if rf64 {
        (MAGIC_RF64, SIZE_IN_DS64, SIZE_IN_DS64, CHUNK_DS64)
    } else {
        let riff32 = u32::try_from(riff).unwrap_or(SIZE_IN_DS64);
        let data32 = u32::try_from(data_bytes).unwrap_or(SIZE_IN_DS64);
        (MAGIC_RIFF, riff32, data32, CHUNK_JUNK)
    };
    out[0..4].copy_from_slice(magic);
    out[4..8].copy_from_slice(&riff32.to_le_bytes());
    out[8..12].copy_from_slice(FORM_WAVE);
    out[12..16].copy_from_slice(reserved_id);
    out[16..20].copy_from_slice(&DS64_BODY_BYTES.to_le_bytes());
    if rf64 {
        let body = &mut out[DS64_BODY_OFFSET..];
        body[0..8].copy_from_slice(&riff.to_le_bytes());
        body[8..16].copy_from_slice(&data_bytes.to_le_bytes());
        let frames = data_bytes / BYTES_PER_SAMPLE as u64;
        body[16..24].copy_from_slice(&frames.to_le_bytes());
        // Bytes 24..28, the table length, stay 0.
    }
    out[FMT_OFFSET..FMT_OFFSET + FMT_CHUNK_BYTES].copy_from_slice(&fmt_chunk(sample_rate_hz));
    out[DATA_OFFSET..DATA_OFFSET + 4].copy_from_slice(CHUNK_DATA);
    out[DATA_OFFSET + 4..DATA_OFFSET + 8].copy_from_slice(&data32.to_le_bytes());
    out
}

/// The `fmt ` chunk, header included, for 16-bit stereo PCM.
fn fmt_chunk(sample_rate_hz: u32) -> [u8; FMT_CHUNK_BYTES] {
    let byte_rate = sample_rate_hz.saturating_mul(u32::from(IQ_BLOCK_ALIGN));
    let mut out = [0u8; FMT_CHUNK_BYTES];
    out[0..4].copy_from_slice(CHUNK_FMT);
    out[4..8].copy_from_slice(&FMT_MIN_BYTES.to_le_bytes());
    out[8..10].copy_from_slice(&FORMAT_TAG_PCM.to_le_bytes());
    out[10..12].copy_from_slice(&IQ_CHANNELS.to_le_bytes());
    out[12..16].copy_from_slice(&sample_rate_hz.to_le_bytes());
    out[16..20].copy_from_slice(&byte_rate.to_le_bytes());
    out[20..22].copy_from_slice(&IQ_BLOCK_ALIGN.to_le_bytes());
    out[22..24].copy_from_slice(&IQ_BITS_PER_SAMPLE.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdr::wav_reader::WavIqReader;
    use num_complex::Complex;
    use std::io::Cursor;

    /// Sample rate of the test files, in hertz.
    const RATE: u32 = 6_000_000;

    fn new_writer<W: Write + Seek>(out: W, sample_rate_hz: u32) -> IqWavWriter<W> {
        IqWavWriter::with_rf64_threshold(out, sample_rate_hz, RIFF_MAX_BYTES).unwrap()
    }

    fn iq_bytes(samples: &[(i16, i16)]) -> Vec<u8> {
        samples
            .iter()
            .flat_map(|&(i, q)| [i.to_le_bytes(), q.to_le_bytes()].concat())
            .collect()
    }

    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    fn u64_at(bytes: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
    }

    /// Read `bytes` back through the WAV reader.
    fn read_back(bytes: &[u8]) -> (u32, Vec<Complex<f32>>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("back.wav");
        std::fs::write(&path, bytes).unwrap();
        let reader = WavIqReader::open(&path).unwrap();
        (reader.sample_rate(), reader.collect())
    }

    fn expected(samples: &[(i16, i16)]) -> Vec<Complex<f32>> {
        samples
            .iter()
            .map(|&(i, q)| Complex::new(f32::from(i) / 32768.0, f32::from(q) / 32768.0))
            .collect()
    }

    #[test]
    fn riff_header_is_finalised_and_reads_back() {
        let samples = [(1, -1), (i16::MAX, i16::MIN), (300, -300)];
        let mut writer = new_writer(Cursor::new(Vec::new()), RATE);
        writer.write_iq(&iq_bytes(&samples)).unwrap();
        assert_eq!(writer.data_bytes(), 12);
        let bytes = writer.finish().unwrap().into_inner();
        assert_eq!(bytes.len(), 92);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(u32_at(&bytes, 4), 84, "RIFF size is the file less 8 bytes");
        assert_eq!(&bytes[12..16], b"JUNK");
        assert_eq!(&bytes[72..76], b"data");
        assert_eq!(u32_at(&bytes, 76), 12);
        assert_eq!(u32_at(&bytes, 60), RATE);
        assert_eq!(u32_at(&bytes, 64), RATE * 4, "byte rate");
        let (rate, got) = read_back(&bytes);
        assert_eq!(rate, RATE);
        assert_eq!(got, expected(&samples));
    }

    #[test]
    fn switches_to_rf64_past_the_threshold() {
        // A threshold of 72 + 8 bytes: the third sample crosses it.
        let threshold = riff_size(8);
        let mut writer =
            IqWavWriter::with_rf64_threshold(Cursor::new(Vec::new()), RATE, threshold).unwrap();
        let samples = [(1, 2), (3, 4), (5, 6), (7, 8)];
        writer.write_iq(&iq_bytes(&samples[..2])).unwrap();
        assert!(!writer.rf64, "exactly at the threshold stays RIFF");
        writer.write_iq(&iq_bytes(&samples[2..])).unwrap();
        assert!(writer.rf64);
        let bytes = writer.finish().unwrap().into_inner();
        assert_eq!(&bytes[0..4], b"RF64");
        assert_eq!(u32_at(&bytes, 4), 0xFFFF_FFFF);
        assert_eq!(&bytes[12..16], b"ds64");
        assert_eq!(u32_at(&bytes, 16), 28);
        assert_eq!(u64_at(&bytes, 20), bytes.len() as u64 - 8, "ds64 riffSize");
        assert_eq!(u64_at(&bytes, 28), 16, "ds64 dataSize");
        assert_eq!(u64_at(&bytes, 36), 4, "ds64 sampleCount");
        assert_eq!(u32_at(&bytes, 76), 0xFFFF_FFFF);
        let (_, got) = read_back(&bytes);
        assert_eq!(got, expected(&samples));
    }

    #[test]
    fn unfinished_file_reads_to_its_end_before_the_first_rewrite() {
        let samples = [(10, 20), (30, 40)];
        let mut writer = new_writer(Cursor::new(Vec::new()), RATE);
        writer.write_iq(&iq_bytes(&samples)).unwrap();
        // A crash: the writer is dropped without finish.
        let bytes = writer.out.into_inner();
        assert_eq!(u32_at(&bytes, 76), 0, "data size not yet written");
        let (_, got) = read_back(&bytes);
        assert_eq!(got, expected(&samples));
    }

    #[test]
    fn header_is_rewritten_every_second_of_samples() {
        // 2 samples per second: the header follows every 8 bytes.
        let mut writer = new_writer(Cursor::new(Vec::new()), 2);
        writer.write_iq(&iq_bytes(&[(1, 1), (2, 2)])).unwrap();
        writer.write_iq(&iq_bytes(&[(3, 3)])).unwrap();
        // A crash after the second write: the header has the first second.
        let bytes = writer.out.get_ref().clone();
        assert_eq!(u32_at(&bytes, 76), 8);
        assert_eq!(read_back(&bytes).1, expected(&[(1, 1), (2, 2)]));
        writer.write_iq(&iq_bytes(&[(4, 4)])).unwrap();
        assert_eq!(writer.out.position(), HEADER_BYTES + 16, "back at the end");
    }

    #[test]
    fn an_unfinished_rf64_file_reads_to_its_last_rewrite() {
        // 2 samples per second, and RF64 from the third sample on.
        let mut writer =
            IqWavWriter::with_rf64_threshold(Cursor::new(Vec::new()), 2, riff_size(8)).unwrap();
        writer.write_iq(&iq_bytes(&[(1, 1), (2, 2)])).unwrap();
        writer.write_iq(&iq_bytes(&[(3, 3), (4, 4)])).unwrap();
        writer.write_iq(&iq_bytes(&[(5, 5)])).unwrap();
        // A crash: the last rewrite holds four samples.
        let bytes = writer.out.into_inner();
        assert_eq!(&bytes[0..4], b"RF64");
        assert_eq!(u64_at(&bytes, 28), 16, "ds64 dataSize at the last rewrite");
        assert_eq!(
            read_back(&bytes).1,
            expected(&[(1, 1), (2, 2), (3, 3), (4, 4)])
        );
    }

    #[test]
    fn partial_samples_are_rejected() {
        let mut writer = new_writer(Cursor::new(Vec::new()), RATE);
        let err = writer.write_iq(&[0; 6]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("6 bytes"), "{err}");
        assert_eq!(writer.data_bytes(), 0);
    }

    /// A writer that fails every write after its first `allowed` bytes,
    /// like a full disk, but can still overwrite what it holds.
    struct FullDisk {
        inner: Cursor<Vec<u8>>,
        allowed: u64,
    }

    impl Write for FullDisk {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let end = self.inner.position() + buf.len() as u64;
            if end > self.allowed {
                return Err(io::Error::new(io::ErrorKind::StorageFull, "disk full"));
            }
            self.inner.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for FullDisk {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.inner.seek(to)
        }
    }

    #[test]
    fn a_failed_write_is_not_counted_and_the_header_still_finishes() {
        let disk = FullDisk {
            inner: Cursor::new(Vec::new()),
            allowed: HEADER_BYTES + 8,
        };
        let mut writer = new_writer(disk, RATE);
        writer.write_iq(&iq_bytes(&[(1, 1), (2, 2)])).unwrap();
        let err = writer.write_iq(&iq_bytes(&[(3, 3)])).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(writer.data_bytes(), 8);
        let bytes = writer.finish().unwrap().inner.into_inner();
        assert_eq!(u32_at(&bytes, 76), 8);
        assert_eq!(read_back(&bytes).1, expected(&[(1, 1), (2, 2)]));
    }
}
