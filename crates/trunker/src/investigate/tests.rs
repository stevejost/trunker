//! The investigate buffer end to end with synthetic channels: what a
//! save writes, how it follows a conversation, and every refusal. All IDs
//! are synthetic.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use num_complex::Complex;

use super::bundle::{self, Manifest, RunSettings};
use super::ring::FrameRecord;
use super::*;
use crate::call_stream::{CallEnd, CallStart, CallUpdate};
use crate::call_tracker::EndReason;
use crate::decode::quality::FrameQuality;
use crate::dsp::cqpsk_rx_filter::CqpskRxFilter;
use crate::p25::nid::NidIntegrityPolicy;
use crate::p25::types::Nac;
use crate::p25::voice::frame::VoiceFrame;
use crate::pipeline::Modulation;
use crate::vocoder::FrameClass;

/// Wideband rate of the synthetic decoder.
const RATE: u32 = 96_000;
/// Wideband samples per IF sample at [`RATE`].
const STRIDE: u64 = 4;
/// IF samples per block.
const BLOCK: usize = 100;
/// Wideband samples per block.
const BLOCK_SAMPLES: u64 = BLOCK as u64 * STRIDE;
/// The window, seconds.
const WINDOW: u32 = 10;
const VOICE: u64 = 851_012_500;
const OTHER_VOICE: u64 = 851_037_500;
const CONTROL: u64 = 851_000_000;
const TALKGROUP: u16 = 4101;
/// Longest a test waits for the writer.
const WAIT: Duration = Duration::from_secs(10);

fn settings() -> RunSettings {
    RunSettings {
        sample_rate: RATE,
        center_frequency_hz: 851_025_000,
        modulation: Modulation::Cqpsk,
        nid_integrity: NidIntegrityPolicy::Strict,
        cqpsk_rx_filter: CqpskRxFilter::Spec,
        call_timeout_s: 3.0,
        window_s: WINDOW,
        binary_version: "test".into(),
        git_sha: None,
    }
}

fn id(value: u64) -> CallId {
    CallId::new(value)
}

fn config(dir: &Path) -> InvestigateConfig {
    InvestigateConfig::new(WINDOW, dir.join("investigations"), settings())
}

/// Wideband samples in `seconds`.
fn at(seconds: f64) -> u64 {
    (seconds * f64::from(RATE)) as u64
}

fn if_block() -> Vec<Complex<f32>> {
    (0..BLOCK)
        .map(|n| Complex::from_polar(0.1, n as f32 * 0.7))
        .collect()
}

/// A voice frame completed at `sample`; `encrypted` labels it as its
/// voice thread's votes would.
fn frame(sample: u64, encrypted: bool) -> FrameRecord {
    FrameRecord {
        sample,
        talkgroup: TalkgroupId::new(TALKGROUP),
        nac: Nac::new(0x293),
        frame: VoiceFrame {
            chunks: [0x123, 0x456, 0x789, 0xABC, 0x1, 0x2, 0x3, 0x4],
            errors: [0, 1, 0, 0, 0, 0, 0],
        },
        quality: encrypted.then_some(FrameQuality {
            class: FrameClass::Clean,
            corrected_bits: 1,
            encrypted: true,
        }),
    }
}

fn started(id: u64, talkgroup: u16, frequency: u64) -> CallEvent {
    call_start(id, talkgroup, frequency, false)
}

fn started_encrypted(id: u64, talkgroup: u16, frequency: u64) -> CallEvent {
    call_start(id, talkgroup, frequency, true)
}

fn call_start(id: u64, talkgroup: u16, frequency: u64, encrypted: bool) -> CallEvent {
    CallEvent::Started(CallStart {
        id: CallId::new(id),
        talkgroup: TalkgroupId::new(talkgroup),
        source: None,
        frequency: Frequency::from_hz(frequency),
        timestamp: SystemTime::UNIX_EPOCH,
        encrypted,
        emergency: false,
        priority: None,
        patched_talkgroups: Vec::new(),
    })
}

fn ended(id: u64) -> CallEvent {
    CallEvent::Ended(CallEnd {
        id: CallId::new(id),
        reason: EndReason::SimpleTerminator,
        frame_count: 0,
        timestamp: SystemTime::UNIX_EPOCH,
        encrypted: false,
    })
}

/// A synthetic decoder feeding a buffer: one control channel and voice
/// channels, a block at a time, on one sample clock.
struct Radio {
    investigation: Option<Investigation>,
    handle: InvestigateHandle,
    control: ChannelRecorder,
    voice: Vec<(u64, ChannelRecorder)>,
    now: u64,
    /// Whether the voice threads' frames are labelled encrypted.
    encrypted_frames: bool,
}

impl Radio {
    fn new(config: InvestigateConfig) -> Self {
        let investigation = Investigation::start(config).unwrap();
        let handle = investigation.handle();
        let control = handle.control_recorder(Frequency::from_hz(CONTROL), 1, None);
        Self {
            investigation: Some(investigation),
            handle,
            control,
            voice: Vec::new(),
            now: 0,
            encrypted_frames: false,
        }
    }

    /// Start a voice thread on `frequency` now.
    fn spawn(&mut self, frequency: u64) {
        let recorder =
            self.handle
                .voice_recorder(Frequency::from_hz(frequency), self.now + 1, Some(1.25));
        self.voice.retain(|(f, _)| *f != frequency);
        self.voice.push((frequency, recorder));
    }

    /// Stop the voice thread on `frequency`.
    fn stop(&mut self, frequency: u64) {
        self.voice.retain(|(f, _)| *f != frequency);
    }

    /// Run `seconds` of blocks: every channel records one per block, the
    /// voice channels a frame every 5 blocks, the control channel a TSBK
    /// line every 10.
    fn run(&mut self, seconds: f64) {
        let block = if_block();
        let blocks = at(seconds) / BLOCK_SAMPLES;
        for _ in 0..blocks {
            let first = self.now + 1;
            self.now += BLOCK_SAMPLES;
            let index = self.now / BLOCK_SAMPLES;
            for (_, recorder) in &mut self.voice {
                if index.is_multiple_of(5) {
                    recorder.note_frame(frame(self.now, self.encrypted_frames));
                }
                recorder.record_block(first, &block);
            }
            self.control.record_block(first, &block);
            if index.is_multiple_of(10) {
                self.handle
                    .note_cc_line(self.now, r#"{"type":"tsbk","opcode":"0x02"}"#);
            }
            self.handle.set_now(self.now);
        }
    }

    fn call(&self, event: &CallEvent) {
        self.handle.note_call(event, self.now);
    }

    fn save_dir(&self) -> PathBuf {
        self.handle.shared.save_dir.clone()
    }

    /// End the decode: the writer finishes the saves in progress.
    fn finish(&mut self) {
        if let Some(investigation) = self.investigation.take() {
            investigation.finish();
        }
    }
}

/// Wait until the bundle's manifest says the save has ended.
fn finished_manifest(dir: &Path, bundle_name: &str) -> Manifest {
    let started = Instant::now();
    loop {
        if let Ok(manifest) = bundle::read_manifest(&dir.join(bundle_name))
            && manifest.status != "recording"
        {
            return manifest;
        }
        assert!(
            started.elapsed() < WAIT,
            "the save of {bundle_name} never ended"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_save_writes_the_conversation_and_the_control_channel() {
    let root = tempfile::tempdir().unwrap();
    let mut radio = Radio::new(config(root.path()));
    radio.run(2.0);
    radio.spawn(VOICE);
    radio.call(&started(1, TALKGROUP, VOICE));
    radio.run(1.0);
    radio.handle.note_heard(id(1), &[7; 160]);
    let accepted = radio.handle.request_save(id(1)).unwrap();
    assert_eq!(accepted.talkgroup, TalkgroupId::new(TALKGROUP));
    // Save forward: the call goes on after the press.
    radio.run(1.0);
    radio.handle.note_heard(id(1), &[8; 160]);
    radio.call(&ended(1));
    radio.stop(VOICE);
    radio.run(12.0);
    let dir = radio.save_dir();
    let manifest = finished_manifest(&dir, &accepted.bundle);
    radio.finish();

    assert_eq!(manifest.status, "complete");
    assert_eq!(manifest.end_reason.as_deref(), Some("idle"));
    assert_eq!(manifest.talkgroup, TALKGROUP);
    assert_eq!(manifest.calls.len(), 1);
    assert_eq!(manifest.heard_samples, 320);
    let bundle_dir = dir.join(&accepted.bundle);
    let wav = std::fs::read(bundle_dir.join(bundle::HEARD_FILE)).unwrap();
    assert_eq!(wav.len(), 44 + 640);
    assert_eq!(&wav[40..44], &640_u32.to_le_bytes());

    let roles: Vec<&str> = manifest.channels.iter().map(|c| c.role.as_str()).collect();
    assert_eq!(roles, ["voice", "control"]);
    let voice = &manifest.channels[0];
    assert_eq!(voice.frequency_hz, VOICE);
    let sidecar = bundle::read_sidecar(&bundle_dir, &voice.sidecar).unwrap();
    assert_eq!((sidecar.sample_rate, sidecar.stride), (24_000, STRIDE));
    assert_eq!(sidecar.epochs.len(), 1);
    assert_eq!(sidecar.epochs[0].lo_ppm, Some(1.25));
    // The voice IF runs from the thread's start to its end: 2 s.
    assert_eq!(voice.blocks, at(2.0) / BLOCK_SAMPLES);
    let blocks = bundle::read_if_blocks(&bundle_dir, &voice.file, &sidecar).unwrap();
    assert_eq!(blocks.len() as u64, voice.blocks);
    let mut decoded = Vec::new();
    blocks[0].decode_into(&mut decoded);
    for (a, b) in decoded.iter().zip(if_block()) {
        assert!((a - b).norm() < 1e-5);
    }
    let size = std::fs::metadata(bundle_dir.join(&voice.file))
        .unwrap()
        .len();
    assert_eq!(size, voice.samples * 4);

    // The control channel covers the conversation from its pre-roll.
    let control = &manifest.channels[1];
    assert_eq!(control.frequency_hz, CONTROL);
    assert!(control.blocks > voice.blocks);

    let frames = bundle::read_frames(&bundle_dir).unwrap();
    assert_eq!(frames.len() as u64, manifest.frames);
    assert_eq!(frames.len() as u64, voice.blocks / 5);
    assert_eq!(frames[0].imbe.len(), 22);
    let cc = std::fs::read_to_string(bundle_dir.join(bundle::CC_FILE)).unwrap();
    assert_eq!(cc.lines().count() as u64, manifest.cc_lines);
    assert!(cc.lines().all(|line| line.starts_with(r#"{"sample":"#)));
    assert!(manifest.start.unwrap().sample < manifest.pressed.sample);
}

#[test]
fn a_conversation_is_gathered_across_channels_and_past_the_window() {
    let root = tempfile::tempdir().unwrap();
    let mut radio = Radio::new(config(root.path()));
    radio.spawn(VOICE);
    radio.call(&started(1, TALKGROUP, VOICE));
    radio.run(1.0);
    let accepted = radio.handle.request_save(id(1)).unwrap();
    // The call runs past the window, then the talkgroup answers on
    // another channel; another talkgroup's call is not part of it.
    for _ in 0..(WINDOW / 2 + 1) {
        radio.run(2.0);
        // Time for the writer to gather, as a live decode gives it.
        std::thread::sleep(Duration::from_millis(300));
    }
    radio.call(&ended(1));
    radio.stop(VOICE);
    radio.spawn(OTHER_VOICE);
    radio.call(&started(2, TALKGROUP, OTHER_VOICE));
    radio.run(1.0);
    radio.call(&ended(2));
    radio.stop(OTHER_VOICE);
    radio.spawn(VOICE);
    radio.call(&started(3, 4102, VOICE));
    radio.run(1.0);
    radio.call(&ended(3));
    radio.stop(VOICE);
    radio.run(12.0);
    let dir = radio.save_dir();
    let manifest = finished_manifest(&dir, &accepted.bundle);
    radio.finish();

    let ids: Vec<u64> = manifest.calls.iter().map(|call| call.call_id).collect();
    assert_eq!(ids, [1, 2]);
    let voice: Vec<(u64, u64)> = manifest
        .channels
        .iter()
        .filter(|channel| channel.role == "voice")
        .map(|channel| (channel.frequency_hz, channel.blocks))
        .collect();
    let first_call_blocks = at(f64::from(WINDOW) + 3.0) / BLOCK_SAMPLES;
    assert!(first_call_blocks > at(f64::from(WINDOW)) / BLOCK_SAMPLES);
    assert_eq!(voice[0].0, VOICE);
    // The whole first call, longer than the window, plus its post-roll.
    assert!(voice[0].1 >= first_call_blocks, "{voice:?}");
    assert!(
        voice[0].1 < first_call_blocks + at(1.5) / BLOCK_SAMPLES,
        "{voice:?}"
    );
    assert_eq!(voice[1].0, OTHER_VOICE);
}

#[test]
fn heard_audio_is_freed_past_the_window_and_a_save_keeps_its_count() {
    let root = tempfile::tempdir().unwrap();
    // A window of 30 s: audio is freed 40 s after a call ends, the call
    // forgotten after 60 s.
    let window = 30;
    let config = InvestigateConfig::new(window, root.path().join("investigations"), settings());
    let mut radio = Radio::new(config);
    radio.spawn(VOICE);
    radio.call(&started(1, TALKGROUP, VOICE));
    radio.run(1.0);
    radio.handle.note_heard(id(1), &[7; 160]);
    let accepted = radio.handle.request_save(id(1)).unwrap();
    radio.handle.note_heard(id(1), &[8; 160]);
    radio.call(&ended(1));
    // The talkgroup answers within the idle time and talks on, so the
    // save is still going when the first call's audio is freed.
    radio.run(5.0);
    radio.call(&started(2, TALKGROUP, VOICE));
    let handle = radio.handle.clone();
    let heard = |call_id: u64| {
        lock(&handle.shared.calls)
            .get(id(call_id))
            .map(|call| call.heard.len())
    };
    for _ in 0..9 {
        radio.handle.note_heard(id(2), &[9; 160]);
        radio.run(5.0);
        // Time for the writer to gather and tidy.
        std::thread::sleep(Duration::from_millis(300));
    }
    // 50 s after its end: the call is still known (a save of it is
    // refused as out of window), its audio is gone.
    assert_eq!(heard(1), Some(0));
    assert_eq!(
        radio.handle.request_save(id(1)),
        Err(SaveRefusal::OutOfWindow(id(1), window))
    );
    assert_eq!(heard(2), Some(9 * 160));
    radio.call(&ended(2));
    radio.stop(VOICE);
    radio.run(12.0);
    let dir = radio.save_dir();
    let manifest = finished_manifest(&dir, &accepted.bundle);
    radio.finish();

    let counts: Vec<(u64, u64)> = manifest
        .calls
        .iter()
        .map(|call| (call.call_id, call.heard_samples))
        .collect();
    assert_eq!(counts, [(1, 320), (2, 9 * 160)]);
    assert_eq!(manifest.heard_samples, 320 + 9 * 160);
}

#[test]
fn a_channel_run_is_saved_whole_between_the_talkgroups_calls() {
    let root = tempfile::tempdir().unwrap();
    let config = InvestigateConfig::new(30, root.path().join("investigations"), settings());
    let mut radio = Radio::new(config);
    radio.spawn(VOICE);
    radio.call(&started(1, TALKGROUP, VOICE));
    radio.run(2.0);
    radio.call(&ended(1));
    // Another talkgroup holds the channel in the same run, past the
    // post-roll and the run look-back, before the talkgroup answers.
    radio.call(&started(2, 4102, VOICE));
    radio.run(12.0);
    radio.call(&ended(2));
    radio.call(&started(3, TALKGROUP, VOICE));
    radio.run(0.5);
    let accepted = radio.handle.request_save(id(3)).unwrap();
    radio.run(0.5);
    radio.call(&ended(3));
    radio.stop(VOICE);
    radio.run(12.0);
    let dir = radio.save_dir();
    let manifest = finished_manifest(&dir, &accepted.bundle);
    radio.finish();

    let ids: Vec<u64> = manifest.calls.iter().map(|call| call.call_id).collect();
    assert_eq!(ids, [1, 3]);
    let voice = &manifest.channels[0];
    assert_eq!(voice.role, "voice");
    // The run's IF without a hole, so a replay is not spliced.
    let bundle_dir = dir.join(&accepted.bundle);
    let sidecar = bundle::read_sidecar(&bundle_dir, &voice.sidecar).unwrap();
    assert_eq!(voice.blocks, at(15.0) / BLOCK_SAMPLES);
    for pair in sidecar.blocks.windows(2) {
        assert_eq!(pair[0].0 + u64::from(pair[0].1) * STRIDE, pair[1].0);
    }
    // The frames follow the IF, the other talkgroup's included.
    assert_eq!(manifest.frames, voice.blocks / 5);
}

#[test]
fn encrypted_unknown_and_old_calls_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let mut radio = Radio::new(config(root.path()));
    radio.call(&started(1, TALKGROUP, VOICE));
    let mut update = CallUpdate::new(CallId::new(1));
    update.encrypted = Some(true);
    radio.call(&CallEvent::Updated(update));
    assert_eq!(
        radio.handle.request_save(id(1)),
        Err(SaveRefusal::Encrypted(id(1)))
    );
    assert_eq!(
        radio.handle.request_save(id(9)),
        Err(SaveRefusal::UnknownCall(id(9)))
    );
    radio.call(&started(2, 4102, VOICE));
    radio.run(0.5);
    radio.call(&ended(2));
    radio.run(f64::from(WINDOW) + 1.0);
    assert_eq!(
        radio.handle.request_save(id(2)),
        Err(SaveRefusal::OutOfWindow(id(2), WINDOW))
    );
    radio.finish();
    assert_eq!(
        radio.handle.request_save(id(2)),
        Err(SaveRefusal::ShuttingDown)
    );
}

/// Ask for a save of `call_id` until a save in progress ends and frees
/// a slot; return the answer.
fn request_when_free(radio: &Radio, call_id: u64) -> Result<SaveAccepted, SaveRefusal> {
    let started = Instant::now();
    loop {
        match radio.handle.request_save(id(call_id)) {
            Err(SaveRefusal::TooManySaves(_)) => {
                assert!(started.elapsed() < WAIT, "no save ever ended");
                std::thread::sleep(Duration::from_millis(20));
            }
            answer => return answer,
        }
    }
}

#[test]
fn the_limits_refuse_further_saves() {
    let root = tempfile::tempdir().unwrap();
    let mut config = config(root.path());
    config.limits.max_in_progress = 2;
    config.limits.max_per_hour = 3;
    let mut radio = Radio::new(config);
    for id in 1..=4 {
        radio.call(&started(id, 4100 + id as u16, VOICE));
    }
    radio.run(0.5);
    assert!(radio.handle.request_save(id(1)).is_ok());
    assert_eq!(
        radio.handle.request_save(id(1)),
        Err(SaveRefusal::AlreadySaving(TalkgroupId::new(4101)))
    );
    assert!(radio.handle.request_save(id(2)).is_ok());
    assert_eq!(
        radio.handle.request_save(id(3)),
        Err(SaveRefusal::TooManySaves(2))
    );
    radio.call(&ended(1));
    radio.run(12.0);
    assert!(request_when_free(&radio, 3).is_ok());
    radio.call(&ended(2));
    radio.call(&ended(3));
    radio.run(12.0);
    assert_eq!(
        request_when_free(&radio, 4),
        Err(SaveRefusal::HourlyLimit(3))
    );
    radio.finish();
}

#[test]
fn a_full_save_folder_refuses_and_cuts_short() {
    let root = tempfile::tempdir().unwrap();
    let mut config = config(root.path());
    let old = config.save_dir.join("investigation-old");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("data"), vec![0u8; 1000]).unwrap();
    config.limits.storage_cap_bytes = 1000;
    let mut radio = Radio::new(config.clone());
    radio.call(&started(1, TALKGROUP, VOICE));
    assert_eq!(
        radio.handle.request_save(id(1)),
        Err(SaveRefusal::StorageFull {
            used: 1000,
            cap: 1000
        })
    );
    radio.finish();
    // The old save is never deleted to make room.
    assert!(old.join("data").exists());

    // Room for the press, not for the rest: the save ends incomplete.
    config.limits.storage_cap_bytes = 1000 + 300_000;
    let mut radio = Radio::new(config);
    radio.spawn(VOICE);
    radio.call(&started(1, TALKGROUP, VOICE));
    radio.run(1.0);
    let accepted = radio.handle.request_save(id(1)).unwrap();
    for _ in 0..5 {
        radio.run(1.0);
        std::thread::sleep(Duration::from_millis(300));
    }
    let dir = radio.save_dir();
    let manifest = finished_manifest(&dir, &accepted.bundle);
    radio.finish();
    assert_eq!(manifest.status, "incomplete");
    assert!(
        manifest
            .problem
            .as_deref()
            .is_some_and(|problem| problem.contains("cap")),
        "{manifest:?}"
    );
    assert!(bundle::stored_bytes(&dir).unwrap() <= 1000 + 300_000);
}

#[test]
fn an_unwritable_folder_or_a_zero_window_keeps_the_buffer_off() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("not-a-dir");
    std::fs::write(&file, b"").unwrap();
    let config = InvestigateConfig::new(WINDOW, file.join("investigations"), settings());
    assert!(matches!(
        Investigation::start(config),
        Err(InvestigateError::Folder { .. })
    ));
    let config = InvestigateConfig::new(0, root.path().into(), settings());
    assert!(matches!(
        Investigation::start(config),
        Err(InvestigateError::ZeroWindow)
    ));
}

#[test]
fn the_shutdown_finishes_a_save_in_progress() {
    let root = tempfile::tempdir().unwrap();
    let mut radio = Radio::new(config(root.path()));
    radio.spawn(VOICE);
    radio.call(&started(1, TALKGROUP, VOICE));
    radio.run(1.0);
    let accepted = radio.handle.request_save(id(1)).unwrap();
    radio.run(1.0);
    let dir = radio.save_dir();
    radio.finish();
    let manifest = bundle::read_manifest(&dir.join(&accepted.bundle)).unwrap();
    assert_eq!(manifest.status, "complete");
    assert_eq!(manifest.end_reason.as_deref(), Some("shutdown"));
    assert_eq!(manifest.calls[0].end_sample, None);
}

#[test]
fn memory_stays_under_the_cap_with_quiet_channels_given_up_first() {
    let root = tempfile::tempdir().unwrap();
    let mut config = config(root.path());
    let block_bytes = block::block_memory_bytes(BLOCK);
    // Room for about 3 s of three channels.
    config.memory_cap_bytes = 3 * block_bytes * (at(3.0) / BLOCK_SAMPLES) as usize;
    let mut radio = Radio::new(config.clone());
    radio.spawn(VOICE);
    radio.run(4.0);
    radio.stop(VOICE);
    radio.spawn(OTHER_VOICE);
    for _ in 0..8 {
        radio.run(1.0);
        // Let the writer's housekeeping run.
        std::thread::sleep(Duration::from_millis(300));
    }
    // Each log may force one block past the cap.
    assert!(radio.handle.memory_bytes() <= config.memory_cap_bytes + 3 * block_bytes);
    let held = |frequency: u64| {
        let log = Arc::clone(
            &lock(&radio.handle.shared.logs)[&(ChannelRole::Voice, Frequency::from_hz(frequency))],
        );
        lock(&log).blocks_between(0, u64::MAX).len()
    };
    // The quiet channel gave up its blocks; the busy one kept the most.
    assert!(
        held(VOICE) < held(OTHER_VOICE),
        "{} {}",
        held(VOICE),
        held(OTHER_VOICE)
    );
    radio.finish();
}

#[test]
fn an_encrypted_call_in_the_run_is_cut_out() {
    let root = tempfile::tempdir().unwrap();
    let config = InvestigateConfig::new(30, root.path().join("investigations"), settings());
    let mut radio = Radio::new(config);
    radio.spawn(VOICE);
    radio.call(&started(1, TALKGROUP, VOICE));
    radio.run(2.0);
    radio.call(&ended(1));
    // Another talkgroup's encrypted call holds the channel in the same
    // run, between the talkgroup's two calls.
    radio.call(&started_encrypted(2, 4102, VOICE));
    radio.run(12.0);
    radio.call(&ended(2));
    radio.call(&started(3, TALKGROUP, VOICE));
    radio.run(0.5);
    let accepted = radio.handle.request_save(id(3)).unwrap();
    radio.run(0.5);
    radio.call(&ended(3));
    radio.stop(VOICE);
    radio.run(12.0);
    let dir = radio.save_dir();
    let manifest = finished_manifest(&dir, &accepted.bundle);
    radio.finish();

    let ids: Vec<u64> = manifest.calls.iter().map(|call| call.call_id).collect();
    assert_eq!(ids, [1, 3]);
    // Nothing from a second before the encrypted call's start to its end.
    let cut = at(1.0)..=at(14.0);
    let bundle_dir = dir.join(&accepted.bundle);
    let voice = &manifest.channels[0];
    let sidecar = bundle::read_sidecar(&bundle_dir, &voice.sidecar).unwrap();
    let starts: Vec<u64> = sidecar.blocks.iter().map(|block| block.0).collect();
    assert!(
        starts.iter().all(|start| !cut.contains(start)),
        "{starts:?}"
    );
    assert!(starts.first().is_some_and(|&start| start < at(1.0)));
    assert!(starts.last().is_some_and(|&start| start > at(14.0)));
    let frames = bundle::read_frames(&bundle_dir).unwrap();
    assert!(!frames.is_empty());
    assert!(frames.iter().all(|frame| !cut.contains(&frame.sample)));
}

#[test]
fn a_call_labelled_encrypted_after_it_was_saved_drops_the_save() {
    let root = tempfile::tempdir().unwrap();
    let mut radio = Radio::new(config(root.path()));
    radio.spawn(VOICE);
    radio.call(&started(1, TALKGROUP, VOICE));
    radio.run(1.0);
    let accepted = radio.handle.request_save(id(1)).unwrap();
    let bundle_dir = radio.save_dir().join(&accepted.bundle);
    for _ in 0..4 {
        radio.run(1.0);
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(bundle_dir.join(bundle::IF_DIR).exists());
    let mut update = CallUpdate::new(CallId::new(1));
    update.encrypted = Some(true);
    radio.call(&CallEvent::Updated(update));
    let waiting = Instant::now();
    while bundle_dir.exists() {
        assert!(waiting.elapsed() < WAIT, "the save was never dropped");
        radio.run(0.1);
        std::thread::sleep(Duration::from_millis(20));
    }
    // The talkgroup is free again, for a clear call.
    assert_eq!(
        radio.handle.request_save(id(1)),
        Err(SaveRefusal::Encrypted(id(1)))
    );
    radio.call(&started(5, TALKGROUP, OTHER_VOICE));
    assert!(radio.handle.request_save(id(5)).is_ok());
    radio.finish();
}

#[test]
fn frames_labelled_encrypted_are_never_written() {
    let root = tempfile::tempdir().unwrap();
    let mut radio = Radio::new(config(root.path()));
    radio.encrypted_frames = true;
    radio.spawn(VOICE);
    radio.call(&started(1, TALKGROUP, VOICE));
    radio.run(1.0);
    let accepted = radio.handle.request_save(id(1)).unwrap();
    radio.run(1.0);
    radio.call(&ended(1));
    radio.stop(VOICE);
    radio.run(12.0);
    let dir = radio.save_dir();
    let manifest = finished_manifest(&dir, &accepted.bundle);
    radio.finish();
    assert_eq!(manifest.frames, 0);
    assert!(
        bundle::read_frames(&dir.join(&accepted.bundle))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn saves_deleted_by_hand_free_room() {
    let root = tempfile::tempdir().unwrap();
    let mut config = config(root.path());
    let old = config.save_dir.join("investigation-old");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("data"), vec![0u8; 1000]).unwrap();
    config.limits.storage_cap_bytes = worker::FINISH_RESERVE_BYTES + 500;
    let mut radio = Radio::new(config);
    radio.call(&started(1, TALKGROUP, VOICE));
    assert_eq!(
        radio.handle.request_save(id(1)),
        Err(SaveRefusal::StorageFull {
            used: 1000,
            cap: worker::FINISH_RESERVE_BYTES + 500
        })
    );
    std::fs::remove_dir_all(&old).unwrap();
    assert!(radio.handle.request_save(id(1)).is_ok());
    radio.finish();
}

#[cfg(unix)]
#[test]
fn a_folder_that_turns_unwritable_loses_the_save_and_frees_the_talkgroup() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let mut radio = Radio::new(config(root.path()));
    let dir = radio.save_dir();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::create_dir(dir.join("probe")).is_ok() {
        // Running as root: permissions do not apply.
        radio.finish();
        return;
    }
    radio.call(&started(1, TALKGROUP, VOICE));
    let accepted = radio.handle.request_save(id(1)).unwrap();
    // The writer cannot create the bundle; it frees the talkgroup.
    let waiting = Instant::now();
    loop {
        match radio.handle.request_save(id(1)) {
            Err(SaveRefusal::AlreadySaving(_)) => {
                assert!(waiting.elapsed() < WAIT, "the talkgroup was never freed");
                std::thread::sleep(Duration::from_millis(20));
            }
            answer => {
                assert!(answer.is_ok(), "{answer:?}");
                break;
            }
        }
    }
    assert!(!dir.join(&accepted.bundle).exists());
    radio.finish();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
}
