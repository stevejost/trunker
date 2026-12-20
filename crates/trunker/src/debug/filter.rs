//! `p25 debug filter`: cut channels out of a recording.
//!
//! Two jobs:
//!
//! - **IF clips** (`--frequency F... --clip-dir DIR`, or `--clip-set FILE`):
//!   every channel asked for is cut to the 24 kHz IF by the channelizer
//!   as `p25 trunk` cuts it at its nominal offset (#194), in one pass
//!   over the recording, and written as a clip: raw CF32 plus a sidecar
//!   recording the source, centre, channel, rate, time range and the
//!   decimator's fingerprint (see [`super::probe::clip`]). A clip that is
//!   already there and fresh is kept; a stale one is cut again. The probe
//!   and the sweep read clips. See docs/TUNING.md.
//! - **One channel at any rate** (`--offset --output-rate -o`): NCO shift,
//!   decimating low-pass, optional normalisation to 0.5 RMS, CF32 out.
//!
//! The input may be CF32, U8 or an SDRconnect WAV (RIFF or RF64), whose
//! header gives the rate and whose name gives the centre frequency.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{ArgGroup, Args};
use num_complex::Complex;

use super::IqFormat;
use super::clip_set::{self, ClipRole, ClipSet, Recording};
use super::probe::clip::{self, CLIP_FORMAT, ClipSidecar, ClipSource};
use super::probe::{OpenedRecording, load_params, open_recording};
use crate::dsp::channelizer::{ChannelTap, Channelizer};
use crate::dsp::filter::decimate;
use crate::dsp::nco::Nco;
use crate::params::ReceiverParams;
use crate::pipeline::{CHANNEL_RATE, DecimationConfig};
use crate::sdr::wav_reader::{self, WavIqReader};

/// Target RMS level for normalized output.
const TARGET_RMS: f64 = 0.5;

/// Arguments of `p25 debug filter`.
#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("job").required(true).args(["output", "clip_dir", "clip_set"])
))]
pub struct FilterArgs {
    /// Recording: CF32, U8, or an SDRconnect WAV.
    #[arg(short, long, required_unless_present = "clip_set")]
    pub input: Option<PathBuf>,

    /// Sample format of --input (a WAV is recognised by its header).
    #[arg(long, default_value = "cf32")]
    pub format: IqFormat,

    /// Sample rate of --input in hertz (a WAV header gives its own).
    #[arg(short, long)]
    pub sample_rate: Option<u32>,

    /// Centre frequency of --input in hertz (an SDRconnect WAV name gives
    /// its own). Needed with --frequency.
    #[arg(long)]
    pub center_freq: Option<u64>,

    /// Channels to cut as 24 kHz IF clips, in hertz. Comma-separated or
    /// repeated; all are cut in one pass.
    #[arg(short, long, value_delimiter = ',', requires = "clip_dir")]
    pub frequency: Vec<u64>,

    /// Directory for the IF clips of --frequency, named
    /// `<recording>_<frequency>.cf32` (created if missing).
    #[arg(long, value_name = "DIR", requires = "frequency")]
    pub clip_dir: Option<PathBuf>,

    /// Cut the missing or stale clips of this clip set (see docs/TUNING.md).
    #[arg(long, value_name = "FILE", conflicts_with_all = ["input", "frequency"])]
    pub clip_set: Option<PathBuf>,

    /// IF clips: seconds of the recording skipped first.
    #[arg(long, value_name = "SECONDS", default_value_t = 0.0)]
    pub start: f64,

    /// IF clips: seconds to cut (the rest of the recording by default).
    #[arg(long, value_name = "SECONDS")]
    pub seconds: Option<f64>,

    /// IF clips: cut again even if a fresh clip is there.
    #[arg(long)]
    pub force: bool,

    /// IF clips: decimator parameter, KEY=VALUE (`decimation.*` keys).
    #[arg(long = "set", value_name = "KEY=VALUE")]
    pub set: Vec<String>,

    /// IF clips: decimator parameters from a JSON file.
    #[arg(long, value_name = "FILE")]
    pub params: Option<PathBuf>,

    /// One channel: NCO frequency offset in hertz. Positive values shift a
    /// channel above the center frequency to baseband.
    #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
    pub offset: f64,

    /// One channel: output sample rate in hertz. The input sample rate
    /// must be an integer multiple of it (e.g. 2400000 -> 24000 or 48000).
    #[arg(long, requires = "output")]
    pub output_rate: Option<u32>,

    /// One channel: output CF32 file.
    #[arg(short, long, requires = "output_rate")]
    pub output: Option<String>,

    /// One channel: keep the filter's level instead of normalising the
    /// output to 0.5 RMS (which puts the Costas loop and Gardner timing at
    /// calibrated gain levels).
    #[arg(long)]
    pub no_normalize: bool,
}

/// Run `p25 debug filter`; progress goes to `report`.
pub fn run(args: &FilterArgs, report: &mut impl Write) -> Result<()> {
    if let Some(path) = &args.clip_set {
        let set = ClipSet::load(path)?;
        // Clips are cut with the decimation only, which no role changes.
        let params = load_params(ClipRole::Control, &args.set, args.params.as_deref())?;
        return clip_set::ensure(&set, &set.clips, &params, args.force, report);
    }
    let Some(input) = &args.input else {
        bail!("give --input FILE, or --clip-set FILE");
    };
    if let Some(dir) = &args.clip_dir {
        return cut_frequencies(args, input, dir, report);
    }
    match (args.output_rate, &args.output) {
        (Some(rate), Some(output)) => resample(args, input, rate, Path::new(output)),
        _ => bail!("give --frequency HZ --clip-dir DIR, or --output-rate HZ -o FILE"),
    }
}

/// Cut `--frequency` channels of `input` into clips in `dir`.
fn cut_frequencies(
    args: &FilterArgs,
    input: &Path,
    dir: &Path,
    report: &mut impl Write,
) -> Result<()> {
    let params = load_params(ClipRole::Control, &args.set, args.params.as_deref())?;
    let recording = Recording {
        path: input.to_path_buf(),
        format: args.format,
        sample_rate_hz: args.sample_rate,
        center_frequency_hz: args.center_freq,
        note: None,
    };
    let stem = input
        .file_stem()
        .map_or_else(|| "recording".into(), |stem| stem.to_string_lossy());
    let requests: Vec<ClipRequest> = args
        .frequency
        .iter()
        .map(|&frequency_hz| ClipRequest {
            path: dir.join(format!("{stem}_{frequency_hz}.cf32")),
            frequency_hz,
            start_seconds: args.start,
            seconds: args.seconds,
        })
        .collect();
    cut_stale(&recording, &requests, &params, args.force, report)
}

/// One IF clip to cut.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipRequest {
    /// The clip's CF32 file; its sidecar goes next to it.
    pub path: PathBuf,
    /// RF frequency of the channel, in hertz.
    pub frequency_hz: u64,
    /// Seconds of the recording skipped first.
    pub start_seconds: f64,
    /// Seconds to cut; the rest of the recording if `None`.
    pub seconds: Option<f64>,
}

/// What the sidecars of a recording's clips record about it.
#[derive(Debug)]
struct RecordingInfo {
    /// Sample rate in hertz.
    sample_rate: u32,
    /// Centre frequency in hertz, if known.
    center: Option<u64>,
    /// Size in bytes.
    file_bytes: u64,
    /// Modification time, in nanoseconds since the Unix epoch, if known.
    modified_ns: Option<u64>,
}

impl RecordingInfo {
    /// Read the rate (a WAV header's, or the one given), the centre and
    /// the size of `recording`, without reading its samples.
    fn read(recording: &Recording) -> Result<Self> {
        let path = &recording.path;
        let sample_rate = if wav_reader::is_wav_file(path)? {
            WavIqReader::open(path)?.sample_rate()
        } else {
            recording.sample_rate_hz.with_context(|| {
                format!(
                    "{}: give the sample rate (only a WAV gives its own)",
                    path.display()
                )
            })?
        };
        let metadata =
            std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
        Ok(Self {
            sample_rate,
            center: recording
                .center_frequency_hz
                .or_else(|| wav_reader::center_frequency_from_filename(path)),
            file_bytes: metadata.len(),
            modified_ns: clip::modified_ns(&metadata),
        })
    }

    /// The sidecar a fresh clip of `request` has, cut with `params`.
    fn sidecar(
        &self,
        recording: &Recording,
        request: &ClipRequest,
        params: &ReceiverParams,
    ) -> Result<ClipSidecar> {
        let Some(center) = self.center else {
            bail!(
                "{}: give its centre frequency (the file name does not give it)",
                recording.path.display()
            );
        };
        let offset_hz = request.frequency_hz.abs_diff(center);
        if offset_hz > u64::from(self.sample_rate / 2) {
            bail!(
                "{} Hz is {offset_hz} Hz from the centre {center} Hz of {}, outside its \
                 {} Hz band",
                request.frequency_hz,
                recording.path.display(),
                self.sample_rate
            );
        }
        let rate = f64::from(self.sample_rate);
        let start_sample = (request.start_seconds * rate).round() as u64;
        let end_sample = request
            .seconds
            .map(|s| start_sample + (s * rate).round() as u64);
        Ok(ClipSidecar {
            format: CLIP_FORMAT.to_string(),
            sample_rate_hz: CHANNEL_RATE,
            frequency_hz: Some(request.frequency_hz),
            modulation: None,
            decimator_fingerprint: clip::decimator_fingerprint(
                self.sample_rate,
                &params.decimation,
            )?,
            source: Some(ClipSource {
                path: clip::source_path_string(&recording.path),
                center_frequency_hz: Some(center),
                sample_rate_hz: self.sample_rate,
                start_sample,
                end_sample,
                file_bytes: Some(self.file_bytes),
                modified_ns: self.modified_ns,
            }),
            if_samples: None,
        })
    }
}

/// Cut the clips of `requests` that are missing or stale, or all of them
/// with `force`, from `recording` in one pass, with the decimator of
/// `params`.
pub fn cut_stale(
    recording: &Recording,
    requests: &[ClipRequest],
    params: &ReceiverParams,
    force: bool,
    report: &mut impl Write,
) -> Result<()> {
    let info = RecordingInfo::read(recording)?;
    let mut stale = Vec::new();
    for request in requests {
        let wanted = info.sidecar(recording, request, params)?;
        if !force && clip::is_fresh(&request.path, &wanted) {
            writeln!(report, "clip fresh: {}", request.path.display())?;
        } else {
            stale.push((request, wanted));
        }
    }
    if stale.is_empty() {
        return Ok(());
    }
    writeln!(
        report,
        "cutting {} clip(s) from {}",
        stale.len(),
        recording.path.display()
    )?;
    let started = std::time::Instant::now();
    cut(recording, &info, &stale, params)?;
    for (request, _) in &stale {
        writeln!(report, "clip written: {}", request.path.display())?;
    }
    writeln!(report, "cut in {:.1} s", started.elapsed().as_secs_f64())?;
    Ok(())
}

/// One channel being cut: its tap of the channelizer and its output.
struct ChannelCut {
    tap: ChannelTap,
    /// Recording samples `[start, end)` that feed the clip.
    start: u64,
    end: u64,
    writer: BufWriter<File>,
    if_samples: u64,
}

impl ChannelCut {
    /// The cut for `sidecar` from `channelizer`, writing to `part`.
    fn new(sidecar: &ClipSidecar, channelizer: &Channelizer, part: &Path) -> Result<Self> {
        let Some(source) = &sidecar.source else {
            bail!("a clip being cut has a source");
        };
        let offset_hz = sidecar.frequency_hz.unwrap_or(0) as f64
            - source.center_frequency_hz.unwrap_or(0) as f64;
        let file =
            File::create(part).with_context(|| format!("cannot create {}", part.display()))?;
        Ok(Self {
            tap: channelizer.tap(offset_hz),
            start: source.start_sample,
            end: source.end_sample.unwrap_or(u64::MAX),
            writer: BufWriter::new(file),
            if_samples: 0,
        })
    }

    /// Write the IF samples of the block `channelizer` just completed
    /// whose recording samples fall in the clip's range; `if_samples` is
    /// a buffer.
    fn process(
        &mut self,
        channelizer: &Channelizer,
        if_samples: &mut Vec<Complex<f32>>,
    ) -> std::io::Result<()> {
        // IF sample m is the filter output at block_start + m·D.
        let first = channelizer.block_start();
        let decimation = channelizer.decimation() as u64;
        let last = first + (channelizer.if_samples_per_block() as u64 - 1) * decimation;
        if last < self.start || first >= self.end {
            return Ok(());
        }
        if_samples.clear();
        self.tap.extract(channelizer, if_samples);
        let input_indices = (0u64..).map(|m| first + m * decimation);
        for (index, out) in input_indices.zip(if_samples.iter()) {
            if (self.start..self.end).contains(&index) {
                self.writer.write_all(&out.re.to_le_bytes())?;
                self.writer.write_all(&out.im.to_le_bytes())?;
                self.if_samples += 1;
            }
        }
        Ok(())
    }
}

/// Where a clip is written until it is complete.
fn part_path(clip: &Path) -> PathBuf {
    clip.with_extension("cf32.part")
}

/// Cut `clips` from `recording` in one pass through one channelizer,
/// as `p25 trunk` channelizes it from its first sample, then move each
/// into place and write its sidecar. As in `p25 trunk`, the IF of the
/// recording's last partial block is never made, so a clip to the end
/// of the recording ends up to a block short of it.
fn cut(
    recording: &Recording,
    info: &RecordingInfo,
    clips: &[(&ClipRequest, ClipSidecar)],
    params: &ReceiverParams,
) -> Result<()> {
    let samples =
        open_recording(&recording.path, recording.format, Some(info.sample_rate))?.samples;
    let mut channelizer = Channelizer::new(info.sample_rate, &params.decimation)?;
    let mut cuts = Vec::with_capacity(clips.len());
    for (request, sidecar) in clips {
        if let Some(dir) = request.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        cuts.push(ChannelCut::new(
            sidecar,
            &channelizer,
            &part_path(&request.path),
        )?);
    }
    let last = cuts.iter().map(|cut| cut.end).max().unwrap_or(0);
    let block = channelizer.samples_per_block() as u64;
    let mut if_samples = Vec::with_capacity(channelizer.if_samples_per_block());
    for sample in samples {
        if !channelizer.push(sample) {
            continue;
        }
        for cut in &mut cuts {
            cut.process(&channelizer, &mut if_samples)?;
        }
        if channelizer.block_start() + block >= last {
            break;
        }
    }
    for ((request, sidecar), mut cut) in clips.iter().zip(cuts) {
        cut.writer.flush()?;
        drop(cut.writer);
        std::fs::rename(part_path(&request.path), &request.path)?;
        let written = ClipSidecar {
            if_samples: Some(cut.if_samples),
            ..sidecar.clone()
        };
        clip::write_sidecar(&request.path, &written)?;
    }
    Ok(())
}

/// One channel at `output_rate`: NCO shift + LPF + decimate, then
/// (unless `--no-normalize`) scale to 0.5 RMS, and write CF32.
///
/// Normalisation needs the whole output's RMS, so the output is held in
/// memory before it is written.
fn resample(args: &FilterArgs, input: &Path, output_rate: u32, output_path: &Path) -> Result<()> {
    let OpenedRecording {
        samples,
        sample_rate,
    } = open_recording(input, args.format, args.sample_rate)?;
    let decimation = DecimationConfig::compute_to(sample_rate, output_rate)?;
    let mut filters = decimation.filters();
    let mut nco = (args.offset != 0.0).then(|| Nco::new(args.offset, f64::from(sample_rate)));

    let mut output_samples: Vec<Complex<f32>> = Vec::new();
    for iq_sample in samples {
        let shifted = match nco.as_mut() {
            Some(nco) => nco.shift(iq_sample),
            None => iq_sample,
        };
        if let Some(out) = decimate(&mut filters, shifted) {
            output_samples.push(out);
        }
    }

    if !args.no_normalize {
        normalize_rms(&mut output_samples);
    }
    write_cf32(output_path, &output_samples)
}

/// Scale samples so the RMS magnitude equals [`TARGET_RMS`].
///
/// Does nothing if the signal has zero energy (avoids division by zero).
fn normalize_rms(samples: &mut [Complex<f32>]) {
    if samples.is_empty() {
        return;
    }

    let sum_sq: f64 = samples
        .iter()
        .map(|s| {
            let re = s.re as f64;
            let im = s.im as f64;
            re * re + im * im
        })
        .sum();

    let rms = (sum_sq / samples.len() as f64).sqrt();
    if rms < 1e-12 {
        return;
    }

    let scale = (TARGET_RMS / rms) as f32;
    for s in samples.iter_mut() {
        s.re *= scale;
        s.im *= scale;
    }
}

/// Write complex samples as interleaved little-endian f32 pairs (CF32).
fn write_cf32(path: &Path, samples: &[Complex<f32>]) -> Result<()> {
    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);

    for s in samples {
        writer.write_all(&s.re.to_le_bytes())?;
        writer.write_all(&s.im.to_le_bytes())?;
    }

    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug::probe::tests::{args as probe_args, write_cf32};
    use crate::debug::probe::{self, ProbeArgs};
    use crate::sdr::cf32_reader::Cf32Reader;
    use crate::test_samples::{Sample, require_sample};
    use std::f32::consts::PI;

    /// Centre frequency of the synthetic recordings, in hertz.
    const CENTER_HZ: u64 = 851_000_000;

    fn write_cf32_file(dir: &Path, name: &str, samples: &[Complex<f32>]) -> PathBuf {
        let path = dir.join(name);
        write_cf32(&path, samples);
        path
    }

    /// A 16-bit stereo PCM WAV of `samples` at `rate`.
    fn write_wav(path: &Path, rate: u32, samples: &[Complex<f32>]) {
        let data: Vec<u8> = samples
            .iter()
            .flat_map(|s| {
                let i = (s.re * 32_767.0) as i16;
                let q = (s.im * 32_767.0) as i16;
                [i.to_le_bytes(), q.to_le_bytes()].concat()
            })
            .collect();
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        for value in [1u16, 2] {
            wav.extend_from_slice(&value.to_le_bytes());
        }
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 4).to_le_bytes());
        for value in [4u16, 16] {
            wav.extend_from_slice(&value.to_le_bytes());
        }
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        std::fs::write(path, wav).unwrap();
    }

    /// Two tones, at +5 kHz and -7 kHz from the centre, at `rate`.
    fn two_tones(rate: f32, count: usize) -> Vec<Complex<f32>> {
        (0..count)
            .map(|n| {
                let t = n as f32 / rate;
                Complex::from_polar(0.3, 2.0 * PI * 5_000.0 * t)
                    + Complex::from_polar(0.2, -2.0 * PI * 7_000.0 * t)
            })
            .collect()
    }

    /// IF samples a clip of a whole recording of `count` samples at
    /// `rate` holds: those of the channelizer's whole blocks.
    fn whole_block_if_samples(rate: u32, count: usize) -> usize {
        let decimation = ReceiverParams::production().decimation;
        let channelizer = Channelizer::new(rate, &decimation).unwrap();
        count / channelizer.samples_per_block() * channelizer.if_samples_per_block()
    }

    fn read_cf32(path: &Path) -> Vec<Complex<f32>> {
        Cf32Reader::open(path, 24_000).unwrap().collect()
    }

    fn compute_rms(samples: &[Complex<f32>]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = samples.iter().map(|s| f64::from(s.norm_sqr())).sum();
        (sum_sq / samples.len() as f64).sqrt()
    }

    fn recording(path: &Path, rate: Option<u32>, center: Option<u64>) -> Recording {
        Recording {
            path: path.to_path_buf(),
            format: IqFormat::Cf32,
            sample_rate_hz: rate,
            center_frequency_hz: center,
            note: None,
        }
    }

    fn request(path: PathBuf, frequency_hz: u64) -> ClipRequest {
        ClipRequest {
            path,
            frequency_hz,
            start_seconds: 0.0,
            seconds: None,
        }
    }

    /// `cut_stale` with the production decimator; its report.
    fn cut_with(
        recording: &Recording,
        requests: &[ClipRequest],
        params: &ReceiverParams,
    ) -> String {
        let mut report = Vec::new();
        cut_stale(recording, requests, params, false, &mut report).unwrap();
        String::from_utf8(report).unwrap()
    }

    #[test]
    fn several_channels_are_cut_in_one_pass_as_the_pipeline_sees_them() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_cf32_file(dir.path(), "wide.cf32", &two_tones(48_000.0, 48_000));
        let up = dir.path().join("up.cf32");
        let down = dir.path().join("down.cf32");
        let requests = [
            request(up.clone(), CENTER_HZ + 5_000),
            request(down.clone(), CENTER_HZ - 7_000),
        ];
        let params = ReceiverParams::production();
        cut_with(
            &recording(&input, Some(48_000), Some(CENTER_HZ)),
            &requests,
            &params,
        );

        // Each tone lands at 0 Hz: a constant after the filter transient.
        for (clip, amplitude) in [(&up, 0.3), (&down, 0.2)] {
            let samples = read_cf32(clip);
            assert_eq!(samples.len(), whole_block_if_samples(48_000, 48_000));
            let settled = &samples[12_000..];
            assert!((compute_rms(settled) - amplitude).abs() < 0.02, "{clip:?}");
        }

        // The clip is the probe's TP1: the IF the pipeline decodes.
        let taps = dir.path().join("taps");
        let probe = ProbeArgs {
            input: Some(input),
            sample_rate: Some(48_000),
            center_freq: Some(CENTER_HZ),
            frequency: Some(CENTER_HZ - 7_000),
            tap: vec!["if".to_string()],
            tap_dir: Some(taps.clone()),
            ..probe_args()
        };
        probe::run(&probe, &mut Vec::new()).unwrap();
        assert_eq!(
            std::fs::read(taps.join("tp1_if.cf32")).unwrap(),
            std::fs::read(&down).unwrap()
        );
    }

    #[test]
    fn the_sidecar_records_the_cut_and_a_fresh_clip_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_cf32_file(dir.path(), "wide.cf32", &two_tones(48_000.0, 9_600));
        let clip = dir.path().join("clips/up.cf32");
        let source = recording(&input, Some(48_000), Some(CENTER_HZ));
        let mut cut_request = request(clip.clone(), CENTER_HZ + 5_000);
        cut_request.start_seconds = 0.05;
        cut_request.seconds = Some(0.1);
        let params = ReceiverParams::production();
        let first = cut_with(&source, std::slice::from_ref(&cut_request), &params);
        assert!(first.contains("cutting 1 clip"), "{first}");

        let sidecar = clip::read_sidecar(&clip).unwrap();
        assert_eq!(sidecar.frequency_hz, Some(CENTER_HZ + 5_000));
        assert_eq!(sidecar.if_samples, Some(2_400));
        assert_eq!(
            sidecar.decimator_fingerprint,
            clip::decimator_fingerprint(48_000, &params.decimation).unwrap()
        );
        let origin = sidecar.source.unwrap();
        assert_eq!(origin.path, input.display().to_string());
        assert_eq!(origin.center_frequency_hz, Some(CENTER_HZ));
        assert_eq!(origin.sample_rate_hz, 48_000);
        assert_eq!(
            (origin.start_sample, origin.end_sample),
            (2_400, Some(7_200))
        );
        assert_eq!(origin.file_bytes, Some(9_600 * 8));
        assert!(origin.modified_ns.is_some());
        assert_eq!(read_cf32(&clip).len(), 2_400);
        assert!(!part_path(&clip).exists());

        let again = cut_with(&source, &[cut_request], &params);
        assert!(
            again.contains("clip fresh") && !again.contains("cutting"),
            "{again}"
        );
    }

    /// #194: a clip is cut from a channelizer run from the recording's
    /// first sample, as in `p25 trunk`, so a clip of part of a recording
    /// is that part of the whole recording's clip, bit for bit, and so
    /// is the probe's IF over that part.
    #[test]
    fn a_clip_of_part_of_a_recording_is_that_part_of_the_whole_clip() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_cf32_file(dir.path(), "wide.cf32", &two_tones(48_000.0, 9_600));
        let source = recording(&input, Some(48_000), Some(CENTER_HZ));
        let whole = dir.path().join("whole.cf32");
        let part = dir.path().join("part.cf32");
        let mut part_request = request(part.clone(), CENTER_HZ + 5_000);
        part_request.start_seconds = 0.05;
        part_request.seconds = Some(0.1);
        let requests = [request(whole.clone(), CENTER_HZ + 5_000), part_request];
        cut_with(&source, &requests, &ReceiverParams::production());

        // 0.05 s is recording sample 2,400, IF sample 1,200.
        assert_eq!(read_cf32(&part), read_cf32(&whole)[1_200..3_600]);

        // The probe's TP1 over the same range is the same clip.
        let taps = dir.path().join("taps");
        let probe = ProbeArgs {
            input: Some(input),
            sample_rate: Some(48_000),
            center_freq: Some(CENTER_HZ),
            frequency: Some(CENTER_HZ + 5_000),
            tap: vec!["if".to_string()],
            tap_dir: Some(taps.clone()),
            start: 0.05,
            seconds: Some(0.1),
            ..probe_args()
        };
        probe::run(&probe, &mut Vec::new()).unwrap();
        assert_eq!(
            std::fs::read(taps.join("tp1_if.cf32")).unwrap(),
            std::fs::read(&part).unwrap()
        );
    }

    #[test]
    fn a_decimator_change_cuts_the_clip_again() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_cf32_file(dir.path(), "wide.cf32", &two_tones(48_000.0, 9_600));
        let clip = dir.path().join("up.cf32");
        let source = recording(&input, Some(48_000), Some(CENTER_HZ));
        let requests = [request(clip.clone(), CENTER_HZ)];
        cut_with(&source, &requests, &ReceiverParams::production());
        let before = std::fs::read(&clip).unwrap();

        let mut narrow = ReceiverParams::production();
        crate::params::registry::set(&mut narrow, "decimation.cutoff_hz", 3_000.0).unwrap();
        let report = cut_with(&source, &requests, &narrow);
        assert!(report.contains("cutting 1 clip"), "{report}");
        let sidecar = clip::read_sidecar(&clip).unwrap();
        assert_eq!(
            sidecar.decimator_fingerprint,
            clip::decimator_fingerprint(48_000, &narrow.decimation).unwrap()
        );
        // The 3 kHz cutoff removes the +5 kHz tone the default kept.
        assert_ne!(std::fs::read(&clip).unwrap(), before);
    }

    #[test]
    fn a_wav_gives_its_rate_and_centre() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir
            .path()
            .join(format!("SDRconnect_IQ_x_{CENTER_HZ}HZ.wav"));
        write_wav(&input, 48_000, &two_tones(48_000.0, 4_800));
        let args = FilterArgs {
            input: Some(input.clone()),
            format: IqFormat::Cf32,
            sample_rate: None,
            center_freq: None,
            frequency: vec![CENTER_HZ + 5_000, CENTER_HZ],
            clip_dir: Some(dir.path().join("clips")),
            clip_set: None,
            start: 0.0,
            seconds: None,
            force: false,
            set: Vec::new(),
            params: None,
            offset: 0.0,
            output_rate: None,
            output: None,
            no_normalize: false,
        };
        run(&args, &mut Vec::new()).unwrap();
        let stem = input.file_stem().unwrap().to_string_lossy().into_owned();
        let clip = dir
            .path()
            .join(format!("clips/{stem}_{}.cf32", CENTER_HZ + 5_000));
        let sidecar = clip::read_sidecar(&clip).unwrap();
        let origin = sidecar.source.unwrap();
        assert_eq!(origin.sample_rate_hz, 48_000);
        assert_eq!(origin.center_frequency_hz, Some(CENTER_HZ));
        assert_eq!(
            read_cf32(&clip).len(),
            whole_block_if_samples(48_000, 4_800)
        );
        assert!(
            dir.path()
                .join(format!("clips/{stem}_{CENTER_HZ}.json"))
                .exists()
        );
    }

    #[test]
    fn a_channel_outside_the_band_or_without_a_centre_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_cf32_file(dir.path(), "wide.cf32", &two_tones(48_000.0, 480));
        let clip = dir.path().join("x.cf32");
        let far = [request(clip.clone(), CENTER_HZ + 30_000)];
        let params = ReceiverParams::production();
        let error = cut_stale(
            &recording(&input, Some(48_000), Some(CENTER_HZ)),
            &far,
            &params,
            false,
            &mut Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("outside its 48000 Hz band"), "{error}");
        let near = [request(clip, CENTER_HZ)];
        let error = cut_stale(
            &recording(&input, Some(48_000), None),
            &near,
            &params,
            false,
            &mut Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("centre frequency"), "{error}");
        let error = cut_stale(
            &recording(&input, None, Some(CENTER_HZ)),
            &near,
            &params,
            false,
            &mut Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("sample rate"), "{error}");
    }

    // -- one channel at any rate --

    /// Arguments for one channel of `input` at `output_rate` into `output`.
    fn one_channel(
        input: &Path,
        sample_rate: u32,
        output_rate: u32,
        output: &Path,
        no_normalize: bool,
    ) -> FilterArgs {
        FilterArgs {
            input: Some(input.to_path_buf()),
            format: IqFormat::Cf32,
            sample_rate: Some(sample_rate),
            center_freq: None,
            frequency: Vec::new(),
            clip_dir: None,
            clip_set: None,
            start: 0.0,
            seconds: None,
            force: false,
            set: Vec::new(),
            params: None,
            offset: 0.0,
            output_rate: Some(output_rate),
            output: Some(output.display().to_string()),
            no_normalize,
        }
    }

    fn tone(rate: f32, amplitude: f32, count: usize) -> Vec<Complex<f32>> {
        (0..count)
            .map(|i| {
                let t = i as f32 / rate;
                Complex::new((2.0 * PI * 1000.0 * t).cos() * amplitude, 0.0)
            })
            .collect()
    }

    #[test]
    fn decimation_produces_correct_sample_count() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_cf32_file(dir.path(), "in.cf32", &tone(48_000.0, 0.5, 48_000));
        let out_path = dir.path().join("out.cf32");
        run(
            &one_channel(&input, 48_000, 24_000, &out_path, true),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(read_cf32(&out_path).len(), 24_000);
    }

    #[test]
    fn output_cf32_is_readable_round_trip() {
        // DC at the same rate (factor-1 LPF): after the ~25-sample
        // transient, DC passes through.
        let dir = tempfile::tempdir().unwrap();
        let input = write_cf32_file(dir.path(), "in.cf32", &vec![Complex::new(0.3, -0.4); 1000]);
        let out_path = dir.path().join("out.cf32");
        run(
            &one_channel(&input, 24_000, 24_000, &out_path, true),
            &mut Vec::new(),
        )
        .unwrap();
        let output = read_cf32(&out_path);
        assert_eq!(output.len(), 1000);
        for (i, s) in output.iter().enumerate().skip(60) {
            assert!(
                (s.re - 0.3).abs() < 1e-3,
                "sample {i} real mismatch: {}",
                s.re
            );
            assert!(
                (s.im + 0.4).abs() < 1e-3,
                "sample {i} imag mismatch: {}",
                s.im
            );
        }
    }

    #[test]
    fn normalization_sets_rms_to_target() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_cf32_file(dir.path(), "in.cf32", &tone(48_000.0, 0.1, 48_000));
        let out_path = dir.path().join("normalized.cf32");
        run(
            &one_channel(&input, 48_000, 24_000, &out_path, false),
            &mut Vec::new(),
        )
        .unwrap();
        let output = read_cf32(&out_path);
        let rms = compute_rms(&output[output.len() / 2..]);
        assert!(
            (rms - 0.5).abs() < 0.05,
            "normalized RMS should be ~0.5, got {rms}"
        );
    }

    #[test]
    fn no_normalize_preserves_original_level() {
        let samples = vec![Complex::new(0.3, 0.0); 1000];
        let dir = tempfile::tempdir().unwrap();
        let input = write_cf32_file(dir.path(), "in.cf32", &samples);
        let out_path = dir.path().join("raw.cf32");
        run(
            &one_channel(&input, 24_000, 24_000, &out_path, true),
            &mut Vec::new(),
        )
        .unwrap();
        let output_rms = compute_rms(&read_cf32(&out_path));
        let input_rms = compute_rms(&samples);
        assert!(
            (output_rms - input_rms).abs() < 0.01,
            "raw output RMS {output_rms} should match input RMS {input_rms}"
        );
    }

    #[test]
    fn rejects_indivisible_output_rate() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_cf32_file(dir.path(), "in.cf32", &vec![Complex::new(0.0, 0.0); 100]);
        let out_path = dir.path().join("out.cf32");
        let error = run(
            &one_channel(&input, 48_000, 44_100, &out_path, true),
            &mut Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("not a multiple of 44100"), "{error}");
    }

    /// Gold voice capture, u8 at 2.4 MS/s.
    const GOLD_U8: Sample = Sample {
        path: "samples/iq/audio/gold_voice_852462500.u8",
        variable: "TRUNKER_GOLD_VOICE_U8",
    };

    /// The same capture, already filtered to CF32 at 24 kHz.
    const GOLD_CF32_24K: Sample = Sample {
        path: "samples/iq/audio/gold_voice_852462500_24k.cf32",
        variable: "TRUNKER_GOLD_VOICE_24K_CF32",
    };

    #[test]
    #[ignore]
    fn gold_file_filter_produces_readable_output() {
        let Some(gold_u8_path) = require_sample(&GOLD_U8) else {
            return;
        };
        let Some(gold_cf32_path) = require_sample(&GOLD_CF32_24K) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("filtered_24k.cf32");
        let mut args = one_channel(&gold_u8_path, 2_400_000, 24_000, &out_path, false);
        args.format = IqFormat::U8;
        run(&args, &mut Vec::new()).unwrap();

        let output = read_cf32(&out_path);
        assert!(!output.is_empty(), "filtered output should not be empty");
        let gold = read_cf32(&gold_cf32_path);
        let diff = output.len().abs_diff(gold.len());
        assert!(
            diff <= 1,
            "sample count diff {diff} (output={}, gold={})",
            output.len(),
            gold.len()
        );
    }
}
