//! One channel's recent past: its IF blocks, its decoded voice frames and
//! the receiver runs that produced them, kept for the investigate window;
//! and the pool of blocks every channel's log draws from.
//!
//! The channel's writer (a voice thread, or the decode thread for the
//! control channel) is the only writer and takes the log's lock once per
//! channelizer block; a save takes it briefly to clone block pointers.
//! Blocks are shared ([`Arc`]) so a save holds them without copying, and
//! recycled through one [`BlockPool`]: a block that ages out of any log
//! goes back to the pool, and a log takes its next block from the pool
//! before it allocates. Every block of a decoder is the same size (one
//! channelizer block of IF), so any block fits any log, and steady state
//! allocates and frees nothing whatever channels come and go (#282). A
//! block still held by a save is never refilled: the log lets it go and
//! the save frees it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use num_complex::Complex;

use crate::decode::quality::FrameQuality;
use crate::p25::types::{Frequency, Nac, TalkgroupId};
use crate::p25::voice::frame::VoiceFrame;

use super::block::{IfBlock, block_memory_bytes};

/// The IF blocks every channel's log shares: the free ones, and the cap on
/// the memory of all of them, in the logs and in the pool, counted in
/// bytes.
#[derive(Debug)]
pub struct BlockPool {
    /// Bytes of every block in the logs and in the pool.
    used: AtomicUsize,
    /// Most bytes the blocks may hold before a log recycles its own
    /// oldest block instead of taking a new one.
    cap: usize,
    /// The free blocks, none shared.
    free: Mutex<FreeBlocks>,
}

/// The pool's free blocks and their bytes.
#[derive(Debug, Default)]
struct FreeBlocks {
    /// Free blocks; the last returned is the first taken (cache warm).
    blocks: Vec<Arc<IfBlock>>,
    /// Bytes of `blocks`.
    bytes: usize,
}

impl BlockPool {
    /// A pool of no blocks under a cap of `cap` bytes.
    pub fn new(cap: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            cap,
            free: Mutex::new(FreeBlocks::default()),
        }
    }

    /// An unshared block with room for `samples` IF samples: a free one,
    /// or a new one if it fits under the cap; `None` when neither. A free
    /// block too small for `samples` (a block size the decoder no longer
    /// uses) is freed, never refilled past its room.
    fn take(&self, samples: usize) -> Option<Arc<IfBlock>> {
        while let Some(block) = self.pop_free() {
            if fits(&block, samples) {
                return Some(block);
            }
            // Dropped here, outside the free list's lock.
            self.release(block.memory_bytes());
        }
        self.try_reserve(block_memory_bytes(samples))
            .then(|| Arc::new(IfBlock::with_capacity(samples)))
    }

    /// The free block returned last, taken off the free list.
    fn pop_free(&self) -> Option<Arc<IfBlock>> {
        let mut free = self.lock_free();
        let block = free.blocks.pop()?;
        free.bytes -= block.memory_bytes();
        Some(block)
    }

    /// A new block with room for `samples`, whatever the cap: for a log
    /// that has no block it may recycle.
    fn take_new(&self, samples: usize) -> Arc<IfBlock> {
        self.used
            .fetch_add(block_memory_bytes(samples), Ordering::Relaxed);
        Arc::new(IfBlock::with_capacity(samples))
    }

    /// Take back a block a log no longer holds: kept for refilling; or,
    /// if a save still holds it (the save frees it) or the blocks are
    /// over the cap (logs that had none to recycle took new ones), no
    /// longer counted.
    fn give_back(&self, mut block: Arc<IfBlock>) {
        let bytes = block.memory_bytes();
        if Arc::get_mut(&mut block).is_some() && self.used() <= self.cap {
            let mut free = self.lock_free();
            free.bytes += bytes;
            free.blocks.push(block);
        } else {
            self.release(bytes);
        }
    }

    /// Stop counting `bytes` of a block that is dropped.
    fn release(&self, bytes: usize) {
        // Never below zero, whatever a caller does.
        let _ = self
            .used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                Some(used.saturating_sub(bytes))
            });
    }

    /// Bytes of every block, in the logs and in the pool.
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    /// Bytes of the free blocks.
    pub fn free_bytes(&self) -> usize {
        self.lock_free().bytes
    }

    /// Bytes of the blocks the logs hold: [`used`](Self::used) less the
    /// free blocks.
    pub fn held_bytes(&self) -> usize {
        let free = self.lock_free();
        self.used().saturating_sub(free.bytes)
    }

    /// The cap in bytes.
    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Count `bytes` more if they fit under the cap. Returns whether they
    /// did.
    fn try_reserve(&self, bytes: usize) -> bool {
        self.used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                let total = used.checked_add(bytes)?;
                (total <= self.cap).then_some(total)
            })
            .is_ok()
    }

    /// The free list, even if a thread panicked holding it: it is only
    /// ever pushed and popped whole.
    fn lock_free(&self) -> MutexGuard<'_, FreeBlocks> {
        self.free.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whether `block` has room for `samples` without growing.
fn fits(block: &IfBlock, samples: usize) -> bool {
    block.samples.capacity() >= samples
}

/// What a log's channel is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChannelRole {
    /// A voice channel, written by its voice threads.
    Voice,
    /// A control channel, written by the decode thread.
    Control,
}

impl ChannelRole {
    /// The role's name in bundle files.
    pub fn name(self) -> &'static str {
        match self {
            Self::Voice => "voice",
            Self::Control => "control",
        }
    }
}

/// One run of a channel's receiver: a voice thread from its spawn, or the
/// control channel from a tuning. A replay starts a fresh pipeline at
/// each, as the decoder did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Epoch {
    /// The run's number, unique within its log.
    pub id: u32,
    /// Wideband sample index at which the run started.
    pub start_sample: u64,
    /// The LO error the run's pipeline was seeded with, in parts per
    /// million; `None` when it was not known.
    pub lo_ppm: Option<f64>,
}

/// A voice frame as its voice thread decoded it.
#[derive(Debug, Clone)]
pub struct FrameRecord {
    /// Wideband sample index of the sample that completed the frame.
    pub sample: u64,
    /// Talkgroup the voice thread was granted to.
    pub talkgroup: TalkgroupId,
    /// NAC of the channel when the frame was decoded.
    pub nac: Nac,
    /// The frame: codewords and FEC error counts.
    pub frame: VoiceFrame,
    /// The frame's classification, as the quality figures count it.
    pub quality: Option<FrameQuality>,
}

/// A channel's IF blocks, frames and receiver runs over the window.
#[derive(Debug)]
pub struct ChannelLog {
    /// The channel's receive frequency.
    frequency: Frequency,
    /// Voice or control.
    role: ChannelRole,
    /// How far back the log keeps, in wideband samples.
    window_samples: u64,
    /// The pool the log takes its blocks from and gives them back to.
    pool: Arc<BlockPool>,
    /// Blocks in wideband sample order, oldest first.
    blocks: VecDeque<Arc<IfBlock>>,
    /// Voice frames in sample order, oldest first.
    frames: VecDeque<FrameRecord>,
    /// Receiver runs, oldest first; the last is the current one.
    epochs: VecDeque<Epoch>,
    /// Number of the next run.
    next_epoch: u32,
    /// Wideband sample index of the newest block or frame.
    newest_sample: u64,
    /// Blocks and frames refused because they arrived out of order (a
    /// stopping voice thread finishing after its successor started).
    out_of_order: u64,
}

impl ChannelLog {
    /// An empty log for the channel at `frequency`, keeping
    /// `window_samples` wideband samples, its blocks taken from `pool`.
    pub fn new(
        frequency: Frequency,
        role: ChannelRole,
        window_samples: u64,
        pool: Arc<BlockPool>,
    ) -> Self {
        Self {
            frequency,
            role,
            window_samples,
            pool,
            blocks: VecDeque::new(),
            frames: VecDeque::new(),
            epochs: VecDeque::new(),
            next_epoch: 0,
            newest_sample: 0,
            out_of_order: 0,
        }
    }

    /// The channel's frequency.
    pub fn frequency(&self) -> Frequency {
        self.frequency
    }

    /// The channel's role.
    pub fn role(&self) -> ChannelRole {
        self.role
    }

    /// Start a receiver run at wideband sample `start_sample`, seeded with
    /// `lo_ppm`, and return its number.
    pub fn start_epoch(&mut self, start_sample: u64, lo_ppm: Option<f64>) -> u32 {
        let id = self.next_epoch;
        self.next_epoch = self.next_epoch.wrapping_add(1);
        self.epochs.push_back(Epoch {
            id,
            start_sample,
            lo_ppm,
        });
        id
    }

    /// Store a block of IF from run `epoch` whose first sample is wideband
    /// sample `first_sample`, in the first of: a free block from the pool;
    /// a new block, under the cap; the log's own oldest block; a new block
    /// past the cap (when a save holds the oldest, or the log has none). A
    /// block older than the newest one is refused and counted.
    pub fn push_block(&mut self, first_sample: u64, epoch: u32, samples: &[Complex<f32>]) {
        if self
            .blocks
            .back()
            .is_some_and(|newest| first_sample <= newest.first_sample)
        {
            self.out_of_order += 1;
            return;
        }
        self.newest_sample = self.newest_sample.max(first_sample);
        self.age_out(first_sample);
        let mut block = self.take_block(samples.len());
        // take_block returns an unshared block, so this fills it in place
        // and never clones. (Unwrapping it and wrapping it in a new Arc
        // would allocate a pointer per block.)
        Arc::make_mut(&mut block).fill(first_sample, epoch, samples);
        self.blocks.push_back(block);
        self.prune_epochs();
    }

    /// Store a decoded voice frame. A frame older than the newest one is
    /// refused and counted.
    pub fn push_frame(&mut self, record: FrameRecord) {
        if self
            .frames
            .back()
            .is_some_and(|newest| record.sample < newest.sample)
        {
            self.out_of_order += 1;
            return;
        }
        self.newest_sample = self.newest_sample.max(record.sample);
        let oldest = record.sample.saturating_sub(self.window_samples);
        while self.frames.front().is_some_and(|f| f.sample < oldest) {
            self.frames.pop_front();
        }
        self.frames.push_back(record);
    }

    /// Drop what is older than the window before wideband sample `now`:
    /// blocks go back to the pool, frames are dropped.
    pub fn age_out(&mut self, now: u64) {
        let oldest = now.saturating_sub(self.window_samples);
        while self
            .blocks
            .front()
            .is_some_and(|block| block.first_sample < oldest)
        {
            if let Some(block) = self.blocks.pop_front() {
                self.pool.give_back(block);
            }
        }
        while self.frames.front().is_some_and(|f| f.sample < oldest) {
            self.frames.pop_front();
        }
    }

    /// Give the oldest blocks back to the pool, for busier logs, until
    /// about `bytes` have gone or the log is empty. Returns the bytes
    /// given back.
    pub fn shed(&mut self, bytes: usize) -> usize {
        let mut shed = 0;
        while shed < bytes {
            let Some(block) = self.blocks.pop_front() else {
                break;
            };
            shed += block.memory_bytes();
            self.pool.give_back(block);
        }
        shed
    }

    /// Wideband sample index of the newest block or frame stored.
    pub fn newest_sample(&self) -> u64 {
        self.newest_sample
    }

    /// Bytes of block memory the log holds.
    pub fn memory_bytes(&self) -> usize {
        self.blocks.iter().map(|block| block.memory_bytes()).sum()
    }

    /// Blocks and frames refused for arriving out of order.
    pub fn out_of_order(&self) -> u64 {
        self.out_of_order
    }

    /// The blocks whose first sample lies in `(after, until]`, shared.
    pub fn blocks_between(&self, after: u64, until: u64) -> Vec<Arc<IfBlock>> {
        let start = self
            .blocks
            .partition_point(|block| block.first_sample <= after);
        self.blocks
            .range(start..)
            .take_while(|block| block.first_sample <= until)
            .cloned()
            .collect()
    }

    /// The frames whose sample lies in `(after, until]`.
    pub fn frames_between(&self, after: u64, until: u64) -> Vec<FrameRecord> {
        let start = self.frames.partition_point(|frame| frame.sample <= after);
        self.frames
            .range(start..)
            .take_while(|frame| frame.sample <= until)
            .cloned()
            .collect()
    }

    /// The receiver run current at wideband sample `sample`: the last one
    /// that started at or before it.
    pub fn epoch_at(&self, sample: u64) -> Option<Epoch> {
        self.epochs
            .iter()
            .rev()
            .find(|epoch| epoch.start_sample <= sample)
            .copied()
    }

    /// Every receiver run still referenced, oldest first.
    pub fn epochs(&self) -> Vec<Epoch> {
        self.epochs.iter().copied().collect()
    }

    /// A block with room for `samples`, not shared: one from the pool
    /// (free, or new under the cap), else the log's oldest block, else (a
    /// log with no block it may recycle) a new one past the cap.
    fn take_block(&mut self, samples: usize) -> Arc<IfBlock> {
        if let Some(block) = self.pool.take(samples) {
            return block;
        }
        if let Some(mut oldest) = self.blocks.pop_front() {
            if Arc::get_mut(&mut oldest).is_some() && fits(&oldest, samples) {
                return oldest;
            }
            // A save holds it (or it is too small): let it go.
            self.pool.release(oldest.memory_bytes());
        }
        self.pool.take_new(samples)
    }

    /// Forget runs that no stored block belongs to, keeping the current
    /// one.
    fn prune_epochs(&mut self) {
        let Some(oldest) = self.blocks.front().map(|block| block.epoch) else {
            return;
        };
        while self.epochs.len() > 1 && self.epochs.front().is_some_and(|e| e.id != oldest) {
            self.epochs.pop_front();
        }
    }
}

impl Drop for ChannelLog {
    fn drop(&mut self) {
        for block in self.blocks.drain(..) {
            self.pool.give_back(block);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: usize = 100;
    const STRIDE: u64 = 250;

    fn samples() -> Vec<Complex<f32>> {
        vec![Complex::new(0.25, -0.5); BLOCK]
    }

    fn log_in(pool: &Arc<BlockPool>, hz: u64, window_blocks: u64) -> ChannelLog {
        ChannelLog::new(
            Frequency::from_hz(hz),
            ChannelRole::Voice,
            window_blocks * BLOCK as u64 * STRIDE,
            Arc::clone(pool),
        )
    }

    fn log(window_blocks: u64, cap: usize) -> ChannelLog {
        log_in(&Arc::new(BlockPool::new(cap)), 851_012_500, window_blocks)
    }

    fn block_start(n: u64) -> u64 {
        1 + n * BLOCK as u64 * STRIDE
    }

    /// The pool counts exactly the logs' blocks and its free ones.
    fn assert_exact(pool: &BlockPool, logs: &[&ChannelLog]) {
        let in_logs: usize = logs.iter().map(|log| log.memory_bytes()).sum();
        assert_eq!(pool.used(), in_logs + pool.free_bytes());
        assert_eq!(pool.held_bytes(), in_logs);
    }

    #[test]
    fn the_ring_recycles_once_the_window_is_full() {
        let mut log = log(10, usize::MAX);
        let epoch = log.start_epoch(0, None);
        for n in 0..100 {
            log.push_block(block_start(n), epoch, &samples());
        }
        let kept = log.blocks_between(0, u64::MAX);
        assert!(kept.len() <= 11, "{} blocks kept", kept.len());
        // Memory stays at the window's worth: aged blocks are refilled.
        assert!(log.pool.used() <= 12 * block_memory_bytes(BLOCK));
        assert_exact(&log.pool, &[&log]);
    }

    #[test]
    fn a_spent_budget_recycles_the_oldest_block() {
        let mut log = log(1000, 3 * block_memory_bytes(BLOCK));
        let epoch = log.start_epoch(0, None);
        for n in 0..10 {
            log.push_block(block_start(n), epoch, &samples());
        }
        let kept = log.blocks_between(0, u64::MAX);
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[0].first_sample, block_start(7));
        assert_eq!(log.pool.used(), 3 * block_memory_bytes(BLOCK));
    }

    #[test]
    fn a_block_a_save_holds_is_never_overwritten() {
        let mut log = log(2, usize::MAX);
        let epoch = log.start_epoch(0, None);
        log.push_block(block_start(0), epoch, &samples());
        let held = log.blocks_between(0, u64::MAX);
        for n in 1..10 {
            log.push_block(block_start(n), epoch, &samples());
        }
        assert_eq!(held[0].first_sample, block_start(0));
        // Let go by the log, it is no longer counted, and never pooled.
        assert_exact(&log.pool, &[&log]);
        drop(held);
        assert_exact(&log.pool, &[&log]);
    }

    #[test]
    fn a_block_a_save_holds_is_never_refilled_by_another_log() {
        let pool = Arc::new(BlockPool::new(usize::MAX));
        let mut quiet = log_in(&pool, 851_012_500, 4);
        let mut busy = log_in(&pool, 851_037_500, 4);
        let epoch = quiet.start_epoch(0, None);
        let tone: Vec<_> = (0..BLOCK)
            .map(|n| Complex::from_polar(0.5, n as f32 * 0.3))
            .collect();
        for n in 0..4 {
            quiet.push_block(block_start(n), epoch, &tone);
        }
        let held = quiet.blocks_between(0, u64::MAX);
        let copies: Vec<IfBlock> = held.iter().map(|block| (**block).clone()).collect();
        // The quiet log ages out; its blocks are held, so none is pooled.
        quiet.age_out(block_start(100));
        assert_eq!(pool.free_bytes(), 0);
        let epoch = busy.start_epoch(0, None);
        for n in 100..120 {
            busy.push_block(block_start(n), epoch, &samples());
        }
        for (block, copy) in held.iter().zip(&copies) {
            assert_eq!(**block, *copy);
            assert!(busy.blocks.iter().all(|b| !Arc::ptr_eq(b, block)));
        }
        drop(held);
        assert_exact(&pool, &[&quiet, &busy]);
    }

    #[test]
    fn the_pool_reuses_blocks_across_channels() {
        let pool = Arc::new(BlockPool::new(usize::MAX));
        let mut first = log_in(&pool, 851_012_500, 10);
        let mut second = log_in(&pool, 851_037_500, 10);
        let epoch = first.start_epoch(0, None);
        for n in 0..10 {
            first.push_block(block_start(n), epoch, &samples());
        }
        let used = pool.used();
        let pointers: Vec<_> = first.blocks.iter().map(Arc::as_ptr).collect();
        // The first channel goes quiet and ages out; the second takes its
        // blocks: nothing new is allocated.
        first.age_out(block_start(100));
        let epoch = second.start_epoch(0, None);
        for n in 100..110 {
            second.push_block(block_start(n), epoch, &samples());
        }
        assert_eq!(pool.used(), used);
        assert_eq!(pool.free_bytes(), 0);
        for block in &second.blocks {
            assert!(pointers.contains(&Arc::as_ptr(block)));
        }
        assert_exact(&pool, &[&first, &second]);
    }

    #[test]
    fn an_idle_log_holds_nothing_once_its_window_has_passed() {
        let pool = Arc::new(BlockPool::new(usize::MAX));
        let mut log = log_in(&pool, 851_012_500, 10);
        let epoch = log.start_epoch(0, None);
        for n in 0..30 {
            log.push_block(block_start(n), epoch, &samples());
        }
        log.age_out(block_start(30 + 11));
        assert_eq!(log.memory_bytes(), 0);
        assert!(log.blocks_between(0, u64::MAX).is_empty());
        // Its blocks wait in the pool, counted: no spares stay with it.
        assert_eq!(pool.free_bytes(), pool.used());
    }

    #[test]
    fn accounting_is_exact_after_churn() {
        let block = block_memory_bytes(BLOCK);
        let pool = Arc::new(BlockPool::new(25 * block));
        let mut logs: Vec<ChannelLog> = (0..3)
            .map(|n| log_in(&pool, 851_000_000 + n * 12_500, 12))
            .collect();
        let epochs: Vec<u32> = logs
            .iter_mut()
            .map(|log| log.start_epoch(0, None))
            .collect();
        let mut saves: Vec<Vec<Arc<IfBlock>>> = Vec::new();
        // A fixed linear congruential sequence picks the steps.
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        for n in 0..3000 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let pick = (state >> 33) as usize;
            let which = pick % 3;
            match (pick / 3) % 10 {
                // Busy channels push most of the time; the third rests.
                0..=5 if which < 2 || n % 500 < 200 => {
                    logs[which].push_block(block_start(n), epochs[which], &samples());
                }
                6 => saves.push(logs[which].blocks_between(0, u64::MAX)),
                7 => drop(saves.pop()),
                8 => {
                    logs[which].shed(4 * block);
                }
                _ => logs[which].age_out(block_start(n)),
            }
            let views: Vec<&ChannelLog> = logs.iter().collect();
            assert_exact(&pool, &views);
            // Past the cap by at most a block per log, one a log takes
            // when its own are all held by saves.
            assert!(pool.used() <= pool.cap() + 3 * block, "step {n}");
        }
        drop(saves);
        let views: Vec<&ChannelLog> = logs.iter().collect();
        assert_exact(&pool, &views);
        drop(views);
        logs.clear();
        assert_eq!(pool.free_bytes(), pool.used());
    }

    #[test]
    fn a_block_too_small_is_freed_not_refilled() {
        let pool = Arc::new(BlockPool::new(usize::MAX));
        let mut log = log_in(&pool, 851_012_500, 2);
        let epoch = log.start_epoch(0, None);
        for n in 0..3 {
            log.push_block(block_start(n), epoch, &samples());
        }
        log.age_out(block_start(100));
        assert!(pool.free_bytes() > 0);
        let bigger = vec![Complex::new(0.1, 0.1); 2 * BLOCK];
        log.push_block(block_start(101), epoch, &bigger);
        assert_eq!(pool.free_bytes(), 0);
        assert_eq!(pool.used(), block_memory_bytes(2 * BLOCK));
        assert_exact(&pool, &[&log]);
        // A smaller block fits a bigger one.
        log.age_out(block_start(200));
        log.push_block(block_start(201), epoch, &samples());
        assert_eq!(pool.used(), block_memory_bytes(2 * BLOCK));
        assert_exact(&pool, &[&log]);
    }

    #[test]
    fn out_of_order_blocks_and_frames_are_refused() {
        let mut log = log(10, usize::MAX);
        let epoch = log.start_epoch(0, None);
        log.push_block(block_start(5), epoch, &samples());
        log.push_block(block_start(4), epoch, &samples());
        assert_eq!(log.blocks_between(0, u64::MAX).len(), 1);
        assert_eq!(log.out_of_order(), 1);
    }

    #[test]
    fn ranges_select_by_first_sample() {
        let mut log = log(100, usize::MAX);
        let epoch = log.start_epoch(0, Some(1.5));
        for n in 0..10 {
            log.push_block(block_start(n), epoch, &samples());
        }
        let picked = log.blocks_between(block_start(2), block_start(5));
        let starts: Vec<u64> = picked.iter().map(|b| b.first_sample).collect();
        assert_eq!(starts, vec![block_start(3), block_start(4), block_start(5)]);
        assert_eq!(
            log.epoch_at(block_start(3)).map(|e| e.lo_ppm),
            Some(Some(1.5))
        );
    }

    #[test]
    fn shedding_gives_the_oldest_blocks_to_the_pool() {
        let mut log = log(4, usize::MAX);
        let epoch = log.start_epoch(0, None);
        for n in 0..4 {
            log.push_block(block_start(n), epoch, &samples());
        }
        let used = log.pool.used();
        let shed = log.shed(2 * block_memory_bytes(BLOCK));
        assert_eq!(shed, 2 * block_memory_bytes(BLOCK));
        assert_eq!(
            log.blocks_between(0, u64::MAX)[0].first_sample,
            block_start(2)
        );
        assert_eq!(log.pool.free_bytes(), shed);
        assert_eq!(log.pool.used(), used);
        log.shed(usize::MAX);
        assert!(log.blocks_between(0, u64::MAX).is_empty());
        assert_exact(&log.pool, &[&log]);
    }

    #[test]
    fn dropping_a_log_gives_its_blocks_to_the_pool() {
        let pool = Arc::new(BlockPool::new(usize::MAX));
        let mut log = ChannelLog::new(
            Frequency::from_hz(1),
            ChannelRole::Control,
            1_000_000,
            Arc::clone(&pool),
        );
        log.push_block(1, 0, &samples());
        let held = log.blocks_between(0, u64::MAX);
        log.push_block(2, 0, &samples());
        assert_eq!(pool.used(), 2 * block_memory_bytes(BLOCK));
        drop(log);
        // The held block is the save's to free; the other is pooled.
        assert_eq!(pool.used(), block_memory_bytes(BLOCK));
        assert_eq!(pool.free_bytes(), pool.used());
        drop(held);
    }
}
