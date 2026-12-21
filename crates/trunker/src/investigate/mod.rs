//! The investigate buffer (#236): the last couple of minutes of every
//! channel, kept in memory so the web page can save a conversation for
//! offline study after hearing something odd.
//!
//! # What is kept
//!
//! For the window (`--investigate-buffer`, 120 s by default):
//!
//! - each voice channel's and the control channel's 24 kHz IF, one
//!   [`IfBlock`](block::IfBlock) per channelizer block, in block floating
//!   point (about 96 KB/s per channel);
//! - each voice channel's decoded frames (codewords, FEC counts, class);
//! - the control channel's TSBKs as JSON lines;
//! - the calls the call stream announced, with the PCM the web page
//!   received for them.
//!
//! The raw wideband signal is not kept.
//!
//! # The hot path
//!
//! A voice thread copies each IF block once into its channel's
//! [`ChannelLog`](ring::ChannelLog), a ring of blocks recycled through
//! one shared [`BlockPool`], under the log's own lock, which only a save
//! or the housekeeping takes besides; the decode thread does the same for
//! the control channel. Neither allocates in steady state and neither
//! does any I/O. A save request clones the blocks' shared pointers and
//! returns at once; a writer thread does every disk write.
//!
//! # Memory
//!
//! Every log takes its blocks from one [`BlockPool`] and gives them back
//! as they age out of the window, so a channel that goes quiet keeps no
//! spare blocks and the next busy one refills them (#282). The blocks in
//! the logs and in the pool count against one cap (256 MB by default). A
//! log that finds the pool empty and the cap reached refills its own
//! oldest block; the writer thread's housekeeping gives the blocks of
//! channels that have gone quiet back to the pool first, so a busy
//! channel keeps its full window as long as possible. The pool frees no
//! block while the cap holds: freeing blocks on one thread that other
//! threads allocated only grew the allocator's arenas.
//!
//! The audio the page heard is kept per call, outside the cap, until a
//! window and 10 s after the call ends: about 16 KB/s per call, against
//! about 96 KB/s per channel of IF.
//!
//! # A save
//!
//! [`InvestigateHandle::request_save`] names a call. The save gathers the
//! call's talkgroup's conversation: every call of that talkgroup in the
//! window, on whatever channel, plus the control channel over the same
//! span. It keeps gathering after the press until the talkgroup has been
//! idle for [`SaveLimits::idle_end_seconds`] or
//! [`SaveLimits::forward_limit_seconds`] have passed, all on the wideband
//! sample clock, and writes a bundle ([`bundle`]). Encrypted calls are
//! never saved.

pub mod block;
pub mod bundle;
mod calls;
pub mod ring;
mod worker;

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::Sender;
use num_complex::Complex;

use crate::call_stream::CallEvent;
use crate::call_tracker::CallId;
use crate::p25::types::{Frequency, TalkgroupId};

use bundle::RunSettings;
use calls::{CallDirectory, SaveBook};
use ring::{BlockPool, ChannelLog, ChannelRole, FrameRecord};
use worker::{Command, SaveProgress};

/// Default investigate window, seconds (`--investigate-buffer`).
pub const DEFAULT_WINDOW_SECONDS: u32 = 120;

/// Default cap on the memory the IF blocks may hold, bytes (256 MiB).
pub const DEFAULT_MEMORY_CAP_BYTES: usize = 256 * 1024 * 1024;

/// Default cap on the save folder, bytes (2 GiB): a save that would pass
/// it is refused or cut short; no save is ever deleted to make room.
pub const DEFAULT_STORAGE_CAP_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Default age after which a save is deleted: 14 days.
pub const DEFAULT_RETENTION: Duration = Duration::from_secs(14 * 24 * 3600);

/// The limits on saves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SaveLimits {
    /// Most saves in progress at once (one per talkgroup at most).
    pub max_in_progress: usize,
    /// Most saves accepted in any hour.
    pub max_per_hour: usize,
    /// Cap on the save folder, bytes.
    pub storage_cap_bytes: u64,
    /// Age after which a save is deleted.
    pub retention: Duration,
    /// A save ends once its talkgroup has been idle this long, seconds of
    /// signal.
    pub idle_end_seconds: f64,
    /// A save ends this long after the press at the latest, seconds of
    /// signal.
    pub forward_limit_seconds: f64,
}

impl Default for SaveLimits {
    fn default() -> Self {
        Self {
            max_in_progress: 4,
            max_per_hour: 30,
            storage_cap_bytes: DEFAULT_STORAGE_CAP_BYTES,
            retention: DEFAULT_RETENTION,
            idle_end_seconds: 10.0,
            forward_limit_seconds: 300.0,
        }
    }
}

/// How to run the investigate buffer.
#[derive(Debug, Clone)]
pub struct InvestigateConfig {
    /// The window, seconds; must be positive.
    pub window_seconds: u32,
    /// The save folder.
    pub save_dir: PathBuf,
    /// Cap on the memory the IF blocks may hold, bytes.
    pub memory_cap_bytes: usize,
    /// The limits on saves.
    pub limits: SaveLimits,
    /// The decoder's settings, recorded in every manifest.
    pub settings: RunSettings,
}

impl InvestigateConfig {
    /// The default configuration for a decoder with `settings`, saving to
    /// `save_dir`.
    pub fn new(window_seconds: u32, save_dir: PathBuf, settings: RunSettings) -> Self {
        Self {
            window_seconds,
            save_dir,
            memory_cap_bytes: DEFAULT_MEMORY_CAP_BYTES,
            limits: SaveLimits::default(),
            settings,
        }
    }
}

/// Why the investigate buffer could not start.
#[derive(Debug, thiserror::Error)]
pub enum InvestigateError {
    /// The save folder cannot be created or written.
    #[error("cannot write the investigation folder {path}: {source}")]
    Folder {
        /// The folder.
        path: PathBuf,
        /// What went wrong.
        source: std::io::Error,
    },
    /// The window is zero: the buffer is off.
    #[error("the investigate window is 0 s: the buffer is off")]
    ZeroWindow,
    /// The writer thread could not be started.
    #[error("cannot start the investigation writer thread: {0}")]
    Thread(std::io::Error),
}

/// Why a save was refused. The message is shown to the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SaveRefusal {
    /// The buffer is off (`--investigate-buffer 0`, or no `--web`).
    #[error("the investigate buffer is off")]
    Off,
    /// No call with that id is in the window.
    #[error("call {} is not in the investigate buffer", .0.value())]
    UnknownCall(CallId),
    /// The call ended before the window (seconds).
    #[error(
        "call {} ended more than {} s ago, before the investigate window",
        .0.value(),
        .1
    )]
    OutOfWindow(CallId, u32),
    /// The call is encrypted.
    #[error("call {} is encrypted; encrypted calls are never saved", .0.value())]
    Encrypted(CallId),
    /// The talkgroup already has a save in progress.
    #[error("a save of talkgroup {0} is already in progress")]
    AlreadySaving(TalkgroupId),
    /// Too many saves are in progress.
    #[error("{0} saves are already in progress; try again when one ends")]
    TooManySaves(usize),
    /// Too many saves were made in the last hour.
    #[error("{0} saves were made in the last hour; try again later")]
    HourlyLimit(usize),
    /// The save folder has no room for another save under its cap.
    #[error(
        "the investigation folder holds {used} bytes, too near its {cap} byte cap; \
         delete old saves"
    )]
    StorageFull {
        /// Bytes the folder holds.
        used: u64,
        /// The cap.
        cap: u64,
    },
    /// The decoder is stopping.
    #[error("the decoder is shutting down")]
    ShuttingDown,
}

/// An accepted save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveAccepted {
    /// The bundle's directory name in the save folder.
    pub bundle: String,
    /// The talkgroup whose conversation is saved.
    pub talkgroup: TalkgroupId,
}

/// Every channel's log, by role and frequency.
type LogMap = BTreeMap<(ChannelRole, Frequency), Arc<Mutex<ChannelLog>>>;

/// State shared by the decoder's threads, the web clients and the writer.
#[derive(Debug)]
struct Shared {
    /// The window, seconds.
    window_seconds: u32,
    /// The window, wideband samples.
    window_samples: u64,
    /// Wideband samples per second.
    sample_rate: u32,
    /// The decoder's sample count at the last completed block.
    now: AtomicU64,
    /// The IF blocks every log shares, and their cap.
    pool: Arc<BlockPool>,
    /// Every channel's log.
    logs: Mutex<LogMap>,
    /// The control channel's JSON lines with their sample index, oldest
    /// first.
    cc_lines: Mutex<VecDeque<(u64, Arc<str>)>>,
    /// The window's calls.
    calls: Mutex<CallDirectory>,
    /// Saves in progress and recent ones.
    book: Mutex<SaveBook>,
    /// Bytes in the save folder.
    stored_bytes: AtomicU64,
    /// The limits.
    limits: SaveLimits,
    /// The save folder.
    save_dir: PathBuf,
    /// The decoder's settings.
    settings: RunSettings,
    /// Set once the decoder has finished: no more saves.
    finished: AtomicBool,
}

impl Shared {
    /// The shared state of a buffer run with `config`, its save folder
    /// holding `stored` bytes.
    fn new(config: InvestigateConfig, stored: u64) -> Self {
        let sample_rate = config.settings.sample_rate;
        Self {
            window_seconds: config.window_seconds,
            window_samples: u64::from(config.window_seconds) * u64::from(sample_rate),
            sample_rate,
            now: AtomicU64::new(0),
            pool: Arc::new(BlockPool::new(config.memory_cap_bytes)),
            logs: Mutex::new(BTreeMap::new()),
            cc_lines: Mutex::new(VecDeque::new()),
            calls: Mutex::new(CallDirectory::default()),
            book: Mutex::new(SaveBook::new(config.limits)),
            stored_bytes: AtomicU64::new(stored),
            limits: config.limits,
            save_dir: config.save_dir,
            settings: config.settings,
            finished: AtomicBool::new(false),
        }
    }
}

/// Count the save folder again from disk when no save is in progress, so
/// saves deleted by hand free room. With a save in progress the running
/// count stands: its bundle is not all on disk yet.
fn recount_if_idle(shared: &Shared) {
    let book = lock(&shared.book);
    if !book.is_idle() {
        return;
    }
    match bundle::stored_bytes(&shared.save_dir) {
        Ok(bytes) => shared.stored_bytes.store(bytes, Ordering::Relaxed),
        Err(error) => tracing::warn!(%error, "cannot count the investigation folder"),
    }
}

/// Lock a mutex, taking the data even if a thread panicked holding it:
/// the buffer's state stays usable, and a panic elsewhere is reported by
/// its own thread.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The running investigate buffer: its writer thread and the handle the
/// decoder and the web server share. Call [`finish`](Self::finish) when
/// the decoder stops.
pub struct Investigation {
    handle: InvestigateHandle,
    /// The writer thread, until it is joined.
    worker: Option<JoinHandle<()>>,
}

impl Investigation {
    /// Prepare the save folder, delete expired saves and start the writer
    /// thread.
    pub fn start(config: InvestigateConfig) -> Result<Self, InvestigateError> {
        if config.window_seconds == 0 {
            return Err(InvestigateError::ZeroWindow);
        }
        let folder_error = |source| InvestigateError::Folder {
            path: config.save_dir.clone(),
            source,
        };
        bundle::prepare_save_dir(&config.save_dir).map_err(folder_error)?;
        if let Err(error) =
            bundle::remove_expired(&config.save_dir, config.limits.retention, SystemTime::now())
        {
            tracing::warn!(%error, "cannot delete expired investigations");
        }
        let stored = bundle::stored_bytes(&config.save_dir).map_err(folder_error)?;
        let shared = Arc::new(Shared::new(config, stored));
        let (commands, receiver) = crossbeam_channel::unbounded();
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("investigate".into())
            .spawn(move || worker::run(&worker_shared, &receiver))
            .map_err(InvestigateError::Thread)?;
        tracing::info!(
            window_s = shared.window_seconds,
            folder = %shared.save_dir.display(),
            stored_bytes = stored,
            "investigate buffer on"
        );
        Ok(Self {
            handle: InvestigateHandle { shared, commands },
            worker: Some(worker),
        })
    }

    /// The handle the decoder and the web server use.
    pub fn handle(&self) -> InvestigateHandle {
        self.handle.clone()
    }

    /// Refuse further saves, end the saves in progress with what has been
    /// gathered and wait for the writer to finish them. Dropping the
    /// investigation does the same.
    pub fn finish(self) {
        drop(self);
    }
}

impl Drop for Investigation {
    fn drop(&mut self) {
        self.handle.shared.finished.store(true, Ordering::Relaxed);
        // The worker may have exited after a panic; then there is nothing
        // to finish.
        let _ = self.handle.commands.send(Command::Finish);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::error!("the investigation writer thread panicked");
        }
    }
}

/// The shared handle to the investigate buffer: cheap to clone, for the
/// decoder's threads and the web clients.
#[derive(Clone)]
pub struct InvestigateHandle {
    shared: Arc<Shared>,
    commands: Sender<Command>,
}

impl std::fmt::Debug for InvestigateHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InvestigateHandle")
            .field("window_seconds", &self.shared.window_seconds)
            .finish_non_exhaustive()
    }
}

impl InvestigateHandle {
    /// The window, seconds.
    pub fn window_seconds(&self) -> u32 {
        self.shared.window_seconds
    }

    /// Bytes of IF block memory held now, in the logs and in the pool.
    pub fn memory_bytes(&self) -> usize {
        self.shared.pool.used()
    }

    /// Advance the buffer's clock to wideband sample `sample` (the
    /// decoder's sample count). Call once per channelizer block.
    pub fn set_now(&self, sample: u64) {
        self.shared.now.store(sample, Ordering::Relaxed);
    }

    /// The recorder for a voice thread on the channel at `frequency`
    /// started at wideband sample `start_sample`, its pipeline seeded with
    /// `lo_ppm`.
    pub fn voice_recorder(
        &self,
        frequency: Frequency,
        start_sample: u64,
        lo_ppm: Option<f64>,
    ) -> ChannelRecorder {
        self.recorder(ChannelRole::Voice, frequency, start_sample, lo_ppm)
    }

    /// The recorder for the control channel tuned to `frequency` at
    /// wideband sample `start_sample`, its pipeline seeded with `lo_ppm`.
    pub fn control_recorder(
        &self,
        frequency: Frequency,
        start_sample: u64,
        lo_ppm: Option<f64>,
    ) -> ChannelRecorder {
        self.recorder(ChannelRole::Control, frequency, start_sample, lo_ppm)
    }

    /// Keep a control channel JSON line decoded at wideband sample
    /// `sample`.
    pub fn note_cc_line(&self, sample: u64, line: &str) {
        let oldest = sample.saturating_sub(self.shared.window_samples);
        let mut lines = lock(&self.shared.cc_lines);
        while lines.front().is_some_and(|(at, _)| *at < oldest) {
            lines.pop_front();
        }
        lines.push_back((sample, Arc::from(line)));
    }

    /// Note a call stream event handled at wideband sample `sample`.
    pub fn note_call(&self, event: &CallEvent, sample: u64) {
        if !matches!(event, CallEvent::Audio(_)) {
            lock(&self.shared.calls).note_call(event, sample);
        }
    }

    /// Keep a block of the PCM the web page received for call `call_id`.
    pub fn note_heard(&self, call_id: CallId, pcm: &[i16]) {
        lock(&self.shared.calls).note_heard(call_id, pcm);
    }

    /// Save the conversation of call `call_id`'s talkgroup.
    ///
    /// Takes shared pointers to what the window holds and returns at once;
    /// the writer thread writes the bundle and keeps gathering until the
    /// conversation ends. Refused for an unknown, encrypted or too old
    /// call, over a limit, with the save folder full, or once the decoder
    /// has stopped.
    pub fn request_save(&self, call_id: CallId) -> Result<SaveAccepted, SaveRefusal> {
        let shared = &self.shared;
        if shared.finished.load(Ordering::Relaxed) {
            return Err(SaveRefusal::ShuttingDown);
        }
        let now = shared.now.load(Ordering::Relaxed);
        let talkgroup = self.talkgroup_of(call_id, now)?;
        self.check_storage()?;
        lock(&shared.book).admit(talkgroup, Instant::now())?;
        let press_time = SystemTime::now();
        let name = bundle::unique_bundle_name(
            &shared.save_dir,
            &bundle::bundle_name(press_time, talkgroup),
        );
        let mut progress = SaveProgress::new(name.clone(), talkgroup, call_id, now, press_time);
        progress.window_start = now.saturating_sub(shared.window_samples);
        let chunk = worker::gather(shared, &mut progress, worker::settled(shared, now));
        let start = Command::Start(Box::new((progress, chunk)));
        if self.commands.send(start).is_err() {
            lock(&shared.book).finish(talkgroup);
            return Err(SaveRefusal::ShuttingDown);
        }
        tracing::info!(bundle = %name, talkgroup = %talkgroup, "investigation started");
        Ok(SaveAccepted {
            bundle: name,
            talkgroup,
        })
    }

    /// Refuse a save when the save folder has no room for one more
    /// ([`worker::FINISH_RESERVE_BYTES`] at least). At the cap the folder
    /// is counted again first, in case saves were deleted by hand.
    fn check_storage(&self) -> Result<(), SaveRefusal> {
        let shared = &self.shared;
        let cap = shared.limits.storage_cap_bytes;
        let full = || {
            let used = shared.stored_bytes.load(Ordering::Relaxed);
            (used.saturating_add(worker::FINISH_RESERVE_BYTES) > cap).then_some(used)
        };
        if full().is_some() {
            recount_if_idle(shared);
        }
        match full() {
            Some(used) => Err(SaveRefusal::StorageFull { used, cap }),
            None => Ok(()),
        }
    }

    /// The talkgroup of call `call_id`, if a save of it may go ahead at
    /// wideband sample `now`.
    fn talkgroup_of(&self, call_id: CallId, now: u64) -> Result<TalkgroupId, SaveRefusal> {
        let calls = lock(&self.shared.calls);
        let call = calls
            .get(call_id)
            .ok_or(SaveRefusal::UnknownCall(call_id))?;
        if call.encrypted {
            return Err(SaveRefusal::Encrypted(call_id));
        }
        let window_start = now.saturating_sub(self.shared.window_samples);
        if !call.reaches(window_start) {
            return Err(SaveRefusal::OutOfWindow(
                call_id,
                self.shared.window_seconds,
            ));
        }
        Ok(call.talkgroup)
    }

    /// A recorder for the channel at `frequency` in `role`, starting a
    /// receiver run in its log.
    fn recorder(
        &self,
        role: ChannelRole,
        frequency: Frequency,
        start_sample: u64,
        lo_ppm: Option<f64>,
    ) -> ChannelRecorder {
        let log = {
            let mut logs = lock(&self.shared.logs);
            Arc::clone(logs.entry((role, frequency)).or_insert_with(|| {
                Arc::new(Mutex::new(ChannelLog::new(
                    frequency,
                    role,
                    self.shared.window_samples,
                    Arc::clone(&self.shared.pool),
                )))
            }))
        };
        let epoch = lock(&log).start_epoch(start_sample, lo_ppm);
        ChannelRecorder {
            log,
            epoch,
            frames: Vec::new(),
        }
    }
}

/// Records one receiver run of a channel into its log: owned by the
/// channel's writer thread.
#[derive(Debug)]
pub struct ChannelRecorder {
    log: Arc<Mutex<ChannelLog>>,
    /// The run's number in the log.
    epoch: u32,
    /// Frames decoded since the last block was recorded (reused buffer).
    frames: Vec<FrameRecord>,
}

impl ChannelRecorder {
    /// Hold a decoded voice frame until the block that completed it is
    /// recorded.
    pub fn note_frame(&mut self, record: FrameRecord) {
        self.frames.push(record);
    }

    /// Store a block of the channel's IF starting at wideband sample
    /// `first_sample`, and the frames held: one lock of the channel's own
    /// log.
    pub fn record_block(&mut self, first_sample: u64, samples: &[Complex<f32>]) {
        let mut log = lock(&self.log);
        log.push_block(first_sample, self.epoch, samples);
        for record in self.frames.drain(..) {
            log.push_frame(record);
        }
    }
}

#[cfg(test)]
mod tests;
