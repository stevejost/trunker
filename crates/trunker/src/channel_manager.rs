//! Voice channel lifecycle management for wideband trunking.
//!
//! Watches control channel grant events, spawns per-channel decode
//! pipelines (NCO + decimation + demod), and tears them down after
//! grant updates stop. Each active voice channel gets its own
//! [`ChannelPipeline`] running on a dedicated thread, fed IQ samples
//! via a bounded crossbeam channel.
//!
//! # Determinism
//!
//! Voice threads tag each decoded event with the wideband sample that
//! produced it. The manager holds events back until a sync point, then
//! releases them in sample order. With [`IqDelivery::Lossless`] (file
//! input) a sync waits for every voice thread to catch up, so decoding
//! the same input twice produces the same events in the same order.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use crossbeam_channel::{RecvTimeoutError, TrySendError};
use num_complex::Complex;

use crate::dsp::nco::Nco;
use crate::p25::ident::IdentTable;
use crate::p25::nid::NidIntegrityPolicy;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::tsbk::{Tsbk, TsbkPayload};
use crate::p25::types::{Frequency, Nac, SourceId, TalkgroupId};
use crate::pipeline::{ChannelPipeline, Modulation, PipelineConfig};
use crate::vocoder::{AudioBuffer, ImbeDecoder, ReceivedFrame, SAMPLES_PER_FRAME};

/// A voice channel event with call context.
#[derive(Debug)]
pub struct VoiceChannelEvent {
    /// Receive frequency of this voice channel in hertz.
    pub frequency: Frequency,
    /// Talkgroup for this call.
    pub talkgroup: TalkgroupId,
    /// Source unit that initiated the call.
    pub source: SourceId,
    /// NAC from the voice channel's NID.
    pub nac: Nac,
    /// The decoded protocol event.
    pub event: ReceiverEvent,
    /// Decoded PCM audio samples (8 kHz, f32) for voice frame events.
    ///
    /// Present only when `--decode-audio` is enabled and the event is a
    /// `VoiceFrame`. Contains 160 samples (20 ms at 8 kHz).
    pub audio: Option<Vec<f32>>,
}

/// How IQ batches reach a voice thread that falls behind the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IqDelivery {
    /// Wait for room in a lagging thread's queue, so every sample reaches
    /// every voice thread, and wait for voice threads at each sync point.
    ///
    /// Use for file input: decoding the same file twice produces the same
    /// voice events in the same order.
    Lossless,
    /// Drop batches for a lagging thread and never wait for voice threads.
    ///
    /// Use for live SDR input, where a slow voice thread must never stall
    /// the radio.
    DropWhenLagging,
}

/// An active voice channel with its DSP pipeline.
///
/// Owned by the voice thread; moved into the thread at spawn time.
struct VoiceChannel {
    /// Receive frequency of this channel.
    frequency: Frequency,
    /// Talkgroup for the active call.
    talkgroup: TalkgroupId,
    /// Source unit that initiated the call.
    source: SourceId,
    /// NCO for shifting this channel to baseband.
    nco: Nco,
    /// Per-channel decode pipeline.
    pipeline: ChannelPipeline,
    /// IMBE vocoder decoder (present when `--decode-audio` is enabled).
    decoder: Option<ImbeDecoder>,
}

/// Handle to a voice channel thread.
///
/// Stored in the manager's HashMap. The actual DSP work runs on the
/// thread; this handle provides the IQ send channel, shared carrier
/// state, and metadata for grant refresh, sync and expiry.
struct VoiceThreadHandle {
    /// Send sequenced IQ batches to this thread. Drop to signal shutdown.
    iq_sender: crossbeam_channel::Sender<IqBatch>,
    /// Thread join handle for cleanup.
    join_handle: Option<thread::JoinHandle<()>>,
    /// Whether carrier has been acquired (shared with voice thread).
    carrier_acquired: Arc<AtomicBool>,
    /// Receive frequency of this channel.
    frequency: Frequency,
    /// Talkgroup for the active call.
    talkgroup: TalkgroupId,
    /// Source unit that initiated the call.
    source: SourceId,
    /// Sample counter at last grant update (for timeout).
    last_grant_sample: u64,
    /// Sequence number of the last batch queued for this thread.
    last_sent_sequence: Option<u64>,
    /// Sequence number of the last batch the thread reported finished.
    last_processed_sequence: Option<u64>,
    /// Batches not delivered because the thread's queue was full
    /// ([`IqDelivery::DropWhenLagging`] only).
    dropped_batches: u64,
    /// Deepest IQ queue seen when sending a batch, in batches.
    max_queue_depth: usize,
}

impl VoiceThreadHandle {
    /// Whether the thread has finished every batch queued for it.
    fn is_caught_up(&self) -> bool {
        self.last_processed_sequence == self.last_sent_sequence
    }

    /// Queue a batch for the thread under the given delivery policy.
    ///
    /// Records the batch as sent only if it was queued.
    fn send(&mut self, batch: IqBatch, delivery: IqDelivery) {
        self.max_queue_depth = self.max_queue_depth.max(self.iq_sender.len());
        let sequence = batch.sequence;
        let queued = match delivery {
            IqDelivery::Lossless => self.iq_sender.send(batch).is_ok(),
            IqDelivery::DropWhenLagging => match self.iq_sender.try_send(batch) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    self.dropped_batches += 1;
                    false
                }
                Err(TrySendError::Disconnected(_)) => false,
            },
        };
        if queued {
            self.last_sent_sequence = Some(sequence);
        }
    }
}

/// Number of IQ samples per batch sent to voice threads.
///
/// 512 samples at 2.4 MS/s is ~0.21 ms per batch. Batching amortizes
/// crossbeam channel overhead across many samples, reducing sends from
/// millions/sec (per-sample) to ~23K/sec at 2.4 MSPS with 5 channels.
const IQ_BATCH_SIZE: usize = 512;

/// Capacity of the bounded IQ batch channel per voice thread.
///
/// 2048 batches of 512 samples = 1048576 samples (~437 ms at 2.4 MSPS).
/// Large buffer absorbs thread startup latency, OS scheduling jitter,
/// and LiveKit/WebRTC thread contention without dropping batches.
/// Memory overhead is minimal: the sample data is `Arc`-shared across
/// channels, so per-channel cost is ~32 KB for the channel's batch queue.
const IQ_CHANNEL_CAPACITY: usize = 2048;

/// Wideband samples between periodic sync points: 100 batches (51,200
/// samples, ~21 ms at 2.4 MS/s).
///
/// At each sync point the manager releases voice events in sample order
/// and checks channel expiry, so this is also the expiry granularity.
/// With [`IqDelivery::Lossless`] each sync waits for the voice threads to
/// drain; at 20 batches that idle time cost ~15% of full-file wall time,
/// at 100 batches it is lost in the noise.
pub const SYNC_INTERVAL_SAMPLES: u64 = 100 * IQ_BATCH_SIZE as u64;

/// How long a sync waits for a voice thread before checking whether the
/// thread has died.
const SYNC_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Post-decimation samples without frame sync before a voice pipeline
/// resets its demodulator: 12,000 at the 24 kHz IF (0.5 s).
///
/// Without a reset, a CQPSK demodulator that misses initial acquisition
/// stays unlocked for the whole call, so a sub-symbol change in the start
/// sample can cost the entire call.
const VOICE_SYNC_TIMEOUT_SAMPLES: u32 = 12_000;

/// A sequenced batch of IQ samples sent to voice threads.
///
/// The first sample index lets voice threads tag events with the wideband
/// sample that produced them and detect dropped batches.
struct IqBatch {
    /// Monotonic batch sequence number (per manager).
    sequence: u64,
    /// Wideband sample index (manager `sample_count`) of the first sample.
    first_sample: u64,
    /// The IQ samples in this batch.
    samples: Arc<[Complex<f32>]>,
}

/// A message from a voice thread to the manager.
enum VoiceThreadMessage {
    /// A decoded event and the wideband sample index that produced it.
    Event {
        /// Wideband sample index (manager `sample_count`) of the sample
        /// whose processing completed the event.
        sample_index: u64,
        /// The decoded event with call context.
        event: VoiceChannelEvent,
    },
    /// The thread has finished every sample of batch `sequence`; all of
    /// that batch's events were sent before this message.
    BatchDone {
        /// Receive frequency of the reporting voice channel.
        frequency: Frequency,
        /// Sequence number of the finished batch.
        sequence: u64,
    },
}

impl VoiceChannel {
    /// Skip `count` samples lost to dropped batches: advance the NCO to
    /// keep its phase coherent and clear the decimation filters so stale
    /// samples don't convolve with post-gap samples.
    fn skip_samples(&mut self, count: u64) {
        self.nco.advance(count);
        self.pipeline.reset_filters();
    }

    /// Run one batch through the pipeline and send each decoded event,
    /// tagged with the wideband sample that completed it.
    fn process_batch(
        &mut self,
        batch: &IqBatch,
        sender: &crossbeam_channel::Sender<VoiceThreadMessage>,
        carrier_acquired: &AtomicBool,
    ) {
        for (offset, &sample) in batch.samples.iter().enumerate() {
            let shifted = self.nco.shift(sample);
            if let Some(event) = self.pipeline.process_sample(shifted) {
                let event = self.with_context(event, carrier_acquired);
                let sample_index = batch.first_sample + offset as u64;
                let _ = sender.send(VoiceThreadMessage::Event {
                    sample_index,
                    event,
                });
            }
        }
    }

    /// Attach call context, and decoded audio once carrier is acquired,
    /// to a pipeline event.
    fn with_context(
        &mut self,
        event: ReceiverEvent,
        carrier_acquired: &AtomicBool,
    ) -> VoiceChannelEvent {
        // Mark carrier acquired on first valid NID decode.
        if let ReceiverEvent::Nid(nid) = &event
            && nid.parity_ok
            && !carrier_acquired.load(Ordering::Relaxed)
        {
            carrier_acquired.store(true, Ordering::Relaxed);
            tracing::debug!(
                frequency = %self.frequency,
                "carrier acquired, audio output enabled"
            );
        }
        let audio = if carrier_acquired.load(Ordering::Relaxed) {
            self.decode_audio(&event)
        } else {
            None
        };
        VoiceChannelEvent {
            frequency: self.frequency,
            talkgroup: self.talkgroup,
            source: self.source,
            nac: self.pipeline.current_nac(),
            event,
            audio,
        }
    }

    /// Decode a voice frame event to PCM, if audio decoding is enabled.
    fn decode_audio(&mut self, event: &ReceiverEvent) -> Option<Vec<f32>> {
        let (Some(decoder), ReceiverEvent::VoiceFrame(vf)) = (self.decoder.as_mut(), event) else {
            return None;
        };
        let mut buffer: AudioBuffer = [0.0; SAMPLES_PER_FRAME];
        decoder.decode(ReceivedFrame::from(vf), &mut buffer);
        Some(buffer.to_vec())
    }
}

/// Voice thread entry point.
///
/// Receives IQ batches from the manager thread, runs the full DSP
/// pipeline (NCO shift, demod, decode), and sends decoded events back to
/// the manager, followed by a [`VoiceThreadMessage::BatchDone`] per batch.
///
/// Every queued batch is processed, starting with the first: the batches
/// queued before the thread is scheduled are the start of the call (HDU
/// and first LDU1), not stale data.
fn voice_thread_main(
    mut channel: VoiceChannel,
    iq_receiver: crossbeam_channel::Receiver<IqBatch>,
    message_sender: crossbeam_channel::Sender<VoiceThreadMessage>,
    carrier_acquired: Arc<AtomicBool>,
) {
    let mut next_sample: Option<u64> = None;
    let mut total_skipped: u64 = 0;

    while let Ok(batch) = iq_receiver.recv() {
        // A gap means the manager dropped batches for this thread.
        if let Some(expected) = next_sample
            && batch.first_sample > expected
        {
            let skipped = batch.first_sample - expected;
            channel.skip_samples(skipped);
            total_skipped += skipped;
            tracing::debug!(
                frequency = %channel.frequency,
                skipped_samples = skipped,
                total_skipped,
                "dropped IQ batches, advanced NCO phase and reset filters"
            );
        }
        next_sample = Some(batch.first_sample + batch.samples.len() as u64);

        channel.process_batch(&batch, &message_sender, &carrier_acquired);
        let _ = message_sender.send(VoiceThreadMessage::BatchDone {
            frequency: channel.frequency,
            sequence: batch.sequence,
        });
    }
    // iq_receiver disconnected — sender was dropped, thread exits cleanly.
    if total_skipped > 0 {
        tracing::warn!(
            frequency = %channel.frequency,
            skipped_samples = total_skipped,
            "voice thread lost IQ samples to dropped batches"
        );
    }
}

/// Configuration for the channel manager.
#[derive(Debug, Clone)]
pub struct ChannelManagerConfig {
    /// Center frequency of the wideband capture in hertz.
    pub center_frequency: Frequency,
    /// Wideband sample rate in hertz.
    pub sample_rate: u32,
    /// Call timeout in seconds (channels torn down after this long without
    /// a grant update).
    pub call_timeout_seconds: f64,
    /// Modulation type for voice channel pipelines.
    pub modulation: Modulation,
    /// NID integrity policy for voice channel pipelines.
    pub nid_integrity: NidIntegrityPolicy,
    /// Whether to decode IMBE voice frames into audio.
    pub decode_audio: bool,
    /// Maximum number of simultaneous voice channel pipelines.
    /// `None` means no limit.
    pub max_channels: Option<usize>,
    /// What to do when a voice thread falls behind: wait (file input) or
    /// drop IQ batches (live SDR input).
    pub iq_delivery: IqDelivery,
}

/// Manages voice channel pipelines for wideband trunking.
///
/// Receives grant events from the control channel and manages the
/// lifecycle of voice channel decode pipelines. Feed wideband IQ
/// samples via [`process_sample`] to decode all active voice channels.
pub struct ChannelManager {
    center_frequency_hz: f64,
    sample_rate: f64,
    /// Usable bandwidth: 80% of sample rate to avoid rolloff at edges.
    usable_bandwidth: f64,
    /// Timeout in samples (converted from seconds).
    call_timeout_samples: u64,
    /// Active voice channel threads keyed by receive frequency.
    active_channels: HashMap<Frequency, VoiceThreadHandle>,
    /// Pipeline configuration for new voice channels.
    pipeline_config: PipelineConfig,
    /// Whether to decode IMBE voice frames into audio.
    decode_audio: bool,
    /// Global sample counter.
    sample_count: u64,
    /// Costas loop state from the CC pipeline, used to seed new voice
    /// channel pipelines for faster carrier acquisition.
    cc_costas_seed: Option<(f32, f32)>,
    /// Maximum simultaneous voice channels (`None` = unlimited).
    max_channels: Option<usize>,
    /// Channels expired due to call timeout (carrier was acquired).
    expired_timeout: u64,
    /// Channels expired due to no carrier acquisition within 1 second.
    expired_no_carrier: u64,
    /// Frequencies torn down since the last [`ChannelManager::take_expired`].
    expired: Vec<Frequency>,
    /// Receiver for messages from all voice threads.
    message_receiver: crossbeam_channel::Receiver<VoiceThreadMessage>,
    /// Sender cloned into each voice thread.
    message_sender: crossbeam_channel::Sender<VoiceThreadMessage>,
    /// Received voice events not yet released, tagged with their wideband
    /// sample index.
    pending: Vec<(u64, VoiceChannelEvent)>,
    /// Accumulates IQ samples before flushing as a batch to voice threads.
    iq_batch: Vec<Complex<f32>>,
    /// Wideband sample index of the first sample in `iq_batch`.
    iq_batch_first_sample: u64,
    /// Monotonic batch sequence number.
    batch_sequence: u64,
    /// Whether to wait for or drop batches for lagging voice threads.
    iq_delivery: IqDelivery,
    /// IQ batches dropped for voice threads that have since been stopped.
    dropped_iq_batches: u64,
}

/// Fraction of sample rate considered usable bandwidth.
/// Signals near the edges of the capture bandwidth are attenuated
/// by the anti-aliasing filter, so we only accept channels within
/// 80% of the Nyquist bandwidth.
const USABLE_BANDWIDTH_FRACTION: f64 = 0.8;

impl ChannelManager {
    /// Create a new channel manager with the given configuration.
    pub fn new(config: ChannelManagerConfig) -> Self {
        let sample_rate = config.sample_rate as f64;
        let timeout_samples = (config.call_timeout_seconds * sample_rate) as u64;
        // Unbounded, so a voice thread never blocks on it and a blocking
        // IQ send from the manager cannot deadlock.
        let (message_sender, message_receiver) = crossbeam_channel::unbounded();

        Self {
            center_frequency_hz: config.center_frequency.hz() as f64,
            sample_rate,
            usable_bandwidth: sample_rate * USABLE_BANDWIDTH_FRACTION,
            call_timeout_samples: timeout_samples,
            active_channels: HashMap::new(),
            pipeline_config: PipelineConfig {
                sample_rate: config.sample_rate,
                modulation: config.modulation,
                nid_integrity: config.nid_integrity,
                // Reset a demodulator that has not found frame sync in
                // 0.5 s, so a failed initial acquisition can retry.
                sync_timeout_samples: Some(VOICE_SYNC_TIMEOUT_SAMPLES),
            },
            decode_audio: config.decode_audio,
            sample_count: 0,
            cc_costas_seed: None,
            max_channels: config.max_channels,
            expired_timeout: 0,
            expired_no_carrier: 0,
            expired: Vec::new(),
            message_receiver,
            message_sender,
            pending: Vec::new(),
            iq_batch: Vec::with_capacity(IQ_BATCH_SIZE),
            iq_batch_first_sample: 0,
            batch_sequence: 0,
            iq_delivery: config.iq_delivery,
            dropped_iq_batches: 0,
        }
    }

    /// Process a grant TSBK from the control channel.
    ///
    /// If the grant frequency is within the capture bandwidth, a voice
    /// channel pipeline is created (or an existing one is refreshed).
    pub fn handle_grant(&mut self, tsbk: &Tsbk, ident_table: &IdentTable) {
        match &tsbk.payload {
            TsbkPayload::GroupVoiceChannelGrant {
                channel,
                talkgroup,
                source,
            } => {
                if let Some(freq) = ident_table.resolve_frequency(*channel) {
                    self.activate_channel(freq, *talkgroup, *source);
                }
            }
            TsbkPayload::GroupVoiceChannelGrantUpdate {
                channel_a,
                talkgroup_a,
                channel_b,
                talkgroup_b,
            } => {
                // Source is not available in grant updates; use zero.
                let zero_source = SourceId::new(0);
                if let Some(freq) = ident_table.resolve_frequency(*channel_a) {
                    self.activate_channel(freq, *talkgroup_a, zero_source);
                }
                if let Some(freq) = ident_table.resolve_frequency(*channel_b) {
                    self.activate_channel(freq, *talkgroup_b, zero_source);
                }
            }
            TsbkPayload::GroupVoiceChannelGrantUpdateExplicit {
                receive_channel,
                talkgroup,
                ..
            } => {
                let zero_source = SourceId::new(0);
                if let Some(freq) = ident_table.resolve_frequency(*receive_channel) {
                    self.activate_channel(freq, *talkgroup, zero_source);
                }
            }
            _ => {}
        }
    }

    /// Feed one wideband IQ sample to all active voice channel threads.
    ///
    /// Samples are batched and fanned out to each voice thread. Every
    /// [`SYNC_INTERVAL_SAMPLES`] samples the manager syncs (see
    /// [`ChannelManager::sync`]), then expires timed-out channels. Decoded
    /// events are appended to `events` in sample order: only at sync
    /// points with [`IqDelivery::Lossless`], as they arrive with
    /// [`IqDelivery::DropWhenLagging`].
    ///
    /// The final events of a voice thread stopped by expiry are returned
    /// in the same call that reports its frequency through
    /// [`ChannelManager::take_expired`].
    pub fn process_sample(&mut self, sample: Complex<f32>, events: &mut Vec<VoiceChannelEvent>) {
        self.sample_count += 1;

        if self.iq_batch.is_empty() {
            self.iq_batch_first_sample = self.sample_count;
        }
        self.iq_batch.push(sample);
        if self.iq_batch.len() >= IQ_BATCH_SIZE {
            self.flush_iq_batch();
        }

        if self.sample_count.is_multiple_of(SYNC_INTERVAL_SAMPLES) {
            self.sync(events);
            self.expire_channels();
            // A stopped thread may have sent events after the sync.
            self.receive_available();
            self.release_pending(events);
        } else if self.iq_delivery == IqDelivery::DropWhenLagging {
            self.receive_available();
            self.release_pending(events);
        }
    }

    /// Bring voice threads up to the current sample and release their
    /// events in sample order.
    ///
    /// Call before acting on a control channel input (such as a grant),
    /// so that voice events from earlier samples are handled first. With
    /// [`IqDelivery::Lossless`] this blocks until every voice thread has
    /// processed every sample fed so far. With
    /// [`IqDelivery::DropWhenLagging`] it releases only what has arrived.
    pub fn sync(&mut self, events: &mut Vec<VoiceChannelEvent>) {
        self.flush_iq_batch();
        if self.iq_delivery == IqDelivery::Lossless {
            self.wait_for_voice_threads();
        }
        self.receive_available();
        self.release_pending(events);
    }

    /// Stop every voice thread and release the events they produced from
    /// the samples already fed, in sample order. Call at end of input.
    ///
    /// Channels stopped here are not reported by
    /// [`ChannelManager::take_expired`].
    pub fn finish(&mut self, events: &mut Vec<VoiceChannelEvent>) {
        self.flush_iq_batch();
        let mut frequencies: Vec<Frequency> = self.active_channels.keys().copied().collect();
        frequencies.sort_unstable();
        for frequency in frequencies {
            if let Some(handle) = self.active_channels.remove(&frequency) {
                self.dropped_iq_batches += stop_voice_thread(handle);
            }
        }
        self.receive_available();
        self.release_pending(events);
    }

    /// Return the frequencies of channels torn down since the last call.
    ///
    /// Covers both call-timeout and no-carrier expiry. Each torn-down
    /// channel is reported exactly once, in frequency order.
    pub fn take_expired(&mut self) -> Vec<Frequency> {
        std::mem::take(&mut self.expired)
    }

    /// Check whether a voice channel pipeline is running at a frequency.
    pub fn is_channel_active(&self, frequency: Frequency) -> bool {
        self.active_channels.contains_key(&frequency)
    }

    /// Flush the accumulated IQ batch to all voice threads.
    ///
    /// Converts the batch buffer to an `Arc` slice and sends a clone to
    /// each voice thread. This amortizes crossbeam channel overhead across
    /// up to `IQ_BATCH_SIZE` samples per send.
    fn flush_iq_batch(&mut self) {
        if self.iq_batch.is_empty() {
            return;
        }

        let samples: Arc<[Complex<f32>]> = Arc::from(self.iq_batch.as_slice());
        let sequence = self.batch_sequence;
        self.batch_sequence += 1;
        self.iq_batch.clear();

        for handle in self.active_channels.values_mut() {
            let batch = IqBatch {
                sequence,
                first_sample: self.iq_batch_first_sample,
                samples: Arc::clone(&samples),
            };
            handle.send(batch, self.iq_delivery);
        }
    }

    /// Block until every voice thread has finished every batch queued
    /// for it, collecting their messages.
    ///
    /// A thread that exits without catching up (a panic) is logged and no
    /// longer waited for.
    fn wait_for_voice_threads(&mut self) {
        while let Some(frequency) = self.lagging_channel() {
            match self.message_receiver.recv_timeout(SYNC_POLL_INTERVAL) {
                Ok(message) => self.accept_message(message),
                Err(RecvTimeoutError::Timeout) => self.abandon_if_exited(frequency),
                // Unreachable: the manager holds a sender.
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// Return the frequency of a voice thread that has not finished every
    /// batch queued for it.
    fn lagging_channel(&self) -> Option<Frequency> {
        self.active_channels
            .values()
            .find(|handle| !handle.is_caught_up())
            .map(|handle| handle.frequency)
    }

    /// Stop waiting for a voice thread that has exited.
    fn abandon_if_exited(&mut self, frequency: Frequency) {
        let Some(handle) = self.active_channels.get_mut(&frequency) else {
            return;
        };
        let exited = handle
            .join_handle
            .as_ref()
            .is_none_or(thread::JoinHandle::is_finished);
        if exited {
            tracing::error!(
                frequency = %frequency,
                "voice thread exited before finishing its IQ batches"
            );
            handle.last_processed_sequence = handle.last_sent_sequence;
        }
    }

    /// Take every message voice threads have sent so far, without waiting.
    fn receive_available(&mut self) {
        while let Ok(message) = self.message_receiver.try_recv() {
            self.accept_message(message);
        }
    }

    /// Hold a voice event for release, or record a thread's progress.
    fn accept_message(&mut self, message: VoiceThreadMessage) {
        match message {
            VoiceThreadMessage::Event {
                sample_index,
                event,
            } => self.pending.push((sample_index, event)),
            VoiceThreadMessage::BatchDone {
                frequency,
                sequence,
            } => {
                if let Some(handle) = self.active_channels.get_mut(&frequency) {
                    handle.last_processed_sequence = Some(sequence);
                }
            }
        }
    }

    /// Append held events to `events`, ordered by sample index, then by
    /// frequency.
    ///
    /// The sort is stable, so events one thread produced at the same
    /// sample keep their order.
    fn release_pending(&mut self, events: &mut Vec<VoiceChannelEvent>) {
        self.pending
            .sort_by_key(|(sample_index, event)| (*sample_index, event.frequency));
        events.extend(self.pending.drain(..).map(|(_, event)| event));
    }

    /// Return the number of currently active voice channels.
    pub fn active_channel_count(&self) -> usize {
        self.active_channels.len()
    }

    /// Return the total number of wideband samples processed.
    pub fn sample_count(&self) -> u64 {
        self.sample_count
    }

    /// Channels expired due to call timeout (had acquired carrier).
    pub fn expired_timeout(&self) -> u64 {
        self.expired_timeout
    }

    /// Channels expired due to no carrier acquisition within 1 second.
    pub fn expired_no_carrier(&self) -> u64 {
        self.expired_no_carrier
    }

    /// Total IQ batches dropped for lagging voice threads.
    ///
    /// Always zero with [`IqDelivery::Lossless`].
    pub fn dropped_iq_batches(&self) -> u64 {
        let active: u64 = self
            .active_channels
            .values()
            .map(|handle| handle.dropped_batches)
            .sum();
        self.dropped_iq_batches + active
    }

    /// Update the Costas loop seed from the control channel pipeline.
    ///
    /// Call this periodically (e.g., on each CC pipeline event) so that
    /// newly spawned voice channels start with the CC's locked Costas
    /// state, reducing acquisition from ~22 frames to ~2-5 frames.
    pub fn update_costas_seed(&mut self, cc_pipeline: &ChannelPipeline) {
        self.cc_costas_seed = cc_pipeline.costas_state();
    }

    /// Refresh an existing voice channel's timeout and talkgroup.
    ///
    /// Called for grant update TSBKs (opcodes 0x02, 0x04) which indicate
    /// an ongoing call but should not create new pipelines. If the
    /// frequency is not already active, the update is silently ignored.
    #[allow(dead_code)]
    fn refresh_channel(&mut self, frequency: Frequency, talkgroup: TalkgroupId) {
        if let Some(handle) = self.active_channels.get_mut(&frequency) {
            handle.talkgroup = talkgroup;
            handle.last_grant_sample = self.sample_count;
            tracing::trace!(
                frequency = %frequency,
                talkgroup = %talkgroup,
                "refreshed voice channel via grant update"
            );
        }
    }

    /// Activate or refresh a voice channel at the given frequency.
    ///
    /// For new channels, spawns a dedicated voice thread with its own
    /// DSP pipeline. For existing channels, refreshes the grant timeout
    /// and metadata on the handle.
    fn activate_channel(&mut self, frequency: Frequency, talkgroup: TalkgroupId, source: SourceId) {
        if !self.is_in_band(frequency) {
            tracing::debug!(
                frequency = %frequency,
                "grant frequency out of capture bandwidth, skipping"
            );
            return;
        }

        if let Some(handle) = self.active_channels.get_mut(&frequency) {
            // Refresh existing channel: update talkgroup, source (if
            // non-zero), and timeout.
            handle.talkgroup = talkgroup;
            if source.value() != 0 {
                handle.source = source;
            }
            handle.last_grant_sample = self.sample_count;
            tracing::debug!(
                frequency = %frequency,
                talkgroup = %talkgroup,
                "refreshed voice channel"
            );
            return;
        }

        // Enforce voice channel cap.
        if let Some(max) = self.max_channels
            && self.active_channels.len() >= max
        {
            tracing::debug!(
                frequency = %frequency,
                max_channels = max,
                "max voice channels reached, skipping"
            );
            return;
        }

        // New channel: compute NCO offset and create pipeline.
        let offset_hz = frequency.hz() as f64 - self.center_frequency_hz;
        let nco = Nco::new(offset_hz, self.sample_rate);
        let mut pipeline = match ChannelPipeline::new(self.pipeline_config) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(
                    frequency = %frequency,
                    error = %e,
                    "failed to create voice channel pipeline"
                );
                return;
            }
        };

        // Seed the Costas loop frequency from the CC's locked state.
        if let Some((_phase, freq)) = self.cc_costas_seed {
            pipeline.seed_costas(0.0, freq);
            tracing::debug!(
                frequency = %frequency,
                seed_freq = freq,
                "seeded voice channel Costas frequency from CC"
            );
        }

        let decoder = if self.decode_audio {
            Some(ImbeDecoder::new())
        } else {
            None
        };

        let channel = VoiceChannel {
            frequency,
            talkgroup,
            source,
            nco,
            pipeline,
            decoder,
        };

        // Create bounded IQ channel and shared carrier state.
        let (iq_sender, iq_receiver) = crossbeam_channel::bounded(IQ_CHANNEL_CAPACITY);
        let carrier_acquired = Arc::new(AtomicBool::new(false));
        let carrier_flag = Arc::clone(&carrier_acquired);
        let message_sender = self.message_sender.clone();

        let join_handle = thread::Builder::new()
            .name(format!("voice-{}", frequency))
            .spawn(move || {
                voice_thread_main(channel, iq_receiver, message_sender, carrier_flag);
            })
            .expect("failed to spawn voice thread");

        tracing::info!(
            frequency = %frequency,
            talkgroup = %talkgroup,
            source = %source,
            offset_hz = offset_hz,
            "activated voice channel (thread)"
        );

        self.active_channels.insert(
            frequency,
            VoiceThreadHandle {
                iq_sender,
                join_handle: Some(join_handle),
                carrier_acquired,
                frequency,
                talkgroup,
                source,
                last_grant_sample: self.sample_count,
                last_sent_sequence: None,
                last_processed_sequence: None,
                dropped_batches: 0,
                max_queue_depth: 0,
            },
        );
    }

    /// Check whether a frequency falls within the usable capture bandwidth.
    pub fn is_in_band(&self, frequency: Frequency) -> bool {
        let offset = (frequency.hz() as f64 - self.center_frequency_hz).abs();
        offset <= self.usable_bandwidth / 2.0
    }

    /// Remove channels that have not received a grant update within the
    /// timeout window, or that failed to acquire carrier within 1 second.
    ///
    /// Expired channels have their IQ sender dropped, which causes the
    /// voice thread to exit, then the thread is joined. Channels are torn
    /// down in frequency order so the order of their reports is stable.
    fn expire_channels(&mut self) {
        let timeout = self.call_timeout_samples;
        let acquisition_timeout = self.sample_rate as u64; // 1 second
        let current = self.sample_count;

        // Collect frequencies to remove (can't borrow self mutably in retain
        // and also join threads, so we do two passes).
        let mut to_remove = Vec::new();

        for (frequency, handle) in &self.active_channels {
            let age = current.saturating_sub(handle.last_grant_sample);

            if !handle.carrier_acquired.load(Ordering::Relaxed) && age > acquisition_timeout {
                tracing::info!(
                    frequency = %handle.frequency,
                    talkgroup = %handle.talkgroup,
                    "voice channel expired (no carrier)"
                );
                to_remove.push((*frequency, false));
            } else if age > timeout {
                tracing::info!(
                    frequency = %handle.frequency,
                    talkgroup = %handle.talkgroup,
                    "voice channel expired"
                );
                to_remove.push((*frequency, true));
            }
        }

        to_remove.sort_unstable();
        for (frequency, had_carrier) in to_remove {
            if let Some(handle) = self.active_channels.remove(&frequency) {
                self.dropped_iq_batches += stop_voice_thread(handle);
                if had_carrier {
                    self.expired_timeout += 1;
                } else {
                    self.expired_no_carrier += 1;
                }
                self.expired.push(frequency);
            }
        }
    }

    /// Shut down all active voice channel threads, discarding their
    /// remaining events.
    ///
    /// Called on `ChannelManager` drop to ensure clean shutdown. Use
    /// [`ChannelManager::finish`] to keep the events instead.
    pub fn shutdown(&mut self) {
        let mut discarded = Vec::new();
        self.finish(&mut discarded);
    }
}

/// Stop a voice thread and log its IQ delivery metrics.
///
/// Dropping the IQ sender makes the thread exit once it has processed its
/// queued batches; the thread is then joined. Returns the number of IQ
/// batches dropped for the thread.
fn stop_voice_thread(handle: VoiceThreadHandle) -> u64 {
    let VoiceThreadHandle {
        iq_sender,
        join_handle,
        frequency,
        dropped_batches,
        max_queue_depth,
        ..
    } = handle;
    drop(iq_sender);
    if let Some(join_handle) = join_handle
        && join_handle.join().is_err()
    {
        tracing::error!(frequency = %frequency, "voice thread panicked");
    }
    tracing::debug!(
        frequency = %frequency,
        dropped_batches,
        max_queue_depth,
        "voice thread stopped"
    );
    if dropped_batches > 0 {
        tracing::warn!(
            frequency = %frequency,
            dropped_batches,
            "voice thread lagged; IQ batches were dropped"
        );
    }
    dropped_batches
}

impl Drop for ChannelManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::tsbk::{TsbkHeader, TsbkOpcode};
    use crate::p25::types::ChannelNumber;

    fn make_config() -> ChannelManagerConfig {
        ChannelManagerConfig {
            center_frequency: Frequency::from_hz(852_000_000),
            sample_rate: 2_400_000,
            call_timeout_seconds: 3.0,
            modulation: Modulation::Cqpsk,
            nid_integrity: NidIntegrityPolicy::default(),
            decode_audio: false,
            max_channels: None,
            iq_delivery: IqDelivery::Lossless,
        }
    }

    /// Call timeout for expiry tests: 48,000 samples at 2.4 MS/s, less
    /// than one sync interval, so the first expiry check can fire.
    const SHORT_TIMEOUT_SECONDS: f64 = 0.02;

    /// Samples fed before a grant refresh in refresh tests.
    const BEFORE_REFRESH: usize = 30_000;

    /// Samples fed after a refresh, ending on the first expiry check:
    /// an unrefreshed channel is then 51,200 samples old (expired), a
    /// refreshed one 21,200 (kept).
    const AFTER_REFRESH: usize = SYNC_INTERVAL_SAMPLES as usize - BEFORE_REFRESH;

    /// Samples up to and including the first expiry check.
    const FIRST_CHECK: usize = SYNC_INTERVAL_SAMPLES as usize;

    fn make_ident_table() -> IdentTable {
        let mut table = IdentTable::new();
        // Identifier 6: base=851006250, spacing=6250, offset=-45MHz
        let tsbk = Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                opcode: TsbkOpcode::IdentifierUpdate,
                manufacturer_id: 0,
            },
            payload: TsbkPayload::IdentifierUpdate {
                identifier: 6,
                bandwidth: 12_500,
                transmit_offset: -45_000_000,
                channel_spacing: 6_250,
                base_frequency: 851_006_250,
            },
        };
        table.update(&tsbk);
        table
    }

    fn make_grant_tsbk(channel: u16, talkgroup: u16, source: u32) -> Tsbk {
        Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                opcode: TsbkOpcode::GroupVoiceChannelGrant,
                manufacturer_id: 0,
            },
            payload: TsbkPayload::GroupVoiceChannelGrant {
                channel: ChannelNumber::new(channel),
                talkgroup: TalkgroupId::new(talkgroup),
                source: SourceId::new(source),
            },
        }
    }

    fn make_grant_update_tsbk(
        channel_a: u16,
        talkgroup_a: u16,
        channel_b: u16,
        talkgroup_b: u16,
    ) -> Tsbk {
        Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                opcode: TsbkOpcode::GroupVoiceChannelGrantUpdate,
                manufacturer_id: 0,
            },
            payload: TsbkPayload::GroupVoiceChannelGrantUpdate {
                channel_a: ChannelNumber::new(channel_a),
                talkgroup_a: TalkgroupId::new(talkgroup_a),
                channel_b: ChannelNumber::new(channel_b),
                talkgroup_b: TalkgroupId::new(talkgroup_b),
            },
        }
    }

    #[test]
    fn new_manager_has_no_active_channels() {
        let manager = ChannelManager::new(make_config());
        assert_eq!(manager.active_channel_count(), 0);
        assert_eq!(manager.sample_count(), 0);
    }

    #[test]
    fn grant_activates_in_band_channel() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        // Channel 0x6009: freq = 851006250 + 6250*9 = 851062500
        // Center = 852000000, offset = -937500 Hz, within 2.4M/2 bandwidth
        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grant(&grant, &ident_table);

        assert_eq!(manager.active_channel_count(), 1);
    }

    #[test]
    fn grant_rejects_out_of_band_channel() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        // Channel 0x6300: freq = 851006250 + 6250*768 = 855806250
        // Offset from center (852M) = +3806250, exceeds 2.4M*0.8/2 = 960000
        let grant = make_grant_tsbk(0x6300, 200, 99999);
        manager.handle_grant(&grant, &ident_table);

        assert_eq!(manager.active_channel_count(), 0);
    }

    #[test]
    fn duplicate_grant_refreshes_channel() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grant(&grant, &ident_table);
        assert_eq!(manager.active_channel_count(), 1);

        // Second grant to same channel refreshes, doesn't duplicate.
        let grant2 = make_grant_tsbk(0x6009, 100, 54321);
        manager.handle_grant(&grant2, &ident_table);
        assert_eq!(manager.active_channel_count(), 1);
    }

    #[test]
    fn grant_update_activates_channels() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        // Grant updates (0x02) must create channels — many systems
        // announce channels primarily via grant updates, not 0x00.
        let update = make_grant_update_tsbk(0x6009, 100, 0x600A, 200);
        manager.handle_grant(&update, &ident_table);

        assert_eq!(
            manager.active_channel_count(),
            2,
            "grant update should create channels"
        );
    }

    #[test]
    fn grant_update_refreshes_existing_channel() {
        let mut config = make_config();
        config.call_timeout_seconds = SHORT_TIMEOUT_SECONDS;
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();

        // Create two channels with real grants.
        let grant_a = make_grant_tsbk(0x6009, 100, 12345);
        let grant_b = make_grant_tsbk(0x600A, 200, 54321);
        manager.handle_grant(&grant_a, &ident_table);
        manager.handle_grant(&grant_b, &ident_table);
        assert_eq!(manager.active_channel_count(), 2);

        run_samples(&mut manager, BEFORE_REFRESH);

        // Grant update refreshes both channels.
        let update = make_grant_update_tsbk(0x6009, 100, 0x600A, 200);
        manager.handle_grant(&update, &ident_table);

        // Without the refresh, both would expire at this expiry check.
        run_samples(&mut manager, AFTER_REFRESH);

        assert_eq!(
            manager.active_channel_count(),
            2,
            "grant update should have refreshed timeout for both channels"
        );
    }

    #[test]
    fn process_sample_increments_counter() {
        let mut manager = ChannelManager::new(make_config());
        let silence = Complex::new(0.0, 0.0);
        let mut events = Vec::new();

        for _ in 0..100 {
            manager.process_sample(silence, &mut events);
        }

        assert_eq!(manager.sample_count(), 100);
    }

    #[test]
    fn channels_expire_after_timeout() {
        let mut config = make_config();
        config.call_timeout_seconds = SHORT_TIMEOUT_SECONDS;
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grant(&grant, &ident_table);
        assert_eq!(manager.active_channel_count(), 1);

        run_samples(&mut manager, FIRST_CHECK);

        assert_eq!(
            manager.active_channel_count(),
            0,
            "channel should have expired"
        );
    }

    #[test]
    fn grant_refresh_prevents_timeout() {
        let mut config = make_config();
        config.call_timeout_seconds = SHORT_TIMEOUT_SECONDS;
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grant(&grant, &ident_table);

        run_samples(&mut manager, BEFORE_REFRESH);
        manager.handle_grant(&grant, &ident_table);
        // Without the refresh, the channel would expire at this check.
        run_samples(&mut manager, AFTER_REFRESH);

        assert_eq!(
            manager.active_channel_count(),
            1,
            "channel should still be active after refresh"
        );
    }

    #[test]
    fn is_in_band_boundary() {
        let manager = ChannelManager::new(make_config());
        // Center = 852M, usable = 2.4M * 0.8 = 1.92M
        // In band: 852M +/- 960kHz = [851040000, 852960000]
        assert!(manager.is_in_band(Frequency::from_hz(852_000_000))); // center
        assert!(manager.is_in_band(Frequency::from_hz(851_050_000))); // just inside
        assert!(manager.is_in_band(Frequency::from_hz(852_950_000))); // just inside
        assert!(!manager.is_in_band(Frequency::from_hz(850_000_000))); // way out
        assert!(!manager.is_in_band(Frequency::from_hz(854_000_000))); // way out
    }

    #[test]
    fn silence_produces_no_voice_events() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grant(&grant, &ident_table);

        let silence = Complex::new(0.0, 0.0);
        let mut events = Vec::new();
        let mut total_events = 0;
        for _ in 0..10_000 {
            events.clear();
            manager.process_sample(silence, &mut events);
            total_events += events.len();
        }

        assert_eq!(total_events, 0, "silence should not produce voice events");
    }

    #[test]
    fn unresolvable_channel_is_skipped() {
        let mut manager = ChannelManager::new(make_config());
        let empty_table = IdentTable::new(); // no identifiers loaded

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grant(&grant, &empty_table);

        assert_eq!(
            manager.active_channel_count(),
            0,
            "unresolvable channel should not be activated"
        );
    }

    #[test]
    fn costas_seed_is_none_by_default() {
        let manager = ChannelManager::new(make_config());
        assert!(manager.cc_costas_seed.is_none());
    }

    #[test]
    fn update_costas_seed_from_cqpsk_pipeline() {
        let mut manager = ChannelManager::new(make_config());
        let config = PipelineConfig {
            sample_rate: 2_400_000,
            modulation: Modulation::Cqpsk,
            nid_integrity: NidIntegrityPolicy::default(),
            sync_timeout_samples: None,
        };
        let cc_pipeline = ChannelPipeline::new(config).unwrap();

        manager.update_costas_seed(&cc_pipeline);
        assert!(
            manager.cc_costas_seed.is_some(),
            "CQPSK pipeline should provide Costas seed"
        );
    }

    #[test]
    fn update_costas_seed_from_c4fm_pipeline_is_none() {
        let mut manager = ChannelManager::new(make_config());
        let config = PipelineConfig {
            sample_rate: 2_400_000,
            modulation: Modulation::C4fm,
            nid_integrity: NidIntegrityPolicy::default(),
            sync_timeout_samples: None,
        };
        let cc_pipeline = ChannelPipeline::new(config).unwrap();

        manager.update_costas_seed(&cc_pipeline);
        assert!(
            manager.cc_costas_seed.is_none(),
            "C4FM pipeline has no Costas loop"
        );
    }

    #[test]
    fn costas_seed_is_applied_to_new_channels() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        // Set a Costas seed as if the CC loop had locked.
        let seed_freq = 0.005_f32;
        manager.cc_costas_seed = Some((0.3, seed_freq));

        // Activate a voice channel via grant. The pipeline is now
        // inside the thread, so we verify indirectly: the channel
        // was successfully created with the seed set.
        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grant(&grant, &ident_table);
        assert_eq!(manager.active_channel_count(), 1);

        // The Costas seed was consumed during activate_channel.
        // We can verify it's still set on the manager for future channels.
        assert_eq!(
            manager.cc_costas_seed,
            Some((0.3, seed_freq)),
            "Costas seed should persist for future channels"
        );
    }

    #[test]
    fn new_channel_has_carrier_not_acquired() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grant(&grant, &ident_table);

        let handle = manager.active_channels.values().next().unwrap();
        assert!(
            !handle.carrier_acquired.load(Ordering::Relaxed),
            "new channel should not have carrier acquired"
        );
    }

    #[test]
    fn max_channels_prevents_new_activations() {
        let mut config = make_config();
        config.max_channels = Some(1);
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();

        // First grant succeeds.
        let grant1 = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grant(&grant1, &ident_table);
        assert_eq!(manager.active_channel_count(), 1);

        // Second grant to a different frequency is rejected.
        let grant2 = make_grant_tsbk(0x600A, 200, 54321);
        manager.handle_grant(&grant2, &ident_table);
        assert_eq!(
            manager.active_channel_count(),
            1,
            "should not exceed max_channels"
        );
    }

    #[test]
    fn unacquired_channel_expires_early() {
        let mut config = make_config();
        config.call_timeout_seconds = 3.0; // normal timeout: 7.2M samples
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grant(&grant, &ident_table);
        assert_eq!(manager.active_channel_count(), 1);

        // Process 2.5M samples (just over 1 second at 2.4 MS/s).
        // The channel has not acquired carrier, so it should expire.
        let silence = Complex::new(0.0, 0.0);
        let mut events = Vec::new();
        for _ in 0..2_500_000 {
            manager.process_sample(silence, &mut events);
        }

        assert_eq!(
            manager.active_channel_count(),
            0,
            "unacquired channel should expire after ~1 second"
        );
    }

    #[test]
    fn max_channels_none_allows_unlimited() {
        let mut manager = ChannelManager::new(make_config()); // max_channels: None
        let ident_table = make_ident_table();

        let grant1 = make_grant_tsbk(0x6009, 100, 12345);
        let grant2 = make_grant_tsbk(0x600A, 200, 54321);
        manager.handle_grant(&grant1, &ident_table);
        manager.handle_grant(&grant2, &ident_table);
        assert_eq!(manager.active_channel_count(), 2);
    }

    #[test]
    fn shutdown_joins_all_voice_threads() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        // Activate two voice channels.
        let grant1 = make_grant_tsbk(0x6009, 100, 12345);
        let grant2 = make_grant_tsbk(0x600A, 200, 54321);
        manager.handle_grant(&grant1, &ident_table);
        manager.handle_grant(&grant2, &ident_table);
        assert_eq!(manager.active_channel_count(), 2);

        // Feed a few samples so threads are actively receiving.
        let silence = Complex::new(0.0, 0.0);
        let mut events = Vec::new();
        for _ in 0..100 {
            manager.process_sample(silence, &mut events);
        }

        // Explicit shutdown: drops senders, joins threads.
        manager.shutdown();
        assert_eq!(
            manager.active_channel_count(),
            0,
            "all channels should be removed after shutdown"
        );
    }

    #[test]
    fn drop_cleans_up_threads() {
        let ident_table = make_ident_table();

        // Scope the manager so it drops at end of block.
        {
            let mut manager = ChannelManager::new(make_config());
            let grant = make_grant_tsbk(0x6009, 100, 12345);
            manager.handle_grant(&grant, &ident_table);
            assert_eq!(manager.active_channel_count(), 1);

            let silence = Complex::new(0.0, 0.0);
            let mut events = Vec::new();
            for _ in 0..100 {
                manager.process_sample(silence, &mut events);
            }
        }
        // If threads weren't joined, this would leak or panic.
        // Test passes = Drop impl correctly cleaned up.
    }

    #[test]
    fn expired_channel_thread_is_joined() {
        let mut config = make_config();
        config.call_timeout_seconds = SHORT_TIMEOUT_SECONDS;
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grant(&grant, &ident_table);
        assert_eq!(manager.active_channel_count(), 1);

        run_samples(&mut manager, FIRST_CHECK);

        // Channel expired via call timeout and thread was joined.
        assert_eq!(manager.active_channel_count(), 0);
        assert_eq!(manager.expired_timeout(), 1);
    }

    /// Sample rate for tests that insert fake voice threads (no DSP), so
    /// one second of expiry time is only 24,000 samples.
    const FAKE_SAMPLE_RATE: u32 = 24_000;

    fn fake_manager() -> ChannelManager {
        let mut config = make_config();
        config.sample_rate = FAKE_SAMPLE_RATE;
        ChannelManager::new(config)
    }

    /// Insert a voice channel whose thread acknowledges each IQ batch,
    /// then on shutdown sends `final_event` (if any), mimicking a real
    /// thread finishing its queued IQ batches after the manager drops its
    /// sender.
    fn insert_fake_channel(
        manager: &mut ChannelManager,
        frequency: Frequency,
        carrier_acquired: bool,
        final_event: Option<VoiceChannelEvent>,
    ) {
        insert_scripted_channel(manager, frequency, carrier_acquired, move |iq, messages| {
            let mut last_sample = 0;
            while let Ok(batch) = iq.recv() {
                last_sample = batch.first_sample + batch.samples.len() as u64 - 1;
                messages.send(batch_done(frequency, &batch)).unwrap();
            }
            if let Some(event) = final_event {
                let sample_index = last_sample;
                let message = VoiceThreadMessage::Event {
                    sample_index,
                    event,
                };
                messages.send(message).unwrap();
            }
        });
    }

    fn batch_done(frequency: Frequency, batch: &IqBatch) -> VoiceThreadMessage {
        VoiceThreadMessage::BatchDone {
            frequency,
            sequence: batch.sequence,
        }
    }

    /// Register a voice channel whose thread runs `script` on its IQ
    /// receiver and the manager's message sender.
    fn insert_scripted_channel(
        manager: &mut ChannelManager,
        frequency: Frequency,
        carrier_acquired: bool,
        script: impl FnOnce(
            crossbeam_channel::Receiver<IqBatch>,
            crossbeam_channel::Sender<VoiceThreadMessage>,
        ) + Send
        + 'static,
    ) {
        let (iq_sender, iq_receiver) = crossbeam_channel::bounded::<IqBatch>(IQ_CHANNEL_CAPACITY);
        let message_sender = manager.message_sender.clone();
        let join_handle = thread::spawn(move || script(iq_receiver, message_sender));
        manager.active_channels.insert(
            frequency,
            VoiceThreadHandle {
                iq_sender,
                join_handle: Some(join_handle),
                carrier_acquired: Arc::new(AtomicBool::new(carrier_acquired)),
                frequency,
                talkgroup: TalkgroupId::new(100),
                source: SourceId::new(0),
                last_grant_sample: manager.sample_count,
                last_sent_sequence: None,
                last_processed_sequence: None,
                dropped_batches: 0,
                max_queue_depth: 0,
            },
        );
    }

    fn run_samples(manager: &mut ChannelManager, count: usize) -> Vec<VoiceChannelEvent> {
        let silence = Complex::new(0.0, 0.0);
        let mut events = Vec::new();
        for _ in 0..count {
            manager.process_sample(silence, &mut events);
        }
        events
    }

    #[test]
    fn take_expired_reports_timed_out_frequency_once() {
        let mut config = make_config();
        config.call_timeout_seconds = SHORT_TIMEOUT_SECONDS;
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();
        manager.handle_grant(&make_grant_tsbk(0x6009, 100, 12345), &ident_table);

        run_samples(&mut manager, FIRST_CHECK);

        assert_eq!(
            manager.take_expired(),
            [Frequency::from_hz(851_062_500)],
            "expired frequency should be reported"
        );
        assert!(manager.take_expired().is_empty(), "reported only once");
    }

    #[test]
    fn take_expired_includes_no_carrier_expiry() {
        let mut manager = fake_manager();
        let frequency = Frequency::from_hz(852_000_000);
        insert_fake_channel(&mut manager, frequency, false, None);

        // 1 s acquisition timeout = 24000 samples; call timeout is 3 s.
        run_samples(&mut manager, FIRST_CHECK);

        assert_eq!(manager.expired_no_carrier(), 1);
        assert_eq!(manager.take_expired(), [frequency]);
    }

    #[test]
    fn take_expired_excludes_refreshed_channel() {
        let mut config = make_config();
        config.call_timeout_seconds = SHORT_TIMEOUT_SECONDS;
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();
        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grant(&grant, &ident_table);

        run_samples(&mut manager, BEFORE_REFRESH);
        manager.handle_grant(&grant, &ident_table);
        run_samples(&mut manager, AFTER_REFRESH);

        assert!(manager.take_expired().is_empty());
        assert_eq!(manager.active_channel_count(), 1);
    }

    #[test]
    fn expired_channel_final_events_drained_before_report() {
        let mut manager = fake_manager();
        let frequency = Frequency::from_hz(852_000_000);
        let final_event = VoiceChannelEvent {
            frequency,
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(0),
            nac: Nac::new(0x5FC),
            event: ReceiverEvent::VoiceFrame(crate::p25::voice::frame::VoiceFrame {
                chunks: [0; 8],
                errors: [0; 7],
            }),
            audio: None,
        };
        insert_fake_channel(&mut manager, frequency, true, Some(final_event));

        // Call timeout is 3 s = 72000 samples; expiry runs every 10k.
        // Stop at the first sample that reports the expiry.
        let silence = Complex::new(0.0, 0.0);
        let mut events = Vec::new();
        let mut expired = Vec::new();
        while expired.is_empty() {
            manager.process_sample(silence, &mut events);
            expired = manager.take_expired();
        }

        assert_eq!(expired, [frequency]);
        assert_eq!(
            events.len(),
            1,
            "the joined thread's final event must be returned with its expiry"
        );
    }

    #[test]
    fn is_channel_active_tracks_spawned_channels() {
        let mut config = make_config();
        config.max_channels = Some(1);
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();
        manager.handle_grant(&make_grant_tsbk(0x6009, 100, 1), &ident_table);
        manager.handle_grant(&make_grant_tsbk(0x600A, 200, 2), &ident_table);

        assert!(manager.is_channel_active(Frequency::from_hz(851_062_500)));
        assert!(
            !manager.is_channel_active(Frequency::from_hz(851_068_750)),
            "grant rejected by the channel cap has no pipeline"
        );
    }

    // -------------------------------------------------------------------
    // Deterministic delivery and ordering (#102)
    // -------------------------------------------------------------------

    fn test_batch(sequence: u64, first_sample: u64, len: usize) -> IqBatch {
        IqBatch {
            sequence,
            first_sample,
            samples: vec![Complex::new(0.0, 0.0); len].into(),
        }
    }

    fn test_voice_channel() -> VoiceChannel {
        let config = make_config();
        VoiceChannel {
            frequency: Frequency::from_hz(851_062_500),
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(0),
            nco: Nco::new(-937_500.0, f64::from(config.sample_rate)),
            pipeline: ChannelPipeline::new(PipelineConfig {
                sample_rate: config.sample_rate,
                modulation: config.modulation,
                nid_integrity: config.nid_integrity,
                sync_timeout_samples: Some(VOICE_SYNC_TIMEOUT_SAMPLES),
            })
            .unwrap(),
            decoder: None,
        }
    }

    /// Batch sequences a voice thread reported finished.
    fn finished_sequences(messages: &crossbeam_channel::Receiver<VoiceThreadMessage>) -> Vec<u64> {
        messages
            .try_iter()
            .filter_map(|message| match message {
                VoiceThreadMessage::BatchDone { sequence, .. } => Some(sequence),
                VoiceThreadMessage::Event { .. } => None,
            })
            .collect()
    }

    #[test]
    fn voice_thread_processes_batches_queued_before_it_starts() {
        // Batches queued before the thread runs are the start of the
        // call; none may be discarded.
        let (iq_sender, iq_receiver) = crossbeam_channel::bounded(IQ_CHANNEL_CAPACITY);
        for sequence in 0..5 {
            let first_sample = 1 + sequence * IQ_BATCH_SIZE as u64;
            iq_sender
                .send(test_batch(sequence, first_sample, IQ_BATCH_SIZE))
                .unwrap();
        }
        drop(iq_sender);
        let (message_sender, message_receiver) = crossbeam_channel::unbounded();

        let carrier = Arc::new(AtomicBool::new(false));
        voice_thread_main(test_voice_channel(), iq_receiver, message_sender, carrier);

        assert_eq!(finished_sequences(&message_receiver), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn voice_thread_continues_after_dropped_batches() {
        let (iq_sender, iq_receiver) = crossbeam_channel::bounded(IQ_CHANNEL_CAPACITY);
        iq_sender.send(test_batch(0, 1, IQ_BATCH_SIZE)).unwrap();
        // Batches 1 and 2 were dropped by the manager.
        let after_gap = 1 + 3 * IQ_BATCH_SIZE as u64;
        iq_sender
            .send(test_batch(3, after_gap, IQ_BATCH_SIZE))
            .unwrap();
        drop(iq_sender);
        let (message_sender, message_receiver) = crossbeam_channel::unbounded();

        let carrier = Arc::new(AtomicBool::new(false));
        voice_thread_main(test_voice_channel(), iq_receiver, message_sender, carrier);

        assert_eq!(finished_sequences(&message_receiver), [0, 3]);
    }

    /// A thread handle around a one-slot IQ queue, for delivery tests.
    fn one_slot_handle() -> (VoiceThreadHandle, crossbeam_channel::Receiver<IqBatch>) {
        let (iq_sender, iq_receiver) = crossbeam_channel::bounded(1);
        let handle = VoiceThreadHandle {
            iq_sender,
            join_handle: None,
            carrier_acquired: Arc::new(AtomicBool::new(false)),
            frequency: Frequency::from_hz(851_062_500),
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(0),
            last_grant_sample: 0,
            last_sent_sequence: None,
            last_processed_sequence: None,
            dropped_batches: 0,
            max_queue_depth: 0,
        };
        (handle, iq_receiver)
    }

    #[test]
    fn drop_when_lagging_drops_batches_for_a_full_queue() {
        let (mut handle, _iq_receiver) = one_slot_handle();

        handle.send(test_batch(0, 1, 4), IqDelivery::DropWhenLagging);
        handle.send(test_batch(1, 5, 4), IqDelivery::DropWhenLagging);

        assert_eq!(handle.dropped_batches, 1);
        assert_eq!(
            handle.last_sent_sequence,
            Some(0),
            "only the first was queued"
        );
        assert_eq!(handle.max_queue_depth, 1);
    }

    #[test]
    fn lossless_waits_for_room_in_a_full_queue() {
        let (mut handle, iq_receiver) = one_slot_handle();
        let consumer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            iq_receiver
                .iter()
                .map(|batch| batch.sequence)
                .collect::<Vec<_>>()
        });

        for sequence in 0..3 {
            handle.send(
                test_batch(sequence, 1 + sequence * 4, 4),
                IqDelivery::Lossless,
            );
        }
        let VoiceThreadHandle { iq_sender, .. } = handle;
        drop(iq_sender);

        assert_eq!(consumer.join().unwrap(), [0, 1, 2]);
    }

    #[test]
    fn lossless_send_to_exited_thread_is_not_recorded() {
        let (mut handle, iq_receiver) = one_slot_handle();
        drop(iq_receiver);

        handle.send(test_batch(0, 1, 4), IqDelivery::Lossless);

        assert_eq!(handle.last_sent_sequence, None);
        assert!(handle.is_caught_up(), "nothing to wait for");
    }

    /// Insert a fake voice thread that counts the IQ samples it receives,
    /// pausing `delay` per batch to lag behind the manager.
    fn insert_counting_channel(
        manager: &mut ChannelManager,
        frequency: Frequency,
        delay: Duration,
    ) -> Arc<std::sync::atomic::AtomicU64> {
        let received = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counter = Arc::clone(&received);
        insert_scripted_channel(manager, frequency, true, move |iq, messages| {
            for batch in iq {
                thread::sleep(delay);
                counter.fetch_add(batch.samples.len() as u64, Ordering::Relaxed);
                messages.send(batch_done(frequency, &batch)).unwrap();
            }
        });
        received
    }

    #[test]
    fn lossless_delivers_every_sample_to_every_thread() {
        let mut manager = fake_manager();
        let slow = insert_counting_channel(
            &mut manager,
            Frequency::from_hz(852_000_000),
            Duration::from_micros(200),
        );
        let fast = insert_counting_channel(
            &mut manager,
            Frequency::from_hz(852_006_250),
            Duration::ZERO,
        );

        // Not a whole number of batches: finish must flush the remainder.
        let fed = 20 * IQ_BATCH_SIZE + 100;
        run_samples(&mut manager, fed);
        manager.finish(&mut Vec::new());

        assert_eq!(slow.load(Ordering::Relaxed), fed as u64);
        assert_eq!(fast.load(Ordering::Relaxed), fed as u64);
        assert_eq!(manager.dropped_iq_batches(), 0);
    }

    fn frame_event(frequency: Frequency, marker: u32) -> VoiceChannelEvent {
        VoiceChannelEvent {
            frequency,
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(0),
            nac: Nac::new(0x5FC),
            event: ReceiverEvent::VoiceFrame(crate::p25::voice::frame::VoiceFrame {
                chunks: [marker, 0, 0, 0, 0, 0, 0, 0],
                errors: [0; 7],
            }),
            audio: None,
        }
    }

    /// Insert a fake voice thread that emits a voice frame (marked with
    /// its sample index) at each of `at_samples`, pausing `delay` per
    /// batch.
    fn insert_emitting_channel(
        manager: &mut ChannelManager,
        frequency: Frequency,
        at_samples: Vec<u64>,
        delay: Duration,
    ) {
        insert_scripted_channel(manager, frequency, true, move |iq, messages| {
            for batch in iq {
                thread::sleep(delay);
                let end = batch.first_sample + batch.samples.len() as u64;
                for &sample_index in at_samples
                    .iter()
                    .filter(|&&s| (batch.first_sample..end).contains(&s))
                {
                    let event = frame_event(frequency, sample_index as u32);
                    let message = VoiceThreadMessage::Event {
                        sample_index,
                        event,
                    };
                    messages.send(message).unwrap();
                }
                messages.send(batch_done(frequency, &batch)).unwrap();
            }
        });
    }

    /// (frequency, marker) for each released voice frame.
    fn frame_markers(events: &[VoiceChannelEvent]) -> Vec<(u64, u32)> {
        events
            .iter()
            .filter_map(|event| match &event.event {
                ReceiverEvent::VoiceFrame(frame) => Some((event.frequency.hz(), frame.chunks[0])),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn sync_releases_events_in_sample_order() {
        let mut manager = fake_manager();
        let (low, high) = (852_000_000, 852_006_250);
        // The low channel lags, so its events arrive last.
        insert_emitting_channel(
            &mut manager,
            Frequency::from_hz(low),
            vec![100, 700],
            Duration::from_millis(5),
        );
        insert_emitting_channel(
            &mut manager,
            Frequency::from_hz(high),
            vec![100, 300, 900],
            Duration::ZERO,
        );

        let mut events = run_samples(&mut manager, 1000);
        assert!(
            events.is_empty(),
            "lossless mode releases only at sync points"
        );
        manager.sync(&mut events);

        assert_eq!(
            frame_markers(&events),
            [
                (low, 100),
                (high, 100),
                (high, 300),
                (low, 700),
                (high, 900)
            ],
            "ordered by sample index, then frequency"
        );
    }

    #[test]
    fn sync_is_deterministic_under_scheduling_jitter() {
        let run = |delays: [u64; 3]| {
            let mut manager = fake_manager();
            for (index, delay) in delays.into_iter().enumerate() {
                let frequency = Frequency::from_hz(852_000_000 + 6_250 * index as u64);
                let at_samples = (0..20).map(|n| 1 + n * 97 + index as u64 * 31).collect();
                let delay = Duration::from_micros(delay);
                insert_emitting_channel(&mut manager, frequency, at_samples, delay);
            }
            let mut events = Vec::new();
            for _ in 0..4 {
                events.extend(run_samples(&mut manager, 500));
                manager.sync(&mut events);
            }
            manager.finish(&mut events);
            frame_markers(&events)
        };

        let first = run([0, 3_000, 500]);
        let second = run([2_000, 0, 0]);

        assert_eq!(first.len(), 60);
        assert_eq!(first, second);
    }

    #[test]
    fn drop_when_lagging_sync_does_not_wait() {
        let mut config = make_config();
        config.sample_rate = FAKE_SAMPLE_RATE;
        config.iq_delivery = IqDelivery::DropWhenLagging;
        let mut manager = ChannelManager::new(config);
        let frequency = Frequency::from_hz(852_000_000);
        insert_emitting_channel(&mut manager, frequency, vec![1], Duration::from_millis(200));

        let mut events = run_samples(&mut manager, 10);
        manager.sync(&mut events);
        assert!(
            events.is_empty(),
            "the lagging thread's event has not arrived"
        );

        manager.finish(&mut events);
        assert_eq!(frame_markers(&events), [(852_000_000, 1)]);
    }

    #[test]
    fn finish_returns_events_produced_after_shutdown_starts() {
        let mut manager = fake_manager();
        let frequency = Frequency::from_hz(852_000_000);
        insert_fake_channel(
            &mut manager,
            frequency,
            true,
            Some(frame_event(frequency, 7)),
        );
        run_samples(&mut manager, 10);

        let mut events = Vec::new();
        manager.finish(&mut events);

        assert_eq!(frame_markers(&events), [(852_000_000, 7)]);
        assert_eq!(manager.active_channel_count(), 0);
        assert!(manager.take_expired().is_empty(), "finish is not expiry");
    }

    #[test]
    fn sync_stops_waiting_for_an_exited_thread() {
        let mut manager = fake_manager();
        let frequency = Frequency::from_hz(852_000_000);
        // Takes one batch, then exits without reporting it finished.
        insert_scripted_channel(&mut manager, frequency, true, |iq, _messages| {
            let _ = iq.recv();
        });
        run_samples(&mut manager, 10);

        let mut events = Vec::new();
        manager.sync(&mut events);

        assert!(events.is_empty());
        assert!(manager.lagging_channel().is_none());
    }
}
