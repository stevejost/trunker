//! `p25 debug replay`: decode a saved investigation (#236) again.
//!
//! Each voice channel's saved 24 kHz IF goes through the current voice
//! pipeline and vocoder, one fresh pipeline per receiver run, seeded as
//! the decoder seeded it. The replay writes:
//!
//! - `<frequency>.wav`: the channel's audio, leveled as the servers level
//!   it (one leveler per receiver run);
//! - `frames.jsonl`: per replayed voice frame, its sample, pitch (from
//!   the IMBE fundamental, TIA-102.BABA-A Eq 46), the vocoder's class and
//!   the leveler's gain, for the low-voice investigation;
//! - `replay.json`: per channel, how many replayed frames match the
//!   bundle's `frames.jsonl` (same sample, codewords and error counts).
//!
//! A run whose start the window cut off starts here mid-call, where the
//! live pipeline had already settled; its first frames may differ.

use std::collections::BTreeMap;
use std::f32::consts::PI;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Args;
use num_complex::Complex;
use serde::Serialize;

use crate::channel_manager::{voice_pipeline, voice_pipeline_config};
use crate::dsp::afc::LoError;
use crate::investigate::block::IfBlock;
use crate::investigate::bundle::{self, FrameLine, Manifest, Sidecar, SidecarEpoch};
use crate::output::json::imbe_to_hex;
use crate::output::level::Leveler;
use crate::output::playback;
use crate::output::wav;
use crate::p25::nid::NidIntegrityPolicy;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::Frequency;
use crate::p25::voice::frame::VoiceFrame;
use crate::pipeline::{ChannelPipeline, Modulation};
use crate::vocoder::descramble::Bootstrap;
use crate::vocoder::params::BaseParams;
use crate::vocoder::{AudioBuffer, FrameClass, ImbeDecoder, SAMPLES_PER_FRAME};

/// Audio sample rate of the vocoder, hertz.
const AUDIO_RATE_HZ: f32 = 8000.0;

/// The replay's output directory inside the bundle, by default.
const DEFAULT_OUT_DIR: &str = "replay";

/// Arguments of `p25 debug replay`.
#[derive(Debug, Args)]
pub struct ReplayArgs {
    /// The investigation bundle (a directory with manifest.json).
    pub bundle: PathBuf,

    /// Where to write the replay [default: <BUNDLE>/replay].
    #[arg(short, long)]
    pub out: Option<PathBuf>,
}

/// One replayed voice frame, as `frames.jsonl` of the replay has it.
#[derive(Debug, Clone, Serialize)]
struct ReplayedFrame {
    frequency_hz: u64,
    sample: u64,
    imbe: String,
    errors: [usize; 7],
    /// Pitch from the IMBE fundamental, hertz; `None` for silence and
    /// invalid frames.
    pitch_hz: Option<f32>,
    /// What the vocoder did with the frame; `None` before carrier
    /// acquisition, when no audio is decoded.
    class: Option<String>,
    /// The leveler's gain at the end of the frame's block, dB.
    gain_db: Option<f32>,
}

/// How one channel's replay compares with the bundle.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ChannelReplay {
    /// The channel, hertz.
    pub frequency_hz: u64,
    /// Receiver runs replayed.
    pub runs: usize,
    /// Runs whose start the window had cut off.
    pub partial_runs: usize,
    /// Holes in the saved IF inside a run (blocks the live decoder
    /// dropped, or that aged out of the buffer before the save took
    /// them); frames after one can differ.
    pub gaps: usize,
    /// Frames the bundle saved for the channel.
    pub saved_frames: usize,
    /// Frames the replay decoded.
    pub replayed_frames: usize,
    /// Replayed frames identical to a saved one at the same sample.
    pub matching: usize,
    /// Frames at the same sample whose codewords or errors differ.
    pub differing: usize,
    /// Saved frames the replay did not decode.
    pub missing: usize,
    /// Replayed frames the bundle does not have.
    pub extra: usize,
}

/// The decoder settings a replay needs from the manifest.
struct Decoder {
    sample_rate: u32,
    modulation: Modulation,
    nid_integrity: NidIntegrityPolicy,
}

impl Decoder {
    fn from_manifest(manifest: &Manifest) -> Result<Self> {
        let settings = &manifest.settings;
        let modulation = match settings.modulation.as_str() {
            "cqpsk" => Modulation::Cqpsk,
            "c4fm" => Modulation::C4fm,
            other => bail!("unknown modulation {other:?} in the manifest"),
        };
        let nid_integrity = match settings.nid_integrity.as_str() {
            "strict" => NidIntegrityPolicy::Strict,
            "permissive" => NidIntegrityPolicy::Permissive,
            other => bail!("unknown NID integrity policy {other:?} in the manifest"),
        };
        Ok(Self {
            sample_rate: settings.sample_rate,
            modulation,
            nid_integrity,
        })
    }

    /// A fresh voice pipeline for `frequency`, seeded with `epoch`'s LO
    /// error, as the decoder started the run.
    fn pipeline(
        &self,
        frequency: Frequency,
        epoch: Option<&SidecarEpoch>,
    ) -> Result<ChannelPipeline> {
        let config = voice_pipeline_config(self.sample_rate, self.modulation, self.nid_integrity);
        let lo_error = epoch.and_then(|epoch| epoch.lo_ppm).map(LoError::from_ppm);
        Ok(voice_pipeline(config, frequency, lo_error)?)
    }
}

/// Run `p25 debug replay`: replay every voice channel of the bundle and
/// print a summary to `out`.
pub fn run(args: &ReplayArgs, out: &mut impl Write) -> Result<()> {
    let manifest = bundle::read_manifest(&args.bundle)
        .with_context(|| format!("cannot read the bundle {}", args.bundle.display()))?;
    let decoder = Decoder::from_manifest(&manifest)?;
    let out_dir = args
        .out
        .clone()
        .unwrap_or_else(|| args.bundle.join(DEFAULT_OUT_DIR));
    fs::create_dir_all(&out_dir).with_context(|| format!("cannot create {}", out_dir.display()))?;
    let saved = saved_frames(&args.bundle)?;
    let mut frames_out = BufWriter::new(File::create(out_dir.join("frames.jsonl"))?);
    let mut summary = Vec::new();
    for channel in manifest.channels.iter().filter(|c| c.role == "voice") {
        let sidecar = bundle::read_sidecar(&args.bundle, &channel.sidecar)?;
        let blocks = bundle::read_if_blocks(&args.bundle, &channel.file, &sidecar)?;
        let frequency = Frequency::from_hz(channel.frequency_hz);
        let wav_path = out_dir.join(format!("{}.wav", channel.frequency_hz));
        let replay = replay_channel(&decoder, frequency, &sidecar, &blocks, &wav_path)?;
        for frame in &replay.frames {
            writeln!(frames_out, "{}", serde_json::to_string(frame)?)?;
        }
        let empty = BTreeMap::new();
        let channel_saved = saved.get(&channel.frequency_hz).unwrap_or(&empty);
        let mut comparison = compare(channel_saved, &replay.frames);
        comparison.frequency_hz = channel.frequency_hz;
        comparison.runs = replay.runs;
        comparison.partial_runs = replay.partial_runs;
        comparison.gaps = replay.gaps;
        writeln!(
            out,
            "{} Hz: {} runs ({} cut by the window, {} gaps), {} frames saved, \
             {} replayed, {} match, {} differ, {} missing, {} extra",
            comparison.frequency_hz,
            comparison.runs,
            comparison.partial_runs,
            comparison.gaps,
            comparison.saved_frames,
            comparison.replayed_frames,
            comparison.matching,
            comparison.differing,
            comparison.missing,
            comparison.extra,
        )?;
        summary.push(comparison);
    }
    frames_out.flush()?;
    fs::write(
        out_dir.join("replay.json"),
        serde_json::to_vec_pretty(&summary)?,
    )?;
    writeln!(out, "replay written to {}", out_dir.display())?;
    Ok(())
}

/// The bundle's saved frames by channel, then by sample.
fn saved_frames(bundle_dir: &Path) -> Result<BTreeMap<u64, BTreeMap<u64, FrameLine>>> {
    let mut saved: BTreeMap<u64, BTreeMap<u64, FrameLine>> = BTreeMap::new();
    for frame in bundle::read_frames(bundle_dir)? {
        saved
            .entry(frame.frequency_hz)
            .or_default()
            .insert(frame.sample, frame);
    }
    Ok(saved)
}

/// What a channel's replay produced.
struct Replayed {
    frames: Vec<ReplayedFrame>,
    runs: usize,
    partial_runs: usize,
    gaps: usize,
}

/// Replay one channel's blocks, a fresh pipeline per receiver run, and
/// write its audio to `wav_path`.
fn replay_channel(
    decoder: &Decoder,
    frequency: Frequency,
    sidecar: &Sidecar,
    blocks: &[IfBlock],
    wav_path: &Path,
) -> Result<Replayed> {
    let mut audio = AudioOut::create(wav_path)?;
    let mut replayed = Replayed {
        frames: Vec::new(),
        runs: 0,
        partial_runs: 0,
        gaps: 0,
    };
    for run in blocks.chunk_by(|a, b| a.epoch == b.epoch) {
        let epoch = sidecar.epochs.iter().find(|e| e.id == run[0].epoch);
        replayed.runs += 1;
        // A run's first IF sample is the wideband sample after its start.
        if epoch.is_none_or(|epoch| run[0].first_sample > epoch.start_sample + sidecar.stride) {
            replayed.partial_runs += 1;
        }
        replayed.gaps += run
            .windows(2)
            .filter(|pair| {
                let end = pair[0].first_sample + pair[0].samples.len() as u64 * sidecar.stride;
                pair[1].first_sample != end
            })
            .count();
        let mut channel = RunDecoder::new(decoder.pipeline(frequency, epoch)?, frequency);
        for block in run {
            channel.process_block(block, sidecar.stride, &mut replayed.frames, &mut audio)?;
        }
        audio.end_run(&mut replayed.frames)?;
    }
    audio.finish()?;
    Ok(replayed)
}

/// One receiver run's pipeline and vocoder.
struct RunDecoder {
    pipeline: ChannelPipeline,
    vocoder: ImbeDecoder,
    frequency: Frequency,
    /// Whether an integrity-OK NID has been decoded: the live voice
    /// thread decodes audio only after that.
    carrier_acquired: bool,
    /// Reused buffer for a block's samples.
    samples: Vec<Complex<f32>>,
}

impl RunDecoder {
    fn new(pipeline: ChannelPipeline, frequency: Frequency) -> Self {
        Self {
            pipeline,
            vocoder: ImbeDecoder::new(),
            frequency,
            carrier_acquired: false,
            samples: Vec::new(),
        }
    }

    /// Decode one block, appending its voice frames to `frames` and their
    /// audio to `audio`.
    fn process_block(
        &mut self,
        block: &IfBlock,
        stride: u64,
        frames: &mut Vec<ReplayedFrame>,
        audio: &mut AudioOut,
    ) -> Result<()> {
        self.samples.clear();
        block.decode_into(&mut self.samples);
        for (offset, &sample) in self.samples.iter().enumerate() {
            let Some(event) = self.pipeline.process_sample(sample) else {
                continue;
            };
            let sample_index = block.first_sample + offset as u64 * stride;
            match event {
                ReceiverEvent::Nid(nid) if nid.integrity_ok => self.carrier_acquired = true,
                ReceiverEvent::VoiceFrame(frame) => {
                    let class = self.carrier_acquired.then(|| {
                        let mut buffer: AudioBuffer = [0.0; SAMPLES_PER_FRAME];
                        let class = playback::play(&mut self.vocoder, &frame, &mut buffer);
                        (class, buffer)
                    });
                    frames.push(replayed_frame(
                        self.frequency,
                        sample_index,
                        &frame,
                        class.map(|c| c.0),
                    ));
                    if let Some((_, buffer)) = class {
                        audio.push(&buffer, frames)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// A replayed frame's record, its gain still unknown.
fn replayed_frame(
    frequency: Frequency,
    sample: u64,
    frame: &VoiceFrame,
    class: Option<FrameClass>,
) -> ReplayedFrame {
    ReplayedFrame {
        frequency_hz: frequency.hz(),
        sample,
        imbe: imbe_to_hex(frame),
        errors: frame.errors,
        pitch_hz: pitch_hz(frame),
        class: class.map(|class| format!("{class:?}").to_lowercase()),
        gain_db: None,
    }
}

/// The frame's pitch in hertz from its fundamental w0 (TIA-102.BABA-A
/// Eq 46); `None` for silence and invalid b0.
fn pitch_hz(frame: &VoiceFrame) -> Option<f32> {
    match Bootstrap::new(&frame.chunks) {
        Bootstrap::Period(period) => {
            let w0 = BaseParams::new(period).fundamental_frequency;
            Some(w0 * AUDIO_RATE_HZ / (2.0 * PI))
        }
        Bootstrap::Silence | Bootstrap::Invalid => None,
    }
}

/// A channel's replayed audio: leveled one block behind, as the servers
/// do, into a WAV file; each written block's gain goes to its frame.
struct AudioOut {
    file: BufWriter<File>,
    leveler: Leveler,
    pcm: Vec<i16>,
    data_bytes: u32,
    /// Index in the frame list of the frame whose block the leveler
    /// holds.
    held: Option<usize>,
}

impl AudioOut {
    fn create(path: &Path) -> Result<Self> {
        let mut file = BufWriter::new(
            File::create(path).with_context(|| format!("cannot create {}", path.display()))?,
        );
        wav::write_header(&mut file, 0)?;
        Ok(Self {
            file,
            leveler: Leveler::new(),
            pcm: Vec::new(),
            data_bytes: 0,
            held: None,
        })
    }

    /// Level the audio of the last frame in `frames`, writing the block
    /// held before it.
    fn push(&mut self, samples: &[f32], frames: &mut [ReplayedFrame]) -> Result<()> {
        if self.leveler.push(samples, &mut self.pcm) {
            self.write_held(frames)?;
        }
        self.held = frames.len().checked_sub(1);
        Ok(())
    }

    /// Write the held block at a run's end; the next run starts a new
    /// leveler, as the next call does on the servers.
    fn end_run(&mut self, frames: &mut [ReplayedFrame]) -> Result<()> {
        if self.leveler.flush(&mut self.pcm) {
            self.write_held(frames)?;
        }
        self.held = None;
        self.leveler = Leveler::new();
        Ok(())
    }

    /// Write the block just released and give its gain to its frame.
    fn write_held(&mut self, frames: &mut [ReplayedFrame]) -> Result<()> {
        for sample in &self.pcm {
            self.file.write_all(&sample.to_le_bytes())?;
        }
        self.data_bytes = self.data_bytes.saturating_add((self.pcm.len() * 2) as u32);
        let gain = self.leveler.end_gain().map(|gain| 20.0 * gain.log10());
        if let Some(frame) = self.held.and_then(|index| frames.get_mut(index)) {
            frame.gain_db = gain;
        }
        Ok(())
    }

    /// Patch the WAV header with the final size.
    fn finish(mut self) -> Result<()> {
        self.file.flush()?;
        let file = self.file.get_mut();
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(0))?;
        wav::write_header(file, self.data_bytes)?;
        file.flush()?;
        Ok(())
    }
}

/// Compare a channel's replayed frames with its saved ones, over the
/// samples the replay covered.
fn compare(saved: &BTreeMap<u64, FrameLine>, replayed: &[ReplayedFrame]) -> ChannelReplay {
    let mut result = ChannelReplay {
        saved_frames: saved.len(),
        replayed_frames: replayed.len(),
        ..ChannelReplay::default()
    };
    let mut seen = 0;
    for frame in replayed {
        match saved.get(&frame.sample) {
            Some(line) if line.imbe == frame.imbe && line.errors == frame.errors => {
                result.matching += 1;
                seen += 1;
            }
            Some(_) => {
                result.differing += 1;
                seen += 1;
            }
            None => result.extra += 1,
        }
    }
    result.missing = saved.len() - seen;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(b0_high: u32) -> VoiceFrame {
        VoiceFrame {
            chunks: [b0_high << 4, 0, 0, 0, 0, 0, 0, 0],
            errors: [0; 7],
        }
    }

    #[test]
    fn pitch_follows_the_fundamental() {
        // b0 = 0: w0 = 4π/39.5, so 16000/39.5 Hz.
        let high = pitch_hz(&frame(0)).unwrap();
        assert!((high - 16_000.0 / 39.5).abs() < 0.01, "{high}");
        // A larger b0 is a lower voice.
        let low = pitch_hz(&frame(0x3F)).unwrap();
        assert!(low < high);
    }

    #[test]
    fn frames_are_compared_by_sample_and_content() {
        let line = |sample, imbe: &str| FrameLine {
            sample,
            frequency_hz: 1,
            talkgroup: 1,
            nac: 1,
            imbe: imbe.into(),
            errors: [0; 7],
            class: None,
            corrected_bits: None,
            encrypted: false,
        };
        let saved: BTreeMap<u64, FrameLine> = [
            (10, line(10, "AA")),
            (20, line(20, "BB")),
            (30, line(30, "CC")),
        ]
        .into_iter()
        .collect();
        let replayed = |sample, imbe: &str| ReplayedFrame {
            frequency_hz: 1,
            sample,
            imbe: imbe.into(),
            errors: [0; 7],
            pitch_hz: None,
            class: None,
            gain_db: None,
        };
        let result = compare(
            &saved,
            &[replayed(10, "AA"), replayed(20, "XX"), replayed(40, "DD")],
        );
        assert_eq!(
            (
                result.matching,
                result.differing,
                result.missing,
                result.extra
            ),
            (1, 1, 1, 1)
        );
    }
}
