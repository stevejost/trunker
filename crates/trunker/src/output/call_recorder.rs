//! Per-call audio recording driven by call events.
//!
//! [`CallRecorder`] consumes the [`CallEvent`]s that `p25 trunk --serve`
//! streams, so each recording has exactly the boundaries, talkgroup and
//! source of a served call. A call that carries audio is written to one
//! file, named by [`call_audio`] from its talkgroup and call id. Audio is
//! written at the shared level from [`level`](crate::output::level), the
//! same as `p25 trunk --serve`.
//!
//! An encrypted call (#161) carries no audio, so it leaves no file; its
//! [`CompletedRecording`] is metadata only, labelled `encrypted`. The
//! recorder also refuses audio for a call labelled encrypted, should any
//! arrive, and drops the block its writer holds back for leveling when a
//! call is labelled encrypted mid-call.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::call_stream::{CallAudio, CallEnd, CallEvent, CallStart, CallUpdate};
use crate::call_tracker::{CallId, EndReason};
use crate::output::call_audio;
use crate::output::call_writer::{AudioFormat, AudioWriter};
use crate::p25::types::{Frequency, SourceId, TalkgroupId};

/// Metadata emitted when a call recording completes.
#[derive(Debug, Clone)]
pub struct CompletedRecording {
    /// Call this recording belongs to.
    pub id: CallId,
    /// Talkgroup for this call.
    pub talkgroup: TalkgroupId,
    /// Last known transmitting unit, if any.
    pub source: Option<SourceId>,
    /// Receive frequency in hertz.
    pub frequency: Frequency,
    /// Number of voice frames the call carried, from its end event.
    pub frame_count: u32,
    /// Why the call ended.
    pub end_reason: EndReason,
    /// Path to the recorded audio file, if audio was captured.
    pub audio_file: Option<PathBuf>,
    /// Whether the call was labelled encrypted when it ended.
    pub encrypted: bool,
}

/// The audio file of a call being recorded.
enum AudioFile {
    /// No audio has arrived yet, so no file exists.
    Unopened,
    /// The file is open and being written. The writer is boxed: it is far
    /// larger than the other variants.
    Open(PathBuf, Box<AudioWriter>),
    /// The file could not be created; the call's audio is dropped.
    Failed,
}

/// A call between its start and end events.
struct Recording {
    talkgroup: TalkgroupId,
    source: Option<SourceId>,
    frequency: Frequency,
    encrypted: bool,
    file: AudioFile,
}

impl Recording {
    /// Apply an update. A call labelled encrypted is cut off: the block
    /// its writer holds for leveling is dropped, not written, so the file
    /// ends with the last block written before the label.
    fn update(&mut self, update: &CallUpdate) {
        self.source = update.source.or(self.source);
        if update.encrypted == Some(true)
            && let AudioFile::Open(_, writer) = &mut self.file
        {
            writer.discard_held();
        }
        self.encrypted = update.encrypted.unwrap_or(self.encrypted);
    }
}

/// Records each announced call to its own audio file.
///
/// Feed every [`CallEvent`] to [`handle_event`](CallRecorder::handle_event)
/// in order. The file is created on a call's first audio, so a call that
/// never carries audio leaves no file.
pub struct CallRecorder {
    /// Directory the audio files are written to.
    output_dir: PathBuf,
    /// Audio encoding format (WAV or Opus).
    audio_format: AudioFormat,
    /// Calls started but not yet ended.
    recordings: HashMap<CallId, Recording>,
}

impl CallRecorder {
    /// Create a recorder writing to the given output directory.
    pub fn new(output_dir: &Path, audio_format: AudioFormat) -> Self {
        Self {
            output_dir: output_dir.to_path_buf(),
            audio_format,
            recordings: HashMap::new(),
        }
    }

    /// Apply one call event.
    ///
    /// Returns the finished recording when an announced call ends. Events
    /// for calls this recorder never saw start are ignored.
    pub fn handle_event(&mut self, event: &CallEvent) -> Option<CompletedRecording> {
        match event {
            CallEvent::Started(start) => self.start(start),
            CallEvent::Audio(audio) => self.write_audio(audio),
            CallEvent::Updated(update) => {
                if let Some(recording) = self.recordings.get_mut(&update.id) {
                    recording.update(update);
                }
            }
            CallEvent::Ended(end) => return self.finish(end),
        }
        None
    }

    /// Number of calls started but not yet ended.
    pub fn active_recording_count(&self) -> usize {
        self.recordings.len()
    }

    /// Begin tracking an announced call; its file waits for audio.
    fn start(&mut self, start: &CallStart) {
        let recording = Recording {
            talkgroup: start.talkgroup,
            source: start.source,
            frequency: start.frequency,
            encrypted: start.encrypted,
            file: AudioFile::Unopened,
        };
        self.recordings.insert(start.id, recording);
    }

    /// Write a block of audio, creating the call's file on its first block.
    fn write_audio(&mut self, audio: &CallAudio) {
        let Some(recording) = self.recordings.get_mut(&audio.id) else {
            return;
        };
        if recording.encrypted {
            return;
        }
        if let AudioFile::Unopened = recording.file {
            recording.file = open_file(
                &self.output_dir,
                self.audio_format,
                recording.talkgroup,
                audio.id,
            );
        }
        if let AudioFile::Open(path, writer) = &mut recording.file
            && let Err(error) = writer.write_samples(&audio.samples)
        {
            tracing::warn!(path = %path.display(), %error, "failed to write audio samples");
        }
    }

    /// Close a call's file and describe the finished recording.
    fn finish(&mut self, end: &CallEnd) -> Option<CompletedRecording> {
        let recording = self.recordings.remove(&end.id)?;
        let audio_file = match recording.file {
            AudioFile::Open(path, writer) => {
                if let Err(error) = writer.finalize() {
                    tracing::warn!(path = %path.display(), %error, "failed to finalize audio file");
                }
                Some(path)
            }
            AudioFile::Unopened | AudioFile::Failed => None,
        };
        Some(CompletedRecording {
            id: end.id,
            talkgroup: recording.talkgroup,
            source: recording.source,
            frequency: recording.frequency,
            frame_count: end.frame_count,
            end_reason: end.reason,
            audio_file,
            encrypted: recording.encrypted,
        })
    }
}

/// Create the audio file for a call, logging why if that fails.
fn open_file(
    output_dir: &Path,
    format: AudioFormat,
    talkgroup: TalkgroupId,
    id: CallId,
) -> AudioFile {
    let created = call_audio::call_audio_path(output_dir, talkgroup, id, format.extension())
        .and_then(|path| AudioWriter::create(format, &path).map(|writer| (path, writer)));
    match created {
        Ok((path, writer)) => {
            tracing::info!(
                call_id = id.value(),
                path = %path.display(),
                ?format,
                "recording started"
            );
            AudioFile::Open(path, Box::new(writer))
        }
        Err(error) => {
            tracing::warn!(
                call_id = id.value(),
                talkgroup = %talkgroup,
                output_dir = %output_dir.display(),
                %error,
                "failed to create audio file"
            );
            AudioFile::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vocoder::{AudioBuffer, ImbeDecoder, ReceivedFrame, SAMPLES_PER_FRAME};
    use std::time::SystemTime;

    /// WAV header size in bytes.
    const WAV_HEADER_BYTES: usize = 44;

    fn started(id: u64, talkgroup: u16, source: Option<u32>) -> CallEvent {
        CallEvent::Started(CallStart {
            id: CallId::new(id),
            talkgroup: TalkgroupId::new(talkgroup),
            source: source.map(SourceId::new),
            frequency: Frequency::from_hz(851_062_500),
            timestamp: SystemTime::UNIX_EPOCH,
            encrypted: false,
            emergency: false,
            priority: None,
            patched_talkgroups: Vec::new(),
        })
    }

    fn audio_of(id: u64, sequence: u32, samples: Vec<f32>) -> CallEvent {
        CallEvent::Audio(CallAudio {
            id: CallId::new(id),
            sequence,
            samples,
        })
    }

    fn audio(id: u64, sequence: u32) -> CallEvent {
        audio_of(id, sequence, vec![0.0; SAMPLES_PER_FRAME])
    }

    fn updated(id: u64, source: u32) -> CallEvent {
        CallEvent::Updated(CallUpdate {
            source: Some(SourceId::new(source)),
            ..CallUpdate::new(CallId::new(id))
        })
    }

    fn ended(id: u64, reason: EndReason, frame_count: u32) -> CallEvent {
        CallEvent::Ended(CallEnd {
            id: CallId::new(id),
            reason,
            frame_count,
            timestamp: SystemTime::UNIX_EPOCH,
            encrypted: false,
        })
    }

    /// Feed events and return every completed recording.
    fn run(recorder: &mut CallRecorder, events: &[CallEvent]) -> Vec<CompletedRecording> {
        events
            .iter()
            .filter_map(|event| recorder.handle_event(event))
            .collect()
    }

    fn wav_recorder(dir: &Path) -> CallRecorder {
        CallRecorder::new(dir, AudioFormat::Wav)
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort_unstable();
        names
    }

    fn pcm_samples(path: &Path) -> Vec<i16> {
        std::fs::read(path).unwrap()[WAV_HEADER_BYTES..]
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
            .collect()
    }

    #[test]
    fn new_recorder_has_no_active_recordings() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(wav_recorder(dir.path()).active_recording_count(), 0);
    }

    #[test]
    fn call_is_recorded_from_start_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = wav_recorder(dir.path());

        let done = run(
            &mut recorder,
            &[
                started(7, 100, Some(4242)),
                audio(7, 0),
                audio(7, 1),
                ended(7, EndReason::LcTerminator, 3),
            ],
        );

        let [recording] = done.as_slice() else {
            panic!("expected one recording: {done:?}");
        };
        assert_eq!(recording.id, CallId::new(7));
        assert_eq!(recording.talkgroup, TalkgroupId::new(100));
        assert_eq!(recording.source, Some(SourceId::new(4242)));
        assert_eq!(recording.frame_count, 3, "taken from the end event");
        assert_eq!(recording.end_reason, EndReason::LcTerminator);
        let path = recording.audio_file.as_ref().unwrap();
        assert_eq!(path, &dir.path().join("100_7.wav"));
        assert_eq!(pcm_samples(path).len(), 2 * SAMPLES_PER_FRAME);
        assert_eq!(recorder.active_recording_count(), 0);
    }

    #[test]
    fn file_waits_for_first_audio() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = wav_recorder(dir.path());

        recorder.handle_event(&started(1, 100, None));
        assert_eq!(recorder.active_recording_count(), 1);
        assert!(file_names(dir.path()).is_empty(), "no audio yet");

        recorder.handle_event(&audio(1, 0));
        assert_eq!(file_names(dir.path()), ["100_1.wav"]);
    }

    #[test]
    fn call_without_audio_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = wav_recorder(dir.path());

        let done = run(
            &mut recorder,
            &[started(1, 100, None), ended(1, EndReason::Timeout, 2)],
        );

        assert_eq!(done.len(), 1);
        assert!(done[0].audio_file.is_none());
        assert_eq!(done[0].frame_count, 2);
        assert!(file_names(dir.path()).is_empty());
    }

    #[test]
    fn same_talkgroup_calls_never_share_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = wav_recorder(dir.path());

        let done = run(
            &mut recorder,
            &[
                started(1, 100, None),
                audio(1, 0),
                ended(1, EndReason::SimpleTerminator, 1),
                started(2, 100, None),
                audio(2, 0),
                audio(2, 1),
                ended(2, EndReason::SimpleTerminator, 2),
            ],
        );

        assert_eq!(done.len(), 2);
        assert_eq!(file_names(dir.path()), ["100_1.wav", "100_2.wav"]);
        assert_eq!(pcm_samples(&dir.path().join("100_1.wav")).len(), 160);
        assert_eq!(pcm_samples(&dir.path().join("100_2.wav")).len(), 320);
    }

    #[test]
    fn concurrent_calls_record_independently() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = wav_recorder(dir.path());

        let done = run(
            &mut recorder,
            &[
                started(1, 100, None),
                started(2, 200, None),
                audio(1, 0),
                audio(2, 0),
                audio(1, 1),
                ended(2, EndReason::Displaced, 1),
                ended(1, EndReason::Timeout, 2),
            ],
        );

        let ids: Vec<u64> = done.iter().map(|r| r.id.value()).collect();
        assert_eq!(ids, [2, 1], "in end order");
        assert_eq!(pcm_samples(&dir.path().join("100_1.wav")).len(), 320);
        assert_eq!(pcm_samples(&dir.path().join("200_2.wav")).len(), 160);
    }

    #[test]
    fn update_sets_the_recorded_source() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = wav_recorder(dir.path());

        let done = run(
            &mut recorder,
            &[
                started(1, 100, None),
                updated(1, 55),
                ended(1, EndReason::Timeout, 0),
            ],
        );

        assert_eq!(done[0].source, Some(SourceId::new(55)));
    }

    #[test]
    fn encrypted_call_is_metadata_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = wav_recorder(dir.path());
        let CallEvent::Started(start) = started(1, 100, Some(1001)) else {
            unreachable!()
        };
        let encrypted_start = CallEvent::Started(CallStart {
            encrypted: true,
            ..start
        });

        let done = run(
            &mut recorder,
            &[
                encrypted_start,
                audio(1, 0),
                ended(1, EndReason::LcTerminator, 9),
            ],
        );

        let [recording] = done.as_slice() else {
            panic!("expected one recording: {done:?}");
        };
        assert!(recording.encrypted);
        assert_eq!(recording.audio_file, None, "audio refused");
        assert_eq!(recording.frame_count, 9);
        assert!(file_names(dir.path()).is_empty());
    }

    #[test]
    fn update_to_encrypted_stops_recording_audio() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = wav_recorder(dir.path());
        let encrypted = CallEvent::Updated(CallUpdate {
            encrypted: Some(true),
            ..CallUpdate::new(CallId::new(1))
        });

        let done = run(
            &mut recorder,
            &[
                started(1, 100, Some(1001)),
                audio(1, 0),
                audio(1, 1),
                encrypted,
                audio(1, 2),
                ended(1, EndReason::Timeout, 3),
            ],
        );

        assert!(done[0].encrypted);
        assert_eq!(done[0].source, Some(SourceId::new(1001)), "source kept");
        let path = done[0].audio_file.as_ref().unwrap();
        // Block 1 was still held for leveling when the label came: dropped.
        assert_eq!(pcm_samples(path).len(), SAMPLES_PER_FRAME);
    }

    #[test]
    fn events_for_unknown_calls_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = wav_recorder(dir.path());

        let done = run(
            &mut recorder,
            &[audio(9, 0), updated(9, 1), ended(9, EndReason::Timeout, 1)],
        );

        assert!(done.is_empty());
        assert!(file_names(dir.path()).is_empty());
        assert_eq!(recorder.active_recording_count(), 0);
    }

    #[test]
    fn earlier_run_recordings_are_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("100_1.wav"), b"earlier run").unwrap();
        let mut recorder = wav_recorder(dir.path());

        let done = run(
            &mut recorder,
            &[
                started(1, 100, None),
                audio(1, 0),
                ended(1, EndReason::Timeout, 1),
            ],
        );

        assert_eq!(
            done[0].audio_file.as_deref(),
            Some(dir.path().join("100_1_1.wav").as_path())
        );
        assert_eq!(
            std::fs::read(dir.path().join("100_1.wav")).unwrap(),
            b"earlier run"
        );
    }

    #[test]
    fn unwritable_output_directory_drops_audio_but_reports_call() {
        let dir = tempfile::tempdir().unwrap();
        let not_a_directory = dir.path().join("file");
        std::fs::write(&not_a_directory, b"").unwrap();
        let mut recorder = wav_recorder(&not_a_directory);

        let done = run(
            &mut recorder,
            &[
                started(1, 100, None),
                audio(1, 0),
                audio(1, 1),
                ended(1, EndReason::Timeout, 2),
            ],
        );

        assert_eq!(done.len(), 1);
        assert!(done[0].audio_file.is_none());
        assert_eq!(done[0].frame_count, 2);
    }

    #[test]
    fn opus_recording_is_an_ogg_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = CallRecorder::new(dir.path(), AudioFormat::Opus);

        let done = run(
            &mut recorder,
            &[
                started(3, 100, None),
                audio(3, 0),
                ended(3, EndReason::Timeout, 1),
            ],
        );

        let path = done[0].audio_file.as_ref().unwrap();
        assert_eq!(path, &dir.path().join("100_3.opus"));
        let data = std::fs::read(path).unwrap();
        assert_eq!(&data[0..4], b"OggS");
        assert!(data.len() > 100, "Opus file with audio should not be tiny");
    }

    #[test]
    fn recorded_audio_uses_the_shared_vocoder_level() {
        use crate::output::level::{LIMIT_PEAK, VOCODER_GAIN};

        let dir = tempfile::tempdir().unwrap();
        let mut recorder = wav_recorder(dir.path());

        // Quiet frames get the fixed gain; loud ones are limited, and the
        // gain ramps down over the quiet frame before them.
        let done = run(
            &mut recorder,
            &[
                started(1, 100, None),
                audio_of(1, 0, vec![500.0; SAMPLES_PER_FRAME]),
                audio_of(1, 1, vec![500.0; SAMPLES_PER_FRAME]),
                audio_of(1, 2, vec![4000.0; SAMPLES_PER_FRAME]),
                audio_of(1, 3, vec![4000.0; SAMPLES_PER_FRAME]),
                ended(1, EndReason::Timeout, 4),
            ],
        );

        let samples = pcm_samples(done[0].audio_file.as_ref().unwrap());
        assert_eq!(samples.len(), 4 * SAMPLES_PER_FRAME, "last block flushed");
        let (quiet, rest) = samples.split_at(SAMPLES_PER_FRAME);
        let (ramp, loud) = rest.split_at(SAMPLES_PER_FRAME);
        assert!(quiet.iter().all(|&s| f32::from(s) == 500.0 * VOCODER_GAIN));
        assert!(ramp.windows(2).all(|pair| pair[1] <= pair[0]), "ramps down");
        assert_eq!(ramp[SAMPLES_PER_FRAME - 1], (LIMIT_PEAK / 8.0) as i16);
        assert!(loud.iter().all(|&s| f32::from(s) == LIMIT_PEAK));
    }

    #[test]
    fn vocoder_decoded_audio_produces_non_silent_wav() {
        let dir = tempfile::tempdir().unwrap();
        let mut recorder = wav_recorder(dir.path());

        // Decode a real IMBE voice frame through the vocoder.
        let mut decoder = ImbeDecoder::new();
        let frame = ReceivedFrame::new(
            [
                0b001000010010,
                0b110011001100,
                0b111000111000,
                0b111111111111,
                0b10100110101,
                0b00101111010,
                0b01110111011,
                0b00001000,
            ],
            [0; 7],
        );
        let mut buffer: AudioBuffer = [0.0; SAMPLES_PER_FRAME];
        decoder.decode(frame, &mut buffer);

        let done = run(
            &mut recorder,
            &[
                started(1, 100, None),
                audio_of(1, 0, buffer.to_vec()),
                ended(1, EndReason::Timeout, 1),
            ],
        );

        let samples = pcm_samples(done[0].audio_file.as_ref().unwrap());
        assert_eq!(samples.len(), SAMPLES_PER_FRAME);
        assert!(
            samples.iter().any(|&s| s != 0),
            "vocoder-decoded audio should produce non-silent WAV output"
        );
    }
}
