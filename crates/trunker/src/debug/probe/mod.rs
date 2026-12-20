//! `p25 debug probe` and `p25 debug params`: the developer bench (#172).
//!
//! The probe decodes ONE channel, from a wideband recording or from a
//! 24 kHz IF clip, with receiver parameters chosen on the command line,
//! and records the test points asked for. Nothing here is reachable from
//! `p25 cc`, `p25 trunk` or live mode: users get no RF knobs. See
//! docs/TUNING.md.

pub mod clip;
pub mod pulse;
mod recorder;
pub(crate) mod stats;
pub mod taps;

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::{Args, ValueEnum};
use num_complex::Complex;
use serde_json::json;

use self::clip::{CLIP_FORMAT, ClipSidecar, ClipSource};
use self::recorder::Recorder;
use super::clip_set::ClipRole;
use super::{DebugModulation, IqFormat};
use crate::decode::quality::{CallQuality, ChannelQuality, ChannelRole, VoiceQualityTap};
use crate::dsp::channelizer::SingleChannel;
use crate::output::event_handler::{self, GatedVocoder};
use crate::output::json::channel_quality_line;
use crate::p25::ident::IdentTable;
use crate::p25::nid::{DataUnit, NidIntegrityPolicy};
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::Frequency;
use crate::params::ReceiverParams;
use crate::params::registry;
use crate::pipeline::{CHANNEL_RATE, ChannelPipeline, DecimationError, Modulation, PipelineConfig};
use crate::sdr::cf32_reader::Cf32Reader;
use crate::sdr::u8_reader::U8Reader;
use crate::sdr::wav_reader::{self, WavIqReader};

/// Arguments of `p25 debug probe`.
#[derive(Debug, Args)]
pub struct ProbeArgs {
    /// Wideband recording: CF32, U8, or an SDRconnect WAV.
    #[arg(short, long, required_unless_present = "clip", conflicts_with = "clip")]
    pub input: Option<PathBuf>,

    /// Sample format of --input (a WAV is recognised by its header).
    #[arg(long, default_value = "cf32")]
    pub format: IqFormat,

    /// Sample rate of --input in hertz (a WAV header gives its own).
    #[arg(short, long)]
    pub sample_rate: Option<u32>,

    /// Centre frequency of --input in hertz (an SDRconnect WAV name gives
    /// its own).
    #[arg(long)]
    pub center_freq: Option<u64>,

    /// Channel to decode, in hertz. Without it, the centre is decoded.
    #[arg(short, long)]
    pub frequency: Option<u64>,

    /// A 24 kHz IF clip (CF32, with its sidecar `.json`) instead of
    /// --input. TP1 writes such a clip.
    #[arg(long)]
    pub clip: Option<PathBuf>,

    /// Modulation: cqpsk (default) or c4fm.
    #[arg(short, long, default_value = "cqpsk")]
    pub modulation: DebugModulation,

    /// What the channel carries: control (default) or voice. It sets the
    /// sync timeout as `p25 trunk` does for that channel
    /// (`framing.cc_sync_timeout_samples` or
    /// `framing.voice_sync_timeout_samples`), and the production
    /// parameters --params and --set apply to: a voice channel's tracking
    /// loops are slower (#201).
    #[arg(long, default_value = "control")]
    pub role: ClipRole,

    /// Set a receiver parameter, KEY=VALUE. Repeatable; applied after
    /// --params. `p25 debug params` lists the keys.
    #[arg(long = "set", value_name = "KEY=VALUE")]
    pub set: Vec<String>,

    /// Receiver parameters from a JSON file (flat or nested keys).
    #[arg(long, value_name = "FILE")]
    pub params: Option<PathBuf>,

    /// Test points to record: TP1..TP10, their names, or all.
    /// Comma-separated or repeated.
    #[arg(long, value_delimiter = ',')]
    pub tap: Vec<String>,

    /// Directory for the tap files (created if missing).
    #[arg(long, value_name = "DIR")]
    pub tap_dir: Option<PathBuf>,

    /// Print per-stage statistics for every second of IF, then a summary
    /// and the channel's quality line.
    #[arg(long)]
    pub stats: bool,

    /// TP5: symbols each side averaged by the data-aided carrier track.
    #[arg(long, value_name = "SYMBOLS", default_value_t = pulse::DEFAULT_TRACK_HALF_WINDOW)]
    pub pulse_track_symbols: usize,

    /// TP5: also divide out the tracked amplitude (simulcast fading).
    #[arg(long)]
    pub pulse_amplitude_track: bool,

    /// Skip this many seconds of input first. They are read, and a
    /// recording's are channelized so the IF is the one `p25 trunk` cuts,
    /// but not decoded.
    #[arg(long, value_name = "SECONDS", default_value_t = 0.0)]
    pub start: f64,

    /// Stop after this many seconds of input (after --start).
    #[arg(long, value_name = "SECONDS")]
    pub seconds: Option<f64>,
}

/// How `p25 debug params` prints the registry.
#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum ParamsFormat {
    /// One line per key: value, range, meaning.
    #[default]
    Text,
    /// The parameters as one flat JSON object (a `--params` file).
    Json,
    /// The docs/TUNING.md table of keys, defaults and ranges.
    Markdown,
}

/// The production parameters of a `role` channel
/// ([`ClipRole::production_params`]), with `file` and then `assignments`
/// applied.
pub fn load_params(
    role: ClipRole,
    assignments: &[String],
    file: Option<&Path>,
) -> Result<ReceiverParams> {
    let mut params = role.production_params();
    if let Some(file) = file {
        registry::apply_file(&mut params, file)?;
    }
    for assignment in assignments {
        registry::apply_assignment(&mut params, assignment)?;
    }
    registry::validate(&params)?;
    Ok(params)
}

/// `p25 debug params`: print the registry with `params`' values.
pub fn print_params(
    params: &ReceiverParams,
    format: ParamsFormat,
    output: &mut impl Write,
) -> Result<()> {
    match format {
        ParamsFormat::Json => writeln!(
            output,
            "{}",
            serde_json::to_string_pretty(&registry::to_json(params))?
        )?,
        ParamsFormat::Markdown => write!(output, "{}", registry::markdown_table())?,
        ParamsFormat::Text => {
            for spec in registry::list() {
                let value = spec.format(spec.get(params));
                let range = format!("[{}, {}]", spec.format(spec.min), spec.format(spec.max));
                writeln!(
                    output,
                    "{:<34} {value:>12}  {range:<20} {}",
                    spec.key, spec.doc
                )?;
            }
        }
    }
    Ok(())
}

/// Where the probe's samples come from.
struct ProbeInput {
    /// The samples, at `sample_rate`.
    samples: Box<dyn Iterator<Item = Complex<f32>>>,
    /// Sample rate in hertz.
    sample_rate: u32,
    /// Cuts the channel's 24 kHz IF out of a recording as `p25 trunk`
    /// does (#194); `None` for a clip, which is already the IF.
    channel: Option<SingleChannel>,
    /// What TP1's sidecar records: the samples' origin.
    sidecar: ClipSidecar,
}

/// Open `--clip` or `--input`.
fn open_input(args: &ProbeArgs, params: &ReceiverParams) -> Result<ProbeInput> {
    let modulation = Some(args.modulation);
    if let Some(clip) = &args.clip {
        return open_clip(clip, modulation, params);
    }
    let Some(path) = &args.input else {
        bail!("give --input FILE (with --frequency HZ) or --clip FILE");
    };
    let OpenedRecording {
        samples,
        sample_rate,
    } = open_recording(path, args.format, args.sample_rate)?;
    let center = args
        .center_freq
        .or_else(|| wav_reader::center_frequency_from_filename(path));
    let offset_hz = match (args.frequency, center) {
        (Some(frequency), Some(center)) => frequency as f64 - center as f64,
        (Some(_), None) => bail!("--frequency needs --center-freq: the file name does not give it"),
        (None, _) => 0.0,
    };
    let channel = SingleChannel::new(sample_rate, offset_hz, &params.decimation)?;
    let metadata = std::fs::metadata(path).ok();
    let sidecar = ClipSidecar {
        format: CLIP_FORMAT.to_string(),
        sample_rate_hz: CHANNEL_RATE,
        frequency_hz: args.frequency.or(center),
        modulation,
        decimator_fingerprint: clip::decimator_fingerprint(sample_rate, &params.decimation)?,
        source: Some(ClipSource {
            path: clip::source_path_string(path),
            center_frequency_hz: center,
            sample_rate_hz: sample_rate,
            start_sample: 0,
            end_sample: None,
            file_bytes: metadata.as_ref().map(std::fs::Metadata::len),
            modified_ns: metadata.as_ref().and_then(clip::modified_ns),
        }),
        if_samples: None,
    };
    Ok(ProbeInput {
        samples,
        sample_rate,
        channel: Some(channel),
        sidecar,
    })
}

/// Open an IF clip; warn if another decimator cut it.
fn open_clip(
    clip: &Path,
    modulation: Option<DebugModulation>,
    params: &ReceiverParams,
) -> Result<ProbeInput> {
    let mut sidecar = clip::read_sidecar(clip)?;
    let source_rate = sidecar.source.as_ref().map(|source| source.sample_rate_hz);
    let wanted = source_rate
        .map(|rate| clip::decimator_fingerprint(rate, &params.decimation))
        .transpose()?;
    if wanted.is_some_and(|wanted| wanted != sidecar.decimator_fingerprint) {
        tracing::warn!(
            clip = %clip.display(),
            "the clip was cut by another decimator; decimation.* keys do not apply to a clip"
        );
    }
    sidecar.modulation = modulation;
    Ok(ProbeInput {
        samples: Box::new(Cf32Reader::open(clip, CHANNEL_RATE)?),
        sample_rate: CHANNEL_RATE,
        channel: None,
        sidecar,
    })
}

/// An opened recording.
pub(crate) struct OpenedRecording {
    /// Its samples.
    pub(crate) samples: Box<dyn Iterator<Item = Complex<f32>>>,
    /// Its sample rate, in hertz.
    pub(crate) sample_rate: u32,
}

/// Open a CF32, U8 or WAV recording. A WAV gives its own rate; the
/// others need `sample_rate`.
pub(crate) fn open_recording(
    path: &Path,
    format: IqFormat,
    sample_rate: Option<u32>,
) -> Result<OpenedRecording> {
    let (samples, sample_rate): (Box<dyn Iterator<Item = Complex<f32>>>, u32) =
        if wav_reader::is_wav_file(path)? {
            let reader = WavIqReader::open(path)?;
            let rate = reader.sample_rate();
            (Box::new(reader), rate)
        } else {
            let Some(rate) = sample_rate else {
                bail!(
                    "--sample-rate is needed for a {format:?} recording (only a WAV gives its own)"
                );
            };
            match format {
                IqFormat::Cf32 => (Box::new(Cf32Reader::open(path, rate)?), rate),
                IqFormat::U8 => (Box::new(U8Reader::open(path, rate)?), rate),
            }
        };
    Ok(OpenedRecording {
        samples,
        sample_rate,
    })
}

/// Narrow the source range TP1's sidecar records to the input samples
/// the probe decodes: `limit` of them after `skip`. A clip's sample is
/// its source's decimation factor of source samples.
fn narrow_source(input: &mut ProbeInput, skip: u64, limit: Option<u64>) {
    let at_if = input.channel.is_none();
    let Some(source) = input.sidecar.source.as_mut() else {
        return;
    };
    let factor = if at_if {
        u64::from(source.sample_rate_hz / CHANNEL_RATE)
    } else {
        1
    };
    source.start_sample += skip * factor;
    if let Some(limit) = limit {
        let end = source.start_sample + limit * factor;
        source.end_sample = Some(source.end_sample.map_or(end, |old| old.min(end)));
    }
}

/// `seconds` of input at `sample_rate` (hertz), in samples.
fn seconds_to_samples(seconds: f64, sample_rate: u32) -> u64 {
    (seconds * f64::from(sample_rate)).round() as u64
}

/// The pipeline the bench decodes one channel's 24 kHz IF with, framed
/// as `p25 trunk` frames that channel: strict NID (the default policy)
/// and the control or voice sync timeout of `params`. `voice` is the
/// voice channel's frequency (it labels the pipeline's logs, as in
/// `p25 trunk`), `None` for a control channel.
///
/// Unlike `p25 trunk`, a voice channel is decoded continuously, not once
/// per grant, and its Costas loop is not seeded from the control channel.
pub(crate) fn bench_pipeline(
    modulation: Modulation,
    params: &ReceiverParams,
    voice: Option<Frequency>,
) -> Result<ChannelPipeline, DecimationError> {
    let framing = &params.framing;
    let timeout = match voice {
        Some(_) => framing.voice_sync_timeout_samples,
        None => framing.cc_sync_timeout_samples,
    };
    let config = PipelineConfig {
        sample_rate: CHANNEL_RATE,
        modulation,
        nid_integrity: NidIntegrityPolicy::Strict,
        sync_timeout_samples: Some(timeout),
    };
    let mut pipeline = ChannelPipeline::with_params_at_if(config, params)?;
    if let Some(frequency) = voice {
        pipeline.set_voice_frequency(frequency);
    }
    Ok(pipeline)
}

/// `p25 debug probe`: decode, record the taps, print events (and, with
/// `--stats`, statistics) to `output`.
pub fn run(args: &ProbeArgs, output: &mut impl Write) -> Result<()> {
    let params = load_params(args.role, &args.set, args.params.as_deref())?;
    let modulation = Modulation::from(args.modulation);
    let taps = taps::parse_taps(&args.tap, modulation)?;
    let mut input = open_input(args, &params)?;
    let voice = (args.role == ClipRole::Voice)
        .then(|| Frequency::from_hz(input.sidecar.frequency_hz.unwrap_or(0)));
    let mut pipeline = bench_pipeline(modulation, &params, voice)?;
    if let Some(dir) = &args.tap_dir {
        std::fs::create_dir_all(dir)?;
        taps::write_json(&dir.join("params.json"), &registry::to_json(&params))?;
    }
    let track = pulse::CarrierTrack {
        half_window: args.pulse_track_symbols,
        amplitude: args.pulse_amplitude_track,
    };
    let mut recorder = Recorder::new(args.tap_dir.as_deref(), &taps, args.stats, track)?;
    let skip = seconds_to_samples(args.start, input.sample_rate);
    let limit = args
        .seconds
        .map(|seconds| seconds_to_samples(seconds, input.sample_rate));
    narrow_source(&mut input, skip, limit);
    let limit = limit.unwrap_or(u64::MAX);
    let tally = decode(
        &mut input,
        skip,
        limit,
        &mut pipeline,
        &mut recorder,
        output,
    )?;
    if args.stats {
        for line in recorder.summary() {
            writeln!(output, "{line}")?;
        }
        let channel = tally.channel(&input.sidecar, &mut pipeline);
        writeln!(output, "{}", channel_quality_line(&channel, modulation))?;
    }
    let extra = json!({
        "modulation": args.modulation,
        "frequency_hz": input.sidecar.frequency_hz,
        "source": input.sidecar.source,
        "params": registry::to_json(&params),
        "changed": registry::changed(&params),
    });
    recorder.finish(&extra, serde_json::to_value(&input.sidecar)?)
}

/// The pipeline's framing counters at the last look.
#[derive(Debug, Default)]
struct Counters {
    coasts: u64,
    rejected: u64,
    resets: u64,
}

impl Counters {
    /// Report what changed since the last call to `recorder`.
    fn update(&mut self, pipeline: &ChannelPipeline, recorder: &mut Recorder) {
        let now = Self {
            coasts: pipeline.coasted_syncs(),
            rejected: pipeline.coasts_rejected(),
            resets: pipeline.sync_timeout_resets(),
        };
        if (now.coasts, now.rejected, now.resets) != (self.coasts, self.rejected, self.resets) {
            recorder.note_counters(
                now.coasts - self.coasts,
                now.rejected - self.rejected,
                now.resets - self.resets,
            );
            *self = now;
        }
    }
}

/// Decode the input samples from `skip` up to `limit` of them: a clip's
/// IF samples, or the IF samples a recording's channel yields there. A
/// recording is channelized from its first sample, and read until the
/// block holding the last sample wanted completes, so every IF sample is
/// the one `p25 trunk` cuts (#194).
fn decode(
    input: &mut ProbeInput,
    skip: u64,
    limit: u64,
    pipeline: &mut ChannelPipeline,
    recorder: &mut Recorder,
    output: &mut impl Write,
) -> Result<ChannelTally> {
    let mut decode = ProbeDecode::new();
    let wanted = skip..skip.saturating_add(limit);
    let Some(channel) = input.channel.as_mut() else {
        let count = usize::try_from(limit).unwrap_or(usize::MAX);
        let skip = usize::try_from(skip).unwrap_or(usize::MAX);
        for sample in input.samples.by_ref().skip(skip).take(count) {
            decode.feed(sample, pipeline, recorder, output)?;
        }
        return Ok(decode.tally);
    };
    let decimation = channel.decimation() as u64;
    for (index, sample) in (0u64..).zip(input.samples.by_ref()) {
        let if_samples = channel.push(sample);
        if if_samples.is_empty() {
            continue;
        }
        // IF sample m of the block ending at input `index` is the filter
        // output at input block_start + m·D.
        let block_start = index + 1 - if_samples.len() as u64 * decimation;
        let input_indices = (0u64..).map(|m| block_start + m * decimation);
        for (input_index, &if_sample) in input_indices.zip(if_samples) {
            if wanted.contains(&input_index) {
                decode.feed(if_sample, pipeline, recorder, output)?;
            }
        }
        if index + 1 >= wanted.end {
            break;
        }
    }
    Ok(decode.tally)
}

/// What the probe keeps between IF samples.
struct ProbeDecode {
    tally: ChannelTally,
    ident_table: IdentTable,
    tsbk_count: u64,
    decoder: Option<GatedVocoder>,
    counters: Counters,
}

impl ProbeDecode {
    /// Nothing decoded yet.
    fn new() -> Self {
        Self {
            tally: ChannelTally::new(CHANNEL_RATE),
            ident_table: IdentTable::new(),
            tsbk_count: 0,
            decoder: None,
            counters: Counters::default(),
        }
    }

    /// Run one IF sample through `pipeline`, recording its taps, and
    /// print the event it completes and the taps' lines to `output`.
    fn feed(
        &mut self,
        sample: Complex<f32>,
        pipeline: &mut ChannelPipeline,
        recorder: &mut Recorder,
        output: &mut impl Write,
    ) -> Result<()> {
        let event = pipeline.process_sample_probed(sample, recorder);
        self.counters.update(pipeline, recorder);
        if let Some(event) = event {
            recorder.note_event(&event);
            self.tally.observe(&event, pipeline);
            let nac = pipeline.current_nac();
            event_handler::handle_receiver_event(
                nac,
                &mut self.ident_table,
                &mut self.tsbk_count,
                &mut self.decoder,
                None,
                event,
                output,
            );
        }
        for line in recorder.take_lines() {
            writeln!(output, "{line}")?;
        }
        Ok(())
    }
}

/// The channel's quality over the probe, as `--quality` measures it.
pub(crate) struct ChannelTally {
    voice: VoiceQualityTap,
    quality: CallQuality,
    /// Voice transmissions seen (an HDU or LDU after anything else).
    calls: u64,
    in_call: bool,
}

impl ChannelTally {
    /// An empty tally for a pipeline fed at `sample_rate` (hertz).
    pub(crate) fn new(sample_rate: u32) -> Self {
        Self {
            voice: VoiceQualityTap::new(sample_rate),
            quality: CallQuality::default(),
            calls: 0,
            in_call: false,
        }
    }

    /// Count one pipeline event.
    pub(crate) fn observe(&mut self, event: &ReceiverEvent, pipeline: &mut ChannelPipeline) {
        if let ReceiverEvent::Nid(nid) = event {
            let voice = matches!(
                nid.data_unit,
                DataUnit::VoiceHeader | DataUnit::VoiceLcFrameGroup | DataUnit::VoiceCcFrameGroup
            );
            self.calls += u64::from(voice && !self.in_call);
            self.in_call = voice;
        }
        if let Some(mut quality) = self.voice.observe(event, pipeline.sample_count()) {
            quality.symbols = pipeline.take_symbol_quality();
            self.quality.add(&quality);
        }
    }

    /// Voice transmissions seen.
    pub(crate) fn calls(&self) -> u64 {
        self.calls
    }

    /// The quality sums so far, with the symbols the pipeline measured
    /// since the last voice event.
    pub(crate) fn quality(&self, pipeline: &mut ChannelPipeline) -> CallQuality {
        let mut quality = self.quality;
        quality.symbols.merge(&pipeline.take_symbol_quality());
        quality
    }

    /// The channel's quality line: a voice channel if it carried voice.
    fn channel(&self, sidecar: &ClipSidecar, pipeline: &mut ChannelPipeline) -> ChannelQuality {
        let quality = self.quality(pipeline);
        let role = if quality.decoded_frames() > 0 {
            ChannelRole::Voice
        } else {
            ChannelRole::Control
        };
        ChannelQuality {
            frequency: Frequency::from_hz(sidecar.frequency_hz.unwrap_or(0)),
            role,
            calls: self.calls,
            quality,
            idle_power: pipeline.idle_power(),
            carrier_offset_hz: (role == ChannelRole::Control)
                .then(|| pipeline.carrier_offset_hz())
                .flatten(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::pulse::{self, encode_tsbk, is_status_position, word_dibits};
    use super::taps::TapId;
    use super::*;
    use crate::dsp::cqpsk_mod::{cqpsk_modulate, nyquist_raised_cosine};
    use crate::dsp::sync::sync_pattern_to_dibits;
    use crate::p25::nid::NidWord;
    use crate::p25::types::{Dibit, Nac};
    use serde_json::Value;

    /// NAC of the synthetic signal.
    const TEST_NAC: u16 = 0x5FC;

    /// A TSBK with a valid CRC, seeded.
    pub(crate) fn tsbk_bytes(seed: u8, last_block: bool) -> [u8; 12] {
        let mut bytes = [0u8; 12];
        for (i, byte) in bytes.iter_mut().take(10).enumerate() {
            *byte = seed
                .wrapping_mul(37)
                .wrapping_add((i as u8).wrapping_mul(53));
        }
        bytes[0] = (bytes[0] & 0x3F) | if last_block { 0x80 } else { 0 };
        let crc = crate::p25::crc::crc16(&bytes[..10]);
        bytes[10..].copy_from_slice(&crc.to_be_bytes());
        bytes
    }

    /// One TSDU of two TSBKs: sync, NID, blocks, status symbols.
    fn tsdu_dibits(seed: u8) -> Vec<Dibit> {
        let nid = NidWord::encode(Nac::new(TEST_NAC), DataUnit::TrunkingSignaling).value();
        let blocks = [
            tsbk_bytes(seed, false),
            tsbk_bytes(seed.wrapping_add(1), true),
        ];
        let mut data = word_dibits(nid, 32).chain(blocks.iter().flat_map(encode_tsbk));
        let mut dibits = sync_pattern_to_dibits().to_vec();
        loop {
            if is_status_position(dibits.len()) {
                dibits.push(Dibit::new(0b01));
                continue;
            }
            match data.next() {
                Some(dibit) => dibits.push(dibit),
                None => return dibits,
            }
        }
    }

    /// `units` TSDUs back to back, modulated at `samples_per_symbol` with
    /// a raised cosine of `rolloff`, offset by `offset_hz` at
    /// `sample_rate`, at amplitude 0.3.
    pub(crate) fn signal(
        units: u8,
        samples_per_symbol: usize,
        rolloff: f32,
        offset_hz: f64,
    ) -> Vec<Complex<f32>> {
        let dibits: Vec<Dibit> = (0..units).flat_map(|unit| tsdu_dibits(unit * 2)).collect();
        let sample_rate = 4800.0 * samples_per_symbol as f64;
        cqpsk_modulate(&dibits, samples_per_symbol, rolloff)
            .into_iter()
            .enumerate()
            .map(|(n, sample)| {
                let phase = std::f64::consts::TAU * offset_hz * n as f64 / sample_rate;
                sample * 0.3 * Complex::from_polar(1.0, phase as f32)
            })
            .collect()
    }

    /// Write `samples` as CF32 to `path`.
    pub(crate) fn write_cf32(path: &Path, samples: &[Complex<f32>]) {
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|s| s.re.to_le_bytes().into_iter().chain(s.im.to_le_bytes()))
            .collect();
        std::fs::write(path, bytes).unwrap();
    }

    /// Write `samples` as an IF clip in `dir`.
    fn write_clip(dir: &Path, samples: &[Complex<f32>]) -> PathBuf {
        let path = dir.join("clip.cf32");
        write_cf32(&path, samples);
        let sidecar = ClipSidecar {
            format: CLIP_FORMAT.to_string(),
            sample_rate_hz: CHANNEL_RATE,
            frequency_hz: Some(851_000_000),
            modulation: None,
            decimator_fingerprint: String::new(),
            source: None,
            if_samples: Some(samples.len() as u64),
        };
        clip::write_sidecar(&path, &sidecar).unwrap();
        path
    }

    pub(crate) fn args() -> ProbeArgs {
        ProbeArgs {
            input: None,
            format: IqFormat::Cf32,
            sample_rate: None,
            center_freq: None,
            frequency: None,
            clip: None,
            modulation: DebugModulation::Cqpsk,
            role: ClipRole::Control,
            set: Vec::new(),
            params: None,
            tap: Vec::new(),
            tap_dir: None,
            stats: false,
            pulse_track_symbols: pulse::DEFAULT_TRACK_HALF_WINDOW,
            pulse_amplitude_track: false,
            start: 0.0,
            seconds: None,
        }
    }

    /// Run the probe; its stdout as JSON values.
    fn run_to_lines(args: &ProbeArgs) -> Vec<Value> {
        let mut output = Vec::new();
        run(args, &mut output).unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The `records` of a stream tap's header.
    fn records(dir: &Path, tap: TapId) -> u64 {
        let header = std::fs::read_to_string(dir.join(format!("{}.json", tap.stem()))).unwrap();
        let header: Value = serde_json::from_str(&header).unwrap();
        header["records"].as_u64().unwrap()
    }

    /// Lines of an event tap.
    fn events(dir: &Path, tap: TapId) -> Vec<Value> {
        let text = std::fs::read_to_string(dir.join(format!("{}.jsonl", tap.stem()))).unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn tsbk_lines(lines: &[Value]) -> usize {
        lines
            .iter()
            .filter(|line| line.get("opcode").is_some())
            .count()
    }

    #[test]
    fn probe_writes_every_tap_with_consistent_lengths() {
        let dir = tempfile::tempdir().unwrap();
        let samples = signal(30, 5, 0.2, 0.0);
        let taps = dir.path().join("taps");
        let probe = ProbeArgs {
            clip: Some(write_clip(dir.path(), &samples)),
            tap: vec!["all".to_string()],
            tap_dir: Some(taps.clone()),
            stats: true,
            ..args()
        };
        let lines = run_to_lines(&probe);
        let if_samples = samples.len() as u64;
        assert_eq!(records(&taps, TapId::If), if_samples);
        let if_bytes = std::fs::metadata(taps.join("tp1_if.cf32")).unwrap().len();
        assert_eq!(if_bytes, 8 * if_samples);
        assert_eq!(records(&taps, TapId::Agc), if_samples);
        assert_eq!(records(&taps, TapId::RxFilter), if_samples);
        let symbols = records(&taps, TapId::Gardner);
        assert!(symbols.abs_diff(if_samples / 5) < 20, "{symbols} symbols");
        assert_eq!(records(&taps, TapId::Carrier), symbols);
        assert_eq!(records(&taps, TapId::Slicer), symbols);
        let slicer_bytes = std::fs::metadata(taps.join("tp7_slicer.bin"))
            .unwrap()
            .len();
        assert_eq!(slicer_bytes, 5 * symbols);

        let syncs = events(&taps, TapId::Sync);
        assert!(syncs.len() >= 29, "{} syncs", syncs.len());
        let framing = events(&taps, TapId::Framing);
        let tsbks = framing.iter().filter(|e| e["event"] == "tsbk").count();
        assert!(tsbks >= 56, "{tsbks} TSBKs in the framing tap");
        assert_eq!(
            tsbk_lines(&lines),
            tsbks,
            "stdout carries the decoded TSBKs"
        );

        let units = pulse::read_units(&taps).unwrap();
        assert!(units.len() >= 28, "{} pulse units", units.len());
        assert!(units.iter().all(|unit| unit.blocks == 2));
        // The signal starts at sample 0 with no preamble, so the first
        // unit arrives while the Gardner loop is still pulling in. Since
        // #165 the wider receive filter passes the BAAA-B signal with
        // 1.8 dB less gain, and the loop gain follows the level (#163);
        // since #162 the unit's sync also ends the AFC's coarse
        // acquisition, which leaves up to about 150 Hz for the Costas loop
        // to take out: that unit may lose two symbols.
        assert!(units[0].symbol_errors <= 2, "{}", units[0].symbol_errors);
        assert!(units[1..].iter().all(|unit| unit.symbol_errors == 0));

        let kinds = |kind: &str| -> Vec<&Value> {
            lines.iter().filter(|line| line["type"] == kind).collect()
        };
        let stages: Vec<&str> = kinds("probe_summary")
            .iter()
            .filter_map(|line| line["stage"].as_str())
            .collect();
        let expected = [
            "if", "agc", "gardner", "carrier", "slicer", "sync", "framing", "pulse",
        ];
        assert_eq!(stages, expected);
        assert!(kinds("probe_stats").iter().any(|line| line["second"] == 0));
        assert_eq!(
            kinds("probe_stats")
                .iter()
                .filter(|l| l["stage"] == "if")
                .count(),
            1
        );
        let quality: Vec<&Value> = lines
            .iter()
            .filter(|line| line["type"] == "channel_quality")
            .collect();
        assert_eq!(quality.len(), 1, "one channel quality line");
        assert!(taps.join("params.json").exists());
    }

    #[test]
    fn tp1_output_is_a_clip_that_decodes_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let first_taps = dir.path().join("first");
        let first = ProbeArgs {
            clip: Some(write_clip(dir.path(), &signal(6, 5, 0.2, 0.0))),
            tap: vec!["if".to_string()],
            tap_dir: Some(first_taps.clone()),
            ..args()
        };
        let first_lines = run_to_lines(&first);
        let again = ProbeArgs {
            clip: Some(first_taps.join("tp1_if.cf32")),
            ..args()
        };
        assert_eq!(run_to_lines(&again), first_lines);
        assert!(tsbk_lines(&first_lines) >= 8, "{first_lines:?}");
    }

    #[test]
    fn a_wild_agc_alpha_changes_the_agc_tap() {
        let dir = tempfile::tempdir().unwrap();
        let clip = write_clip(dir.path(), &signal(3, 5, 0.2, 0.0));
        let agc_tap = |name: &str, set: Vec<String>| -> Vec<u8> {
            let taps = dir.path().join(name);
            let probe = ProbeArgs {
                clip: Some(clip.clone()),
                set,
                tap: vec!["agc".to_string()],
                tap_dir: Some(taps.clone()),
                ..args()
            };
            run_to_lines(&probe);
            std::fs::read(taps.join("tp2_agc.bin")).unwrap()
        };
        let default = agc_tap("default", Vec::new());
        let wild = agc_tap("wild", vec!["agc.alpha=0.5".to_string()]);
        assert_eq!(default.len(), wild.len());
        assert_ne!(default, wild);
        let header = std::fs::read_to_string(dir.path().join("wild/tp2_agc.json")).unwrap();
        assert!(
            header.contains("agc.alpha=0.5"),
            "the header lists the change: {header}"
        );
    }

    #[test]
    fn a_channel_off_the_centre_of_a_recording_decodes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.cf32");
        write_cf32(&path, &signal(6, 10, 0.2, 5_000.0));
        let probe = ProbeArgs {
            input: Some(path),
            sample_rate: Some(48_000),
            center_freq: Some(851_000_000),
            frequency: Some(851_005_000),
            ..args()
        };
        assert!(tsbk_lines(&run_to_lines(&probe)) >= 10);
    }

    /// |H(f)| of a real FIR at the 24 kHz IF, in dB re DC.
    fn fir_magnitude_db(taps: &[f32], hz: f64) -> f64 {
        let w = std::f64::consts::TAU * hz / 24_000.0;
        let response = |w: f64| -> f64 {
            taps.iter()
                .enumerate()
                .map(|(i, &t)| Complex::from_polar(f64::from(t), -w * i as f64))
                .sum::<Complex<f64>>()
                .norm()
        };
        20.0 * (response(w) / response(0.0)).log10()
    }

    #[test]
    fn the_pulse_tap_recovers_the_transmit_pulse_to_4_khz() {
        // Roll-off 1 puts energy out to 4.8 kHz, so 4 kHz is measurable.
        // On top of a 100 Hz offset, the carrier phase wanders ±2 rad at
        // 8 Hz, as a simulcast carrier's does.
        let dir = tempfile::tempdir().unwrap();
        let taps = dir.path().join("taps");
        let wander = |n: usize| 2.0 * (std::f32::consts::TAU * 8.0 * n as f32 / 24_000.0).sin();
        let samples: Vec<Complex<f32>> = signal(12, 5, 1.0, 100.0)
            .into_iter()
            .enumerate()
            .map(|(n, sample)| sample * Complex::from_polar(1.0, wander(n)))
            .collect();
        let probe = ProbeArgs {
            clip: Some(write_clip(dir.path(), &samples)),
            tap: vec!["pulse".to_string()],
            tap_dir: Some(taps.clone()),
            ..args()
        };
        run_to_lines(&probe);
        let units = pulse::read_units(&taps).unwrap();
        assert!(units.len() >= 10, "{} units", units.len());
        let transmit = nyquist_raised_cosine(5, 1.0);
        for unit in units.iter().skip(1) {
            let cfo_hz = unit.cfo_rad_per_sample * 24_000.0 / std::f64::consts::TAU;
            assert!((cfo_hz - 100.0).abs() < 50.0, "CFO estimate {cfo_hz} Hz");
            let fit = pulse::fit_pulse(unit, pulse::CarrierTrack::default()).unwrap();
            assert!(fit.evm_db < -25.0, "EVM {} dB", fit.evm_db);
            for hz in (0..=16).map(|i| f64::from(i) * 250.0) {
                let expected = fir_magnitude_db(&transmit, hz);
                let fitted = fit.magnitude_db(hz);
                assert!(
                    (fitted - expected).abs() < 0.5,
                    "{hz} Hz: fitted {fitted:.2} dB, transmitted {expected:.2} dB"
                );
            }
        }
    }

    #[test]
    fn the_amplitude_track_takes_fading_out_of_the_residual() {
        // The amplitude fades ±50 % at 8 Hz, as a simulcast channel's can
        // within one TSDU.
        let dir = tempfile::tempdir().unwrap();
        let taps = dir.path().join("taps");
        let fade = |n: usize| 1.0 + 0.5 * (std::f32::consts::TAU * 8.0 * n as f32 / 24_000.0).sin();
        let samples: Vec<Complex<f32>> = signal(8, 5, 0.2, 0.0)
            .into_iter()
            .enumerate()
            .map(|(n, sample)| sample * fade(n))
            .collect();
        let probe = ProbeArgs {
            clip: Some(write_clip(dir.path(), &samples)),
            tap: vec!["pulse".to_string()],
            tap_dir: Some(taps.clone()),
            pulse_amplitude_track: true,
            ..args()
        };
        run_to_lines(&probe);
        let header = std::fs::read_to_string(taps.join("tp5_pulse.jsonl")).unwrap();
        assert!(header.contains("\"amplitude_track\":true"), "{header}");
        let units = pulse::read_units(&taps).unwrap();
        assert!(units.len() >= 6, "{} units", units.len());
        let tracked = pulse::CarrierTrack {
            amplitude: true,
            half_window: 6,
        };
        for unit in units.iter().skip(1) {
            let phase_only = pulse::fit_pulse(unit, pulse::CarrierTrack::default()).unwrap();
            let both = pulse::fit_pulse(unit, tracked).unwrap();
            assert!(
                both.evm_db < phase_only.evm_db - 3.0,
                "EVM {} dB with the amplitude track, {} dB without",
                both.evm_db,
                phase_only.evm_db
            );
        }
    }

    #[test]
    fn the_probe_needs_an_input() {
        let error = run(&args(), &mut Vec::new()).unwrap_err().to_string();
        assert!(
            error.contains("--input") && error.contains("--clip"),
            "{error}"
        );
    }

    #[test]
    fn a_frequency_needs_a_centre() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.cf32");
        write_cf32(&path, &signal(1, 5, 0.2, 0.0));
        let probe = ProbeArgs {
            input: Some(path),
            sample_rate: Some(24_000),
            frequency: Some(851_000_000),
            ..args()
        };
        let error = run(&probe, &mut Vec::new()).unwrap_err().to_string();
        assert!(error.contains("--center-freq"), "{error}");
    }

    #[test]
    fn taps_need_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let probe = ProbeArgs {
            clip: Some(write_clip(dir.path(), &signal(1, 5, 0.2, 0.0))),
            tap: vec!["agc".to_string()],
            ..args()
        };
        let error = run(&probe, &mut Vec::new()).unwrap_err().to_string();
        assert!(error.contains("--tap-dir"), "{error}");
    }

    #[test]
    fn an_unknown_key_is_refused_before_decoding() {
        let probe = ProbeArgs {
            set: vec!["agc.alpah=0.1".to_string()],
            ..args()
        };
        let error = run(&probe, &mut Vec::new()).unwrap_err().to_string();
        assert!(error.contains("did you mean agc.alpha"), "{error}");
    }

    #[test]
    fn params_print_as_text_json_and_markdown() {
        let params = load_params(ClipRole::Control, &["agc.alpha=0.25".to_string()], None).unwrap();
        let print = |format| {
            let mut output = Vec::new();
            print_params(&params, format, &mut output).unwrap();
            String::from_utf8(output).unwrap()
        };
        let text = print(ParamsFormat::Text);
        assert_eq!(text.lines().count(), registry::list().len());
        assert!(
            text.lines()
                .any(|line| line.starts_with("agc.alpha") && line.contains("0.25"))
        );
        let json: Value = serde_json::from_str(&print(ParamsFormat::Json)).unwrap();
        assert_eq!(json["agc.alpha"], 0.25);
        assert_eq!(print(ParamsFormat::Markdown), registry::markdown_table());
    }
}
