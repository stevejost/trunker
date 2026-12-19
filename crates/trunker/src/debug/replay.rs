//! `p25 debug replay`: decode a saved investigation (#236) again.
//!
//! Each voice channel's saved 24 kHz IF goes through the current voice
//! pipeline and vocoder, one fresh pipeline per receiver run, seeded as
//! the decoder seeded it, with the CQPSK receive filter the decoder used.
//! The replay writes:
//!
//! - `<frequency>.wav`: the channel's audio. It is leveled one block
//!   behind with a fresh leveler per transmission (reset at each
//!   terminator and at each run's end), as the servers level each call.
//!   A call the servers ended without a terminator (a timeout, another
//!   grant) is leveled on here into the next transmission, so its gain
//!   can differ from `heard.wav`.
//! - `frames.jsonl`: per replayed voice frame, its sample, pitch (from
//!   the IMBE fundamental, TIA-102.BABA-A Eq 46), the vocoder's class and
//!   the leveler's gain, for the low-voice investigation;
//! - `replay.json`: per channel, how many replayed frames match the
//!   bundle's `frames.jsonl` (same sample, codewords and error counts).
//!
//! Encrypted transmissions stay silent, as in the decoder (#161): the
//! header, encryption sync and link control vote as in the call stream,
//! a frame's audio is written only while clear votes lead, frames of a
//! transmission whose encryption is not known yet are held, and frames
//! of an encrypted one are left out of the output altogether. A bundle
//! holds no encrypted call, so this guards against a mislabelled one.
//!
//! A run whose start the window cut off starts here mid-call, where the
//! live pipeline had already settled; its first frames may differ.

use std::collections::{BTreeMap, VecDeque};
use std::f32::consts::PI;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Args;
use num_complex::Complex;
use serde::Serialize;

use crate::call_stream::MAX_HELD_AUDIO_FRAMES;
use crate::channel_manager::{voice_pipeline, voice_pipeline_config};
use crate::decode::quality::EncryptionVotes;
use crate::dsp::afc::LoError;
use crate::dsp::cqpsk_rx_filter::{self, CqpskRxFilter};
use crate::investigate::block::IfBlock;
use crate::investigate::bundle::{
    self, FrameLine, Manifest, ManifestChannel, RunSettings, Sidecar, SidecarEpoch,
};
use crate::output::json::imbe_to_hex;
use crate::output::level::Leveler;
use crate::output::playback;
use crate::output::wav;
use crate::p25::nid::DataUnit;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::Frequency;
use crate::p25::voice::frame::VoiceFrame;
use crate::pipeline::ChannelPipeline;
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
    class: Option<FrameClass>,
    /// The leveler's gain at the end of the frame's block, dB; `None`
    /// when the frame's audio was not written.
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
    /// Replayed frames of encrypted transmissions, left out with their
    /// audio (not counted in `replayed_frames`).
    pub encrypted_frames: usize,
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
    settings: RunSettings,
}

impl Decoder {
    /// The decoder of `manifest`. Uses its CQPSK receive filter for this
    /// process; fails if another one is already in force.
    fn from_manifest(manifest: &Manifest) -> Result<Self> {
        let filter: CqpskRxFilter = manifest.settings.cqpsk_rx_filter;
        if cqpsk_rx_filter::process_rx_filter() != filter {
            cqpsk_rx_filter::set_process_rx_filter(filter).with_context(|| {
                format!("the bundle was decoded with the {filter:?} CQPSK receive filter")
            })?;
        }
        Ok(Self {
            settings: manifest.settings.clone(),
        })
    }

    /// A fresh voice pipeline for `frequency`, seeded with `epoch`'s LO
    /// error, as the decoder started the run.
    fn pipeline(
        &self,
        frequency: Frequency,
        epoch: Option<&SidecarEpoch>,
    ) -> Result<ChannelPipeline> {
        let settings = &self.settings;
        let config = voice_pipeline_config(
            settings.sample_rate,
            settings.modulation,
            settings.nid_integrity,
        );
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
        let (comparison, frames) = replay_one(&decoder, &args.bundle, channel, &out_dir, &saved)?;
        for frame in &frames {
            writeln!(frames_out, "{}", serde_json::to_string(frame)?)?;
        }
        print_channel(out, &comparison)?;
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

/// Replay one voice channel of the bundle into `out_dir`, and compare it
/// with the channel's `saved` frames.
fn replay_one(
    decoder: &Decoder,
    bundle_dir: &Path,
    channel: &ManifestChannel,
    out_dir: &Path,
    saved: &BTreeMap<u64, BTreeMap<u64, FrameLine>>,
) -> Result<(ChannelReplay, Vec<ReplayedFrame>)> {
    let sidecar = bundle::read_sidecar(bundle_dir, &channel.sidecar)?;
    let blocks = bundle::read_if_blocks(bundle_dir, &channel.file, &sidecar)?;
    let frequency = Frequency::from_hz(channel.frequency_hz);
    let wav_path = out_dir.join(format!("{}.wav", channel.frequency_hz));
    let replay = replay_channel(decoder, frequency, &sidecar, &blocks, &wav_path)?;
    let empty = BTreeMap::new();
    let channel_saved = saved.get(&channel.frequency_hz).unwrap_or(&empty);
    let mut comparison = compare(channel_saved, &replay.frames);
    comparison.frequency_hz = channel.frequency_hz;
    comparison.runs = replay.runs;
    comparison.partial_runs = replay.partial_runs;
    comparison.gaps = replay.gaps;
    comparison.encrypted_frames = replay.encrypted_frames;
    Ok((comparison, replay.frames))
}

/// Print one channel's comparison line.
fn print_channel(out: &mut impl Write, comparison: &ChannelReplay) -> Result<()> {
    writeln!(
        out,
        "{} Hz: {} runs ({} cut by the window, {} gaps), {} frames saved, \
         {} replayed, {} match, {} differ, {} missing, {} extra, {} encrypted left out",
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
        comparison.encrypted_frames,
    )?;
    Ok(())
}

/// The bundle's saved frames by channel, then by sample. Lines marked
/// encrypted are skipped.
fn saved_frames(bundle_dir: &Path) -> Result<BTreeMap<u64, BTreeMap<u64, FrameLine>>> {
    let mut saved: BTreeMap<u64, BTreeMap<u64, FrameLine>> = BTreeMap::new();
    for frame in bundle::read_frames(bundle_dir)? {
        if frame.encrypted {
            continue;
        }
        saved
            .entry(frame.frequency_hz)
            .or_default()
            .insert(frame.sample, frame);
    }
    Ok(saved)
}

/// What a channel's replay produced.
#[derive(Default)]
struct Replayed {
    frames: Vec<ReplayedFrame>,
    runs: usize,
    partial_runs: usize,
    gaps: usize,
    encrypted_frames: usize,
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
    let mut output = Output {
        audio: AudioOut::create(wav_path)?,
        replayed: Replayed::default(),
    };
    for run in blocks.chunk_by(|a, b| a.epoch == b.epoch) {
        let epoch = sidecar.epochs.iter().find(|e| e.id == run[0].epoch);
        let replayed = &mut output.replayed;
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
            channel.process_block(block, sidecar.stride, &mut output)?;
        }
        channel.gate.end(&mut output)?;
        output.audio.end_transmission(&mut output.replayed.frames)?;
    }
    let Output { audio, replayed } = output;
    audio.finish()?;
    Ok(replayed)
}

/// Where released frames go: the frame list and the channel's audio.
struct Output {
    audio: AudioOut,
    replayed: Replayed,
}

impl Output {
    /// Add a frame, and its audio when it has some.
    fn release(&mut self, frame: HeldFrame) -> Result<()> {
        self.replayed.frames.push(frame.frame);
        if let Some(buffer) = frame.audio {
            self.audio.push(&buffer, &mut self.replayed.frames)?;
        }
        Ok(())
    }
}

/// A frame waiting for its transmission's encryption verdict.
struct HeldFrame {
    frame: ReplayedFrame,
    /// Its vocoded audio; `None` before carrier acquisition, or once the
    /// hold is full.
    audio: Option<AudioBuffer>,
}

/// Keeps an encrypted transmission silent, as the call stream does
/// (#161): frames go out while clear votes lead, wait while the votes
/// tie or are none, and are left out while encrypted votes lead.
#[derive(Default)]
struct EncryptionGate {
    votes: EncryptionVotes,
    held: VecDeque<HeldFrame>,
}

impl EncryptionGate {
    /// Count a pipeline event's vote. A NID that starts a new
    /// transmission first ends the current one ([`Self::end`]).
    fn observe(&mut self, event: &ReceiverEvent, output: &mut Output) -> Result<()> {
        if let ReceiverEvent::Nid(nid) = event
            && !matches!(
                nid.data_unit,
                DataUnit::VoiceLcFrameGroup | DataUnit::VoiceCcFrameGroup
            )
        {
            self.end(output)?;
        }
        self.votes.observe(event);
        self.settle(output)
    }

    /// Take a decoded frame: out now, held, or left out, by the verdict.
    fn frame(&mut self, frame: HeldFrame, output: &mut Output) -> Result<()> {
        self.held.push_back(frame);
        // The live hold keeps only the newest audio.
        if let Some(index) = self.held.len().checked_sub(MAX_HELD_AUDIO_FRAMES + 1) {
            self.held[index].audio = None;
        }
        self.settle(output)
    }

    /// Release the held frames once the transmission is clear; leave them
    /// out once it is encrypted.
    fn settle(&mut self, output: &mut Output) -> Result<()> {
        match self.votes.verdict() {
            Some(false) => {
                while let Some(frame) = self.held.pop_front() {
                    output.release(frame)?;
                }
            }
            Some(true) => {
                output.replayed.encrypted_frames += self.held.len();
                self.held.clear();
            }
            None => {}
        }
        Ok(())
    }

    /// End the transmission: frames still held, of unknown encryption,
    /// go out without audio, as the call stream never releases theirs.
    fn end(&mut self, output: &mut Output) -> Result<()> {
        while let Some(mut frame) = self.held.pop_front() {
            frame.audio = None;
            output.release(frame)?;
        }
        self.votes = EncryptionVotes::default();
        Ok(())
    }
}

/// One receiver run's pipeline, vocoder and encryption gate.
struct RunDecoder {
    pipeline: ChannelPipeline,
    vocoder: ImbeDecoder,
    frequency: Frequency,
    /// Whether an integrity-OK NID has been decoded: the live voice
    /// thread decodes audio only after that.
    carrier_acquired: bool,
    gate: EncryptionGate,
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
            gate: EncryptionGate::default(),
            samples: Vec::new(),
        }
    }

    /// Decode one block, sending its voice frames and their audio through
    /// the encryption gate to `output`.
    fn process_block(&mut self, block: &IfBlock, stride: u64, output: &mut Output) -> Result<()> {
        let mut samples = std::mem::take(&mut self.samples);
        samples.clear();
        block.decode_into(&mut samples);
        for (offset, &sample) in samples.iter().enumerate() {
            let Some(event) = self.pipeline.process_sample(sample) else {
                continue;
            };
            let sample_index = block.first_sample + offset as u64 * stride;
            if let ReceiverEvent::VoiceFrame(frame) = &event {
                let held = self.decode_frame(frame, sample_index);
                self.gate.frame(held, output)?;
                continue;
            }
            self.gate.observe(&event, output)?;
            if let ReceiverEvent::Nid(nid) = &event {
                self.carrier_acquired |= nid.integrity_ok;
                if matches!(
                    nid.data_unit,
                    DataUnit::VoiceSimpleTerminator | DataUnit::VoiceLcTerminator
                ) {
                    // The servers level each call afresh.
                    output.audio.end_transmission(&mut output.replayed.frames)?;
                }
            }
        }
        self.samples = samples;
        Ok(())
    }

    /// A frame's record and, once carrier is acquired, its audio.
    fn decode_frame(&mut self, frame: &VoiceFrame, sample: u64) -> HeldFrame {
        let audio = self.carrier_acquired.then(|| {
            let mut buffer: AudioBuffer = [0.0; SAMPLES_PER_FRAME];
            let class = playback::play(&mut self.vocoder, frame, &mut buffer);
            (class, buffer)
        });
        HeldFrame {
            frame: replayed_frame(self.frequency, sample, frame, audio.map(|a| a.0)),
            audio: audio.map(|a| a.1),
        }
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
        class,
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
            let gain = self.leveler.end_gain();
            self.write_held(gain, frames)?;
        }
        self.held = frames.len().checked_sub(1);
        Ok(())
    }

    /// Write the held block at a transmission's end; the leveler is then
    /// fresh for the next, as a new call's is on the servers.
    fn end_transmission(&mut self, frames: &mut [ReplayedFrame]) -> Result<()> {
        if let Some(gain) = self.leveler.flush_with_gain(&mut self.pcm) {
            self.write_held(Some(gain), frames)?;
        }
        self.held = None;
        Ok(())
    }

    /// Write the block just leveled and give its `gain` to its frame.
    fn write_held(&mut self, gain: Option<f32>, frames: &mut [ReplayedFrame]) -> Result<()> {
        for sample in &self.pcm {
            self.file.write_all(&sample.to_le_bytes())?;
        }
        self.data_bytes = self.data_bytes.saturating_add((self.pcm.len() * 2) as u32);
        if let Some(frame) = self.held.and_then(|index| frames.get_mut(index)) {
            frame.gain_db = gain.map(|gain| 20.0 * gain.log10());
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

    fn replayed(sample: u64, imbe: &str) -> ReplayedFrame {
        ReplayedFrame {
            frequency_hz: 1,
            sample,
            imbe: imbe.into(),
            errors: [0; 7],
            pitch_hz: None,
            class: Some(FrameClass::Clean),
            gain_db: None,
        }
    }

    /// A held frame with a block of audio at `level`.
    fn voiced(sample: u64, level: f32) -> HeldFrame {
        HeldFrame {
            frame: replayed(sample, "AA"),
            audio: Some([level; SAMPLES_PER_FRAME]),
        }
    }

    fn output(dir: &Path) -> Output {
        Output {
            audio: AudioOut::create(&dir.join("a.wav")).unwrap(),
            replayed: Replayed::default(),
        }
    }

    #[test]
    fn the_gate_holds_until_the_votes_say_clear_or_encrypted() {
        let dir = tempfile::tempdir().unwrap();
        let mut output = output(dir.path());
        let mut gate = EncryptionGate::default();
        // No vote yet: held.
        gate.frame(voiced(1, 0.1), &mut output).unwrap();
        assert!(output.replayed.frames.is_empty());
        // Clear: released in order, then passed straight through.
        gate.votes.vote(false);
        gate.settle(&mut output).unwrap();
        gate.frame(voiced(2, 0.1), &mut output).unwrap();
        let samples: Vec<u64> = output.replayed.frames.iter().map(|f| f.sample).collect();
        assert_eq!(samples, [1, 2]);
        // The next transmission is encrypted: nothing of it goes out.
        gate.end(&mut output).unwrap();
        gate.frame(voiced(3, 0.1), &mut output).unwrap();
        gate.votes.vote(true);
        gate.settle(&mut output).unwrap();
        gate.frame(voiced(4, 0.1), &mut output).unwrap();
        assert_eq!(output.replayed.frames.len(), 2);
        assert_eq!(output.replayed.encrypted_frames, 2);
        // A tie holds; the transmission's end lets the frames out silent.
        gate.end(&mut output).unwrap();
        gate.votes.vote(true);
        gate.votes.vote(false);
        gate.frame(voiced(5, 0.1), &mut output).unwrap();
        gate.end(&mut output).unwrap();
        assert_eq!(output.replayed.frames.len(), 3);
        output
            .audio
            .end_transmission(&mut output.replayed.frames)
            .unwrap();
        let Output { audio, replayed } = output;
        audio.finish().unwrap();
        // Only the two clear frames were heard: frame 5 has no audio.
        let wav = std::fs::read(dir.path().join("a.wav")).unwrap();
        assert_eq!(wav.len(), 44 + 2 * SAMPLES_PER_FRAME * 2);
        assert!(replayed.frames[2].gain_db.is_none());
    }

    #[test]
    fn each_transmission_is_leveled_afresh() {
        let dir = tempfile::tempdir().unwrap();
        let mut output = output(dir.path());
        let mut gate = EncryptionGate::default();
        gate.votes.vote(false);
        // A loud first transmission (raw vocoder scale) pulls the gain
        // down...
        for sample in 0..10 {
            gate.frame(voiced(sample, 30_000.0), &mut output).unwrap();
        }
        output
            .audio
            .end_transmission(&mut output.replayed.frames)
            .unwrap();
        // ...and a quiet second one starts at full gain, not from there.
        gate.frame(voiced(10, 100.0), &mut output).unwrap();
        gate.frame(voiced(11, 100.0), &mut output).unwrap();
        output
            .audio
            .end_transmission(&mut output.replayed.frames)
            .unwrap();
        let gains: Vec<f32> = output
            .replayed
            .frames
            .iter()
            .map(|frame| frame.gain_db.unwrap())
            .collect();
        assert!(gains[9] < gains[10] - 1.0, "{gains:?}");
        assert!((gains[10] - gains[11]).abs() < 0.01, "{gains:?}");
    }
}
