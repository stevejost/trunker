//! One channel's recent past: its IF blocks, its decoded voice frames and
//! the receiver runs that produced them, kept for the investigate window.
//!
//! The channel's writer (a voice thread, or the decode thread for the
//! control channel) is the only writer and takes the log's lock once per
//! channelizer block; a save takes it briefly to clone block pointers.
//! Blocks are shared ([`Arc`]) so a save holds them without copying, and
//! recycled: once the ring has grown to the window, the block that ages
//! out is refilled in place, so steady state allocates nothing. A block
//! still held by a save is not refilled; the ring lets it go and takes a
//! new one.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use num_complex::Complex;

use crate::decode::quality::FrameQuality;
use crate::p25::types::{Frequency, Nac, TalkgroupId};
use crate::p25::voice::frame::VoiceFrame;

use super::block::{IfBlock, block_memory_bytes};

/// The memory every channel's blocks may hold together, shared by the
/// logs: a running count against a cap, in bytes.
#[derive(Debug)]
pub struct MemoryBudget {
    /// Bytes held now.
    used: AtomicUsize,
    /// Most bytes the logs may hold before they recycle their own oldest
    /// blocks.
    cap: usize,
}

impl MemoryBudget {
    /// A budget of `cap` bytes, none used.
    pub fn new(cap: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            cap,
        }
    }

    /// Take `bytes` if they fit under the cap. Returns whether they did.
    pub fn try_reserve(&self, bytes: usize) -> bool {
        self.used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                let total = used.checked_add(bytes)?;
                (total <= self.cap).then_some(total)
            })
            .is_ok()
    }

    /// Take `bytes` whatever the cap: for the one block a log always
    /// holds.
    pub fn force_reserve(&self, bytes: usize) {
        self.used.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Give back `bytes` taken earlier.
    pub fn release(&self, bytes: usize) {
        // Never below zero, whatever a caller does.
        let _ = self
            .used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                Some(used.saturating_sub(bytes))
            });
    }

    /// Bytes held now.
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    /// The cap in bytes.
    pub fn cap(&self) -> usize {
        self.cap
    }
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
    /// Shared memory budget the blocks count against.
    budget: Arc<MemoryBudget>,
    /// Blocks in wideband sample order, oldest first.
    blocks: VecDeque<Arc<IfBlock>>,
    /// Aged-out blocks kept for refilling, their memory still counted.
    spare: Vec<Arc<IfBlock>>,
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
    /// `window_samples` wideband samples, its blocks counted in `budget`.
    pub fn new(
        frequency: Frequency,
        role: ChannelRole,
        window_samples: u64,
        budget: Arc<MemoryBudget>,
    ) -> Self {
        Self {
            frequency,
            role,
            window_samples,
            budget,
            blocks: VecDeque::new(),
            spare: Vec::new(),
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
    /// sample `first_sample`, recycling the oldest block once the window
    /// is full or the budget is spent. A block older than the newest one
    /// is refused and counted.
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
        match Arc::get_mut(&mut block) {
            Some(storage) => storage.fill(first_sample, epoch, samples),
            // take_block returns only unshared blocks; a fresh one if not.
            None => {
                let mut fresh = IfBlock::with_capacity(samples.len());
                fresh.fill(first_sample, epoch, samples);
                block = Arc::new(fresh);
            }
        }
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
    /// blocks go to the spare list (or are released when a save still
    /// holds them), frames are dropped.
    pub fn age_out(&mut self, now: u64) {
        let oldest = now.saturating_sub(self.window_samples);
        while self
            .blocks
            .front()
            .is_some_and(|block| block.first_sample < oldest)
        {
            if let Some(block) = self.blocks.pop_front() {
                self.retire(block);
            }
        }
        while self.frames.front().is_some_and(|f| f.sample < oldest) {
            self.frames.pop_front();
        }
    }

    /// Free the spare blocks, then the oldest blocks, until about `bytes`
    /// have been freed or the log is empty. Returns the bytes freed.
    pub fn shed(&mut self, bytes: usize) -> usize {
        let mut freed = 0;
        while freed < bytes {
            let block = match self.spare.pop() {
                Some(block) => block,
                None => match self.blocks.pop_front() {
                    Some(block) => block,
                    None => break,
                },
            };
            let size = block.memory_bytes();
            self.budget.release(size);
            freed += size;
        }
        freed
    }

    /// Wideband sample index of the newest block or frame stored.
    pub fn newest_sample(&self) -> u64 {
        self.newest_sample
    }

    /// Bytes of block memory the log holds.
    pub fn memory_bytes(&self) -> usize {
        self.blocks
            .iter()
            .chain(&self.spare)
            .map(|block| block.memory_bytes())
            .sum()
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

    /// A block with room for `samples`, not shared: a spare, a new one
    /// within the budget, or else the oldest block.
    fn take_block(&mut self, samples: usize) -> Arc<IfBlock> {
        if let Some(block) = self.spare.pop() {
            return block;
        }
        let bytes = block_memory_bytes(samples);
        if !self.budget.try_reserve(bytes) {
            if let Some(mut oldest) = self.blocks.pop_front() {
                if Arc::get_mut(&mut oldest).is_some() {
                    return oldest;
                }
                // A save holds it: let it go and take a new one instead.
                self.budget.release(oldest.memory_bytes());
            }
            self.budget.force_reserve(bytes);
        }
        Arc::new(IfBlock::with_capacity(samples))
    }

    /// Keep an aged-out block for refilling, or release it if a save
    /// still holds it.
    fn retire(&mut self, mut block: Arc<IfBlock>) {
        if Arc::get_mut(&mut block).is_some() {
            self.spare.push(block);
        } else {
            self.budget.release(block.memory_bytes());
        }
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
        let bytes = self.memory_bytes();
        self.budget.release(bytes);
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

    fn log(window_blocks: u64, cap: usize) -> ChannelLog {
        ChannelLog::new(
            Frequency::from_hz(851_012_500),
            ChannelRole::Voice,
            window_blocks * BLOCK as u64 * STRIDE,
            Arc::new(MemoryBudget::new(cap)),
        )
    }

    fn block_start(n: u64) -> u64 {
        1 + n * BLOCK as u64 * STRIDE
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
        assert!(log.memory_bytes() <= 12 * block_memory_bytes(BLOCK));
        assert_eq!(log.budget.used(), log.memory_bytes());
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
        assert_eq!(log.budget.used(), 3 * block_memory_bytes(BLOCK));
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
        drop(held);
        assert_eq!(log.budget.used(), log.memory_bytes());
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
    fn shedding_frees_spares_then_the_oldest_blocks() {
        let mut log = log(2, usize::MAX);
        let epoch = log.start_epoch(0, None);
        for n in 0..6 {
            log.push_block(block_start(n), epoch, &samples());
        }
        let before = log.budget.used();
        let freed = log.shed(usize::MAX);
        assert_eq!(freed, before);
        assert_eq!(log.budget.used(), 0);
        assert!(log.blocks_between(0, u64::MAX).is_empty());
    }

    #[test]
    fn dropping_a_log_returns_its_memory() {
        let budget = Arc::new(MemoryBudget::new(usize::MAX));
        let mut log = ChannelLog::new(
            Frequency::from_hz(1),
            ChannelRole::Control,
            1_000_000,
            Arc::clone(&budget),
        );
        log.push_block(1, 0, &samples());
        assert!(budget.used() > 0);
        drop(log);
        assert_eq!(budget.used(), 0);
    }
}
