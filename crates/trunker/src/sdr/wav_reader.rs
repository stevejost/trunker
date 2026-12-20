//! Reader for 16-bit stereo IQ WAV files (RIFF, RF64 and BW64).
//!
//! SDR apps such as SDRconnect record IQ as a WAV file: two 16-bit PCM
//! channels, I in the left (first) channel and Q in the right, at the
//! capture sample rate. Recordings over 4 GiB use RF64, where the 32-bit
//! sizes are `0xFFFFFFFF` and the real sizes live in a `ds64` chunk.
//!
//! SDRconnect's size fields cannot be fully trusted: one RIFF recording
//! declares a `data` chunk 36 bytes longer than the file, and its RF64
//! `ds64` sample count is half the real one. The reader therefore uses
//! only the data size, clamps it to the bytes the file really holds, and
//! never reads past the `data` chunk.
//!
//! Each 16-bit value `v` becomes `v / 32768.0`, so full scale is 1.0 and
//! the samples match a CF32 conversion bit for bit.

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use num_complex::Complex;

use super::error::{SdrError, WavError};
use super::iq_sidecar::{read_center_frequency, read_passband, sidecar_path};
use super::passband::Passband;

/// RIFF magic: a WAV file under 4 GiB.
pub(super) const MAGIC_RIFF: &[u8; 4] = b"RIFF";
/// RF64 magic (EBU Tech 3306): a WAV file whose sizes are in `ds64`.
pub(super) const MAGIC_RF64: &[u8; 4] = b"RF64";
/// BW64 magic (ITU-R BS.2088): the same layout as RF64.
const MAGIC_BW64: &[u8; 4] = b"BW64";
/// Form type at bytes 8..12 of every WAV file.
pub(super) const FORM_WAVE: &[u8; 4] = b"WAVE";

/// Chunk ids the reader acts on; every other chunk is skipped.
pub(super) const CHUNK_DS64: &[u8; 4] = b"ds64";
/// Format chunk id (note the trailing space).
pub(super) const CHUNK_FMT: &[u8; 4] = b"fmt ";
/// Sample data chunk id.
pub(super) const CHUNK_DATA: &[u8; 4] = b"data";

/// Bytes in the RIFF header: magic, size and form type.
const RIFF_HEADER_BYTES: usize = 12;
/// Bytes in a chunk header: a 4-byte id and a u32 little-endian size.
const CHUNK_HEADER_BYTES: usize = 8;
/// Bytes of a `ds64` chunk that are read: riffSize and dataSize (u64 each).
const DS64_MIN_BYTES: u32 = 16;
/// Bytes of a `fmt ` chunk that every format has.
pub(super) const FMT_MIN_BYTES: u32 = 16;
/// Bytes of a `fmt ` chunk with `WAVE_FORMAT_EXTENSIBLE` fields.
const FMT_EXTENSIBLE_BYTES: u32 = 40;
/// Bytes of the `fmt ` chunk the reader looks at.
const FMT_READ_BYTES: usize = 40;
/// Offset of the SubFormat GUID inside an extensible `fmt ` chunk.
const FMT_SUBFORMAT_OFFSET: usize = 24;

/// A 32-bit chunk size meaning "see `ds64`" (RF64) or "unknown" (RIFF).
pub(super) const SIZE_IN_DS64: u32 = 0xFFFF_FFFF;

/// `wFormatTag` for integer PCM.
pub(super) const FORMAT_TAG_PCM: u16 = 0x0001;
/// `wFormatTag` for `WAVE_FORMAT_EXTENSIBLE`.
const FORMAT_TAG_EXTENSIBLE: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_PCM`, 00000001-0000-0010-8000-00AA00389B71, in
/// its on-disk byte order.
const SUBFORMAT_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// Channels in an IQ WAV: I (left) and Q (right).
pub(super) const IQ_CHANNELS: u16 = 2;
/// Bits per channel value.
pub(super) const IQ_BITS_PER_SAMPLE: u16 = 16;
/// Bytes per complex sample: two 16-bit values.
pub(super) const IQ_BLOCK_ALIGN: u16 = 4;
/// Bytes per complex sample, as a buffer size.
pub(super) const BYTES_PER_SAMPLE: usize = IQ_BLOCK_ALIGN as usize;

/// Divisor that maps a 16-bit value to [-1.0, 1.0). A power of two, so
/// the conversion is exact.
pub(super) const I16_FULL_SCALE: f32 = 32768.0;

/// Complex samples converted per file read (256 KiB of WAV data).
const BUFFER_SAMPLES: usize = 65_536;

/// Where the IQ samples are in a WAV file, and at what rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WavLayout {
    /// Sample rate from the `fmt ` chunk, in hertz (complex samples/s).
    sample_rate: u32,
    /// Byte offset of the first sample.
    data_offset: u64,
    /// Bytes of sample data to read: a whole number of samples that the
    /// file really holds.
    data_bytes: u64,
}

/// What the chunk walk found before the `data` chunk.
#[derive(Debug, Default)]
struct HeaderState {
    /// `dataSize` from the `ds64` chunk, in bytes.
    ds64_data_bytes: Option<u64>,
    /// Sample rate from the `fmt ` chunk, in hertz.
    sample_rate: Option<u32>,
}

/// Whether `header` (the first 12 bytes of a file) starts a WAV file.
fn has_wav_magic(header: &[u8]) -> bool {
    let Some(header) = header.get(..RIFF_HEADER_BYTES) else {
        return false;
    };
    let magic = &header[..4];
    let wave_magic = [MAGIC_RIFF, MAGIC_RF64, MAGIC_BW64]
        .iter()
        .any(|m| magic == m.as_slice());
    wave_magic && &header[8..12] == FORM_WAVE
}

/// Whether the file at `path` is a WAV file (RIFF, RF64 or BW64).
///
/// A file shorter than the 12-byte RIFF header is not a WAV file, and
/// neither is a FIFO, pipe or device: the WAV reader must seek, and
/// reading a header here would consume the start of the stream (#131).
pub fn is_wav_file(path: &Path) -> Result<bool, SdrError> {
    if std::fs::metadata(path).is_ok_and(|metadata| !metadata.is_file()) {
        return Ok(false);
    }
    let mut file = open(path)?;
    let mut header = [0u8; RIFF_HEADER_BYTES];
    match file.read_exact(&mut header) {
        Ok(()) => Ok(has_wav_magic(&header)),
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(SdrError::Read(err)),
    }
}

/// Centre frequency in hertz from a file name such as
/// `SDRconnect_IQ_20261217_101353_852453125HZ.wav`.
///
/// The last `_`-separated part of the name (without extension) must be
/// digits followed by `Hz` in any case. Anything else, such as `852kHz`
/// or a zero, gives `None`.
pub fn center_frequency_from_filename(path: &Path) -> Option<u64> {
    let stem = path.file_stem()?.to_str()?;
    let token = stem.rsplit('_').next()?;
    let split = token.len().checked_sub(2)?;
    let (digits, unit) = (token.get(..split)?, token.get(split..)?);
    if !unit.eq_ignore_ascii_case("hz") || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|&hz| hz > 0)
}

/// The centre frequency in hertz of the IQ file at `path`: from its
/// `--record-iq` sidecar (`<path>.json`, #144), else from a `_<digits>HZ`
/// file name ([`center_frequency_from_filename`]), else `None`.
///
/// When both are present they must agree, or this fails with
/// [`SdrError::CenterFrequencyConflict`]. A sidecar that exists but
/// cannot be read fails with [`SdrError::Sidecar`].
pub fn capture_center_frequency(path: &Path) -> Result<Option<u64>, SdrError> {
    let from_name = center_frequency_from_filename(path);
    let from_sidecar = read_center_frequency(path).map_err(|source| SdrError::Sidecar {
        path: sidecar_path(path),
        source,
    })?;
    match (from_name, from_sidecar) {
        (Some(file_name_hz), Some(sidecar_hz)) if file_name_hz != sidecar_hz => {
            Err(SdrError::CenterFrequencyConflict {
                path: path.to_path_buf(),
                file_name_hz,
                sidecar_hz,
            })
        }
        (from_name, from_sidecar) => Ok(from_sidecar.or(from_name)),
    }
}

/// Read the WAV header and find the sample data.
///
/// `file_len` is the length of the whole file in bytes; the data size is
/// clamped to what the file holds.
fn read_layout<R: Read + Seek>(reader: &mut R, file_len: u64) -> Result<WavLayout, WavError> {
    let mut riff = [0u8; RIFF_HEADER_BYTES];
    read_header_bytes(reader, &mut riff, 0)?;
    if !has_wav_magic(&riff) {
        return Err(WavError::BadMagic {
            found: riff.escape_ascii().to_string(),
        });
    }
    let rf64 = &riff[..4] != MAGIC_RIFF;
    let mut state = HeaderState::default();
    let mut offset = RIFF_HEADER_BYTES as u64;
    loop {
        let mut header = [0u8; CHUNK_HEADER_BYTES];
        read_header_bytes(reader, &mut header, offset)?;
        let id = [header[0], header[1], header[2], header[3]];
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        let body = offset + CHUNK_HEADER_BYTES as u64;
        if &id == CHUNK_DATA {
            let sample_rate = state
                .sample_rate
                .ok_or(WavError::DataBeforeFormat { offset })?;
            let declared = declared_data_bytes(size, rf64, state.ds64_data_bytes)?;
            let available = file_len.saturating_sub(body);
            return Ok(WavLayout {
                sample_rate,
                data_offset: body,
                data_bytes: usable_data_bytes(declared, available),
            });
        }
        read_chunk(reader, &id, size, body, &mut state)?;
        offset = body + u64::from(size) + u64::from(size & 1);
        reader.seek(SeekFrom::Start(offset))?;
    }
}

/// Read a chunk the reader needs (`ds64`, `fmt `) into `state`; leave
/// any other chunk for the caller to skip.
fn read_chunk<R: Read>(
    reader: &mut R,
    id: &[u8; 4],
    size: u32,
    body: u64,
    state: &mut HeaderState,
) -> Result<(), WavError> {
    if id == CHUNK_DS64 {
        require_size(id, size, DS64_MIN_BYTES)?;
        let mut sizes = [0u8; DS64_MIN_BYTES as usize];
        read_header_bytes(reader, &mut sizes, body)?;
        // Bytes 0..8 are riffSize (unused); 8..16 are dataSize.
        let mut data_bytes = [0u8; 8];
        data_bytes.copy_from_slice(&sizes[8..16]);
        state.ds64_data_bytes = Some(u64::from_le_bytes(data_bytes));
    } else if id == CHUNK_FMT {
        require_size(id, size, FMT_MIN_BYTES)?;
        let mut fmt = [0u8; FMT_READ_BYTES];
        let len = (size as usize).min(FMT_READ_BYTES);
        read_header_bytes(reader, &mut fmt[..len], body)?;
        state.sample_rate = Some(parse_format(&fmt[..len])?);
    }
    Ok(())
}

/// Fail with [`WavError::ChunkTooShort`] when a chunk is under `min` bytes.
fn require_size(id: &[u8; 4], size: u32, min: u32) -> Result<(), WavError> {
    if size < min {
        return Err(WavError::ChunkTooShort {
            id: id.escape_ascii().to_string(),
            size,
            min,
        });
    }
    Ok(())
}

/// Check a `fmt ` chunk body (16 to 40 bytes) for 16-bit stereo PCM, and
/// return its sample rate in hertz.
fn parse_format(fmt: &[u8]) -> Result<u32, WavError> {
    let u16_at = |at: usize| u16::from_le_bytes([fmt[at], fmt[at + 1]]);
    let tag = u16_at(0);
    let channels = u16_at(2);
    let sample_rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
    let block_align = u16_at(12);
    let bits = u16_at(14);
    let pcm = match tag {
        FORMAT_TAG_PCM => true,
        FORMAT_TAG_EXTENSIBLE => {
            fmt.len() >= FMT_EXTENSIBLE_BYTES as usize
                && fmt[FMT_SUBFORMAT_OFFSET..FMT_SUBFORMAT_OFFSET + 16] == SUBFORMAT_PCM
        }
        _ => false,
    };
    let iq = channels == IQ_CHANNELS && bits == IQ_BITS_PER_SAMPLE && block_align == IQ_BLOCK_ALIGN;
    if !pcm || !iq || sample_rate == 0 {
        return Err(WavError::UnsupportedFormat {
            tag,
            channels,
            bits,
            sample_rate,
        });
    }
    Ok(sample_rate)
}

/// The data size the header declares, in bytes.
///
/// RF64 and BW64 put it in `ds64` when the 32-bit size is `0xFFFFFFFF`.
/// In plain RIFF a size of 0 or `0xFFFFFFFF` means the recording was not
/// finished, so the data runs to the end of the file (`u64::MAX` here,
/// clamped later).
fn declared_data_bytes(size: u32, rf64: bool, ds64: Option<u64>) -> Result<u64, WavError> {
    match (rf64, size) {
        (true, SIZE_IN_DS64) => ds64.ok_or(WavError::MissingDs64),
        (false, 0 | SIZE_IN_DS64) => {
            tracing::info!(
                size,
                "WAV data size is unset; reading to the end of the file"
            );
            Ok(u64::MAX)
        }
        _ => Ok(u64::from(size)),
    }
}

/// Clamp the declared data size to the `available` bytes after the data
/// chunk header, and round it down to whole samples.
fn usable_data_bytes(declared: u64, available: u64) -> u64 {
    let mut bytes = declared;
    if bytes > available {
        if declared != u64::MAX {
            tracing::info!(
                declared,
                available,
                "WAV data size runs past the end of the file; reading what is there"
            );
        }
        bytes = available;
    }
    let partial = bytes % BYTES_PER_SAMPLE as u64;
    if partial != 0 {
        tracing::warn!(
            partial,
            "WAV data ends with a partial sample; ignoring its {partial} bytes"
        );
    }
    bytes - partial
}

/// `read_exact`, but a short read is a truncated header at `offset`.
fn read_header_bytes<R: Read>(reader: &mut R, buf: &mut [u8], offset: u64) -> Result<(), WavError> {
    reader.read_exact(buf).map_err(|err| match err.kind() {
        ErrorKind::UnexpectedEof => WavError::Truncated { offset },
        _ => WavError::Io(err),
    })
}

/// Open a file, naming it in the error.
fn open(path: &Path) -> Result<File, SdrError> {
    File::open(path).map_err(|source| SdrError::OpenFile {
        path: path.to_path_buf(),
        source,
    })
}

/// A buffered reader for 16-bit stereo IQ WAV files.
///
/// Yields `Complex<f32>` samples via the `Iterator` trait, I from the
/// left channel and Q from the right, scaled by 1/32768.
#[derive(Debug)]
pub struct WavIqReader {
    file: File,
    layout: WavLayout,
    /// Sample data bytes not yet read.
    remaining_bytes: u64,
    /// Raw file bytes, reused for every read.
    raw: Vec<u8>,
    buffer: Vec<Complex<f32>>,
    position: usize,
    /// The analog passband from a `--record-iq` sidecar, if any.
    recorded_passband: Option<Passband>,
}

impl WavIqReader {
    /// Open a WAV file and read its header.
    pub fn open(path: &Path) -> Result<Self, SdrError> {
        let mut file = open(path)?;
        let file_len = file.metadata()?.len();
        let wav_error = |source| SdrError::Wav {
            path: path.to_path_buf(),
            source,
        };
        let layout = read_layout(&mut file, file_len).map_err(wav_error)?;
        file.seek(SeekFrom::Start(layout.data_offset))?;
        tracing::info!(
            sample_rate = layout.sample_rate,
            data_offset = layout.data_offset,
            seconds = layout.data_bytes as f64
                / (BYTES_PER_SAMPLE as f64 * f64::from(layout.sample_rate)),
            "reading 16-bit IQ WAV"
        );
        Ok(Self {
            file,
            layout,
            remaining_bytes: layout.data_bytes,
            raw: vec![0u8; BUFFER_SAMPLES * BYTES_PER_SAMPLE],
            buffer: Vec::with_capacity(BUFFER_SAMPLES),
            position: 0,
            recorded_passband: read_passband(path),
        })
    }

    /// The analog passband the live decode used, from the file's
    /// `--record-iq` sidecar; `None` without one (e.g. SDRconnect files).
    pub fn recorded_passband(&self) -> Option<Passband> {
        self.recorded_passband
    }

    /// Return the sample rate from the WAV header, in hertz.
    pub fn sample_rate(&self) -> u32 {
        self.layout.sample_rate
    }

    /// Read and convert the next chunk of samples into the buffer.
    ///
    /// Returns the number of samples read, or 0 at the end of the data.
    fn fill_buffer(&mut self) -> Result<usize, SdrError> {
        let len = usize::try_from(self.remaining_bytes)
            .unwrap_or(usize::MAX)
            .min(self.raw.len());
        let raw = &mut self.raw[..len];
        self.file.read_exact(raw)?;
        self.remaining_bytes -= len as u64;
        self.buffer.clear();
        self.buffer
            .extend(raw.chunks_exact(BYTES_PER_SAMPLE).map(|sample| {
                let i = i16::from_le_bytes([sample[0], sample[1]]);
                let q = i16::from_le_bytes([sample[2], sample[3]]);
                Complex::new(f32::from(i) / I16_FULL_SCALE, f32::from(q) / I16_FULL_SCALE)
            }));
        self.position = 0;
        Ok(self.buffer.len())
    }
}

impl Iterator for WavIqReader {
    type Item = Complex<f32>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.position >= self.buffer.len() {
            match self.fill_buffer() {
                Ok(0) => return None,
                Ok(_) => {}
                Err(e) => {
                    tracing::error!("IQ read error: {e}");
                    return None;
                }
            }
        }
        let sample = self.buffer[self.position];
        self.position += 1;
        Some(sample)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    /// Sample rate used by the hand-built headers, in hertz.
    const RATE: u32 = 6_000_000;

    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        if body.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    fn fmt_body(tag: u16, channels: u16, bits: u16) -> Vec<u8> {
        let block_align = channels * bits / 8;
        let mut body = Vec::new();
        body.extend_from_slice(&tag.to_le_bytes());
        body.extend_from_slice(&channels.to_le_bytes());
        body.extend_from_slice(&RATE.to_le_bytes());
        body.extend_from_slice(&(RATE * u32::from(block_align)).to_le_bytes());
        body.extend_from_slice(&block_align.to_le_bytes());
        body.extend_from_slice(&bits.to_le_bytes());
        body
    }

    fn pcm_fmt() -> Vec<u8> {
        chunk(CHUNK_FMT, &fmt_body(FORMAT_TAG_PCM, 2, 16))
    }

    fn iq_bytes(samples: &[(i16, i16)]) -> Vec<u8> {
        samples
            .iter()
            .flat_map(|&(i, q)| [i.to_le_bytes(), q.to_le_bytes()].concat())
            .collect()
    }

    /// A RIFF file: header, the given chunks, then a `data` chunk with
    /// `declared` as its size and `data` as its bytes.
    fn riff(magic: &[u8; 4], chunks: &[Vec<u8>], declared: u32, data: &[u8]) -> Vec<u8> {
        let mut out = magic.to_vec();
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(FORM_WAVE);
        for c in chunks {
            out.extend_from_slice(c);
        }
        out.extend_from_slice(CHUNK_DATA);
        out.extend_from_slice(&declared.to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    fn layout_of(bytes: &[u8]) -> Result<WavLayout, WavError> {
        read_layout(&mut Cursor::new(bytes), bytes.len() as u64)
    }

    fn write_temp(bytes: &[u8], name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
        (dir, path)
    }

    #[test]
    fn plain_riff_layout() {
        let data = iq_bytes(&[(1, 2), (3, 4)]);
        let bytes = riff(MAGIC_RIFF, &[pcm_fmt()], data.len() as u32, &data);
        let layout = layout_of(&bytes).unwrap();
        assert_eq!(layout.sample_rate, RATE);
        assert_eq!(layout.data_offset, 44);
        assert_eq!(layout.data_bytes, 8);
    }

    #[test]
    fn rf64_takes_data_size_from_ds64() {
        let data = iq_bytes(&[(1, 2), (3, 4), (5, 6)]);
        let mut ds64 = Vec::new();
        ds64.extend_from_slice(&999u64.to_le_bytes()); // riffSize: wrong, ignored
        ds64.extend_from_slice(&8u64.to_le_bytes()); // dataSize: 2 samples
        ds64.extend_from_slice(&1u64.to_le_bytes()); // sampleCount: wrong, ignored
        ds64.extend_from_slice(&0u32.to_le_bytes()); // table length
        let chunks = [chunk(CHUNK_DS64, &ds64), pcm_fmt()];
        let bytes = riff(MAGIC_RF64, &chunks, SIZE_IN_DS64, &data);
        let layout = layout_of(&bytes).unwrap();
        assert_eq!(layout.data_offset, 80, "same offset as the SDRconnect file");
        assert_eq!(layout.data_bytes, 8);
    }

    /// A `ds64` chunk body with `data_bytes` as its dataSize.
    fn ds64_body(data_bytes: u64) -> Vec<u8> {
        let mut body = 0u64.to_le_bytes().to_vec(); // riffSize: ignored
        body.extend_from_slice(&data_bytes.to_le_bytes());
        body
    }

    #[test]
    fn rf64_ds64_size_past_end_of_file_is_clamped() {
        // SDRconnect's ds64 can declare more data than the file holds.
        let data = iq_bytes(&[(1, 2), (3, 4)]);
        let chunks = [chunk(CHUNK_DS64, &ds64_body(1 << 40)), pcm_fmt()];
        let bytes = riff(MAGIC_RF64, &chunks, SIZE_IN_DS64, &data);
        assert_eq!(layout_of(&bytes).unwrap().data_bytes, 8);
    }

    #[test]
    fn short_ds64_chunk_is_rejected() {
        let chunks = [chunk(CHUNK_DS64, &[0; 8]), pcm_fmt()];
        let bytes = riff(MAGIC_RF64, &chunks, SIZE_IN_DS64, &[0; 4]);
        match layout_of(&bytes) {
            Err(WavError::ChunkTooShort { id, size, min }) => {
                assert_eq!((id.as_str(), size, min), ("ds64", 8, DS64_MIN_BYTES));
            }
            other => panic!("short ds64: {other:?}"),
        }
    }

    #[test]
    fn zero_sample_rate_is_rejected() {
        let mut body = fmt_body(FORMAT_TAG_PCM, 2, 16);
        body[4..8].copy_from_slice(&0u32.to_le_bytes());
        let bytes = riff(MAGIC_RIFF, &[chunk(CHUNK_FMT, &body)], 4, &[0; 4]);
        assert!(matches!(
            layout_of(&bytes),
            Err(WavError::UnsupportedFormat { sample_rate: 0, .. })
        ));
    }

    #[test]
    fn block_align_mismatch_is_rejected() {
        // Otherwise valid 2-channel 16-bit PCM, but 8 bytes per sample.
        let mut body = fmt_body(FORMAT_TAG_PCM, 2, 16);
        body[12..14].copy_from_slice(&8u16.to_le_bytes());
        let bytes = riff(MAGIC_RIFF, &[chunk(CHUNK_FMT, &body)], 4, &[0; 4]);
        assert!(matches!(
            layout_of(&bytes),
            Err(WavError::UnsupportedFormat {
                channels: 2,
                bits: 16,
                ..
            })
        ));
    }

    #[test]
    fn rf64_without_ds64_is_an_error() {
        let bytes = riff(MAGIC_BW64, &[pcm_fmt()], SIZE_IN_DS64, &[0; 8]);
        assert!(matches!(layout_of(&bytes), Err(WavError::MissingDs64)));
    }

    #[test]
    fn junk_and_odd_chunks_are_skipped() {
        let chunks = [
            chunk(b"JUNK", &[0; 28]),
            chunk(b"LIST", &[7; 5]), // odd size: one pad byte follows
            pcm_fmt(),
        ];
        let bytes = riff(MAGIC_RIFF, &chunks, 4, &iq_bytes(&[(9, 9)]));
        let layout = layout_of(&bytes).unwrap();
        assert_eq!(layout.data_offset, 12 + 36 + 14 + 24 + 8);
        assert_eq!(layout.data_bytes, 4);
    }

    #[test]
    fn data_size_past_end_of_file_is_clamped() {
        // SDRconnect RUSH1M declares 36 bytes more than the file holds.
        let data = iq_bytes(&[(1, 1), (2, 2)]);
        let bytes = riff(MAGIC_RIFF, &[pcm_fmt()], 8 + 36, &data);
        assert_eq!(layout_of(&bytes).unwrap().data_bytes, 8);
    }

    #[test]
    fn unset_riff_data_size_reads_to_end_of_file() {
        let data = iq_bytes(&[(1, 1), (2, 2), (3, 3)]);
        for declared in [0, SIZE_IN_DS64] {
            let bytes = riff(MAGIC_RIFF, &[pcm_fmt()], declared, &data);
            assert_eq!(layout_of(&bytes).unwrap().data_bytes, 12, "{declared:#x}");
        }
    }

    #[test]
    fn partial_trailing_sample_is_dropped() {
        let mut data = iq_bytes(&[(1, 1)]);
        data.extend_from_slice(&[5, 6, 7]);
        let bytes = riff(MAGIC_RIFF, &[pcm_fmt()], data.len() as u32, &data);
        assert_eq!(layout_of(&bytes).unwrap().data_bytes, 4);
    }

    #[test]
    fn bad_magic_is_rejected() {
        let mut bytes = riff(MAGIC_RIFF, &[pcm_fmt()], 0, &[]);
        bytes[8..12].copy_from_slice(b"AVI ");
        let err = layout_of(&bytes).unwrap_err();
        assert!(matches!(err, WavError::BadMagic { .. }), "{err}");
        assert!(err.to_string().contains("AVI"), "{err}");
    }

    #[test]
    fn wrong_formats_are_rejected() {
        let cases = [
            (FORMAT_TAG_PCM, 1, 16),        // mono
            (FORMAT_TAG_PCM, 2, 8),         // 8-bit
            (3, 2, 32),                     // float
            (FORMAT_TAG_EXTENSIBLE, 2, 16), // extensible without SubFormat
        ];
        for (tag, channels, bits) in cases {
            let fmt = chunk(CHUNK_FMT, &fmt_body(tag, channels, bits));
            let bytes = riff(MAGIC_RIFF, &[fmt], 0, &[]);
            match layout_of(&bytes) {
                Err(WavError::UnsupportedFormat {
                    tag: t,
                    channels: c,
                    bits: b,
                    ..
                }) => assert_eq!((t, c, b), (tag, channels, bits)),
                other => panic!("tag {tag} {channels}ch {bits}bit: {other:?}"),
            }
        }
    }

    #[test]
    fn extensible_pcm_is_accepted() {
        let mut body = fmt_body(FORMAT_TAG_EXTENSIBLE, 2, 16);
        body.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        body.extend_from_slice(&16u16.to_le_bytes()); // valid bits
        body.extend_from_slice(&3u32.to_le_bytes()); // channel mask
        body.extend_from_slice(&SUBFORMAT_PCM);
        let bytes = riff(MAGIC_RIFF, &[chunk(CHUNK_FMT, &body)], 4, &[0; 4]);
        assert_eq!(layout_of(&bytes).unwrap().sample_rate, RATE);
    }

    #[test]
    fn short_fmt_chunk_is_rejected() {
        let bytes = riff(MAGIC_RIFF, &[chunk(CHUNK_FMT, &[1, 0, 2, 0])], 0, &[]);
        assert!(matches!(
            layout_of(&bytes),
            Err(WavError::ChunkTooShort {
                size: 4,
                min: 16,
                ..
            })
        ));
    }

    #[test]
    fn data_before_fmt_is_rejected() {
        let bytes = riff(MAGIC_RIFF, &[], 4, &[0; 4]);
        assert!(matches!(
            layout_of(&bytes),
            Err(WavError::DataBeforeFormat { offset: 12 })
        ));
    }

    #[test]
    fn truncated_headers_are_rejected() {
        let bytes = riff(MAGIC_RIFF, &[pcm_fmt()], 4, &[0; 4]);
        // Cut inside the RIFF header, inside fmt, and inside the data chunk header.
        for cut in [6, 30, 40] {
            let err = layout_of(&bytes[..cut]).unwrap_err();
            assert!(
                matches!(err, WavError::Truncated { .. }),
                "cut {cut}: {err}"
            );
        }
    }

    #[test]
    fn magic_sniffing() {
        let bytes = riff(MAGIC_RF64, &[], 0, &[]);
        assert!(has_wav_magic(&bytes));
        assert!(!has_wav_magic(&bytes[..8]));
        assert!(!has_wav_magic(&[0u8; 16]));
        let (_dir, wav) = write_temp(&bytes, "a.wav");
        assert!(is_wav_file(&wav).unwrap());
        let (_dir2, short) = write_temp(b"RIFF", "short.iq");
        assert!(!is_wav_file(&short).unwrap());
        assert!(is_wav_file(Path::new("/nonexistent/x.wav")).is_err());
    }

    /// A FIFO holding a WAV header is not sniffed: the header stays in
    /// the FIFO for the raw reader (#131). Linux lets this process hold
    /// both ends through one read-write open, so nothing blocks.
    #[cfg(target_os = "linux")]
    #[test]
    fn fifo_is_not_sniffed() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("iq.fifo");
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: c_path is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let mut fifo = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let header = riff(MAGIC_RIFF, &[], 0, &[]);
        fifo.write_all(&header[..RIFF_HEADER_BYTES]).unwrap();

        assert!(!is_wav_file(&path).unwrap());

        let mut left = [0u8; RIFF_HEADER_BYTES];
        fifo.read_exact(&mut left).unwrap();
        assert_eq!(left, header[..RIFF_HEADER_BYTES]);
    }

    #[test]
    fn reader_yields_left_as_i_and_right_as_q() {
        let samples = [(16384, -16384), (i16::MIN, i16::MAX), (1, 0)];
        let data = iq_bytes(&samples);
        let bytes = riff(MAGIC_RIFF, &[pcm_fmt()], data.len() as u32 + 36, &data);
        let (_dir, path) = write_temp(&bytes, "iq.wav");
        let reader = WavIqReader::open(&path).unwrap();
        assert_eq!(reader.sample_rate(), RATE);
        let got: Vec<_> = reader.collect();
        assert_eq!(
            got,
            [
                Complex::new(0.5, -0.5),
                Complex::new(-1.0, 32767.0 / 32768.0),
                Complex::new(1.0 / 32768.0, 0.0),
            ]
        );
    }

    #[test]
    fn reader_stops_at_data_end_and_spans_buffers() {
        let count = BUFFER_SAMPLES + 3;
        let value = |n: usize| (n % 30_000) as i16;
        let samples: Vec<(i16, i16)> = (0..count).map(|n| (value(n), -value(n))).collect();
        let data = iq_bytes(&samples);
        let trailer = chunk(b"LIST", &[0x55; 64]); // must not be read as IQ
        let mut bytes = riff(MAGIC_RIFF, &[pcm_fmt()], data.len() as u32, &data);
        bytes.extend_from_slice(&trailer);
        let (_dir, path) = write_temp(&bytes, "long.wav");
        let got: Vec<_> = WavIqReader::open(&path).unwrap().collect();
        assert_eq!(got.len(), count);
        let last = f32::from(value(count - 1)) / 32768.0;
        assert_eq!(got[count - 1], Complex::new(last, -last));
    }

    #[test]
    fn open_reports_path_on_bad_header() {
        let (_dir, path) = write_temp(&[0u8; 64], "bad.wav");
        let err = WavIqReader::open(&path).unwrap_err().to_string();
        assert!(
            err.contains("bad.wav") && err.contains("not a WAV file"),
            "{err}"
        );
    }

    #[test]
    fn filename_center_frequency() {
        let parse = |name: &str| center_frequency_from_filename(Path::new(name));
        assert_eq!(
            parse("/x/SDRconnect_IQ_20261217_101353_852453125HZ.wav"),
            Some(852_453_125)
        );
        assert_eq!(parse("capture_852350000Hz.iq"), Some(852_350_000));
        assert_eq!(parse("852350000hz"), Some(852_350_000));
        assert_eq!(parse("srrcs_wideband_852350000_2400k_cf32.iq"), None);
        assert_eq!(parse("capture_852453kHz.wav"), None);
        assert_eq!(parse("capture_HZ.wav"), None);
        assert_eq!(parse("capture_0HZ.wav"), None);
        assert_eq!(parse("capture_85x2HZ.wav"), None);
        assert_eq!(parse("capture_99999999999999999999999HZ.wav"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn capture_center_frequency_prefers_an_agreeing_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let write_sidecar = |path: &Path, hz: u64| {
            let json = format!(r#"{{"format":"trunker-iq-recording","center_frequency_hz":{hz}}}"#);
            std::fs::write(sidecar_path(path), json).unwrap();
        };
        let plain = dir.path().join("live.wav");
        assert_eq!(capture_center_frequency(&plain).unwrap(), None);
        write_sidecar(&plain, 852_453_125);
        assert_eq!(capture_center_frequency(&plain).unwrap(), Some(852_453_125));

        let named = dir.path().join("live_852453125HZ.wav");
        assert_eq!(capture_center_frequency(&named).unwrap(), Some(852_453_125));
        write_sidecar(&named, 852_453_125);
        assert_eq!(capture_center_frequency(&named).unwrap(), Some(852_453_125));

        write_sidecar(&named, 852_350_000);
        let err = capture_center_frequency(&named).unwrap_err();
        assert!(
            matches!(err, SdrError::CenterFrequencyConflict { .. }),
            "{err}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("852453125") && msg.contains("852350000"),
            "{msg}"
        );

        std::fs::write(sidecar_path(&plain), "{").unwrap();
        let msg = capture_center_frequency(&plain).unwrap_err().to_string();
        assert!(
            msg.contains("live.wav.json") && msg.contains("JSON"),
            "{msg}"
        );
    }

    /// Compare the first 64 MB of a real SDRconnect WAV with its CF32
    /// conversion (int16 / 32768). Set `TRUNKER_RUSH_WAV` and
    /// `TRUNKER_RUSH_IQ` to the two files.
    #[test]
    #[ignore = "needs TRUNKER_RUSH_WAV and TRUNKER_RUSH_IQ"]
    fn rush_wav_matches_cf32_conversion() {
        let wav = std::env::var("TRUNKER_RUSH_WAV").expect("TRUNKER_RUSH_WAV");
        let cf32 = std::env::var("TRUNKER_RUSH_IQ").expect("TRUNKER_RUSH_IQ");
        const COMPARE_SAMPLES: usize = 8_000_000; // 64 MB of CF32
        let reader = WavIqReader::open(Path::new(&wav)).unwrap();
        assert_eq!(reader.sample_rate(), RATE);
        let expected = super::super::cf32_reader::Cf32Reader::open(Path::new(&cf32), RATE).unwrap();
        let mut compared = 0;
        for (n, (got, want)) in reader.zip(expected).take(COMPARE_SAMPLES).enumerate() {
            assert_eq!(got, want, "sample {n}");
            compared += 1;
        }
        assert_eq!(compared, COMPARE_SAMPLES);
    }
}
