//! The investigate writer thread: gathers each save from the logs, writes
//! its bundle, keeps it going until the conversation ends, and keeps the
//! logs inside the window and the memory cap.
//!
//! Every tick ([`TICK`]) each save in progress gathers what the logs
//! hold beyond what it has written (shared block pointers, taken under
//! each log's lock for a moment) and appends it to its bundle, so a
//! conversation longer than the window is saved whole.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, RecvTimeoutError};

use crate::p25::types::{Frequency, TalkgroupId};

use super::block::IfBlock;
use super::bundle::{self, BundleWriter, Manifest, ManifestCall, TimePoint};
use super::ring::{ChannelRole, Epoch, FrameRecord};
use super::{Shared, lock};

/// How often the writer gathers the saves in progress and tidies the
/// logs.
const TICK: Duration = Duration::from_millis(250);

/// How often expired saves are deleted.
const RETENTION_INTERVAL: Duration = Duration::from_secs(3600);

/// Signal kept before a call's start, seconds: the grant and the
/// channel's first blocks.
const PREROLL_SECONDS: f64 = 1.0;

/// Signal kept after a call's end, seconds.
const POSTROLL_SECONDS: f64 = 1.0;

/// How far before a call's start its channel's IF is taken back to the
/// start of the voice thread that decoded it, seconds: a replay then
/// starts its pipeline where the live one started.
const EPOCH_LOOKBACK_SECONDS: f64 = 10.0;

/// A log idle this long, seconds, belongs to a call that has ended; its
/// blocks are freed first under memory pressure.
const IDLE_LOG_SECONDS: f64 = 1.0;

/// Memory pressure starts at this share of the cap...
const PRESSURE_START: f64 = 15.0 / 16.0;

/// ...and the housekeeping frees idle logs down to this share.
const PRESSURE_TARGET: f64 = 7.0 / 8.0;

/// A message to the writer thread.
pub(super) enum Command {
    /// Start a save with what the press gathered.
    Start(Box<(SaveProgress, Chunk)>),
    /// The decoder has stopped: finish every save and exit.
    Finish,
}

/// Why a save ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndReason {
    /// The talkgroup was idle long enough.
    Idle,
    /// The forward limit after the press passed.
    TimeLimit,
    /// The decoder stopped.
    Shutdown,
    /// A write failed or the save folder filled.
    Failed,
}

impl EndReason {
    fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::TimeLimit => "time_limit",
            Self::Shutdown => "shutdown",
            Self::Failed => "failed",
        }
    }
}

/// One call of a save's conversation, as far as it has been gathered.
#[derive(Debug, Clone)]
pub(super) struct CallProgress {
    frequency: Frequency,
    start_sample: u64,
    end_sample: Option<u64>,
    /// Samples of its heard audio gathered so far.
    heard_taken: usize,
}

/// What a save has gathered so far.
#[derive(Debug)]
pub(super) struct SaveProgress {
    /// The bundle's name.
    pub name: String,
    pub talkgroup: TalkgroupId,
    /// The call the save was asked for.
    pub call_id: u64,
    /// Wideband sample index of the press.
    pub press_sample: u64,
    /// Wall clock time of the press.
    pub press_time: SystemTime,
    /// The oldest wideband sample the window held at the press.
    pub window_start: u64,
    /// Start of the conversation's span (its first call's start, less the
    /// pre-roll), once known.
    span_start: Option<u64>,
    calls: BTreeMap<u64, CallProgress>,
    /// Calls left out for being encrypted.
    excluded: BTreeSet<u64>,
    /// Per log, the first sample of the last block gathered.
    if_through: BTreeMap<(ChannelRole, Frequency), u64>,
    /// Per voice channel, the sample of the last frame gathered.
    frames_through: BTreeMap<Frequency, u64>,
    /// Sample of the last control channel line gathered.
    cc_through: Option<u64>,
}

impl SaveProgress {
    /// A save of `talkgroup`'s conversation asked for on call `call_id`
    /// at wideband sample `press_sample`, wall clock `press_time`.
    pub fn new(
        name: String,
        talkgroup: TalkgroupId,
        call_id: u64,
        press_sample: u64,
        press_time: SystemTime,
    ) -> Self {
        Self {
            name,
            talkgroup,
            call_id,
            press_sample,
            press_time,
            window_start: 0,
            span_start: None,
            calls: BTreeMap::new(),
            excluded: BTreeSet::new(),
            if_through: BTreeMap::new(),
            frames_through: BTreeMap::new(),
            cc_through: None,
        }
    }
}

/// One channel's blocks in a chunk.
pub(super) struct ChannelChunk {
    role: ChannelRole,
    frequency: Frequency,
    blocks: Vec<Arc<IfBlock>>,
    epochs: Vec<Epoch>,
}

/// What one gather took from the logs: shared blocks and copies of the
/// small records.
#[derive(Default)]
pub(super) struct Chunk {
    channels: Vec<ChannelChunk>,
    frames: Vec<(Frequency, Vec<FrameRecord>)>,
    cc_lines: Vec<(u64, Arc<str>)>,
    heard: Vec<i16>,
}

/// Wideband samples in `seconds`.
fn samples(shared: &Shared, seconds: f64) -> u64 {
    (seconds * f64::from(shared.sample_rate)) as u64
}

/// Take from the logs what `save` has not gathered yet, up to wideband
/// sample `now`.
pub(super) fn gather(shared: &Shared, save: &mut SaveProgress, now: u64) -> Chunk {
    let mut chunk = Chunk::default();
    gather_calls(shared, save, &mut chunk);
    let intervals = call_intervals(shared, save, now);
    let span_start = *save.span_start.get_or_insert_with(|| {
        intervals
            .values()
            .flatten()
            .map(|&(start, _)| start)
            .min()
            .unwrap_or(now)
    });
    let logs: Vec<_> = lock(&shared.logs)
        .iter()
        .filter(|((role, frequency), _)| {
            *role == ChannelRole::Control || intervals.contains_key(frequency)
        })
        .map(|(key, log)| (*key, Arc::clone(log)))
        .collect();
    for ((role, frequency), log) in logs {
        let log = lock(&log);
        let wanted = match role {
            ChannelRole::Control => vec![(span_start, now)],
            ChannelRole::Voice => intervals
                .get(&frequency)
                .map_or_else(Vec::new, |ranges| with_epoch_starts(shared, &log, ranges)),
        };
        let through = save.if_through.entry((role, frequency)).or_insert(0);
        let blocks = take_ranges(
            &wanted,
            through,
            |after, until| log.blocks_between(after, until),
            |block| block.first_sample,
        );
        if !blocks.is_empty() {
            chunk.channels.push(ChannelChunk {
                role,
                frequency,
                blocks,
                epochs: log.epochs(),
            });
        }
        if role == ChannelRole::Voice {
            let through = save.frames_through.entry(frequency).or_insert(0);
            let frames = take_ranges(
                &wanted,
                through,
                |after, until| log.frames_between(after, until),
                |frame| frame.sample,
            );
            if !frames.is_empty() {
                chunk.frames.push((frequency, frames));
            }
        }
    }
    gather_cc_lines(shared, save, span_start, now, &mut chunk);
    chunk
}

/// Update `save`'s calls from the directory and take their new heard
/// audio. Encrypted calls are left out.
fn gather_calls(shared: &Shared, save: &mut SaveProgress, chunk: &mut Chunk) {
    let calls = lock(&shared.calls);
    for (id, call) in calls.calls_of(save.talkgroup, save.window_start) {
        if call.encrypted {
            save.excluded.insert(id);
            save.calls.remove(&id);
            continue;
        }
        if save.excluded.contains(&id) {
            continue;
        }
        let progress = save.calls.entry(id).or_insert(CallProgress {
            frequency: call.frequency,
            start_sample: call.start_sample,
            end_sample: None,
            heard_taken: 0,
        });
        progress.end_sample = call.end_sample;
        if let Some(new) = call.heard.get(progress.heard_taken..) {
            chunk.heard.extend_from_slice(new);
        }
        progress.heard_taken = call.heard.len();
    }
}

/// Each voice channel's call intervals in wideband samples: start less
/// the pre-roll to end plus the post-roll (or `now` while the call
/// runs), capped at `now`.
fn call_intervals(
    shared: &Shared,
    save: &SaveProgress,
    now: u64,
) -> BTreeMap<Frequency, Vec<(u64, u64)>> {
    let preroll = samples(shared, PREROLL_SECONDS);
    let postroll = samples(shared, POSTROLL_SECONDS);
    let mut intervals: BTreeMap<Frequency, Vec<(u64, u64)>> = BTreeMap::new();
    for call in save.calls.values() {
        let start = call.start_sample.saturating_sub(preroll);
        let end = call.end_sample.map_or(now, |end| end + postroll).min(now);
        intervals
            .entry(call.frequency)
            .or_default()
            .push((start, end));
    }
    intervals
}

/// `intervals` with each start moved back to the start of the receiver
/// run it falls in, if that run began at most
/// [`EPOCH_LOOKBACK_SECONDS`] earlier; sorted and merged, and joined
/// across the gap between two intervals of one run, so a replay feeds
/// the run's pipeline the IF it had, without a splice.
fn with_epoch_starts(
    shared: &Shared,
    log: &super::ring::ChannelLog,
    intervals: &[(u64, u64)],
) -> Vec<(u64, u64)> {
    let lookback = samples(shared, EPOCH_LOOKBACK_SECONDS);
    let preroll = samples(shared, PREROLL_SECONDS);
    let mut moved: Vec<(u64, u64)> = intervals
        .iter()
        .map(|&(start, end)| {
            // The call itself starts a pre-roll after the interval.
            let call_start = start + preroll;
            let run_start = log
                .epoch_at(call_start)
                .map(|epoch| epoch.start_sample)
                .filter(|&run| call_start - run <= lookback);
            (run_start.map_or(start, |run| run.min(start)), end)
        })
        .collect();
    moved.sort_unstable();
    let run_of = |sample| log.epoch_at(sample).map(|epoch| epoch.id);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(moved.len());
    for (start, end) in moved {
        match merged.last_mut() {
            Some(last) if start <= last.1 || run_of(start) == run_of(last.1) => {
                last.1 = last.1.max(end);
            }
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// The items of `ranges` (inclusive, sorted) after `through`, by
/// `between(after, until)`, which returns items in `(after, until]`;
/// moves `through` to the last item taken, by `sample_of`.
fn take_ranges<T>(
    ranges: &[(u64, u64)],
    through: &mut u64,
    between: impl Fn(u64, u64) -> Vec<T>,
    sample_of: impl Fn(&T) -> u64,
) -> Vec<T> {
    let mut taken = Vec::new();
    for &(start, end) in ranges {
        if end <= *through {
            continue;
        }
        let after = (*through).max(start.saturating_sub(1));
        let items = between(after, end);
        if let Some(last) = items.last() {
            *through = sample_of(last);
        }
        taken.extend(items);
    }
    taken
}

/// Take the control channel lines from `span_start` to `now` that `save`
/// has not gathered yet.
fn gather_cc_lines(
    shared: &Shared,
    save: &mut SaveProgress,
    span_start: u64,
    now: u64,
    chunk: &mut Chunk,
) {
    let lines = lock(&shared.cc_lines);
    let after = save.cc_through;
    chunk.cc_lines.extend(
        lines
            .iter()
            .filter(|(sample, _)| {
                *sample >= span_start && *sample <= now && after.is_none_or(|a| *sample > a)
            })
            .cloned(),
    );
    if let Some((sample, _)) = chunk.cc_lines.last() {
        save.cc_through = Some(*sample);
    }
}

/// A save in progress: what it has gathered and its bundle.
struct ActiveSave {
    progress: SaveProgress,
    writer: BundleWriter,
}

/// The writer thread: start saves as they are asked for, gather and
/// write them every tick, end them, and tidy the logs.
pub(super) fn run(shared: &Shared, commands: &Receiver<Command>) {
    let mut saves: Vec<ActiveSave> = Vec::new();
    let mut last_retention = Instant::now();
    loop {
        match commands.recv_timeout(TICK) {
            Ok(Command::Start(start)) => {
                let (progress, chunk) = *start;
                if let Some(save) = begin(shared, progress, &chunk) {
                    saves.push(save);
                }
            }
            Ok(Command::Finish) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        let now = shared.now.load(Ordering::Relaxed);
        saves = saves
            .into_iter()
            .filter_map(|save| step(shared, save, now))
            .collect();
        tidy(shared, now);
        if last_retention.elapsed() >= RETENTION_INTERVAL {
            last_retention = Instant::now();
            remove_expired(shared);
        }
    }
    let now = shared.now.load(Ordering::Relaxed);
    for mut save in saves {
        let chunk = gather(shared, &mut save.progress, now);
        let reason = match write_chunk(shared, &mut save, &chunk) {
            Ok(()) => EndReason::Shutdown,
            Err(_) => EndReason::Failed,
        };
        end(shared, save, reason, None);
    }
}

/// Create a save's bundle and write what the press gathered. `None`,
/// logged, if the bundle cannot be created.
fn begin(shared: &Shared, progress: SaveProgress, chunk: &Chunk) -> Option<ActiveSave> {
    let talkgroup = progress.talkgroup;
    let manifest = first_manifest(shared, &progress);
    match BundleWriter::create(&shared.save_dir, manifest) {
        Ok(writer) => {
            let mut save = ActiveSave { progress, writer };
            if let Err(problem) = write_chunk(shared, &mut save, chunk) {
                end(shared, save, EndReason::Failed, Some(problem));
                return None;
            }
            Some(save)
        }
        Err(error) => {
            tracing::warn!(
                bundle = %progress.name,
                folder = %shared.save_dir.display(),
                %error,
                "cannot create the investigation"
            );
            lock(&shared.book).finish(talkgroup);
            None
        }
    }
}

/// Gather and write one tick of a save; end it once its conversation has
/// ended. Returns the save if it goes on.
fn step(shared: &Shared, mut save: ActiveSave, now: u64) -> Option<ActiveSave> {
    let chunk = gather(shared, &mut save.progress, now);
    if let Err(problem) = write_chunk(shared, &mut save, &chunk) {
        end(shared, save, EndReason::Failed, Some(problem));
        return None;
    }
    match end_reason(shared, &save.progress, now) {
        Some(reason) => {
            end(shared, save, reason, None);
            None
        }
        None => Some(save),
    }
}

/// Why `save` should end at wideband sample `now`, if it should.
fn end_reason(shared: &Shared, save: &SaveProgress, now: u64) -> Option<EndReason> {
    let forward_limit = samples(shared, shared.limits.forward_limit_seconds);
    if now >= save.press_sample + forward_limit {
        return Some(EndReason::TimeLimit);
    }
    let idle = samples(shared, shared.limits.idle_end_seconds);
    let running = save.calls.values().any(|call| call.end_sample.is_none());
    let last_end = save
        .calls
        .values()
        .filter_map(|call| call.end_sample)
        .max()
        .unwrap_or(save.press_sample);
    (!running && now >= last_end + idle).then_some(EndReason::Idle)
}

/// Write a chunk to a save's bundle, unless the save folder's cap would
/// be passed. Returns the problem on failure.
fn write_chunk(shared: &Shared, save: &mut ActiveSave, chunk: &Chunk) -> Result<(), String> {
    let cap = shared.limits.storage_cap_bytes;
    let used = shared.stored_bytes.load(Ordering::Relaxed);
    if used.saturating_add(chunk_bytes(chunk)) > cap {
        return Err(format!(
            "the investigation folder reached its {cap} byte cap"
        ));
    }
    let before = save.writer.bytes();
    let result = write_chunk_files(shared, &mut save.writer, chunk);
    let written = save.writer.bytes() - before;
    shared.stored_bytes.fetch_add(written, Ordering::Relaxed);
    result.map_err(|error| {
        tracing::warn!(bundle = %save.writer.dir().display(), %error, "investigation write failed");
        format!("write failed: {error}")
    })
}

/// About how many bytes a chunk takes on disk.
fn chunk_bytes(chunk: &Chunk) -> u64 {
    /// A frame line's length, about.
    const FRAME_LINE_BYTES: u64 = 220;
    let if_bytes: u64 = chunk
        .channels
        .iter()
        .flat_map(|channel| &channel.blocks)
        .map(|block| (block.samples.len() * super::block::BYTES_PER_SAMPLE) as u64)
        .sum();
    let frames: u64 = chunk
        .frames
        .iter()
        .map(|(_, frames)| frames.len() as u64)
        .sum();
    let lines: u64 = chunk
        .cc_lines
        .iter()
        .map(|(_, line)| line.len() as u64 + 20)
        .sum();
    if_bytes + frames * FRAME_LINE_BYTES + lines + chunk.heard.len() as u64 * 2
}

/// Append every part of a chunk to the bundle.
fn write_chunk_files(
    shared: &Shared,
    writer: &mut BundleWriter,
    chunk: &Chunk,
) -> std::io::Result<()> {
    let stride = u64::from(shared.sample_rate / bundle::IF_SAMPLE_RATE_HZ);
    for channel in &chunk.channels {
        writer.write_blocks(
            channel.role,
            channel.frequency,
            stride,
            &channel.blocks,
            &channel.epochs,
        )?;
    }
    for (frequency, frames) in &chunk.frames {
        writer.write_frames(*frequency, frames)?;
    }
    writer.write_cc_lines(&chunk.cc_lines)?;
    writer.write_heard(&chunk.heard)
}

/// Finish a save's bundle and release its talkgroup.
fn end(shared: &Shared, save: ActiveSave, reason: EndReason, problem: Option<String>) {
    let ActiveSave { progress, writer } = save;
    lock(&shared.book).finish(progress.talkgroup);
    let calls = manifest_calls(&progress);
    let dir = writer.dir().to_path_buf();
    let time_of = |sample| time_of(shared, &progress, sample);
    let before = writer.bytes();
    match writer.finish(calls, reason.name(), problem.clone(), time_of) {
        Ok(total) => {
            shared
                .stored_bytes
                .fetch_add(total.saturating_sub(before), Ordering::Relaxed);
            tracing::info!(
                bundle = %dir.display(),
                bytes = total,
                end_reason = reason.name(),
                problem = problem.as_deref(),
                "investigation saved"
            );
        }
        Err(error) => {
            tracing::warn!(bundle = %dir.display(), %error, "cannot finish the investigation");
        }
    }
}

/// The UTC time of wideband sample `sample` in `save`.
fn time_of(shared: &Shared, save: &SaveProgress, sample: u64) -> TimePoint {
    bundle::time_point(
        sample,
        save.press_sample,
        save.press_time,
        shared.sample_rate,
    )
}

/// The manifest a save starts with.
fn first_manifest(shared: &Shared, save: &SaveProgress) -> Manifest {
    Manifest {
        format: bundle::MANIFEST_FORMAT.into(),
        version: bundle::MANIFEST_VERSION,
        name: save.name.clone(),
        status: "recording".into(),
        talkgroup: save.talkgroup.value(),
        requested_call_id: save.call_id,
        pressed: time_of(shared, save, save.press_sample),
        start: None,
        end: None,
        end_reason: None,
        problem: None,
        calls: manifest_calls(save),
        channels: Vec::new(),
        frames: 0,
        cc_lines: 0,
        heard_samples: 0,
        settings: shared.settings.clone(),
    }
}

/// A save's calls as the manifest lists them.
fn manifest_calls(save: &SaveProgress) -> Vec<ManifestCall> {
    save.calls
        .iter()
        .map(|(&call_id, call)| ManifestCall {
            call_id,
            frequency_hz: call.frequency.hz(),
            start_sample: call.start_sample,
            end_sample: call.end_sample,
            heard_samples: call.heard_taken as u64,
        })
        .collect()
}

/// Keep the logs inside the window and the memory cap, and forget calls
/// long out of the window.
fn tidy(shared: &Shared, now: u64) {
    let logs: Vec<_> = lock(&shared.logs).values().cloned().collect();
    for log in &logs {
        lock(log).age_out(now);
    }
    relieve_memory_pressure(shared, &logs, now);
    lock(&shared.calls).prune(now.saturating_sub(2 * shared.window_samples));
}

/// Over [`PRESSURE_START`] of the cap (blocks plus heard audio), free the
/// blocks of idle logs, least recently written first, down to
/// [`PRESSURE_TARGET`].
fn relieve_memory_pressure(
    shared: &Shared,
    logs: &[Arc<std::sync::Mutex<super::ring::ChannelLog>>],
    now: u64,
) {
    let cap = shared.budget.cap() as f64;
    let used = || (shared.budget.used() + lock(&shared.calls).heard_bytes()) as f64;
    if used() < cap * PRESSURE_START {
        return;
    }
    let idle = samples(shared, IDLE_LOG_SECONDS);
    let mut idle_logs: Vec<_> = logs
        .iter()
        .map(|log| (lock(log).newest_sample(), log))
        .filter(|(newest, _)| newest + idle < now)
        .collect();
    idle_logs.sort_by_key(|(newest, _)| *newest);
    for (_, log) in idle_logs {
        let excess = used() - cap * PRESSURE_TARGET;
        if excess <= 0.0 {
            break;
        }
        lock(log).shed(excess as usize);
    }
}

/// Delete expired saves and count the bytes freed.
fn remove_expired(shared: &Shared) {
    match bundle::remove_expired(&shared.save_dir, shared.limits.retention, SystemTime::now()) {
        Ok(freed) => {
            let _ =
                shared
                    .stored_bytes
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                        Some(used.saturating_sub(freed))
                    });
        }
        Err(error) => tracing::warn!(%error, "cannot delete expired investigations"),
    }
}
