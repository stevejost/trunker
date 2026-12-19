//! The on-disk form of a save: a bundle directory, and the save folder
//! that holds the bundles.
//!
//! A bundle holds:
//!
//! - `manifest.json`: the talkgroup, the calls, the channels, the time
//!   range (wideband sample indices and UTC), the binary's version and
//!   the decoder settings ([`Manifest`]). Written when the save starts
//!   (status `recording`) and again when it ends.
//! - `heard.wav`: the 8 kHz 16-bit PCM the web page received for the
//!   conversation's calls, back to back.
//! - `frames.jsonl`: every voice frame decoded on the conversation's
//!   channels over its calls ([`FrameLine`]).
//! - `cc.jsonl`: the control channel's TSBKs over the conversation, the
//!   JSON lines `p25 trunk --json-output` prints, each with its wideband
//!   sample index added as `sample`.
//! - `if/<frequency>.cs16` and `if/<frequency>.json`: each channel's
//!   24 kHz IF as interleaved little-endian i16 I/Q, and its sidecar
//!   ([`Sidecar`]): the sample rate, the start sample and each block's
//!   start sample, length, scale exponent and receiver run.
//!
//! Names carry the UTC time and the talkgroup; nothing in a manifest or a
//! file name identifies a unit.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::dsp::cqpsk_rx_filter::CqpskRxFilter;
use crate::output::json::imbe_to_hex;
use crate::output::time::{decompose_system_time, format_utc_timestamp};
use crate::output::wav;
use crate::p25::nid::NidIntegrityPolicy;
use crate::p25::types::{Frequency, TalkgroupId};
use crate::pipeline::Modulation;
use crate::vocoder::FrameClass;

use super::block::{BYTES_PER_SAMPLE, IfBlock};
use super::ring::{ChannelRole, Epoch, FrameRecord};

/// Prefix of every bundle directory's name; retention only ever deletes
/// directories that carry it.
pub const BUNDLE_PREFIX: &str = "investigation-";

/// The manifest's file name.
pub const MANIFEST_FILE: &str = "manifest.json";

/// The heard audio's file name.
pub const HEARD_FILE: &str = "heard.wav";

/// The voice frames' file name.
pub const FRAMES_FILE: &str = "frames.jsonl";

/// The control channel lines' file name.
pub const CC_FILE: &str = "cc.jsonl";

/// The directory of the channels' IF files.
pub const IF_DIR: &str = "if";

/// The `format` of a manifest.
pub const MANIFEST_FORMAT: &str = "trunker-investigation";

/// The manifest version this build writes and reads.
pub const MANIFEST_VERSION: u32 = 1;

/// The `format` of an IF file: interleaved little-endian i16 I/Q.
pub const IF_FORMAT: &str = "cs16le";

/// The IF sample rate of every channel, hertz.
pub const IF_SAMPLE_RATE_HZ: u32 = 24_000;

/// Bytes of one heard audio sample.
const HEARD_SAMPLE_BYTES: u64 = 2;

/// Most bytes one block's entry takes in a compact sidecar:
/// `[first_sample,samples,exponent,epoch],` with a 20-digit u64, two
/// 10-digit u32s and a 4-character i8.
pub const SIDECAR_BLOCK_BYTES: u64 = 50;

/// Most bytes one line of `frames.jsonl` takes, newline included: the
/// field names, a 20-digit sample, a 22-digit IMBE hex and seven
/// error counts.
pub const FRAME_LINE_BYTES: u64 = 256;

/// Most bytes `cc.jsonl` adds to a control channel line: `"sample":`,
/// a 20-digit index, a comma and the newline.
pub const CC_LINE_EXTRA_BYTES: u64 = 31;

/// The decoder's settings, as a save records them and a replay uses
/// them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSettings {
    /// Wideband sample rate, hertz.
    pub sample_rate: u32,
    /// Capture centre frequency, hertz.
    pub center_frequency_hz: u64,
    /// The modulation.
    pub modulation: Modulation,
    /// The NID integrity policy.
    pub nid_integrity: NidIntegrityPolicy,
    /// The CQPSK receive filter (an A/B switch for testing only).
    #[serde(default)]
    pub cqpsk_rx_filter: CqpskRxFilter,
    /// The call timeout, seconds.
    pub call_timeout_s: f64,
    /// The investigate window, seconds.
    pub window_s: u32,
    /// The binary's version.
    pub binary_version: String,
    /// The binary's git commit, when the build knew it.
    pub git_sha: Option<String>,
}

/// A moment of a save: a wideband sample index and its UTC time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimePoint {
    /// Wideband sample index (the decoder's sample count).
    pub sample: u64,
    /// UTC time, ISO 8601, derived from the wall clock at the press.
    pub utc: String,
}

/// One call of a saved conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestCall {
    /// The engine's call id (as the web page knows it).
    pub call_id: u64,
    /// The voice channel, hertz.
    pub frequency_hz: u64,
    /// Wideband sample index at which the call started.
    pub start_sample: u64,
    /// Wideband sample index at which it ended; `None` if the save ended
    /// first.
    pub end_sample: Option<u64>,
    /// Samples of heard audio saved for it.
    pub heard_samples: u64,
}

/// One channel's IF in a bundle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManifestChannel {
    /// The channel's frequency, hertz.
    pub frequency_hz: u64,
    /// `voice` or `control`.
    pub role: String,
    /// The IF file, relative to the bundle.
    pub file: String,
    /// The sidecar, relative to the bundle.
    pub sidecar: String,
    /// IF blocks saved.
    pub blocks: u64,
    /// IF samples saved.
    pub samples: u64,
}

/// A bundle's `manifest.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// Always [`MANIFEST_FORMAT`].
    pub format: String,
    /// [`MANIFEST_VERSION`].
    pub version: u32,
    /// The bundle's directory name.
    pub name: String,
    /// `recording`, `complete` or `incomplete`.
    pub status: String,
    /// The conversation's talkgroup.
    pub talkgroup: u16,
    /// The call the save was asked for.
    pub requested_call_id: u64,
    /// When the save was asked for.
    pub pressed: TimePoint,
    /// The span of the saved data, once there is some.
    pub start: Option<TimePoint>,
    /// The end of the saved data, once there is some.
    pub end: Option<TimePoint>,
    /// Why the save ended: `idle`, `time_limit` or `shutdown`.
    pub end_reason: Option<String>,
    /// What went wrong, for an incomplete save.
    pub problem: Option<String>,
    /// The conversation's calls.
    pub calls: Vec<ManifestCall>,
    /// The channels whose IF is saved.
    pub channels: Vec<ManifestChannel>,
    /// Voice frames in `frames.jsonl`.
    pub frames: u64,
    /// Lines in `cc.jsonl`.
    pub cc_lines: u64,
    /// Samples in `heard.wav`.
    pub heard_samples: u64,
    /// The decoder's settings.
    pub settings: RunSettings,
}

/// A receiver run in a sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SidecarEpoch {
    /// The run's number.
    pub id: u32,
    /// Wideband sample index at which it started.
    pub start_sample: u64,
    /// The LO error its pipeline was seeded with, ppm.
    pub lo_ppm: Option<f64>,
}

impl From<Epoch> for SidecarEpoch {
    fn from(epoch: Epoch) -> Self {
        Self {
            id: epoch.id,
            start_sample: epoch.start_sample,
            lo_ppm: epoch.lo_ppm,
        }
    }
}

/// One block in a sidecar: `[first_sample, samples, exponent, epoch]`.
/// A sample is `(i, q) × 2^exponent`.
pub type SidecarBlock = (u64, u32, i8, u32);

/// A channel's IF sidecar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sidecar {
    /// The channel's frequency, hertz.
    pub frequency_hz: u64,
    /// `voice` or `control`.
    pub role: String,
    /// Always [`IF_FORMAT`].
    pub format: String,
    /// IF sample rate, hertz ([`IF_SAMPLE_RATE_HZ`]).
    pub sample_rate: u32,
    /// Wideband samples per IF sample: IF sample `n` of a block is at
    /// wideband sample `first_sample + n × stride`.
    pub stride: u64,
    /// Wideband sample index of the first saved IF sample.
    pub start_sample: Option<u64>,
    /// The receiver runs the blocks belong to.
    pub epochs: Vec<SidecarEpoch>,
    /// The blocks, in file order.
    pub blocks: Vec<SidecarBlock>,
}

/// One voice frame in `frames.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameLine {
    /// Wideband sample index of the sample that completed the frame.
    pub sample: u64,
    /// The voice channel, hertz.
    pub frequency_hz: u64,
    /// The talkgroup its voice thread was granted to.
    pub talkgroup: u16,
    /// The channel's NAC.
    pub nac: u16,
    /// The 88 IMBE bits as hex, as `--json-output` prints them.
    pub imbe: String,
    /// Bit errors corrected in chunks u_0..u_6.
    pub errors: [usize; 7],
    /// What the vocoder does with the frame: `clean`, `corrected`,
    /// `repeated`, `muted` or `silence`.
    pub class: Option<FrameClass>,
    /// FEC bit errors corrected, capped at 255.
    pub corrected_bits: Option<u8>,
    /// Whether the transmission counted as encrypted.
    pub encrypted: bool,
}

impl FrameLine {
    /// The line for `record`, decoded on the channel at `frequency`.
    pub fn new(frequency: Frequency, record: &FrameRecord) -> Self {
        let class = record.quality.map(|quality| quality.class);
        Self {
            sample: record.sample,
            frequency_hz: frequency.hz(),
            talkgroup: record.talkgroup.value(),
            nac: record.nac.value(),
            imbe: imbe_to_hex(&record.frame),
            errors: record.frame.errors,
            class,
            corrected_bits: record.quality.map(|quality| quality.corrected_bits),
            encrypted: record.quality.is_some_and(|quality| quality.encrypted),
        }
    }
}

/// A bundle's name: [`BUNDLE_PREFIX`], the UTC time of `time` to the
/// second and the talkgroup.
pub fn bundle_name(time: SystemTime, talkgroup: TalkgroupId) -> String {
    let (year, month, day, hour, minute, second) =
        decompose_system_time(time).unwrap_or((1970, 1, 1, 0, 0, 0));
    format!(
        "{BUNDLE_PREFIX}{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z-tg{}",
        talkgroup.value()
    )
}

/// Most suffixes [`unique_bundle_name`] tries before giving up.
const MAX_NAME_SUFFIX: u32 = 100;

/// `name`, or `name-2`, `name-3`, ... if a bundle of that name is in
/// `root` already (a save of the same talkgroup in the same second, as a
/// file decode can make). A save of the talkgroup still in progress is
/// refused before a name is chosen, so only finished bundles collide.
/// After [`MAX_NAME_SUFFIX`] tries the last name is returned, and
/// creating it fails.
pub fn unique_bundle_name(root: &Path, name: &str) -> String {
    let mut candidate = name.to_string();
    for suffix in 2..=MAX_NAME_SUFFIX {
        if !root.join(&candidate).exists() {
            break;
        }
        candidate = format!("{name}-{suffix}");
    }
    candidate
}

/// The UTC time of wideband sample `sample`, given that sample `anchor`
/// was taken at `anchor_time`, at `sample_rate` hertz.
pub fn time_point(
    sample: u64,
    anchor: u64,
    anchor_time: SystemTime,
    sample_rate: u32,
) -> TimePoint {
    let rate = f64::from(sample_rate.max(1));
    let time = if sample >= anchor {
        anchor_time + Duration::from_secs_f64((sample - anchor) as f64 / rate)
    } else {
        anchor_time
            .checked_sub(Duration::from_secs_f64((anchor - sample) as f64 / rate))
            .unwrap_or(SystemTime::UNIX_EPOCH)
    };
    TimePoint {
        sample,
        utc: format_utc_timestamp(time),
    }
}

/// The IF file's name for the channel at `frequency`.
pub fn if_file_name(frequency: Frequency) -> String {
    format!("{IF_DIR}/{}.cs16", frequency.hz())
}

/// The sidecar's name for the channel at `frequency`.
pub fn sidecar_file_name(frequency: Frequency) -> String {
    format!("{IF_DIR}/{}.json", frequency.hz())
}

/// One channel's open IF file and its sidecar so far.
struct ChannelFile {
    data: BufWriter<File>,
    sidecar: Sidecar,
    samples: u64,
}

impl ChannelFile {
    /// Create the IF file of the channel at `frequency` in `dir`.
    fn create(
        dir: &Path,
        role: ChannelRole,
        frequency: Frequency,
        stride: u64,
    ) -> io::Result<Self> {
        let file = File::create(dir.join(if_file_name(frequency)))?;
        Ok(Self {
            data: BufWriter::new(file),
            sidecar: Sidecar {
                frequency_hz: frequency.hz(),
                role: role.name().into(),
                format: IF_FORMAT.into(),
                sample_rate: IF_SAMPLE_RATE_HZ,
                stride,
                start_sample: None,
                epochs: Vec::new(),
                blocks: Vec::new(),
            },
            samples: 0,
        })
    }

    /// Append one block to the file and the sidecar. Returns the bytes
    /// counted for it: its samples and [`SIDECAR_BLOCK_BYTES`].
    fn append(&mut self, block: &IfBlock) -> io::Result<u64> {
        for [i, q] in &block.samples {
            self.data.write_all(&i.to_le_bytes())?;
            self.data.write_all(&q.to_le_bytes())?;
        }
        let samples = block.samples.len() as u64;
        self.sidecar.start_sample.get_or_insert(block.first_sample);
        self.sidecar.blocks.push((
            block.first_sample,
            samples as u32,
            block.exponent,
            block.epoch,
        ));
        self.samples += samples;
        Ok(samples * BYTES_PER_SAMPLE as u64 + SIDECAR_BLOCK_BYTES)
    }

    /// Flush the IF file and write the sidecar, compact, to `dir`.
    /// Returns the sidecar's size in bytes.
    fn finish(mut self, dir: &Path, frequency: Frequency) -> io::Result<u64> {
        self.data.flush()?;
        let sidecar = serde_json::to_vec(&self.sidecar).map_err(io::Error::other)?;
        fs::write(dir.join(sidecar_file_name(frequency)), &sidecar)?;
        Ok(sidecar.len() as u64)
    }
}

/// Writes a bundle as a save gathers it.
pub struct BundleWriter {
    dir: PathBuf,
    manifest: Manifest,
    channels: BTreeMap<(ChannelRole, Frequency), ChannelFile>,
    frames: BufWriter<File>,
    cc: BufWriter<File>,
    heard: BufWriter<File>,
    /// Bytes written so far, for the save folder's cap: the data, the
    /// manifest as it stands, and [`SIDECAR_BLOCK_BYTES`] per IF block
    /// until the sidecars are written.
    bytes: u64,
    /// Size of the manifest last written.
    manifest_bytes: u64,
    /// The earliest and latest wideband samples written.
    span: Option<(u64, u64)>,
}

impl BundleWriter {
    /// Create the bundle directory `manifest.name` under `root`, its
    /// files and its first manifest. Fails if the directory exists.
    pub fn create(root: &Path, manifest: Manifest) -> io::Result<Self> {
        let dir = root.join(&manifest.name);
        fs::create_dir(&dir)?;
        fs::create_dir(dir.join(IF_DIR))?;
        let mut heard = BufWriter::new(File::create(dir.join(HEARD_FILE))?);
        wav::write_header(&mut heard, 0)?;
        let mut writer = Self {
            frames: BufWriter::new(File::create(dir.join(FRAMES_FILE))?),
            cc: BufWriter::new(File::create(dir.join(CC_FILE))?),
            heard,
            dir,
            manifest,
            channels: BTreeMap::new(),
            bytes: u64::from(wav::HEADER_SIZE),
            manifest_bytes: 0,
            span: None,
        };
        writer.write_manifest()?;
        Ok(writer)
    }

    /// The bundle's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Bytes written so far.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Append IF blocks of the channel at `frequency`, from receiver runs
    /// among `epochs`, with `stride` wideband samples per IF sample.
    pub fn write_blocks(
        &mut self,
        role: ChannelRole,
        frequency: Frequency,
        stride: u64,
        blocks: &[std::sync::Arc<IfBlock>],
        epochs: &[Epoch],
    ) -> io::Result<()> {
        if blocks.is_empty() {
            return Ok(());
        }
        let channel = match self.channels.entry((role, frequency)) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(ChannelFile::create(&self.dir, role, frequency, stride)?)
            }
        };
        for epoch in epochs {
            if !channel.sidecar.epochs.iter().any(|e| e.id == epoch.id) {
                channel.sidecar.epochs.push((*epoch).into());
            }
        }
        for block in blocks {
            self.bytes += channel.append(block)?;
            let samples = block.samples.len() as u64;
            let last = block.first_sample + samples.saturating_sub(1) * stride;
            self.span = Some(widen(self.span, block.first_sample, last));
        }
        Ok(())
    }

    /// Append voice frames decoded on the channel at `frequency`. A frame
    /// of an encrypted transmission is never written.
    pub fn write_frames(&mut self, frequency: Frequency, frames: &[FrameRecord]) -> io::Result<()> {
        let clear = frames
            .iter()
            .filter(|record| !record.quality.is_some_and(|quality| quality.encrypted));
        for record in clear {
            let line = serde_json::to_string(&FrameLine::new(frequency, record))
                .map_err(io::Error::other)?;
            writeln!(self.frames, "{line}")?;
            self.bytes += line.len() as u64 + 1;
            self.manifest.frames += 1;
            self.span = Some(widen(self.span, record.sample, record.sample));
        }
        Ok(())
    }

    /// Append control channel JSON lines, each with its wideband sample
    /// index.
    pub fn write_cc_lines(&mut self, lines: &[(u64, std::sync::Arc<str>)]) -> io::Result<()> {
        for (sample, line) in lines {
            let line = with_sample(line, *sample);
            writeln!(self.cc, "{line}")?;
            self.bytes += line.len() as u64 + 1;
            self.manifest.cc_lines += 1;
        }
        Ok(())
    }

    /// Append heard audio.
    pub fn write_heard(&mut self, pcm: &[i16]) -> io::Result<()> {
        for sample in pcm {
            self.heard.write_all(&sample.to_le_bytes())?;
        }
        let samples = pcm.len() as u64;
        self.manifest.heard_samples += samples;
        self.bytes += samples * HEARD_SAMPLE_BYTES;
        Ok(())
    }

    /// Finish the bundle: flush every file, write the sidecars, patch the
    /// WAV header and write the final manifest with `calls`, the reason
    /// the save ended and any `problem`. `time_of` gives the UTC time of
    /// a wideband sample. Returns the bundle's size in bytes.
    pub fn finish(
        mut self,
        calls: Vec<ManifestCall>,
        end_reason: &str,
        problem: Option<String>,
        time_of: impl Fn(u64) -> TimePoint,
    ) -> io::Result<u64> {
        self.frames.flush()?;
        self.cc.flush()?;
        self.finish_heard()?;
        self.manifest.channels = self.finish_channels()?;
        self.manifest.calls = calls;
        self.manifest.status = if problem.is_some() {
            "incomplete"
        } else {
            "complete"
        }
        .into();
        self.manifest.end_reason = Some(end_reason.into());
        self.manifest.problem = problem;
        if let Some((start, end)) = self.span {
            self.manifest.start = Some(time_of(start));
            self.manifest.end = Some(time_of(end));
        }
        self.write_manifest()?;
        Ok(self.bytes)
    }

    /// Delete the bundle unfinished. Returns the bytes it had written.
    pub fn discard(self) -> io::Result<u64> {
        let Self { dir, bytes, .. } = self;
        fs::remove_dir_all(&dir)?;
        Ok(bytes)
    }

    /// Write every channel's sidecar, replacing the per-block estimate in
    /// the byte count with the sidecar's size, and list the channels for
    /// the manifest.
    fn finish_channels(&mut self) -> io::Result<Vec<ManifestChannel>> {
        let mut channels = Vec::new();
        for ((role, frequency), channel) in std::mem::take(&mut self.channels) {
            let blocks = channel.sidecar.blocks.len() as u64;
            let samples = channel.samples;
            let sidecar_bytes = channel.finish(&self.dir, frequency)?;
            self.bytes = self.bytes - blocks * SIDECAR_BLOCK_BYTES + sidecar_bytes;
            channels.push(ManifestChannel {
                frequency_hz: frequency.hz(),
                role: role.name().into(),
                file: if_file_name(frequency),
                sidecar: sidecar_file_name(frequency),
                blocks,
                samples,
            });
        }
        Ok(channels)
    }

    /// Patch the heard audio's WAV header with its final size.
    fn finish_heard(&mut self) -> io::Result<()> {
        self.heard.flush()?;
        let data_bytes =
            u32::try_from(self.manifest.heard_samples * HEARD_SAMPLE_BYTES).unwrap_or(u32::MAX);
        let file = self.heard.get_mut();
        file.seek(SeekFrom::Start(0))?;
        wav::write_header(file, data_bytes)?;
        file.flush()
    }

    /// Write the manifest as it stands, counting its size in place of the
    /// last one's.
    fn write_manifest(&mut self) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(&self.manifest).map_err(io::Error::other)?;
        fs::write(self.dir.join(MANIFEST_FILE), &json)?;
        self.bytes = self.bytes - self.manifest_bytes + json.len() as u64;
        self.manifest_bytes = json.len() as u64;
        Ok(())
    }
}

/// `span` widened to cover `first..=last`.
fn widen(span: Option<(u64, u64)>, first: u64, last: u64) -> (u64, u64) {
    match span {
        Some((start, end)) => (start.min(first), end.max(last)),
        None => (first, last),
    }
}

/// A JSON object line with `"sample":N` added as its first field.
fn with_sample(line: &str, sample: u64) -> String {
    match line.strip_prefix('{') {
        Some(rest) if rest.trim_start().starts_with('}') => format!("{{\"sample\":{sample}}}"),
        Some(rest) => format!("{{\"sample\":{sample},{rest}"),
        None => format!(
            "{{\"sample\":{sample},\"line\":{}}}",
            serde_json::json!(line)
        ),
    }
}

// ---------------------------------------------------------------------------
// The save folder
// ---------------------------------------------------------------------------

/// Name of the save folder under the platform's data directory.
const SAVE_SUBDIR: [&str; 2] = ["trunker", "investigations"];

/// The default save folder: `$XDG_DATA_HOME/trunker/investigations`,
/// else `~/.local/share/trunker/investigations`; on Windows
/// `%LOCALAPPDATA%\trunker\investigations`. `None` when none of those
/// variables is set.
pub fn default_save_dir() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
    }?;
    Some(SAVE_SUBDIR.iter().fold(base, |dir, part| dir.join(part)))
}

/// Name of the probe file that proves the save folder is writable.
const PROBE_FILE: &str = ".trunker-write-probe";

/// Create the save folder if needed and prove it is writable.
pub fn prepare_save_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let probe = dir.join(PROBE_FILE);
    fs::write(&probe, b"ok")?;
    fs::remove_file(probe)
}

/// Whether `name` is a bundle directory's name.
fn is_bundle_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.starts_with(BUNDLE_PREFIX))
}

/// Total bytes of the bundles in the save folder.
pub fn stored_bytes(dir: &Path) -> io::Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && is_bundle_name(&entry.file_name()) {
            total += tree_bytes(&entry.path())?;
        }
    }
    Ok(total)
}

/// Total bytes of the files under `dir`.
fn tree_bytes(dir: &Path) -> io::Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            total += tree_bytes(&entry.path())?;
        } else if kind.is_file() {
            total += entry.metadata()?.len();
        }
    }
    Ok(total)
}

/// When a bundle was last written: its manifest's modification time
/// (rewritten when the save ends, and untouched by `p25 debug replay`),
/// else the directory's.
fn bundle_written(bundle: &Path) -> io::Result<SystemTime> {
    match fs::metadata(bundle.join(MANIFEST_FILE)) {
        Ok(manifest) => manifest.modified(),
        Err(_) => fs::metadata(bundle)?.modified(),
    }
}

/// Delete the bundles in the save folder written more than `max_age`
/// before `now` ([`bundle_written`]). Returns the bytes freed.
pub fn remove_expired(dir: &Path, max_age: Duration, now: SystemTime) -> io::Result<u64> {
    let mut freed = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || !is_bundle_name(&entry.file_name()) {
            continue;
        }
        let modified = bundle_written(&entry.path())?;
        let expired = now.duration_since(modified).is_ok_and(|age| age > max_age);
        if expired {
            let path = entry.path();
            let bytes = tree_bytes(&path)?;
            fs::remove_dir_all(&path)?;
            tracing::info!(bundle = %path.display(), bytes, "deleted an expired investigation");
            freed += bytes;
        }
    }
    Ok(freed)
}

// ---------------------------------------------------------------------------
// Reading a bundle
// ---------------------------------------------------------------------------

/// Read a bundle's manifest.
pub fn read_manifest(bundle: &Path) -> io::Result<Manifest> {
    let text = fs::read_to_string(bundle.join(MANIFEST_FILE))?;
    serde_json::from_str(&text).map_err(io::Error::other)
}

/// Read a channel's sidecar, named relative to the bundle.
pub fn read_sidecar(bundle: &Path, name: &str) -> io::Result<Sidecar> {
    let text = fs::read_to_string(bundle.join(name))?;
    serde_json::from_str(&text).map_err(io::Error::other)
}

/// Read a channel's IF file, named relative to the bundle, as blocks in
/// file order, as its sidecar lists them.
pub fn read_if_blocks(bundle: &Path, name: &str, sidecar: &Sidecar) -> io::Result<Vec<IfBlock>> {
    let mut reader = BufReader::new(File::open(bundle.join(name))?);
    let mut blocks = Vec::with_capacity(sidecar.blocks.len());
    let mut bytes = Vec::new();
    for &(first_sample, samples, exponent, epoch) in &sidecar.blocks {
        bytes.resize(samples as usize * BYTES_PER_SAMPLE, 0);
        reader.read_exact(&mut bytes)?;
        let samples = bytes
            .chunks_exact(BYTES_PER_SAMPLE)
            .map(|pair| {
                [
                    i16::from_le_bytes([pair[0], pair[1]]),
                    i16::from_le_bytes([pair[2], pair[3]]),
                ]
            })
            .collect();
        blocks.push(IfBlock {
            first_sample,
            epoch,
            exponent,
            samples,
        });
    }
    Ok(blocks)
}

/// Read a bundle's voice frames.
pub fn read_frames(bundle: &Path) -> io::Result<Vec<FrameLine>> {
    let reader = BufReader::new(File::open(bundle.join(FRAMES_FILE))?);
    reader
        .lines()
        .map(|line| serde_json::from_str(&line?).map_err(io::Error::other))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_carry_utc_time_and_talkgroup() {
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_766_142_000);
        assert_eq!(
            bundle_name(time, TalkgroupId::new(4101)),
            "investigation-20251219T110000Z-tg4101"
        );
    }

    #[test]
    fn a_sample_is_added_to_a_json_line() {
        assert_eq!(with_sample(r#"{"a":1}"#, 7), r#"{"sample":7,"a":1}"#);
        assert_eq!(with_sample("{}", 7), r#"{"sample":7}"#);
        assert_eq!(with_sample("x", 7), r#"{"sample":7,"line":"x"}"#);
    }

    #[test]
    fn time_points_count_from_the_anchor() {
        let anchor = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        assert_eq!(
            time_point(6_000_000, 0, anchor, 6_000_000).utc,
            "1970-01-01T00:16:41Z"
        );
        assert_eq!(
            time_point(0, 6_000_000, anchor, 6_000_000).utc,
            "1970-01-01T00:16:39Z"
        );
    }

    #[test]
    fn expired_bundles_are_deleted_and_nothing_else() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("investigation-old");
        fs::create_dir(&bundle).unwrap();
        fs::write(bundle.join("a"), [0u8; 10]).unwrap();
        let other = root.path().join("keep-me");
        fs::create_dir(&other).unwrap();
        assert_eq!(stored_bytes(root.path()).unwrap(), 10);
        let later = SystemTime::now() + Duration::from_secs(100);
        let freed = remove_expired(root.path(), Duration::from_secs(10), later).unwrap();
        assert_eq!(freed, 10);
        assert!(!bundle.exists());
        assert!(other.exists());
        let none = remove_expired(root.path(), Duration::from_secs(10), later).unwrap();
        assert_eq!(none, 0);
    }

    #[test]
    fn a_taken_name_gets_a_suffix() {
        let root = tempfile::tempdir().unwrap();
        let name = "investigation-20251219T110000Z-tg4101";
        assert_eq!(unique_bundle_name(root.path(), name), name);
        fs::create_dir(root.path().join(name)).unwrap();
        assert_eq!(unique_bundle_name(root.path(), name), format!("{name}-2"));
        fs::create_dir(root.path().join(format!("{name}-2"))).unwrap();
        assert_eq!(unique_bundle_name(root.path(), name), format!("{name}-3"));
    }

    #[test]
    fn a_bundle_ages_from_its_manifest_not_its_directory() {
        let root = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let make = |name: &str, manifest_age: Duration| {
            let bundle = root.path().join(name);
            fs::create_dir(&bundle).unwrap();
            let manifest = bundle.join(MANIFEST_FILE);
            fs::write(&manifest, b"{}").unwrap();
            File::options()
                .write(true)
                .open(&manifest)
                .unwrap()
                .set_modified(now - manifest_age)
                .unwrap();
            // A replay written into it now leaves the manifest alone.
            fs::create_dir(bundle.join("replay")).unwrap();
            bundle
        };
        let old = make("investigation-old", Duration::from_secs(1000));
        let new = make("investigation-new", Duration::from_secs(1));
        remove_expired(root.path(), Duration::from_secs(100), now).unwrap();
        assert!(!old.exists());
        assert!(new.exists());
    }

    #[test]
    fn an_unwritable_save_dir_is_reported() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        fs::write(&file, b"").unwrap();
        assert!(prepare_save_dir(&file.join("investigations")).is_err());
        assert!(prepare_save_dir(&root.path().join("a/b")).is_ok());
    }
}
