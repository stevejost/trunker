//! Voice channel lifecycle management for wideband trunking.
//!
//! Watches control channel grant events, spawns per-channel decode
//! pipelines, and tears them down after grant updates stop. Each active
//! voice channel gets its own [`ChannelPipeline`] running on a dedicated
//! thread, fed IQ samples via a bounded crossbeam channel.
//!
//! # Front end
//!
//! With the FFT channelizer ([`ChannelManager::with_front_end`], #145)
//! the manager owns the [`Channelizer`]: every voice channel's tap turns
//! each block into the channel's 24 kHz IF on this thread, and the thread
//! gets that IF, one batch per block, to demodulate. The control channel
//! takes its IF from the same channelizer
//! ([`ChannelManager::completed_block`]). With the per-channel DDC
//! ([`ChannelManager::new`], kept for A/B comparison) every thread gets
//! the wideband samples and runs its own NCO and decimation cascade.
//!
//! # Ordering
//!
//! The call stream needs its inputs (voice events, channel expiries and
//! grants) in wideband sample order. Voice threads tag each decoded event
//! with the wideband sample that produced it; grants and expiries are
//! tagged with the sample at which the manager saw them. The manager holds
//! every input in a reorder buffer and releases, in sample order, those at
//! or before a watermark: the latest sample through which every voice
//! thread has reported its events. At equal samples, voice comes before
//! expiry, and expiry before a grant.
//!
//! With [`IqDelivery::Lossless`] (file input) a sync waits for every voice
//! thread to catch up, so the watermark is the current sample and decoding
//! the same input twice produces the same inputs in the same order.
//!
//! With [`IqDelivery::DropWhenLagging`] (live input) the manager never
//! waits. A lagging voice thread holds the watermark back, by at most one
//! full IQ queue (about 0.44 s at 2.4 MS/s); a voice event that arrives
//! after the watermark has passed it is dropped and counted (see
//! [`ChannelManager::late_voice_events`]), so a grant is never applied
//! before earlier voice.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crossbeam_channel::{RecvTimeoutError, TrySendError};
use num_complex::Complex;

use crate::call_stream::{CallInput, VoiceGrant};
use crate::decode::quality::{EventQuality, VoiceQualityTap};
use crate::dsp::afc::LoError;
use crate::dsp::channelizer::{ChannelTap, Channelizer, FrontEnd};
use crate::dsp::nco::Nco;
use crate::dsp::quality::PowerMeter;
use crate::p25::nid::NidIntegrityPolicy;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::{Frequency, Nac, SourceId, TalkgroupId};
use crate::params::ReceiverParams;
use crate::pipeline::{
    ChannelPipeline, DecimationError, Modulation, PipelineConfig, VOICE_SYNC_TIMEOUT_SAMPLES,
};
use crate::sdr::passband::{Passband, UsableBand};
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
    /// Quality measured up to this event (#135): present on voice frame
    /// and NID events.
    pub quality: Option<EventQuality>,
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
    /// Drop batches for a lagging thread and never wait for voice threads
    /// before [`ChannelManager::finish`]: an expired channel's thread is
    /// joined only once it has exited, or at `finish`.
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
    /// NCO for shifting this channel to baseband (per-channel DDC only;
    /// `None` when the channelizer delivers the channel's IF).
    nco: Option<Nco>,
    /// Per-channel decode pipeline.
    pipeline: ChannelPipeline,
    /// IMBE vocoder decoder (present when `--decode-audio` is enabled).
    decoder: Option<ImbeDecoder>,
    /// Whether an integrity-OK NID has been decoded; audio is decoded only
    /// after that.
    carrier_acquired: bool,
    /// Frame classification and lost-frame counting for this channel.
    quality: VoiceQualityTap,
}

/// Handle to a voice channel thread.
///
/// Stored in the manager's HashMap. The actual DSP work runs on the
/// thread; this handle provides the IQ send channel and the state for
/// grant refresh, sync and expiry.
struct VoiceThreadHandle {
    /// Send sequenced IQ batches to this thread. Drop to signal shutdown.
    iq_sender: crossbeam_channel::Sender<IqBatch>,
    /// The channel's tap of the manager's channelizer, which makes its IF
    /// batches; `None` with the per-channel DDC.
    tap: Option<ChannelTap>,
    /// Thread join handle for cleanup.
    join_handle: Option<thread::JoinHandle<()>>,
    /// NAC of the channel's first integrity-OK NID; `None` until carrier is
    /// acquired.
    locked_nac: Option<Nac>,
    /// Receive frequency of this channel.
    frequency: Frequency,
    /// Talkgroup for the active call.
    talkgroup: TalkgroupId,
    /// Source unit that initiated the call.
    source: SourceId,
    /// Wideband sample counter when the thread was spawned.
    spawn_sample: u64,
    /// Sample counter at last grant update (for timeout).
    last_grant_sample: u64,
    /// Wideband sample of the latest voice activity (see
    /// [`VoiceThreadHandle::note_event`]); the spawn sample until then.
    last_activity_sample: u64,
    /// Sequence number of the last batch queued for this thread.
    last_sent_sequence: Option<u64>,
    /// Sequence number of the last batch the thread reported finished.
    last_processed_sequence: Option<u64>,
    /// Last wideband sample of the last batch the thread reported
    /// finished; the spawn sample until then.
    processed_through: u64,
    /// Batches not delivered because the thread's queue was full
    /// ([`IqDelivery::DropWhenLagging`] only).
    dropped_batches: u64,
    /// Deepest IQ queue seen when sending a batch, in batches.
    max_queue_depth: usize,
}

/// Why a voice channel is torn down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Expiry {
    /// No integrity-OK NID within the acquisition timeout of the last grant.
    NoCarrier,
    /// Neither a grant nor voice activity within the call timeout.
    Timeout,
}

impl VoiceThreadHandle {
    /// Update carrier and activity state from an event the thread
    /// produced at wideband sample `sample_index`.
    ///
    /// The first integrity-OK NID acquires carrier and locks the channel's
    /// NAC. Activity is an integrity-OK voice NID (see
    /// [`DataUnit::is_voice`](crate::p25::nid::DataUnit::is_voice))
    /// carrying the locked NAC; voice frames are covered by their LDU's
    /// NID every 180 ms.
    ///
    /// The caller drops events from before the spawn sample (see
    /// [`ChannelManager::accept_message`]).
    fn note_event(&mut self, sample_index: u64, event: &ReceiverEvent) {
        let ReceiverEvent::Nid(nid) = event else {
            return;
        };
        if !nid.integrity_ok {
            return;
        }
        let locked_nac = *self.locked_nac.get_or_insert(nid.access_code);
        if nid.access_code == locked_nac && nid.data_unit.is_voice() {
            self.last_activity_sample = self.last_activity_sample.max(sample_index);
        }
    }

    /// Decide whether the channel expires at wideband sample `now`.
    ///
    /// A channel without carrier expires `acquisition_timeout` samples
    /// after the last grant. Any channel expires once both the last grant
    /// and the last voice activity are older than `call_timeout`, so a
    /// live transmission outlasts a gap in grant updates.
    fn expiry(&self, now: u64, call_timeout: u64, acquisition_timeout: u64) -> Option<Expiry> {
        let grant_age = now.saturating_sub(self.last_grant_sample);
        let activity_age = now.saturating_sub(self.last_activity_sample);
        if self.locked_nac.is_none() && grant_age > acquisition_timeout {
            Some(Expiry::NoCarrier)
        } else if grant_age > call_timeout && activity_age > call_timeout {
            Some(Expiry::Timeout)
        } else {
            None
        }
    }

    /// Whether the thread has finished every batch queued for it.
    fn is_caught_up(&self) -> bool {
        self.last_processed_sequence == self.last_sent_sequence
    }

    /// The last wideband sample whose events the thread has sent, given
    /// that the manager has flushed batches through `flushed_through`.
    ///
    /// Batches dropped for the thread count as processed: once it has
    /// finished every batch it was sent, it is done with every sample
    /// flushed so far.
    fn reported_through(&self, flushed_through: u64) -> u64 {
        if self.is_caught_up() {
            flushed_through
        } else {
            self.processed_through
        }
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

/// Number of IQ samples per batch sent to voice threads: 4096 (1.7 ms
/// at 2.4 MS/s, 0.68 ms at 6 MS/s).
///
/// Batching amortizes the crossbeam channel's overhead across many
/// samples. The larger cost is the voice threads' waiting: a voice thread
/// outruns the manager thread, so it waits for nearly every batch, and
/// crossbeam spins before it blocks. With 512-sample batches that spinning
/// was 16% of a whole-file decode's user CPU (OLD, sampled); 4096 cuts it
/// eightfold. Events are released in sample order at sync points, so the
/// batch size does not change what is decoded.
const IQ_BATCH_SIZE: usize = 4096;

/// Capacity of the bounded IQ batch channel per voice thread.
///
/// 256 batches of 4096 samples = 1048576 samples (~437 ms at 2.4 MSPS).
/// Large buffer absorbs thread startup latency, OS scheduling jitter and
/// contention with other threads (such as the audio server) without
/// dropping batches.
/// Memory overhead is minimal: the sample data is `Arc`-shared across
/// channels, so per-channel cost is ~4 KB for the channel's batch queue.
const IQ_CHANNEL_CAPACITY: usize = 256;

/// Furthest the release watermark may trail the current sample with
/// [`IqDelivery::DropWhenLagging`]: one full IQ queue, 1,048,576 samples
/// (0.44 s at 2.4 MS/s, 0.17 s at 6 MS/s).
///
/// A delivered batch waits at most this long in a voice thread's queue,
/// so only a stalled thread's events can arrive later than this.
const REORDER_WINDOW_SAMPLES: u64 = (IQ_CHANNEL_CAPACITY * IQ_BATCH_SIZE) as u64;

/// Wideband samples between periodic sync points: 51,200 (~21 ms at
/// 2.4 MS/s), 12.5 batches; each sync flushes the batch in progress.
///
/// At each sync point the manager releases voice events in sample order
/// and checks channel expiry, so this is also the expiry granularity.
/// With [`IqDelivery::Lossless`] each sync waits for the voice threads to
/// drain; at 10,240 samples that idle time cost ~15% of full-file wall
/// time, at 51,200 it is lost in the noise.
pub const SYNC_INTERVAL_SAMPLES: u64 = 51_200;

/// How long a sync waits for a voice thread before checking whether the
/// thread has died.
const SYNC_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// A sequenced batch of IQ samples sent to voice threads: wideband
/// samples (per-channel DDC), or one channelizer block of the channel's
/// 24 kHz IF.
///
/// The first sample index lets voice threads tag events with the wideband
/// sample that produced them and detect dropped batches.
struct IqBatch {
    /// Monotonic batch sequence number (per manager).
    sequence: u64,
    /// Wideband sample index (manager `sample_count`) of the first sample.
    first_sample: u64,
    /// Wideband samples per sample of the batch: 1 for wideband samples,
    /// the decimation for IF samples.
    stride: u64,
    /// The IQ samples in this batch.
    samples: Arc<[Complex<f32>]>,
}

impl IqBatch {
    /// Wideband sample index of the sample at `offset` in the batch.
    fn sample_index(&self, offset: usize) -> u64 {
        self.first_sample + offset as u64 * self.stride
    }

    /// Wideband sample index just after the batch: the first sample of
    /// the next batch, unless batches were dropped in between.
    fn end_sample(&self) -> u64 {
        self.sample_index(self.samples.len())
    }

    /// Wideband sample index of the last wideband sample the batch covers
    /// (the first for an empty batch, which the manager never sends).
    fn last_sample(&self) -> u64 {
        self.end_sample().saturating_sub(1).max(self.first_sample)
    }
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
    /// The thread is exiting; the power its channel measured while idle.
    /// Sent after every event.
    IdlePower {
        /// Receive frequency of the reporting voice channel.
        frequency: Frequency,
        /// IF power while the channel was idle.
        idle_power: PowerMeter,
    },
    /// The thread has finished every sample of batch `sequence`; all of
    /// that batch's events were sent before this message.
    BatchDone {
        /// Receive frequency of the reporting voice channel.
        frequency: Frequency,
        /// Sequence number of the finished batch.
        sequence: u64,
        /// Wideband sample index of the batch's last sample.
        last_sample: u64,
    },
}

/// Order of call stream inputs tagged with the same wideband sample.
///
/// Matches [`IqDelivery::Lossless`], where the sync before each grant
/// releases earlier voice first, and expiry follows the voice released at
/// its sync point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum InputClass {
    /// A voice channel event.
    Voice,
    /// A channel expiry.
    Expired,
    /// A grant.
    Grant,
}

/// A call stream input held in the reorder buffer.
struct PendingInput {
    /// Wideband sample index the input belongs to.
    sample_index: u64,
    /// The held input.
    input: CallInput,
}

impl PendingInput {
    /// Release order: by sample index, then class, then frequency. Sorts
    /// are stable, so inputs that tie keep their arrival order.
    fn order_key(&self) -> (u64, InputClass, Frequency) {
        let class = match self.input {
            CallInput::Voice(_) => InputClass::Voice,
            CallInput::Expired(_) => InputClass::Expired,
            CallInput::Grant(_) => InputClass::Grant,
        };
        (self.sample_index, class, self.input.frequency())
    }
}

impl VoiceChannel {
    /// Skip `count` wideband samples lost to dropped batches: advance the
    /// NCO to keep its phase coherent and clear the decimation filters so
    /// stale samples don't convolve with post-gap samples. With the
    /// channelizer there is neither: its taps run on regardless.
    fn skip_samples(&mut self, count: u64) {
        if let Some(nco) = &mut self.nco {
            nco.advance(count);
        }
        self.pipeline.reset_filters();
    }

    /// Run one batch through the pipeline and send each decoded event,
    /// tagged with the wideband sample that completed it.
    fn process_batch(
        &mut self,
        batch: &IqBatch,
        sender: &crossbeam_channel::Sender<VoiceThreadMessage>,
    ) {
        for (offset, &sample) in batch.samples.iter().enumerate() {
            let shifted = match &mut self.nco {
                Some(nco) => nco.shift(sample),
                None => sample,
            };
            if let Some(event) = self.pipeline.process_sample(shifted) {
                let sample_index = batch.sample_index(offset);
                let event = self.with_context(event, sample_index);
                let _ = sender.send(VoiceThreadMessage::Event {
                    sample_index,
                    event,
                });
            }
        }
    }

    /// Attach call context, quality, and decoded audio once carrier is
    /// acquired, to a pipeline event completed at wideband sample
    /// `sample_index`.
    fn with_context(&mut self, event: ReceiverEvent, sample_index: u64) -> VoiceChannelEvent {
        // Mark carrier acquired on first valid NID decode.
        if let ReceiverEvent::Nid(nid) = &event
            && nid.integrity_ok
            && !self.carrier_acquired
        {
            self.carrier_acquired = true;
            tracing::debug!(
                frequency = %self.frequency,
                "carrier acquired, audio output enabled"
            );
        }
        let audio = if self.carrier_acquired {
            self.decode_audio(&event)
        } else {
            None
        };
        let quality = self
            .quality
            .observe(&event, sample_index)
            .map(|quality| EventQuality {
                symbols: self.pipeline.take_symbol_quality(),
                ..quality
            });
        VoiceChannelEvent {
            frequency: self.frequency,
            talkgroup: self.talkgroup,
            source: self.source,
            nac: self.pipeline.current_nac(),
            event,
            audio,
            quality,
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

/// Send `handle`'s thread its IF of `channelizer`'s latest block as batch
/// `sequence`. Does nothing for a thread without a tap (per-channel DDC).
fn send_block(
    channelizer: &Channelizer,
    handle: &mut VoiceThreadHandle,
    sequence: u64,
    delivery: IqDelivery,
) {
    let Some(tap) = &mut handle.tap else {
        return;
    };
    let mut samples = Vec::with_capacity(channelizer.if_samples_per_block());
    tap.extract(channelizer, &mut samples);
    // IF sample m is the filter output at input sample (from 0)
    // block_start + m·D, which is sample count block_start + m·D + 1.
    let batch = IqBatch {
        sequence,
        first_sample: channelizer.block_start() + 1,
        stride: channelizer.decimation() as u64,
        samples: samples.into(),
    };
    handle.send(batch, delivery);
}

/// Wideband samples lost to dropped batches just before `batch`, given
/// the sample the previous batch ended at (`expected`, its
/// [`IqBatch::end_sample`]; `None` before the first batch).
fn skipped_before(expected: Option<u64>, batch: &IqBatch) -> u64 {
    expected.map_or(0, |expected| batch.first_sample.saturating_sub(expected))
}

/// Voice thread entry point.
///
/// Receives IQ batches from the manager thread, runs the DSP pipeline
/// (NCO shift and decimation with the DDC, then demod and decode), and
/// sends decoded events back to
/// the manager, followed by a [`VoiceThreadMessage::BatchDone`] per batch.
///
/// Every queued batch is processed, starting with the first: the batches
/// queued before the thread is scheduled are the start of the call (HDU
/// and first LDU1), not stale data.
fn voice_thread_main(
    mut channel: VoiceChannel,
    iq_receiver: crossbeam_channel::Receiver<IqBatch>,
    message_sender: crossbeam_channel::Sender<VoiceThreadMessage>,
) {
    let mut next_sample: Option<u64> = None;
    let mut total_skipped: u64 = 0;

    while let Ok(batch) = iq_receiver.recv() {
        // A gap means the manager dropped batches for this thread.
        let skipped = skipped_before(next_sample, &batch);
        if skipped > 0 {
            channel.skip_samples(skipped);
            total_skipped += skipped;
            tracing::debug!(
                frequency = %channel.frequency,
                skipped_samples = skipped,
                total_skipped,
                "dropped IQ batches, advanced NCO phase and reset filters"
            );
        }
        next_sample = Some(batch.end_sample());

        channel.process_batch(&batch, &message_sender);
        let _ = message_sender.send(VoiceThreadMessage::BatchDone {
            frequency: channel.frequency,
            sequence: batch.sequence,
            last_sample: batch.last_sample(),
        });
    }
    // iq_receiver disconnected — sender was dropped, thread exits cleanly.
    let _ = message_sender.send(VoiceThreadMessage::IdlePower {
        frequency: channel.frequency,
        idle_power: channel.pipeline.idle_power(),
    });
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
    /// Call timeout in seconds: a channel is torn down once this long has
    /// passed with neither a grant update nor voice activity on it.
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
    /// The source's analog passband: with the sample rate, it bounds the
    /// band voice channels are spawned in (#168).
    pub passband: Passband,
}

/// Manages voice channel pipelines for wideband trunking.
///
/// Receives grant events from the control channel and manages the
/// lifecycle of voice channel decode pipelines. Feed wideband IQ
/// samples via [`process_sample`] to decode all active voice channels.
pub struct ChannelManager {
    center_frequency_hz: f64,
    sample_rate: f64,
    /// The offsets from the centre a voice channel may be spawned at.
    usable_band: UsableBand,
    /// Frequencies granted outside the usable band, each logged once.
    out_of_band: BTreeSet<Frequency>,
    /// See [`ChannelManager::out_of_band_grants`].
    out_of_band_grants: u64,
    /// Timeout in samples (converted from seconds).
    call_timeout_samples: u64,
    /// Carrier acquisition timeout in samples.
    acquisition_timeout_samples: u64,
    /// Active voice channel threads keyed by receive frequency.
    active_channels: HashMap<Frequency, VoiceThreadHandle>,
    /// Pipeline configuration for new voice channels.
    pipeline_config: PipelineConfig,
    /// Whether to decode IMBE voice frames into audio.
    decode_audio: bool,
    /// Global sample counter.
    sample_count: u64,
    /// The receiver's LO error measured on the control channel (#162):
    /// every new voice channel's NCO corrects it.
    lo_error: Option<LoError>,
    /// The voice channel cap and the calls it refused.
    capacity: Capacity,
    /// Channels expired due to call timeout (carrier was acquired).
    expired_timeout: u64,
    /// Channels expired due to no carrier acquisition within
    /// [`ACQUISITION_TIMEOUT_SECONDS`].
    expired_no_carrier: u64,
    /// Receiver for messages from all voice threads.
    message_receiver: crossbeam_channel::Receiver<VoiceThreadMessage>,
    /// Sender cloned into each voice thread.
    message_sender: crossbeam_channel::Sender<VoiceThreadMessage>,
    /// The reorder buffer: call stream inputs not yet released.
    pending: Vec<PendingInput>,
    /// Watermark of the last release: every input at or before this
    /// wideband sample has been released.
    released_through: u64,
    /// Voice events dropped because they arrived after the watermark had
    /// passed their sample.
    late_voice_events: u64,
    /// Wideband sample index of the last sample flushed to voice threads.
    flushed_through: u64,
    /// How the wideband samples reach the voice threads.
    feed: Feed,
    /// Monotonic batch sequence number.
    batch_sequence: u64,
    /// Whether to wait for or drop batches for lagging voice threads.
    iq_delivery: IqDelivery,
    /// IQ batches dropped for voice threads that have since been stopped.
    dropped_iq_batches: u64,
    /// Threads of expired channels, not yet joined, keyed by their
    /// channel's frequency ([`IqDelivery::DropWhenLagging`] only).
    stopping_threads: Vec<(Frequency, thread::JoinHandle<()>)>,
    /// Idle power reported by exited voice threads, per frequency.
    idle_power: BTreeMap<Frequency, PowerMeter>,
}

/// How the manager gets the wideband samples to its voice threads.
enum Feed {
    /// The FFT channelizer every channel takes its IF from (#145): each
    /// thread is sent its IF of every block.
    Channelizer {
        channelizer: Channelizer,
        /// Whether the last sample fed completed a block.
        block_completed: bool,
    },
    /// The per-channel DDC: every thread is sent the wideband samples, in
    /// batches of [`IQ_BATCH_SIZE`].
    Ddc {
        /// Samples not yet sent.
        batch: Vec<Complex<f32>>,
        /// Wideband sample index of the first sample in `batch`.
        first_sample: u64,
    },
}

/// Seconds of signal between warnings about calls dropped at the voice
/// channel cap; drops in between are counted into the next warning.
const DROP_WARNING_INTERVAL_SECONDS: f64 = 10.0;

/// A call not decoded because the voice channel cap was reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DroppedCall {
    /// Receive frequency of the refused voice channel.
    pub frequency: Frequency,
    /// Talkgroup of the refused grant.
    pub talkgroup: TalkgroupId,
    /// Voice channels active when the grant was refused.
    pub active_channels: usize,
}

/// A call refused at the cap, remembered so the grant updates it keeps
/// getting are not counted as new calls.
#[derive(Debug, Clone, Copy)]
struct DeniedCall {
    talkgroup: TalkgroupId,
    /// Wideband sample of its last grant.
    last_grant_sample: u64,
}

/// The voice channel cap and its accounting (#142).
///
/// A refused call is counted once: a grant on a frequency with no refused
/// call, or for another talkgroup than the one refused there, is a new
/// dropped call; any other is a refresh. A refused call is forgotten once
/// it gets no grant for the call timeout (as an active channel would
/// expire), or when its channel is activated after all; it stays counted,
/// since its start was lost.
#[derive(Debug)]
struct Capacity {
    /// Maximum simultaneous voice channels (`None` = unlimited).
    max_channels: Option<usize>,
    /// Refused calls still being granted, by frequency.
    denied: HashMap<Frequency, DeniedCall>,
    /// Dropped calls not yet handed over by
    /// [`ChannelManager::drain_dropped_calls`].
    unreported: Vec<DroppedCall>,
    /// See [`ChannelManager::dropped_calls`].
    dropped_calls: u64,
    /// See [`ChannelManager::dropped_grants`].
    dropped_grants: u64,
    /// Most of active channels plus refused calls at any one time.
    peak_demand: usize,
    warnings: DropWarnings,
}

impl Capacity {
    fn new(max_channels: Option<usize>, warning_interval_samples: u64) -> Self {
        Self {
            max_channels,
            denied: HashMap::new(),
            unreported: Vec::new(),
            dropped_calls: 0,
            dropped_grants: 0,
            peak_demand: 0,
            warnings: DropWarnings::new(warning_interval_samples),
        }
    }

    /// Whether a new channel would exceed the cap with `active` running.
    fn is_full(&self, active: usize) -> bool {
        self.max_channels.is_some_and(|max| active >= max)
    }

    /// Record a grant refused at wideband sample `sample` with `active`
    /// channels running, and warn (rate limited) if it starts a new call.
    fn deny(&mut self, frequency: Frequency, talkgroup: TalkgroupId, active: usize, sample: u64) {
        self.dropped_grants += 1;
        let refused = DeniedCall {
            talkgroup,
            last_grant_sample: sample,
        };
        let previous = self.denied.insert(frequency, refused);
        self.note_demand(active);
        if previous.is_some_and(|call| call.talkgroup == talkgroup) {
            return;
        }
        self.dropped_calls += 1;
        self.unreported.push(DroppedCall {
            frequency,
            talkgroup,
            active_channels: active,
        });
        if let Some(suppressed) = self.warnings.note(sample) {
            tracing::warn!(
                frequency = %frequency,
                talkgroup = %talkgroup,
                active,
                "call not decoded: voice channel cap (--max-voices {}) reached \
                 (+{suppressed} more since last warning)",
                self.max_channels.unwrap_or_default(),
            );
        }
    }

    /// Record that the channel at `frequency` was activated, leaving
    /// `active` channels running.
    fn admit(&mut self, frequency: Frequency, active: usize) {
        self.denied.remove(&frequency);
        self.note_demand(active);
    }

    /// Forget refused calls with no grant in the last `call_timeout`
    /// samples before wideband sample `now`.
    fn expire(&mut self, now: u64, call_timeout: u64) {
        self.denied
            .retain(|_, call| now.saturating_sub(call.last_grant_sample) <= call_timeout);
    }

    /// Raise the peak demand to `active` channels plus refused calls.
    fn note_demand(&mut self, active: usize) {
        self.peak_demand = self.peak_demand.max(active + self.denied.len());
    }
}

/// Rate limit for dropped-call warnings: at most one per interval of
/// signal, timed in wideband samples so the log is deterministic.
#[derive(Debug)]
struct DropWarnings {
    interval_samples: u64,
    last_warning_sample: Option<u64>,
    /// Drops noted since the last warning without one of their own.
    suppressed: u64,
}

impl DropWarnings {
    fn new(interval_samples: u64) -> Self {
        Self {
            interval_samples,
            last_warning_sample: None,
            suppressed: 0,
        }
    }

    /// Note a dropped call at wideband sample `sample`. Returns, when a
    /// warning is due, the number of drops noted since the last warning.
    fn note(&mut self, sample: u64) -> Option<u64> {
        let due = self
            .last_warning_sample
            .is_none_or(|last| sample.saturating_sub(last) >= self.interval_samples);
        if !due {
            self.suppressed += 1;
            return None;
        }
        self.last_warning_sample = Some(sample);
        Some(std::mem::take(&mut self.suppressed))
    }
}

/// Seconds after a grant within which a new voice channel must decode an
/// integrity-OK NID, or be torn down as having no carrier.
const ACQUISITION_TIMEOUT_SECONDS: f64 = 1.0;

impl ChannelManager {
    /// A channel manager whose voice channels each run their own NCO and
    /// decimation cascade on the wideband samples: the per-channel DDC
    /// used before #145, kept for A/B comparison.
    pub fn new(config: ChannelManagerConfig) -> Self {
        let sample_rate = config.sample_rate as f64;
        let timeout_samples = (config.call_timeout_seconds * sample_rate) as u64;
        // Unbounded, so a voice thread never blocks on it and a blocking
        // IQ send from the manager cannot deadlock.
        let (message_sender, message_receiver) = crossbeam_channel::unbounded();

        Self {
            center_frequency_hz: config.center_frequency.hz() as f64,
            sample_rate,
            usable_band: UsableBand::new(config.sample_rate, config.passband),
            out_of_band: BTreeSet::new(),
            out_of_band_grants: 0,
            call_timeout_samples: timeout_samples,
            acquisition_timeout_samples: (ACQUISITION_TIMEOUT_SECONDS * sample_rate) as u64,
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
            lo_error: None,
            capacity: Capacity::new(
                config.max_channels,
                (DROP_WARNING_INTERVAL_SECONDS * sample_rate) as u64,
            ),
            expired_timeout: 0,
            expired_no_carrier: 0,
            message_receiver,
            message_sender,
            pending: Vec::new(),
            released_through: 0,
            late_voice_events: 0,
            flushed_through: 0,
            feed: Feed::Ddc {
                batch: Vec::with_capacity(IQ_BATCH_SIZE),
                first_sample: 0,
            },
            batch_sequence: 0,
            iq_delivery: config.iq_delivery,
            dropped_iq_batches: 0,
            stopping_threads: Vec::new(),
            idle_power: BTreeMap::new(),
        }
    }

    /// A channel manager whose voice channels reach their IF through
    /// `front_end`: with the channelizer (#145), built here for the
    /// configured sample rate with the production decimation filter, or
    /// with the per-channel DDC ([`ChannelManager::new`]). With the
    /// channelizer the control channel takes its IF from it too (see
    /// [`completed_block`](Self::completed_block)). Fails when the sample
    /// rate is not a multiple of the 24 kHz IF.
    pub fn with_front_end(
        config: ChannelManagerConfig,
        front_end: FrontEnd,
    ) -> Result<Self, DecimationError> {
        let sample_rate = config.sample_rate;
        let mut manager = Self::new(config);
        if front_end == FrontEnd::Channelizer {
            let decimation = ReceiverParams::production().decimation;
            manager.feed = Feed::Channelizer {
                channelizer: Channelizer::new(sample_rate, &decimation)?,
                block_completed: false,
            };
        }
        Ok(manager)
    }

    /// The channelizer, when the sample just fed completed a block: the
    /// control channel's tap extracts its IF from it.
    pub fn completed_block(&self) -> Option<&Channelizer> {
        match &self.feed {
            Feed::Channelizer {
                channelizer,
                block_completed: true,
            } => Some(channelizer),
            _ => None,
        }
    }

    /// The channelizer channels take their IF from; `None` with the
    /// per-channel DDC.
    pub fn channelizer(&self) -> Option<&Channelizer> {
        match &self.feed {
            Feed::Channelizer { channelizer, .. } => Some(channelizer),
            Feed::Ddc { .. } => None,
        }
    }

    /// How the voice channels reach their IF.
    fn front_end(&self) -> FrontEnd {
        match self.feed {
            Feed::Channelizer { .. } => FrontEnd::Channelizer,
            Feed::Ddc { .. } => FrontEnd::Ddc,
        }
    }

    /// Spawn or refresh the voice channels of resolved grants (see
    /// [`voice_grants`](crate::call_stream::voice_grants)), and pass each
    /// grant whose channel has a running pipeline on to the call stream.
    ///
    /// A grant whose frequency is within the capture bandwidth gets a
    /// voice channel pipeline, or refreshes the existing one. Only a
    /// running pipeline can produce voice or expire, so a call for any
    /// other grant (out of band, over the cap) would never end.
    ///
    /// Returns the grants the call stream may apply now: those at or
    /// before the release watermark, which is the current sample right
    /// after a [`ChannelManager::sync`] with [`IqDelivery::Lossless`]. The
    /// rest are held and released as [`CallInput::Grant`] after the voice
    /// events of earlier samples.
    pub fn handle_grants(&mut self, grants: &[VoiceGrant]) -> Vec<VoiceGrant> {
        let mut ready = Vec::new();
        for grant in grants {
            self.activate_channel(grant.frequency, grant.talkgroup, grant.source);
            if !self.is_channel_active(grant.frequency) {
                continue;
            }
            if self.sample_count <= self.released_through {
                ready.push(*grant);
            } else {
                self.pending.push(PendingInput {
                    sample_index: self.sample_count,
                    input: CallInput::Grant(*grant),
                });
            }
        }
        ready
    }

    /// Feed one wideband IQ sample to all active voice channel threads.
    ///
    /// With the channelizer the sample goes into its block, and when the
    /// block is complete each voice thread is sent its IF of it. With the
    /// per-channel DDC samples are batched and fanned out to each voice
    /// thread. Every
    /// [`SYNC_INTERVAL_SAMPLES`] samples the manager syncs (see
    /// [`ChannelManager::sync`]) and expires timed-out channels. Call
    /// stream inputs are appended to `inputs` in sample order: only at
    /// sync points with [`IqDelivery::Lossless`]; with
    /// [`IqDelivery::DropWhenLagging`] also after each IQ batch, up to
    /// the watermark (see the module documentation).
    ///
    /// With [`IqDelivery::Lossless`], the final events of a voice thread
    /// stopped by expiry are released just before its
    /// [`CallInput::Expired`]. With [`IqDelivery::DropWhenLagging`] expiry
    /// does not wait for the thread, so its final events may be released
    /// later, or dropped as late or because a new channel has started on
    /// the frequency meanwhile.
    pub fn process_sample(&mut self, sample: Complex<f32>, inputs: &mut Vec<CallInput>) {
        self.sample_count += 1;
        let batch_sent = self.feed_sample(sample);

        if self.sample_count.is_multiple_of(SYNC_INTERVAL_SAMPLES) {
            self.catch_up();
            self.expire_channels();
            // A stopped thread may have sent events after catching up.
            self.receive_available();
            self.release_ready(inputs);
        } else if batch_sent && self.iq_delivery == IqDelivery::DropWhenLagging {
            self.receive_available();
            self.release_ready(inputs);
        }
    }

    /// Add the sample just counted to the feed, and send the voice
    /// threads a batch if that completes one: a channelizer block, or a
    /// full batch of wideband samples. Returns whether it did.
    fn feed_sample(&mut self, sample: Complex<f32>) -> bool {
        match &mut self.feed {
            Feed::Channelizer {
                channelizer,
                block_completed,
            } => {
                *block_completed = channelizer.push(sample);
                if !*block_completed {
                    return false;
                }
                self.deliver_block();
            }
            Feed::Ddc {
                batch,
                first_sample,
            } => {
                if batch.is_empty() {
                    *first_sample = self.sample_count;
                }
                batch.push(sample);
                if batch.len() < IQ_BATCH_SIZE {
                    return false;
                }
                self.flush_iq_batch();
            }
        }
        true
    }

    /// Bring voice threads up to the current sample and release call
    /// stream inputs in sample order.
    ///
    /// Call before acting on a control channel input (such as a grant),
    /// so that voice events from earlier samples are handled first. With
    /// [`IqDelivery::Lossless`] this blocks until every voice thread has
    /// processed every sample fed so far, and releases every input. With
    /// [`IqDelivery::DropWhenLagging`] it releases inputs up to the
    /// watermark.
    pub fn sync(&mut self, inputs: &mut Vec<CallInput>) {
        self.catch_up();
        self.release_ready(inputs);
    }

    /// Flush the IQ batch, wait for voice threads to process it with
    /// [`IqDelivery::Lossless`], and take every message they have sent.
    fn catch_up(&mut self) {
        self.flush_iq_batch();
        if self.iq_delivery == IqDelivery::Lossless {
            self.wait_for_voice_threads();
        }
        self.receive_available();
    }

    /// Stop every voice thread, wait for it and for the threads of expired
    /// channels to exit, and release the events they produced from the
    /// samples already fed, in sample order. Call at end of input.
    ///
    /// Channels stopped here are not reported as [`CallInput::Expired`].
    pub fn finish(&mut self, inputs: &mut Vec<CallInput>) {
        self.flush_iq_batch();
        // Expired threads first, while the channels that replaced them are
        // still active, so their late events are dropped (see
        // `accept_message`).
        self.join_stopping_threads();
        self.receive_available();
        let mut frequencies: Vec<Frequency> = self.active_channels.keys().copied().collect();
        frequencies.sort_unstable();
        for frequency in frequencies {
            if let Some(handle) = self.active_channels.remove(&frequency) {
                self.stop_channel(handle);
            }
        }
        self.join_stopping_threads();
        self.receive_available();
        self.release_ready(inputs);
    }

    /// Wait for every stopped voice thread to exit.
    fn join_stopping_threads(&mut self) {
        for (frequency, join_handle) in self.stopping_threads.drain(..) {
            join_voice_thread(frequency, join_handle);
        }
    }

    /// Check whether a voice channel pipeline is running at a frequency.
    pub fn is_channel_active(&self, frequency: Frequency) -> bool {
        self.active_channels.contains_key(&frequency)
    }

    /// Flush the accumulated IQ batch to all voice threads (per-channel
    /// DDC; the channelizer sends each block as it completes).
    ///
    /// Converts the batch buffer to an `Arc` slice and sends a clone to
    /// each voice thread. This amortizes crossbeam channel overhead across
    /// up to `IQ_BATCH_SIZE` samples per send.
    fn flush_iq_batch(&mut self) {
        let Feed::Ddc {
            batch,
            first_sample,
        } = &mut self.feed
        else {
            return;
        };
        if batch.is_empty() {
            return;
        }

        let samples: Arc<[Complex<f32>]> = Arc::from(batch.as_slice());
        batch.clear();
        let first_sample = *first_sample;
        let sequence = self.batch_sequence;
        self.batch_sequence += 1;
        // The batch always ends at the latest sample fed.
        self.flushed_through = self.sample_count;

        for handle in self.active_channels.values_mut() {
            let batch = IqBatch {
                sequence,
                first_sample,
                stride: 1,
                samples: Arc::clone(&samples),
            };
            handle.send(batch, self.iq_delivery);
        }
    }

    /// Send every voice thread its IF of the channelizer block just
    /// completed, which ends at the current sample.
    fn deliver_block(&mut self) {
        let Feed::Channelizer { channelizer, .. } = &self.feed else {
            return;
        };
        let sequence = self.batch_sequence;
        self.batch_sequence += 1;
        self.flushed_through = self.sample_count;
        for handle in self.active_channels.values_mut() {
            send_block(channelizer, handle, sequence, self.iq_delivery);
        }
    }

    /// Batches a voice thread's queue holds: with the channelizer, as many
    /// blocks as cover [`REORDER_WINDOW_SAMPLES`], so a delivered batch
    /// waits at most that long either way.
    fn iq_channel_capacity(&self) -> usize {
        match self.channelizer() {
            Some(channelizer) => {
                let block = channelizer.samples_per_block() as u64;
                REORDER_WINDOW_SAMPLES.div_ceil(block) as usize
            }
            None => IQ_CHANNEL_CAPACITY,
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
            } => self.accept_event(sample_index, event),
            VoiceThreadMessage::IdlePower {
                frequency,
                idle_power,
            } => self
                .idle_power
                .entry(frequency)
                .or_default()
                .merge(&idle_power),
            VoiceThreadMessage::BatchDone {
                frequency,
                sequence,
                last_sample,
            } => {
                if let Some(handle) = self.active_channels.get_mut(&frequency) {
                    handle.last_processed_sequence = Some(sequence);
                    handle.processed_through = last_sample;
                }
            }
        }
    }

    /// Note a voice event's activity and hold it for release.
    ///
    /// An event from before the spawn sample of the channel now active on
    /// its frequency is dropped. It comes from an expired thread on that
    /// frequency that has not exited yet ([`IqDelivery::DropWhenLagging`]),
    /// and would otherwise be counted against the new channel's call,
    /// after events already released. The new thread cannot produce such
    /// an event as long as its first batch starts less than one event's
    /// worth of signal before the spawn sample: a DDC batch starts at it,
    /// and a channelizer channel's first block (the one its grant was
    /// decoded in) ends at it, and a block (5 ms at most) is shorter than
    /// the frame sync and NID before a pipeline's first event (11.7 ms;
    /// `a_block_is_shorter_than_a_channels_first_event`).
    ///
    /// An event at or before the last release watermark is late: inputs
    /// after it have already been released. It still counts as channel
    /// activity, but is dropped and counted in
    /// [`ChannelManager::late_voice_events`].
    fn accept_event(&mut self, sample_index: u64, event: VoiceChannelEvent) {
        if let Some(handle) = self.active_channels.get_mut(&event.frequency) {
            if sample_index < handle.spawn_sample {
                tracing::debug!(
                    frequency = %event.frequency,
                    sample_index,
                    spawn_sample = handle.spawn_sample,
                    "dropped a late event from an expired voice thread"
                );
                return;
            }
            handle.note_event(sample_index, &event.event);
        }
        if sample_index <= self.released_through {
            self.late_voice_events += 1;
            tracing::debug!(
                frequency = %event.frequency,
                sample_index,
                released_through = self.released_through,
                "dropped a voice event that arrived after its release"
            );
            return;
        }
        self.pending.push(PendingInput {
            sample_index,
            input: CallInput::Voice(event),
        });
    }

    /// The latest wideband sample through which every voice thread has
    /// sent its events, or the current sample with no voice threads.
    ///
    /// A thread lagging by more than [`REORDER_WINDOW_SAMPLES`] no longer
    /// holds the watermark back. The watermark never moves backwards.
    fn watermark(&self) -> u64 {
        let slowest = self
            .active_channels
            .values()
            .map(|handle| handle.reported_through(self.flushed_through))
            .min()
            .unwrap_or(self.sample_count);
        let floor = self.sample_count.saturating_sub(REORDER_WINDOW_SAMPLES);
        slowest.max(floor).max(self.released_through)
    }

    /// Append every held input at or before the watermark to `inputs`,
    /// ordered by [`PendingInput::order_key`]. Later inputs stay held.
    fn release_ready(&mut self, inputs: &mut Vec<CallInput>) {
        self.released_through = self.watermark();
        if self.pending.is_empty() {
            return;
        }
        let released_through = self.released_through;
        let mut ready: Vec<PendingInput> = self
            .pending
            .extract_if(.., |pending| pending.sample_index <= released_through)
            .collect();
        ready.sort_by_key(PendingInput::order_key);
        inputs.extend(ready.into_iter().map(|pending| pending.input));
    }

    /// Voice events dropped because they arrived after the release
    /// watermark had passed their sample.
    ///
    /// Always zero with [`IqDelivery::Lossless`].
    pub fn late_voice_events(&self) -> u64 {
        self.late_voice_events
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

    /// Channels expired due to no carrier acquisition within
    /// [`ACQUISITION_TIMEOUT_SECONDS`].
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

    /// Calls not decoded because the voice channel cap was reached: each
    /// call is counted once, however many grants it gets.
    ///
    /// Always zero without a cap.
    pub fn dropped_calls(&self) -> u64 {
        self.capacity.dropped_calls
    }

    /// Grants refused because the voice channel cap was reached, grant
    /// updates of already refused calls included.
    ///
    /// Always zero without a cap.
    pub fn dropped_grants(&self) -> u64 {
        self.capacity.dropped_grants
    }

    /// Grants not followed because their channel lies outside the usable
    /// band, grant updates included.
    pub fn out_of_band_grants(&self) -> u64 {
        self.out_of_band_grants
    }

    /// Most voice channels wanted at once: active channels plus calls
    /// refused at the cap and still being granted. The cap that would
    /// have dropped nothing.
    pub fn peak_demand(&self) -> usize {
        self.capacity.peak_demand
    }

    /// Power each voice channel measured while idle (see
    /// [`ChannelPipeline::idle_power`]), summed over the threads that have
    /// exited; every thread has after [`ChannelManager::finish`].
    pub fn idle_power(&self) -> &BTreeMap<Frequency, PowerMeter> {
        &self.idle_power
    }

    /// Hand over the calls dropped at the cap since the last call, in
    /// the order their grants arrived.
    pub fn drain_dropped_calls(&mut self) -> std::vec::Drain<'_, DroppedCall> {
        self.capacity.unreported.drain(..)
    }

    /// Set the receiver's LO error, as measured on the control channel
    /// (#162). Voice channels activated from now on are tuned to their
    /// nominal frequency plus the error's offset there, so they start on
    /// frequency from their first sample; channels already running keep
    /// their own AFC.
    pub fn set_lo_error(&mut self, lo_error: LoError) {
        self.lo_error = Some(lo_error);
    }

    /// The LO error new voice channels are corrected for, if known.
    pub fn lo_error(&self) -> Option<LoError> {
        self.lo_error
    }

    /// The NCO offset that brings the voice channel at `frequency` to
    /// 0 Hz, in hertz: its distance from the centre, plus the LO error's
    /// offset at that frequency when the error is known.
    fn channel_offset_hz(&self, frequency: Frequency) -> f64 {
        let nominal = frequency.hz() as f64 - self.center_frequency_hz;
        nominal + self.lo_error.map_or(0.0, |lo| lo.offset_hz(frequency))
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
    ///
    /// `source` refreshes an existing channel's source only when known.
    fn activate_channel(
        &mut self,
        frequency: Frequency,
        talkgroup: TalkgroupId,
        source: Option<SourceId>,
    ) {
        if !self.is_in_band(frequency) {
            self.note_out_of_band(frequency);
            return;
        }

        if let Some(handle) = self.active_channels.get_mut(&frequency) {
            // Refresh existing channel: update talkgroup, source (if
            // known), and timeout.
            handle.talkgroup = talkgroup;
            if let Some(source) = source {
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
        let active = self.active_channels.len();
        if self.capacity.is_full(active) {
            self.capacity
                .deny(frequency, talkgroup, active, self.sample_count);
            return;
        }

        // New channel: tune it and create its pipeline.
        let source = source.unwrap_or(SourceId::UNKNOWN);
        let offset_hz = self.channel_offset_hz(frequency);
        let tap = self.channelizer().map(|c| c.tap(offset_hz));
        let nco = tap.is_none().then(|| Nco::new(offset_hz, self.sample_rate));
        let pipeline = match self.new_voice_pipeline(frequency) {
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
            carrier_acquired: false,
            quality: VoiceQualityTap::new(self.pipeline_config.sample_rate),
        };

        let (iq_sender, iq_receiver) = crossbeam_channel::bounded(self.iq_channel_capacity());
        let message_sender = self.message_sender.clone();

        let join_handle = thread::Builder::new()
            .name(format!("voice-{}", frequency))
            .spawn(move || {
                voice_thread_main(channel, iq_receiver, message_sender);
            })
            .expect("failed to spawn voice thread");

        tracing::info!(
            frequency = %frequency,
            talkgroup = %talkgroup,
            source = %source,
            offset_hz = offset_hz,
            lo_ppm = self.lo_error.map(LoError::ppm),
            "activated voice channel (thread)"
        );

        let mut handle = VoiceThreadHandle {
            iq_sender,
            tap,
            join_handle: Some(join_handle),
            locked_nac: None,
            frequency,
            talkgroup,
            source,
            spawn_sample: self.sample_count,
            last_grant_sample: self.sample_count,
            last_activity_sample: self.sample_count,
            last_sent_sequence: None,
            last_processed_sequence: None,
            processed_through: self.sample_count,
            dropped_batches: 0,
            max_queue_depth: 0,
        };
        // The grant was decoded from the channelizer block just completed:
        // start the channel with that block, as the per-channel DDC started
        // at the grant, rather than a block (up to 5 ms) later.
        if let Some(channelizer) = self.channelizer().filter(|c| c.has_block()) {
            let sequence = self.batch_sequence.saturating_sub(1);
            send_block(channelizer, &mut handle, sequence, self.iq_delivery);
        }
        self.active_channels.insert(frequency, handle);
        self.capacity.admit(frequency, self.active_channels.len());
    }

    /// Build the decode pipeline for the voice channel at `frequency`.
    ///
    /// With the LO error known, the channel's NCO corrects it (see
    /// [`channel_offset_hz`](Self::channel_offset_hz)), so the pipeline
    /// is seeded on frequency: no coarse acquisition, and its Costas loop
    /// starts at the centre of the right quadrant's basin, where a loop
    /// left with the LO error could lock 90 degrees off (#116, #162). Its
    /// timing loop is centred on the sample clock error the same reference
    /// implies (#163).
    fn new_voice_pipeline(&self, frequency: Frequency) -> Result<ChannelPipeline, DecimationError> {
        let mut pipeline = ChannelPipeline::for_front_end(self.pipeline_config, self.front_end())?;
        pipeline.set_voice_frequency(frequency);
        if let Some(lo_error) = self.lo_error {
            pipeline.seed_lo_error(lo_error);
        }
        Ok(pipeline)
    }

    /// Whether the whole channel at `frequency` lies inside the usable
    /// band: the source's passband and the Nyquist band, less their
    /// guards (see [`UsableBand`]). The offset tested is the one the
    /// channel is tuned to, the LO error included when it is known.
    pub fn is_in_band(&self, frequency: Frequency) -> bool {
        self.usable_band.contains(self.channel_offset_hz(frequency))
    }

    /// Count a grant outside the usable band, and log its frequency the
    /// first time it is granted.
    fn note_out_of_band(&mut self, frequency: Frequency) {
        self.out_of_band_grants += 1;
        if self.out_of_band.insert(frequency) {
            tracing::info!(
                frequency = %frequency,
                offset_hz = frequency.hz() as f64 - self.center_frequency_hz,
                max_offset_hz = self.usable_band.max_offset_hz(),
                "voice channel outside the usable band; its grants are skipped"
            );
        }
    }

    /// Remove channels whose call is over (no grant update and no voice
    /// activity within the call timeout), or that failed to acquire
    /// carrier within [`ACQUISITION_TIMEOUT_SECONDS`] of the last grant.
    ///
    /// Expired channels have their IQ sender dropped, which causes the
    /// voice thread to exit once it has processed its queued batches (see
    /// [`ChannelManager::stop_channel`] for when it is joined). Each
    /// expiry is held for release as a [`CallInput::Expired`] at the
    /// current sample. Channels are torn down in frequency order so the
    /// order of their reports is stable. Calls refused at the cap are
    /// forgotten by the same call timeout.
    fn expire_channels(&mut self) {
        self.join_exited_threads();
        self.capacity
            .expire(self.sample_count, self.call_timeout_samples);
        let mut to_remove: Vec<(Frequency, Expiry)> = self
            .active_channels
            .values()
            .filter_map(|handle| {
                let expiry = handle.expiry(
                    self.sample_count,
                    self.call_timeout_samples,
                    self.acquisition_timeout_samples,
                )?;
                Some((handle.frequency, expiry))
            })
            .collect();

        to_remove.sort_unstable();
        for (frequency, expiry) in to_remove {
            if let Some(handle) = self.active_channels.remove(&frequency) {
                tracing::info!(
                    frequency = %frequency,
                    talkgroup = %handle.talkgroup,
                    reason = ?expiry,
                    "voice channel expired"
                );
                self.stop_channel(handle);
                match expiry {
                    Expiry::Timeout => self.expired_timeout += 1,
                    Expiry::NoCarrier => self.expired_no_carrier += 1,
                }
                self.pending.push(PendingInput {
                    sample_index: self.sample_count,
                    input: CallInput::Expired(frequency),
                });
            }
        }
    }

    /// Stop a removed channel's voice thread.
    ///
    /// With [`IqDelivery::Lossless`] the thread is joined at once, so its
    /// final events are available to the caller. With
    /// [`IqDelivery::DropWhenLagging`] the caller (the radio thread) must
    /// not wait for a thread that may be working off a full queue, so the
    /// thread is kept for [`ChannelManager::join_exited_threads`] or
    /// [`ChannelManager::finish`] to join.
    fn stop_channel(&mut self, handle: VoiceThreadHandle) {
        let frequency = handle.frequency;
        let (dropped_batches, join_handle) = release_voice_thread(handle);
        self.dropped_iq_batches += dropped_batches;
        let Some(join_handle) = join_handle else {
            return;
        };
        match self.iq_delivery {
            IqDelivery::Lossless => join_voice_thread(frequency, join_handle),
            IqDelivery::DropWhenLagging => self.stopping_threads.push((frequency, join_handle)),
        }
    }

    /// Join the threads of expired channels that have already exited, so
    /// their resources are freed without waiting.
    fn join_exited_threads(&mut self) {
        let (exited, running) = std::mem::take(&mut self.stopping_threads)
            .into_iter()
            .partition(|(_, join_handle)| join_handle.is_finished());
        self.stopping_threads = running;
        for (frequency, join_handle) in exited {
            join_voice_thread(frequency, join_handle);
        }
    }
}

/// Drop a voice thread's IQ sender and log its IQ delivery metrics.
///
/// Dropping the IQ sender makes the thread exit once it has processed its
/// queued batches. Returns the number of IQ batches dropped for the thread
/// and the thread's join handle.
fn release_voice_thread(handle: VoiceThreadHandle) -> (u64, Option<thread::JoinHandle<()>>) {
    let VoiceThreadHandle {
        iq_sender,
        join_handle,
        frequency,
        dropped_batches,
        max_queue_depth,
        ..
    } = handle;
    drop(iq_sender);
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
    (dropped_batches, join_handle)
}

/// Wait for a stopped voice thread to exit, logging a panic.
fn join_voice_thread(frequency: Frequency, join_handle: thread::JoinHandle<()>) {
    if join_handle.join().is_err() {
        tracing::error!(frequency = %frequency, "voice thread panicked");
    }
}

impl Drop for ChannelManager {
    /// Stop and join every voice thread, discarding their remaining
    /// events. Use [`ChannelManager::finish`] to keep them.
    fn drop(&mut self) {
        let mut discarded = Vec::new();
        self.finish(&mut discarded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_stream::{CallEvent, CallStream, GrantKind, VoiceGrant, voice_grants};
    use crate::p25::ident::IdentTable;
    use crate::p25::nid::DataUnit;
    use crate::p25::service_options::ServiceOptions;
    use crate::p25::tsbk::{Tsbk, TsbkHeader, TsbkOpcode, TsbkPayload};
    use crate::vocoder::FrameClass;
    use std::sync::atomic::Ordering as AtomicOrdering;
    use std::time::Instant;

    /// NAC of the test voice channels.
    const TEST_NAC_VALUE: u16 = 0x5FC;
    use crate::p25::types::ChannelNumber;
    use crate::sdr::sdrplay_config::TunerBandwidth;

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
            passband: Passband::Flat,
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
                bandwidth: Some(12_500),
                transmit_offset: Some(-45_000_000),
                channel_spacing: 6_250,
                base_frequency: 851_006_250,
                channel_type: None,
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
                service_options: ServiceOptions::new(0x04),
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
        manager.handle_grants(&voice_grants(&grant, &ident_table));

        assert_eq!(manager.active_channel_count(), 1);
    }

    /// A manager taking its channels' IF from a channelizer, at the
    /// [`make_config`] rate.
    fn channelizer_manager() -> ChannelManager {
        ChannelManager::with_front_end(make_config(), FrontEnd::Channelizer).unwrap()
    }

    /// Samples per channelizer block at the [`make_config`] rate.
    fn block_samples(manager: &ChannelManager) -> usize {
        manager.channelizer().unwrap().samples_per_block()
    }

    #[test]
    fn a_channelizer_manager_sends_its_channels_a_block_at_a_time() {
        let mut manager = channelizer_manager();
        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grants(&voice_grants(&grant, &make_ident_table()));
        let frequency = Frequency::from_hz(851_062_500);
        let block = block_samples(&manager);

        run_samples(&mut manager, block - 1);
        assert!(manager.completed_block().is_none());
        assert_eq!(manager.active_channels[&frequency].last_sent_sequence, None);

        run_samples(&mut manager, 1);
        assert!(manager.completed_block().is_some());
        assert_eq!(manager.flushed_through, block as u64);
        let handle = &manager.active_channels[&frequency];
        assert_eq!(handle.last_sent_sequence, Some(0));
        assert_eq!(handle.tap.as_ref().unwrap().offset_hz(), -937_500.0);

        run_samples(&mut manager, 1);
        assert!(
            manager.completed_block().is_none(),
            "only on the block's last sample"
        );
        let mut inputs = Vec::new();
        manager.sync(&mut inputs);
        assert_eq!(
            manager.active_channels[&frequency].last_processed_sequence,
            Some(0)
        );
    }

    #[test]
    fn a_channel_granted_in_a_block_starts_with_that_block() {
        let mut manager = channelizer_manager();
        let block = block_samples(&manager);
        run_samples(&mut manager, block);

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grants(&voice_grants(&grant, &make_ident_table()));

        let handle = &manager.active_channels[&Frequency::from_hz(851_062_500)];
        assert_eq!(handle.last_sent_sequence, Some(0), "sent the block at once");
        assert_eq!(handle.spawn_sample, block as u64);
    }

    #[test]
    fn a_channelizer_batch_steps_by_the_decimation() {
        let batch = IqBatch {
            sequence: 0,
            first_sample: 12_101,
            stride: 100,
            samples: vec![Complex::new(0.0, 0.0); 121].into(),
        };
        assert_eq!(batch.sample_index(1), 12_201);
        assert_eq!(batch.end_sample(), 24_201, "the next block's first sample");
        assert_eq!(batch.last_sample(), 24_200);
    }

    /// Channelizer block `sequence` at 2.4 MS/s: 121 IF samples, one per
    /// 100 wideband samples, starting at wideband sample 1 + 12,100 per
    /// block.
    fn if_block(sequence: u64) -> IqBatch {
        let mut batch = test_batch(sequence, 1 + sequence * 12_100, 121);
        batch.stride = 100;
        batch
    }

    #[test]
    fn a_dropped_channelizer_block_is_one_blocks_gap() {
        let first = if_block(0);
        assert_eq!(skipped_before(None, &first), 0, "nothing before the first");
        let expected = Some(first.end_sample());
        assert_eq!(skipped_before(expected, &if_block(1)), 0, "contiguous");
        assert_eq!(
            skipped_before(expected, &if_block(2)),
            12_100,
            "block 1 lost"
        );
    }

    #[test]
    fn drop_when_lagging_drops_whole_channelizer_blocks() {
        let mut config = make_config();
        config.iq_delivery = IqDelivery::DropWhenLagging;
        let mut manager = ChannelManager::with_front_end(config, FrontEnd::Channelizer).unwrap();
        let frequency = Frequency::from_hz(852_000_000);
        let (gate_sender, gate) = crossbeam_channel::bounded::<()>(0);
        insert_gated_channel(&mut manager, frequency, gate);
        let tap = manager.channelizer().unwrap().tap(0.0);
        manager.active_channels.get_mut(&frequency).unwrap().tap = Some(tap);

        let blocks = 5;
        let samples = blocks * block_samples(&manager);
        run_samples(&mut manager, samples);

        // The one-slot queue holds the first block; the rest are dropped.
        assert_eq!(manager.dropped_iq_batches(), blocks as u64 - 1);
        let handle = &manager.active_channels[&frequency];
        assert_eq!(handle.last_sent_sequence, Some(0));
        drop(gate_sender);
        manager.finish(&mut Vec::new());
    }

    /// [`ChannelManager::accept_event`] drops a channel's events from
    /// before its spawn sample, and a channelizer channel starts with the
    /// block that ends there. So at every supported rate a block must be
    /// shorter than the signal before a pipeline's first event: the frame
    /// sync and NID of its first frame (24 + 32 symbols, TIA-102.BAAA-B).
    /// Half of it leaves room for the filter delay a longer developer
    /// filter adds.
    #[test]
    fn a_block_is_shorter_than_a_channels_first_event() {
        use crate::p25::consts::{NID_DIBITS, SYMBOL_RATE, SYNC_SYMBOLS};
        let first_event_seconds = (SYNC_SYMBOLS + NID_DIBITS) as f64 / f64::from(SYMBOL_RATE);
        for sample_rate in [
            1_200_000, 2_400_000, 2_880_000, 3_000_000, 4_800_000, 6_000_000, 7_200_000, 9_600_000,
        ] {
            let config = ChannelManagerConfig {
                sample_rate,
                ..make_config()
            };
            let manager = ChannelManager::with_front_end(config, FrontEnd::Channelizer).unwrap();
            let block = manager.channelizer().unwrap().samples_per_block();
            let block_seconds = block as f64 / f64::from(sample_rate);
            assert!(
                block_seconds < first_event_seconds / 2.0,
                "{sample_rate} S/s: a block is {:.2} ms",
                block_seconds * 1e3
            );
        }
    }

    #[test]
    fn a_channelizer_queue_holds_the_reorder_window() {
        let manager = channelizer_manager();
        let block = block_samples(&manager) as u64;
        let capacity = manager.iq_channel_capacity() as u64;
        assert!(capacity * block >= REORDER_WINDOW_SAMPLES);
        assert!((capacity - 1) * block < REORDER_WINDOW_SAMPLES);
        assert_eq!(
            ChannelManager::new(make_config()).iq_channel_capacity(),
            IQ_CHANNEL_CAPACITY
        );
    }

    #[test]
    fn voice_thread_decodes_if_batches_without_an_nco() {
        let mut channel = test_voice_channel();
        channel.nco = None;
        let config = make_config();
        let pipeline_config = PipelineConfig {
            sample_rate: config.sample_rate,
            modulation: config.modulation,
            nid_integrity: config.nid_integrity,
            sync_timeout_samples: Some(VOICE_SYNC_TIMEOUT_SAMPLES),
        };
        channel.pipeline =
            ChannelPipeline::for_front_end(pipeline_config, FrontEnd::Channelizer).unwrap();
        let (iq_sender, iq_receiver) = crossbeam_channel::bounded(IQ_CHANNEL_CAPACITY);
        for sequence in 0..3 {
            let mut batch = test_batch(sequence, 1 + sequence * 12_100, 121);
            batch.stride = 100;
            iq_sender.send(batch).unwrap();
        }
        drop(iq_sender);
        let (message_sender, message_receiver) = crossbeam_channel::unbounded();

        voice_thread_main(channel, iq_receiver, message_sender);

        assert_eq!(finished_sequences(&message_receiver), [0, 1, 2]);
    }

    #[test]
    fn grant_rejects_out_of_band_channel() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        // Channel 0x6300: freq = 851006250 + 6250*768 = 855806250
        // Offset from center (852M) = +3806250, beyond Nyquist (1.2 MHz).
        let grant = make_grant_tsbk(0x6300, 200, 99999);
        manager.handle_grants(&voice_grants(&grant, &ident_table));

        assert_eq!(manager.active_channel_count(), 0);
    }

    #[test]
    fn duplicate_grant_refreshes_channel() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grants(&voice_grants(&grant, &ident_table));
        assert_eq!(manager.active_channel_count(), 1);

        // Second grant to same channel refreshes, doesn't duplicate.
        let grant2 = make_grant_tsbk(0x6009, 100, 54321);
        manager.handle_grants(&voice_grants(&grant2, &ident_table));
        assert_eq!(manager.active_channel_count(), 1);
    }

    #[test]
    fn grant_update_activates_channels() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        // Grant updates (0x02) must create channels — many systems
        // announce channels primarily via grant updates, not 0x00.
        let update = make_grant_update_tsbk(0x6009, 100, 0x600A, 200);
        manager.handle_grants(&voice_grants(&update, &ident_table));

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
        manager.handle_grants(&voice_grants(&grant_a, &ident_table));
        manager.handle_grants(&voice_grants(&grant_b, &ident_table));
        assert_eq!(manager.active_channel_count(), 2);

        run_samples(&mut manager, BEFORE_REFRESH);

        // Grant update refreshes both channels.
        let update = make_grant_update_tsbk(0x6009, 100, 0x600A, 200);
        manager.handle_grants(&voice_grants(&update, &ident_table));

        // Without the refresh, both would expire at this expiry check.
        run_samples(&mut manager, AFTER_REFRESH);

        assert_eq!(
            manager.active_channel_count(),
            2,
            "grant update should have refreshed timeout for both channels"
        );
    }

    /// A Motorola group regroup channel grant (MOT_GRG_CN_GRANT, 0x02/$90).
    fn make_motorola_grant_tsbk(channel: u16, supergroup: u16, source: u32) -> Tsbk {
        Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                // Raw opcode 0x02; under MFID $90 it is MOT_GRG_CN_GRANT.
                opcode: TsbkOpcode::GroupVoiceChannelGrantUpdate,
                manufacturer_id: crate::p25::consts::MFID_MOTOROLA,
            },
            payload: TsbkPayload::MotorolaGroupRegroupChannelGrant {
                service_options: 0,
                channel: ChannelNumber::new(channel),
                supergroup: TalkgroupId::new(supergroup),
                source: SourceId::new(source),
            },
        }
    }

    /// The (talkgroup, source) recorded on the voice channel at `channel`.
    fn channel_metadata(manager: &ChannelManager, channel: u16) -> (u16, u32) {
        let frequency = make_ident_table()
            .resolve_frequency(ChannelNumber::new(channel))
            .unwrap();
        let handle = &manager.active_channels[&frequency];
        (handle.talkgroup.value(), handle.source.value())
    }

    #[test]
    fn motorola_supergroup_grant_activates_channel() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        let grant = make_motorola_grant_tsbk(0x6009, 3705, 1002);
        manager.handle_grants(&voice_grants(&grant, &ident_table));

        assert_eq!(manager.active_channel_count(), 1);
        assert_eq!(channel_metadata(&manager, 0x6009), (3705, 1002));
    }

    #[test]
    fn grant_without_source_keeps_known_source() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grants(&voice_grants(&grant, &ident_table));
        let update = make_grant_update_tsbk(0x6009, 100, 0x600A, 200);
        manager.handle_grants(&voice_grants(&update, &ident_table));
        let special_source = make_grant_tsbk(0x6009, 100, 0xFF_FFFF);
        manager.handle_grants(&voice_grants(&special_source, &ident_table));
        assert_eq!(channel_metadata(&manager, 0x6009), (100, 12345));
        assert_eq!(
            channel_metadata(&manager, 0x600A),
            (200, 0),
            "no source yet"
        );

        let new_talker = make_grant_tsbk(0x6009, 100, 777);
        manager.handle_grants(&voice_grants(&new_talker, &ident_table));
        assert_eq!(channel_metadata(&manager, 0x6009), (100, 777));
    }

    #[test]
    fn handle_grants_spawns_exactly_the_in_band_voice_grants() {
        let ident_table = make_ident_table();
        // 0x6009 is 851.0625 MHz and 0x600A is 851.06875 MHz, both in band.
        // 0x6300 is 855.80625 MHz, out of band. Identifier 7 is not in the
        // table.
        let cases: [(Tsbk, &[u64]); 5] = [
            (make_grant_tsbk(0x6009, 100, 1), &[851_062_500]),
            (make_grant_tsbk(0x6300, 100, 1), &[]),
            (
                make_grant_update_tsbk(0x600A, 200, 0x7009, 300),
                &[851_068_750],
            ),
            (make_motorola_grant_tsbk(0x600A, 3705, 2), &[851_068_750]),
            (make_motorola_grant_tsbk(0x6300, 3705, 2), &[]),
        ];
        for (tsbk, expected) in &cases {
            let mut manager = ChannelManager::new(make_config());
            manager.handle_grants(&voice_grants(tsbk, &ident_table));

            let mut active: Vec<u64> = manager.active_channels.keys().map(|f| f.hz()).collect();
            active.sort_unstable();
            assert_eq!(active, *expected, "{:?}", tsbk.payload);
        }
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
        manager.handle_grants(&voice_grants(&grant, &ident_table));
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
        manager.handle_grants(&voice_grants(&grant, &ident_table));

        run_samples(&mut manager, BEFORE_REFRESH);
        manager.handle_grants(&voice_grants(&grant, &ident_table));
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
        // Centre 852 MHz at 2.4 MS/s. Flat (an RTL-SDR): channel edges to
        // 1.2 MHz less the 250 kHz alias guard, so centres to
        // ±943.75 kHz. The SDRplay's 1.536 MHz filter: edges to 768 kHz
        // less the 25 kHz guard, so centres to ±736.75 kHz.
        let cases = [
            (Passband::Flat, 943_750),
            (TunerBandwidth::Khz1536.passband(), 736_750),
        ];
        for (passband, max_offset) in cases {
            let manager = ChannelManager::new(ChannelManagerConfig {
                passband,
                ..make_config()
            });
            let in_band =
                |offset: i64| manager.is_in_band(Frequency::from_hz((852_000_000 + offset) as u64));
            assert!(in_band(0), "{passband:?}");
            for sign in [1, -1] {
                assert!(in_band(sign * max_offset), "{passband:?}");
                assert!(!in_band(sign * (max_offset + 1)), "{passband:?}");
            }
        }
    }

    #[test]
    fn is_in_band_tests_the_lo_corrected_offset() {
        // The edge channel at -943.75 kHz is in band until an LO error
        // tunes it 2 kHz further out.
        let mut manager = ChannelManager::new(make_config());
        let edge = Frequency::from_hz(852_000_000 - 943_750);
        assert!(manager.is_in_band(edge));
        manager.set_lo_error(LoError::from_offset(-2_000.0, edge).unwrap());
        assert!(!manager.is_in_band(edge));
    }

    #[test]
    fn out_of_band_grants_are_counted_and_not_passed_on() {
        let ident_table = make_ident_table();
        let mut manager = ChannelManager::new(make_config());
        // 0x6300 is 855.80625 MHz, out of band; 0x6009 851.0625 MHz, in.
        let out = make_grant_tsbk(0x6300, 100, 1);
        let inside = make_grant_tsbk(0x6009, 300, 2);
        let mut passed = Vec::new();
        for tsbk in [&out, &out, &inside] {
            passed.extend(manager.handle_grants(&voice_grants(tsbk, &ident_table)));
        }
        let passed: Vec<u64> = passed.iter().map(|grant| grant.frequency.hz()).collect();
        assert_eq!(passed, [851_062_500]);
        assert_eq!(manager.out_of_band_grants(), 2);
        assert_eq!(manager.out_of_band.len(), 1);
        assert_eq!(manager.active_channel_count(), 1);
    }

    #[test]
    fn silence_produces_no_voice_events() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grants(&voice_grants(&grant, &ident_table));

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
        manager.handle_grants(&voice_grants(&grant, &empty_table));

        assert_eq!(
            manager.active_channel_count(),
            0,
            "unresolvable channel should not be activated"
        );
    }

    #[test]
    fn lo_error_is_unknown_by_default() {
        let manager = ChannelManager::new(make_config());
        assert_eq!(manager.lo_error(), None);
        let frequency = Frequency::from_hz(851_062_500);
        let nominal = frequency.hz() as f64 - manager.center_frequency_hz;
        assert_eq!(manager.channel_offset_hz(frequency), nominal);
    }

    #[test]
    fn lo_error_retunes_new_channels_and_seeds_them_on_frequency() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();
        let frequency = Frequency::from_hz(851_062_500);
        let nominal = frequency.hz() as f64 - manager.center_frequency_hz;
        let lo_error = LoError::from_offset(446.0, Frequency::from_hz(853_450_000)).unwrap();
        manager.set_lo_error(lo_error);

        let correction = manager.channel_offset_hz(frequency) - nominal;
        assert!((correction - lo_error.offset_hz(frequency)).abs() < 1e-6);
        assert!((correction - 444.75).abs() < 0.01, "{correction}");
        let pipeline = manager
            .new_voice_pipeline(frequency)
            .expect("2.4 MS/s is a valid rate");
        assert_eq!(
            pipeline.carrier_offset_hz(),
            Some(0.0),
            "seeded on frequency"
        );
        assert_eq!(pipeline.costas_state(), Some((0.0, 0.0)));
        assert_eq!(
            pipeline.clock_error_ppm(),
            Some(lo_error.clock_error_ppm()),
            "timing loop centred on the clock error"
        );

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grants(&voice_grants(&grant, &ident_table));
        assert_eq!(manager.active_channel_count(), 1);
        assert_eq!(
            manager.lo_error(),
            Some(lo_error),
            "kept for future channels"
        );
    }

    #[test]
    fn voice_pipeline_without_lo_error_starts_cold() {
        let manager = ChannelManager::new(make_config());
        let pipeline = manager
            .new_voice_pipeline(Frequency::from_hz(851_062_500))
            .expect("2.4 MS/s is a valid rate");
        assert_eq!(pipeline.costas_state(), Some((0.0, 0.0)));
        assert_eq!(pipeline.carrier_offset_hz(), None, "acquires on its own");
        assert_eq!(pipeline.clock_error_ppm(), None);
    }

    #[test]
    fn new_channel_has_carrier_not_acquired() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grants(&voice_grants(&grant, &ident_table));

        let handle = manager.active_channels.values().next().unwrap();
        assert!(
            handle.locked_nac.is_none(),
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
        manager.handle_grants(&voice_grants(&grant1, &ident_table));
        assert_eq!(manager.active_channel_count(), 1);

        // Second grant to a different frequency is rejected.
        let grant2 = make_grant_tsbk(0x600A, 200, 54321);
        manager.handle_grants(&voice_grants(&grant2, &ident_table));
        assert_eq!(
            manager.active_channel_count(),
            1,
            "should not exceed max_channels"
        );
    }

    /// Four in-band channels: 851.0625, 851.06875, 851.075 and 851.08125.
    const CAP_TEST_CHANNELS: [u16; 4] = [0x6009, 0x600A, 0x600B, 0x600C];

    #[test]
    fn grants_over_the_cap_are_counted_once_per_call_and_warned_rate_limited() {
        const CAP: usize = 2;
        let mut config = make_config();
        config.max_channels = Some(CAP);
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();

        // N + 2 concurrent calls, each granted three times (the
        // control channel repeats grant updates about every second).
        for _ in 0..3 {
            for (talkgroup, channel) in (100..).zip(CAP_TEST_CHANNELS) {
                let grant = make_grant_tsbk(channel, talkgroup, 12345);
                manager.handle_grants(&voice_grants(&grant, &ident_table));
            }
        }

        assert_eq!(manager.active_channel_count(), CAP);
        assert_eq!(manager.dropped_calls(), 2);
        assert_eq!(manager.dropped_grants(), 6);
        assert_eq!(manager.peak_demand(), 4);
        let dropped: Vec<DroppedCall> = manager.drain_dropped_calls().collect();
        let expected: Vec<DroppedCall> = [(0x600B, 102), (0x600C, 103)]
            .into_iter()
            .map(|(channel, talkgroup)| DroppedCall {
                frequency: ident_table
                    .resolve_frequency(ChannelNumber::new(channel))
                    .unwrap(),
                talkgroup: TalkgroupId::new(talkgroup),
                active_channels: CAP,
            })
            .collect();
        assert_eq!(dropped, expected);
        assert_eq!(manager.drain_dropped_calls().count(), 0, "drained");
        // Both drops at one sample: the first warned, the second waits.
        assert_eq!(manager.capacity.warnings.suppressed, 1);
    }

    #[test]
    fn without_a_cap_nothing_is_dropped_and_demand_is_the_active_peak() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();
        for (talkgroup, channel) in (100..).zip(CAP_TEST_CHANNELS) {
            let grant = make_grant_tsbk(channel, talkgroup, 12345);
            manager.handle_grants(&voice_grants(&grant, &ident_table));
        }
        assert_eq!(manager.active_channel_count(), 4);
        assert_eq!((manager.dropped_calls(), manager.dropped_grants()), (0, 0));
        assert_eq!(manager.peak_demand(), 4);
        assert_eq!(manager.drain_dropped_calls().count(), 0);
    }

    /// Frequencies for [`Capacity`] tests, which need no channel plan.
    const CAP_A_HZ: u64 = 851_062_500;
    const CAP_B_HZ: u64 = 851_068_750;

    /// Samples between dropped-call warnings in [`Capacity`] tests.
    const WARNING_INTERVAL: u64 = 1_000;

    #[test]
    fn a_new_talkgroup_on_a_refused_frequency_is_a_new_call() {
        let mut capacity = Capacity::new(Some(1), WARNING_INTERVAL);
        capacity.deny(Frequency::from_hz(CAP_A_HZ), TalkgroupId::new(100), 1, 10);
        capacity.deny(Frequency::from_hz(CAP_A_HZ), TalkgroupId::new(100), 1, 20);
        capacity.deny(Frequency::from_hz(CAP_A_HZ), TalkgroupId::new(200), 1, 30);
        assert_eq!((capacity.dropped_calls, capacity.dropped_grants), (2, 3));
        assert_eq!(capacity.peak_demand, 2, "one channel plus one call");
    }

    #[test]
    fn a_refused_call_is_forgotten_after_the_call_timeout() {
        let mut capacity = Capacity::new(Some(1), WARNING_INTERVAL);
        capacity.deny(Frequency::from_hz(CAP_A_HZ), TalkgroupId::new(100), 1, 0);
        capacity.expire(500, 500);
        capacity.deny(Frequency::from_hz(CAP_A_HZ), TalkgroupId::new(100), 1, 500);
        assert_eq!(capacity.dropped_calls, 1, "kept while granted");

        capacity.expire(1_001, 500);
        assert!(capacity.denied.is_empty());
        capacity.deny(
            Frequency::from_hz(CAP_A_HZ),
            TalkgroupId::new(100),
            1,
            1_001,
        );
        assert_eq!(capacity.dropped_calls, 2, "a later call is a new drop");
    }

    #[test]
    fn an_admitted_call_stays_counted_but_is_no_longer_refused() {
        let mut capacity = Capacity::new(Some(2), WARNING_INTERVAL);
        assert!(!capacity.is_full(1));
        assert!(capacity.is_full(2));
        capacity.deny(Frequency::from_hz(CAP_A_HZ), TalkgroupId::new(100), 2, 0);
        capacity.deny(Frequency::from_hz(CAP_B_HZ), TalkgroupId::new(200), 2, 0);
        assert_eq!(capacity.peak_demand, 4);

        capacity.admit(Frequency::from_hz(CAP_A_HZ), 2);
        assert_eq!(capacity.dropped_calls, 2);
        assert!(!capacity.denied.contains_key(&Frequency::from_hz(CAP_A_HZ)));
        capacity.deny(Frequency::from_hz(CAP_B_HZ), TalkgroupId::new(200), 2, 10);
        assert_eq!(capacity.dropped_calls, 2, "B is still the same call");
        assert_eq!(capacity.peak_demand, 4);
    }

    #[test]
    fn without_a_cap_nothing_is_full() {
        let capacity = Capacity::new(None, WARNING_INTERVAL);
        assert!(!capacity.is_full(0));
        assert!(!capacity.is_full(usize::MAX));
    }

    #[test]
    fn drop_warnings_are_rate_limited_by_sample_time() {
        let mut warnings = DropWarnings::new(WARNING_INTERVAL);
        assert_eq!(warnings.note(5), Some(0), "the first drop warns");
        assert_eq!(warnings.note(6), None);
        assert_eq!(warnings.note(1_004), None, "one sample short");
        assert_eq!(warnings.note(1_005), Some(2), "with the two held back");
        assert_eq!(warnings.note(1_006), None);
        assert_eq!(warnings.note(5_000), Some(1));
        assert_eq!(warnings.note(10_000), Some(0));
    }

    #[test]
    fn unacquired_channel_expires_early() {
        let mut config = make_config();
        config.call_timeout_seconds = 3.0; // normal timeout: 7.2M samples
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();

        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grants(&voice_grants(&grant, &ident_table));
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
        manager.handle_grants(&voice_grants(&grant1, &ident_table));
        manager.handle_grants(&voice_grants(&grant2, &ident_table));
        assert_eq!(manager.active_channel_count(), 2);
    }

    #[test]
    fn shutdown_joins_all_voice_threads() {
        let mut manager = ChannelManager::new(make_config());
        let ident_table = make_ident_table();

        // Activate two voice channels.
        let grant1 = make_grant_tsbk(0x6009, 100, 12345);
        let grant2 = make_grant_tsbk(0x600A, 200, 54321);
        manager.handle_grants(&voice_grants(&grant1, &ident_table));
        manager.handle_grants(&voice_grants(&grant2, &ident_table));
        assert_eq!(manager.active_channel_count(), 2);

        // Feed a few samples so threads are actively receiving.
        let silence = Complex::new(0.0, 0.0);
        let mut events = Vec::new();
        for _ in 0..100 {
            manager.process_sample(silence, &mut events);
        }

        // Explicit shutdown: drops senders, joins threads.
        manager.finish(&mut events);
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
            manager.handle_grants(&voice_grants(&grant, &ident_table));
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
        manager.handle_grants(&voice_grants(&grant, &ident_table));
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
            last_sample: batch.last_sample(),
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
        insert_scripted_channel_with_capacity(
            manager,
            frequency,
            carrier_acquired,
            IQ_CHANNEL_CAPACITY,
            script,
        );
    }

    /// [`insert_scripted_channel`] with an IQ queue of `capacity` batches.
    fn insert_scripted_channel_with_capacity(
        manager: &mut ChannelManager,
        frequency: Frequency,
        carrier_acquired: bool,
        capacity: usize,
        script: impl FnOnce(
            crossbeam_channel::Receiver<IqBatch>,
            crossbeam_channel::Sender<VoiceThreadMessage>,
        ) + Send
        + 'static,
    ) {
        let (iq_sender, iq_receiver) = crossbeam_channel::bounded::<IqBatch>(capacity);
        let message_sender = manager.message_sender.clone();
        let join_handle = thread::spawn(move || script(iq_receiver, message_sender));
        manager.active_channels.insert(
            frequency,
            VoiceThreadHandle {
                iq_sender,
                tap: None,
                join_handle: Some(join_handle),
                locked_nac: carrier_acquired.then(|| Nac::new(TEST_NAC_VALUE)),
                frequency,
                talkgroup: TalkgroupId::new(100),
                source: SourceId::new(0),
                spawn_sample: manager.sample_count,
                last_grant_sample: manager.sample_count,
                last_activity_sample: manager.sample_count,
                last_sent_sequence: None,
                last_processed_sequence: None,
                processed_through: manager.sample_count,
                dropped_batches: 0,
                max_queue_depth: 0,
            },
        );
    }

    fn run_samples(manager: &mut ChannelManager, count: usize) -> Vec<CallInput> {
        let silence = Complex::new(0.0, 0.0);
        let mut inputs = Vec::new();
        for _ in 0..count {
            manager.process_sample(silence, &mut inputs);
        }
        inputs
    }

    /// Frequencies of the released channel expiries, in release order.
    fn expired_in(inputs: &[CallInput]) -> Vec<Frequency> {
        inputs
            .iter()
            .filter_map(|input| match input {
                CallInput::Expired(frequency) => Some(*frequency),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn expiry_of_a_timed_out_channel_is_released_once() {
        let mut config = make_config();
        config.call_timeout_seconds = SHORT_TIMEOUT_SECONDS;
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();
        manager.handle_grants(&voice_grants(
            &make_grant_tsbk(0x6009, 100, 12345),
            &ident_table,
        ));

        let inputs = run_samples(&mut manager, FIRST_CHECK);

        assert_eq!(
            expired_in(&inputs),
            [Frequency::from_hz(851_062_500)],
            "expired frequency should be reported"
        );
        let later = run_samples(&mut manager, FIRST_CHECK);
        assert!(expired_in(&later).is_empty(), "reported only once");
    }

    #[test]
    fn no_carrier_expiry_is_released() {
        let mut manager = fake_manager();
        let frequency = Frequency::from_hz(852_000_000);
        insert_fake_channel(&mut manager, frequency, false, None);

        // 1 s acquisition timeout = 24000 samples; call timeout is 3 s.
        let inputs = run_samples(&mut manager, FIRST_CHECK);

        assert_eq!(manager.expired_no_carrier(), 1);
        assert_eq!(expired_in(&inputs), [frequency]);
    }

    #[test]
    fn refreshed_channel_does_not_expire() {
        let mut config = make_config();
        config.call_timeout_seconds = SHORT_TIMEOUT_SECONDS;
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();
        let grant = make_grant_tsbk(0x6009, 100, 12345);
        manager.handle_grants(&voice_grants(&grant, &ident_table));

        let mut inputs = run_samples(&mut manager, BEFORE_REFRESH);
        manager.handle_grants(&voice_grants(&grant, &ident_table));
        inputs.extend(run_samples(&mut manager, AFTER_REFRESH));

        assert!(expired_in(&inputs).is_empty());
        assert_eq!(manager.active_channel_count(), 1);
    }

    #[test]
    fn expired_channel_final_events_are_released_before_its_expiry() {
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
            quality: None,
        };
        insert_fake_channel(&mut manager, frequency, true, Some(final_event));

        // Call timeout is 3 s = 72000 samples; expiry runs every 51,200.
        // Stop at the first sample that releases the expiry.
        let silence = Complex::new(0.0, 0.0);
        let mut inputs = Vec::new();
        while expired_in(&inputs).is_empty() {
            manager.process_sample(silence, &mut inputs);
        }

        let [CallInput::Voice(_), CallInput::Expired(expired)] = inputs.as_slice() else {
            panic!("expected the final event, then the expiry: {inputs:?}");
        };
        assert_eq!(*expired, frequency);
    }

    #[test]
    fn is_channel_active_tracks_spawned_channels() {
        let mut config = make_config();
        config.max_channels = Some(1);
        let mut manager = ChannelManager::new(config);
        let ident_table = make_ident_table();
        manager.handle_grants(&voice_grants(
            &make_grant_tsbk(0x6009, 100, 1),
            &ident_table,
        ));
        manager.handle_grants(&voice_grants(
            &make_grant_tsbk(0x600A, 200, 2),
            &ident_table,
        ));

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
            stride: 1,
            samples: vec![Complex::new(0.0, 0.0); len].into(),
        }
    }

    fn test_voice_channel() -> VoiceChannel {
        let config = make_config();
        VoiceChannel {
            frequency: Frequency::from_hz(851_062_500),
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(0),
            nco: Some(Nco::new(-937_500.0, f64::from(config.sample_rate))),
            pipeline: ChannelPipeline::new(PipelineConfig {
                sample_rate: config.sample_rate,
                modulation: config.modulation,
                nid_integrity: config.nid_integrity,
                sync_timeout_samples: Some(VOICE_SYNC_TIMEOUT_SAMPLES),
            })
            .unwrap(),
            decoder: None,
            carrier_acquired: false,
            quality: VoiceQualityTap::new(config.sample_rate),
        }
    }

    /// Batch sequences a voice thread reported finished.
    fn finished_sequences(messages: &crossbeam_channel::Receiver<VoiceThreadMessage>) -> Vec<u64> {
        messages
            .try_iter()
            .filter_map(|message| match message {
                VoiceThreadMessage::BatchDone { sequence, .. } => Some(sequence),
                VoiceThreadMessage::Event { .. } | VoiceThreadMessage::IdlePower { .. } => None,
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

        voice_thread_main(test_voice_channel(), iq_receiver, message_sender);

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

        voice_thread_main(test_voice_channel(), iq_receiver, message_sender);

        assert_eq!(finished_sequences(&message_receiver), [0, 3]);
    }

    #[test]
    fn skip_samples_keeps_nco_phase_coherent() {
        let mut channel = test_voice_channel();
        let mut reference = Nco::new(-937_500.0, f64::from(make_config().sample_rate));
        let probe = Complex::new(1.0, 0.0);
        let (before_gap, gap) = (IQ_BATCH_SIZE as u64, 3 * IQ_BATCH_SIZE as u64 + 17);

        let (message_sender, _messages) = crossbeam_channel::unbounded();
        channel.process_batch(&test_batch(0, 1, before_gap as usize), &message_sender);
        channel.skip_samples(gap);
        for _ in 0..before_gap + gap {
            reference.shift(probe);
        }

        let nco = channel.nco.as_mut().unwrap();
        let (after_gap, expected) = (nco.shift(probe), reference.shift(probe));
        assert!(
            (after_gap - expected).norm() < 1e-3,
            "phase after gap {after_gap} differs from continuous {expected}"
        );
    }

    /// A thread handle around a one-slot IQ queue, for delivery tests.
    fn one_slot_handle() -> (VoiceThreadHandle, crossbeam_channel::Receiver<IqBatch>) {
        let (iq_sender, iq_receiver) = crossbeam_channel::bounded(1);
        let handle = VoiceThreadHandle {
            iq_sender,
            tap: None,
            join_handle: None,
            locked_nac: None,
            frequency: Frequency::from_hz(851_062_500),
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(0),
            spawn_sample: 0,
            last_grant_sample: 0,
            last_activity_sample: 0,
            last_sent_sequence: None,
            last_processed_sequence: None,
            processed_through: 0,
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
                counter.fetch_add(batch.samples.len() as u64, AtomicOrdering::Relaxed);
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

        assert_eq!(slow.load(AtomicOrdering::Relaxed), fed as u64);
        assert_eq!(fast.load(AtomicOrdering::Relaxed), fed as u64);
        assert_eq!(manager.dropped_iq_batches(), 0);
    }

    fn channel_event(frequency: Frequency, event: ReceiverEvent) -> VoiceChannelEvent {
        VoiceChannelEvent {
            frequency,
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(0),
            nac: Nac::new(TEST_NAC_VALUE),
            event,
            audio: None,
            quality: None,
        }
    }

    /// A voice frame whose first codeword is `marker`.
    fn frame(marker: u32) -> ReceiverEvent {
        ReceiverEvent::VoiceFrame(crate::p25::voice::frame::VoiceFrame {
            chunks: [marker, 0, 0, 0, 0, 0, 0, 0],
            errors: [0; 7],
        })
    }

    fn frame_event(frequency: Frequency, marker: u32) -> VoiceChannelEvent {
        channel_event(frequency, frame(marker))
    }

    /// Voice frames at `samples`, each marked with its sample index.
    fn frames_at(samples: Vec<u64>) -> Vec<(u64, ReceiverEvent)> {
        samples
            .into_iter()
            .map(|sample| (sample, frame(sample as u32)))
            .collect()
    }

    /// Insert a fake voice thread that emits each scripted event at its
    /// wideband sample index (ascending), pausing `delay` per batch.
    fn insert_emitting_channel(
        manager: &mut ChannelManager,
        frequency: Frequency,
        script: Vec<(u64, ReceiverEvent)>,
        delay: Duration,
    ) {
        insert_scripted_channel(manager, frequency, false, move |iq, messages| {
            emit_script(frequency, script, delay, &iq, &messages);
        });
    }

    /// Insert a fake voice thread like [`insert_emitting_channel`], with
    /// carrier acquired, that takes no batches until `gate` is dropped,
    /// lagging the manager.
    fn insert_lagging_channel(
        manager: &mut ChannelManager,
        frequency: Frequency,
        script: Vec<(u64, ReceiverEvent)>,
        gate: crossbeam_channel::Receiver<()>,
    ) {
        insert_scripted_channel(manager, frequency, true, move |iq, messages| {
            let _ = gate.recv();
            emit_script(frequency, script, Duration::ZERO, &iq, &messages);
        });
    }

    /// Voice thread body: for each batch, send the scripted events (by
    /// ascending sample index) that fall in it, then the batch's
    /// [`VoiceThreadMessage::BatchDone`], pausing `delay` per batch.
    fn emit_script(
        frequency: Frequency,
        script: Vec<(u64, ReceiverEvent)>,
        delay: Duration,
        iq: &crossbeam_channel::Receiver<IqBatch>,
        messages: &crossbeam_channel::Sender<VoiceThreadMessage>,
    ) {
        let mut script = script.into_iter().peekable();
        for batch in iq {
            thread::sleep(delay);
            let end = batch.first_sample + batch.samples.len() as u64;
            while let Some((sample_index, event)) =
                script.next_if(|(sample_index, _)| *sample_index < end)
            {
                let event = channel_event(frequency, event);
                let message = VoiceThreadMessage::Event {
                    sample_index,
                    event,
                };
                messages.send(message).unwrap();
            }
            messages.send(batch_done(frequency, &batch)).unwrap();
        }
    }

    /// (frequency, marker) for each released voice frame.
    fn frame_markers(inputs: &[CallInput]) -> Vec<(u64, u32)> {
        inputs
            .iter()
            .filter_map(CallInput::voice_event)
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
            frames_at(vec![100, 700]),
            Duration::from_millis(5),
        );
        insert_emitting_channel(
            &mut manager,
            Frequency::from_hz(high),
            frames_at(vec![100, 300, 900]),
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
                let at_samples =
                    frames_at((0..20).map(|n| 1 + n * 97 + index as u64 * 31).collect());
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

    /// Insert a channel with a one-batch IQ queue whose thread takes no
    /// batches until `gate` is dropped, then drains its queue.
    fn insert_gated_channel(
        manager: &mut ChannelManager,
        frequency: Frequency,
        gate: crossbeam_channel::Receiver<()>,
    ) {
        insert_scripted_channel_with_capacity(manager, frequency, true, 1, move |iq, messages| {
            let _ = gate.recv();
            for batch in iq {
                let _ = messages.send(batch_done(frequency, &batch));
            }
        });
    }

    #[test]
    fn dropped_iq_batches_are_summed_and_kept_after_finish() {
        let mut config = make_config();
        config.sample_rate = FAKE_SAMPLE_RATE;
        config.iq_delivery = IqDelivery::DropWhenLagging;
        let mut manager = ChannelManager::new(config);
        let (gate_sender, gate) = crossbeam_channel::bounded::<()>(0);
        for index in 0..2 {
            let frequency = Frequency::from_hz(852_000_000 + 12_500 * index);
            insert_gated_channel(&mut manager, frequency, gate.clone());
        }

        let batches = 10;
        run_samples(&mut manager, batches * IQ_BATCH_SIZE);

        // Each one-slot queue holds one batch; the rest are dropped.
        let dropped = manager.dropped_iq_batches();
        assert_eq!(dropped, 2 * (batches as u64 - 1), "summed across channels");

        drop(gate_sender);
        let mut events = Vec::new();
        manager.finish(&mut events);
        assert_eq!(manager.active_channel_count(), 0);
        assert_eq!(
            manager.dropped_iq_batches(),
            dropped,
            "stopped channels' drops are kept"
        );
    }

    #[test]
    fn drop_when_lagging_sync_does_not_wait() {
        let mut config = make_config();
        config.sample_rate = FAKE_SAMPLE_RATE;
        config.iq_delivery = IqDelivery::DropWhenLagging;
        let mut manager = ChannelManager::new(config);
        let frequency = Frequency::from_hz(852_000_000);
        insert_emitting_channel(
            &mut manager,
            frequency,
            frames_at(vec![1]),
            Duration::from_millis(200),
        );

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
        assert!(expired_in(&events).is_empty(), "finish is not expiry");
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

    // -------------------------------------------------------------------
    // Activity-aware expiry (#101)
    // -------------------------------------------------------------------

    /// Wideband samples per LDU (180 ms) at the fake sample rate.
    const LDU_SAMPLES: u64 = 4_320;

    /// Call timeout of the fake manager in samples (3 s at 24 kHz).
    const FAKE_CALL_TIMEOUT: u64 = 72_000;

    fn nid(nac: u16, data_unit: DataUnit, integrity_ok: bool) -> ReceiverEvent {
        ReceiverEvent::Nid(crate::p25::nid::NetworkId {
            access_code: Nac::new(nac),
            data_unit,
            integrity_ok,
        })
    }

    /// One NID per LDU from `start` (inclusive) to `end` (exclusive).
    fn nids_every_ldu(
        start: u64,
        end: u64,
        event: impl Fn() -> ReceiverEvent,
    ) -> Vec<(u64, ReceiverEvent)> {
        (start..end)
            .step_by(LDU_SAMPLES as usize)
            .map(|sample| (sample, event()))
            .collect()
    }

    /// Feed silence up to (and including) the first expiry check at or
    /// after wideband sample `sample`.
    fn run_through_check_after(manager: &mut ChannelManager, sample: u64) -> Vec<CallInput> {
        let target = sample.div_ceil(SYNC_INTERVAL_SAMPLES) * SYNC_INTERVAL_SAMPLES;
        run_samples(manager, (target - manager.sample_count()) as usize)
    }

    fn ldu1() -> ReceiverEvent {
        nid(TEST_NAC_VALUE, DataUnit::VoiceLcFrameGroup, true)
    }

    #[test]
    fn live_transmission_survives_a_grant_gap() {
        let mut manager = fake_manager();
        let frequency = Frequency::from_hz(852_000_000);
        // Voice for 12.5 s after the only grant, at sample 0.
        let transmission_end = 300_000;
        let script = nids_every_ldu(1_000, transmission_end, ldu1);
        insert_emitting_channel(&mut manager, frequency, script, Duration::ZERO);

        let inputs = run_through_check_after(&mut manager, 4 * FAKE_CALL_TIMEOUT);
        assert!(
            manager.is_channel_active(frequency),
            "voice activity keeps the channel past the call timeout"
        );
        assert!(expired_in(&inputs).is_empty());

        let inputs = run_through_check_after(&mut manager, transmission_end + FAKE_CALL_TIMEOUT);
        assert!(!manager.is_channel_active(frequency), "expires once idle");
        assert_eq!(expired_in(&inputs), [frequency]);
        assert_eq!(
            (manager.expired_timeout(), manager.expired_no_carrier()),
            (1, 0)
        );
    }

    #[test]
    fn idle_channel_with_carrier_expires_after_call_timeout() {
        let mut manager = fake_manager();
        let frequency = Frequency::from_hz(852_000_000);
        insert_emitting_channel(&mut manager, frequency, vec![(100, ldu1())], Duration::ZERO);

        run_through_check_after(&mut manager, FAKE_CALL_TIMEOUT - SYNC_INTERVAL_SAMPLES);
        assert!(
            manager.is_channel_active(frequency),
            "within the call timeout"
        );

        let inputs = run_through_check_after(&mut manager, FAKE_CALL_TIMEOUT + 100);
        assert_eq!(expired_in(&inputs), [frequency]);
        assert_eq!(
            (manager.expired_timeout(), manager.expired_no_carrier()),
            (1, 0),
            "carrier was acquired, so this is a call timeout"
        );
    }

    #[test]
    fn only_voice_nids_on_the_locked_nac_count_as_activity() {
        const OTHER_NAC: u16 = 0x123;
        let mut manager = fake_manager();
        let end = 300_000;
        let channels = [
            // Locks the NAC with an LDU1, then hears only another NAC.
            (852_000_000, {
                let mut script = vec![(100, ldu1())];
                script.extend(nids_every_ldu(1_000, end, || {
                    nid(OTHER_NAC, DataUnit::VoiceLcFrameGroup, true)
                }));
                script
            }),
            // Signaling, not voice.
            (
                852_006_250,
                nids_every_ldu(100, end, || {
                    nid(TEST_NAC_VALUE, DataUnit::TrunkingSignaling, true)
                }),
            ),
            // Failed NID: carrier is never acquired.
            (
                852_012_500,
                nids_every_ldu(100, end, || {
                    nid(TEST_NAC_VALUE, DataUnit::VoiceLcFrameGroup, false)
                }),
            ),
            // Control: a valid transmission.
            (852_018_750, nids_every_ldu(100, end, ldu1)),
        ];
        for (frequency_hz, script) in channels {
            insert_emitting_channel(
                &mut manager,
                Frequency::from_hz(frequency_hz),
                script,
                Duration::ZERO,
            );
        }

        let inputs = run_through_check_after(&mut manager, FAKE_CALL_TIMEOUT + 1_000);

        let expired: Vec<u64> = expired_in(&inputs).iter().map(|f| f.hz()).collect();
        // The channel without carrier goes at the first check (1 s), the
        // others once the call timeout passes.
        assert_eq!(expired, [852_012_500, 852_000_000, 852_006_250]);
        assert_eq!(manager.expired_no_carrier(), 1, "failed-parity channel");
        assert_eq!(manager.expired_timeout(), 2);
        assert!(manager.is_channel_active(Frequency::from_hz(852_018_750)));
    }

    #[test]
    fn activity_does_not_rescue_a_channel_without_carrier_lock() {
        // Before any integrity-OK NID there is no carrier, and the
        // acquisition timeout applies whatever else the thread decodes.
        let mut manager = fake_manager();
        let frequency = Frequency::from_hz(852_000_000);
        let script = frames_at((100..60_000).step_by(480).collect());
        insert_emitting_channel(&mut manager, frequency, script, Duration::ZERO);

        let inputs = run_samples(&mut manager, FIRST_CHECK);

        assert_eq!(expired_in(&inputs), [frequency]);
        assert_eq!(manager.expired_no_carrier(), 1);
    }

    #[test]
    fn expired_channels_are_reported_in_frequency_order() {
        let mut manager = fake_manager();
        for frequency_hz in [852_012_500, 852_000_000, 852_025_000, 852_006_250] {
            insert_fake_channel(&mut manager, Frequency::from_hz(frequency_hz), false, None);
        }

        let inputs = run_samples(&mut manager, FIRST_CHECK);

        let expired: Vec<u64> = expired_in(&inputs).iter().map(|f| f.hz()).collect();
        assert_eq!(
            expired,
            [852_000_000, 852_006_250, 852_012_500, 852_025_000]
        );
    }

    #[test]
    fn note_event_locks_the_first_integrity_ok_nac() {
        let (mut handle, _iq_receiver) = one_slot_handle();

        handle.note_event(10, &nid(0x111, DataUnit::VoiceHeader, false));
        assert_eq!(handle.locked_nac, None, "a failed NID does not lock");
        handle.note_event(20, &nid(0x222, DataUnit::TrunkingSignaling, true));
        handle.note_event(30, &nid(0x333, DataUnit::VoiceHeader, true));
        handle.note_event(40, &frame(0));

        assert_eq!(handle.locked_nac, Some(Nac::new(0x222)));
        assert_eq!(handle.last_activity_sample, 0, "no voice NID on 0x222");
        handle.note_event(50, &nid(0x222, DataUnit::VoiceSimpleTerminator, true));
        assert_eq!(handle.last_activity_sample, 50);
        handle.note_event(45, &nid(0x222, DataUnit::VoiceLcTerminator, true));
        assert_eq!(handle.last_activity_sample, 50, "activity never moves back");
    }

    fn event_message(sample_index: u64, event: VoiceChannelEvent) -> VoiceThreadMessage {
        VoiceThreadMessage::Event {
            sample_index,
            event,
        }
    }

    #[test]
    fn accept_message_drops_events_from_before_the_active_channel_spawned() {
        let mut manager = fake_manager();
        let frequency = Frequency::from_hz(852_000_000);
        manager.sample_count = 100;
        insert_fake_channel(&mut manager, frequency, false, None);

        manager.accept_message(event_message(99, channel_event(frequency, ldu1())));
        assert!(manager.pending.is_empty(), "an expired thread's event");
        let handle = &manager.active_channels[&frequency];
        assert_eq!(
            handle.locked_nac, None,
            "an expired thread's NID does not lock the new channel"
        );

        manager.accept_message(event_message(100, channel_event(frequency, ldu1())));
        assert_eq!(manager.pending.len(), 1);
        let handle = &manager.active_channels[&frequency];
        assert_eq!(handle.locked_nac, Some(Nac::new(TEST_NAC_VALUE)));
        assert_eq!(handle.last_activity_sample, 100);
    }

    #[test]
    fn accept_message_keeps_late_events_of_a_frequency_with_no_channel() {
        let mut manager = fake_manager();
        manager.sample_count = 100;
        let frequency = Frequency::from_hz(852_000_000);

        manager.accept_message(event_message(5, frame_event(frequency, 7)));

        let mut inputs = Vec::new();
        manager.release_ready(&mut inputs);
        assert_eq!(frame_markers(&inputs), [(852_000_000, 7)]);
    }

    #[test]
    fn idle_power_reports_merge_per_frequency() {
        let mut manager = fake_manager();
        let low = Frequency::from_hz(851_000_000);
        let high = Frequency::from_hz(852_000_000);
        let report = |frequency, power: f32| {
            let mut idle_power = PowerMeter::default();
            idle_power.add(power);
            VoiceThreadMessage::IdlePower {
                frequency,
                idle_power,
            }
        };
        manager.accept_message(report(high, 1e-6));
        manager.accept_message(report(low, 1e-4));
        manager.accept_message(report(high, 3e-6));

        let idle_power = manager.idle_power();
        let frequencies: Vec<Frequency> = idle_power.keys().copied().collect();
        assert_eq!(frequencies, [low, high], "ascending frequency");
        assert_eq!(idle_power[&high].samples(), 2);
        let high_dbfs = idle_power[&high].dbfs().unwrap();
        assert!(
            (high_dbfs - -56.99).abs() < 0.01,
            "mean of 1e-6 and 3e-6: {high_dbfs}"
        );
    }

    #[test]
    fn voice_events_carry_frame_quality_but_other_events_do_not() {
        let mut channel = test_voice_channel();
        let frame_event = channel.with_context(frame(0), 0);
        let quality = frame_event.quality.expect("a voice frame has quality");
        assert_eq!(quality.frame.map(|f| f.class), Some(FrameClass::Clean));
        assert_eq!(quality.symbols.symbols(), 0, "no symbols were measured");

        let nid_event = channel.with_context(ldu1(), 1);
        assert!(nid_event.quality.is_some_and(|q| q.frame.is_none()));
        let lc_event = channel.with_context(
            ReceiverEvent::LinkControl(crate::p25::voice::control::LinkControlFields::new([0; 9])),
            2,
        );
        assert!(lc_event.quality.is_none());
    }

    // -------------------------------------------------------------------
    // Live expiry never waits for a voice thread (#121)
    // -------------------------------------------------------------------

    /// How long the deliberately slow voice thread waits before it starts
    /// on its queue, unless released earlier.
    const SLOW_THREAD_DELAY: Duration = Duration::from_secs(2);

    /// Longest an expiry may take with [`IqDelivery::DropWhenLagging`]:
    /// far below [`SLOW_THREAD_DELAY`], with room for a loaded machine.
    const EXPIRY_TIME_LIMIT: Duration = Duration::from_millis(50);

    fn drop_when_lagging_manager() -> ChannelManager {
        let mut config = make_config();
        config.sample_rate = FAKE_SAMPLE_RATE;
        config.iq_delivery = IqDelivery::DropWhenLagging;
        ChannelManager::new(config)
    }

    #[test]
    fn drop_when_lagging_expiry_does_not_wait_for_a_slow_voice_thread() {
        let mut manager = drop_when_lagging_manager();
        let frequency = Frequency::from_hz(852_000_000);
        let (gate_sender, gate) = crossbeam_channel::bounded::<()>(0);
        // Without carrier, the channel expires at the first check.
        insert_scripted_channel(&mut manager, frequency, false, move |iq, messages| {
            let _ = gate.recv_timeout(SLOW_THREAD_DELAY);
            for batch in iq {
                let _ = messages.send(batch_done(frequency, &batch));
            }
            let event = frame_event(frequency, 7);
            let _ = messages.send(VoiceThreadMessage::Event {
                sample_index: 1,
                event,
            });
        });
        let mut events = run_samples(&mut manager, FIRST_CHECK - 1);

        let start = Instant::now();
        manager.process_sample(Complex::new(0.0, 0.0), &mut events);
        let elapsed = start.elapsed();

        assert_eq!(expired_in(&events), [frequency]);
        assert!(
            elapsed < EXPIRY_TIME_LIMIT,
            "expiry waited {elapsed:?} for the voice thread"
        );
        assert!(
            frame_markers(&events).is_empty(),
            "the slow thread's event has not arrived"
        );

        drop(gate_sender);
        manager.finish(&mut events);
        assert!(manager.stopping_threads.is_empty(), "finish joins it");
        assert!(
            frame_markers(&events).is_empty(),
            "an event from before its released expiry is late"
        );
        assert_eq!(manager.late_voice_events(), 1);
    }

    #[test]
    fn drop_when_lagging_joins_an_expired_thread_once_it_exits() {
        let mut manager = drop_when_lagging_manager();
        let frequency = Frequency::from_hz(852_000_000);
        insert_fake_channel(&mut manager, frequency, false, None);

        let inputs = run_samples(&mut manager, FIRST_CHECK);
        assert_eq!(expired_in(&inputs), [frequency]);
        assert_eq!(manager.stopping_threads.len(), 1, "not joined at expiry");

        let deadline = Instant::now() + SLOW_THREAD_DELAY;
        while !manager.stopping_threads[0].1.is_finished() {
            assert!(Instant::now() < deadline, "voice thread did not exit");
            thread::sleep(Duration::from_millis(1));
        }
        run_samples(&mut manager, FIRST_CHECK);
        assert!(
            manager.stopping_threads.is_empty(),
            "the next expiry check joins the exited thread"
        );
    }

    #[test]
    fn lossless_expiry_joins_the_thread_at_once() {
        let mut manager = fake_manager();
        let frequency = Frequency::from_hz(852_000_000);
        insert_fake_channel(&mut manager, frequency, false, None);

        let inputs = run_samples(&mut manager, FIRST_CHECK);

        assert_eq!(expired_in(&inputs), [frequency]);
        assert!(manager.stopping_threads.is_empty());
    }

    /// Talkgroup of the call on a respawned channel.
    const NEW_TALKGROUP: u16 = 200;

    /// Run released inputs through a call stream that saw an explicit
    /// grant of `frequency` to [`NEW_TALKGROUP`].
    fn calls_after_new_grant(frequency: Frequency, inputs: &[CallInput]) -> Vec<CallEvent> {
        let mut calls = CallStream::new();
        let mut out = Vec::new();
        let grant = VoiceGrant {
            frequency,
            talkgroup: TalkgroupId::new(NEW_TALKGROUP),
            source: Some(SourceId::new(1234)),
            kind: GrantKind::Explicit,
            service_options: None,
        };
        calls.handle_grant(grant, &mut out);
        for input in inputs {
            calls.handle_input(input, &mut out);
        }
        calls.finish(&mut out);
        out
    }

    #[test]
    fn late_events_of_an_expired_thread_never_reach_its_replacement() {
        let mut manager = drop_when_lagging_manager();
        let frequency = Frequency::from_hz(852_000_000);
        let (gate_sender, gate) = crossbeam_channel::bounded::<()>(0);
        // The old transmission: a slow thread whose events are all from
        // before the respawn, sent only once the gate opens.
        insert_scripted_channel(&mut manager, frequency, false, move |iq, messages| {
            let _ = gate.recv_timeout(SLOW_THREAD_DELAY);
            for batch in iq {
                let _ = messages.send(batch_done(frequency, &batch));
            }
            for (sample_index, event) in [(10, ldu1()), (20, frame(20)), (30, frame(30))] {
                let event = channel_event(frequency, event);
                let _ = messages.send(event_message(sample_index, event));
            }
        });
        let inputs = run_samples(&mut manager, FIRST_CHECK);
        assert_eq!(expired_in(&inputs), [frequency]);

        // A new grant respawns the channel, which decodes one frame.
        let new_frame = FIRST_CHECK as u64 + 600;
        insert_emitting_channel(
            &mut manager,
            frequency,
            frames_at(vec![new_frame]),
            Duration::ZERO,
        );
        drop(gate_sender);
        let mut events = run_samples(&mut manager, 2 * IQ_BATCH_SIZE);
        manager.finish(&mut events);

        assert_eq!(
            frame_markers(&events),
            [(852_000_000, new_frame as u32)],
            "only the new thread's frame is released"
        );
        let calls = calls_after_new_grant(frequency, &events);
        let started: Vec<u16> = calls
            .iter()
            .filter_map(|call| match call {
                CallEvent::Started(start) => Some(start.talkgroup.value()),
                _ => None,
            })
            .collect();
        assert_eq!(started, [NEW_TALKGROUP]);
        let frame_counts: Vec<u32> = calls
            .iter()
            .filter_map(|call| match call {
                CallEvent::Ended(end) => Some(end.frame_count),
                _ => None,
            })
            .collect();
        assert_eq!(frame_counts, [1], "old frames are not counted");
    }

    // -------------------------------------------------------------------
    // Live ordering: the watermark-gated reorder buffer (#128)
    // -------------------------------------------------------------------

    /// An explicit grant of `frequency` to `talkgroup`.
    fn explicit_grant(frequency: Frequency, talkgroup: u16) -> VoiceGrant {
        VoiceGrant {
            frequency,
            talkgroup: TalkgroupId::new(talkgroup),
            source: Some(SourceId::new(u32::from(talkgroup) + 1_000)),
            kind: GrantKind::Explicit,
            service_options: None,
        }
    }

    /// One compact label per input: a voice frame's marker, an expiry's
    /// frequency, a grant's talkgroup.
    fn input_labels(inputs: &[CallInput]) -> Vec<String> {
        inputs
            .iter()
            .map(|input| match input {
                CallInput::Voice(event) => match &event.event {
                    ReceiverEvent::VoiceFrame(frame) => format!("voice {}", frame.chunks[0]),
                    other => format!("voice {other:?}"),
                },
                CallInput::Expired(frequency) => format!("expired {}", frequency.hz()),
                CallInput::Grant(grant) => format!("grant {}", grant.talkgroup.value()),
            })
            .collect()
    }

    /// (talkgroup, frame count) of each ended call, in end order.
    fn ended_calls(events: &[CallEvent]) -> Vec<(u16, u32)> {
        let mut talkgroups = HashMap::new();
        let mut ended = Vec::new();
        for event in events {
            match event {
                CallEvent::Started(start) => {
                    talkgroups.insert(start.id, start.talkgroup.value());
                }
                CallEvent::Ended(end) => ended.push((talkgroups[&end.id], end.frame_count)),
                CallEvent::Audio(_) | CallEvent::Updated(_) => {}
            }
        }
        ended
    }

    #[test]
    fn lagging_voice_reaches_the_call_stream_before_a_later_grant() {
        let mut manager = drop_when_lagging_manager();
        let frequency = Frequency::from_hz(852_000_000);
        let (gate_sender, gate) = crossbeam_channel::bounded::<()>(0);
        // Talkgroup 100 talks until sample 1000. Talkgroup 200 is granted
        // at sample 2000 and talks at 2500.
        let script = frames_at(vec![500, 800, 1000, 2500]);
        insert_lagging_channel(&mut manager, frequency, script, gate);
        let mut calls = CallStream::new();
        let mut call_events = Vec::new();
        for grant in manager.handle_grants(&[explicit_grant(frequency, 100)]) {
            calls.handle_grant(grant, &mut call_events);
        }

        let mut inputs = run_samples(&mut manager, 2000);
        assert!(inputs.is_empty(), "the lagging thread holds the watermark");
        let ready = manager.handle_grants(&[explicit_grant(frequency, 200)]);
        assert!(ready.is_empty(), "the grant waits for earlier voice");

        // The thread catches up: its voice from sample 1000 now arrives
        // after the grant from sample 2000.
        drop(gate_sender);
        inputs.extend(run_samples(&mut manager, 1000));
        manager.finish(&mut inputs);

        assert_eq!(
            input_labels(&inputs),
            [
                "voice 500",
                "voice 800",
                "voice 1000",
                "grant 200",
                "voice 2500"
            ]
        );
        for input in &inputs {
            calls.handle_input(input, &mut call_events);
        }
        calls.finish(&mut call_events);
        assert_eq!(
            ended_calls(&call_events),
            [(100, 3), (200, 1)],
            "every frame is attributed to the talkgroup it was sent on"
        );
        assert_eq!(manager.late_voice_events(), 0);
    }

    #[test]
    fn voice_beyond_the_reorder_window_is_dropped_and_counted() {
        let mut config = make_config();
        config.sample_rate = FAKE_SAMPLE_RATE;
        config.iq_delivery = IqDelivery::DropWhenLagging;
        // Longer than the test, so the stalled channel never expires.
        config.call_timeout_seconds = 3_600.0;
        let mut manager = ChannelManager::new(config);
        let frequency = Frequency::from_hz(852_000_000);
        let (gate_sender, gate) = crossbeam_channel::bounded::<()>(0);
        insert_lagging_channel(&mut manager, frequency, frames_at(vec![1000]), gate);

        let fed = REORDER_WINDOW_SAMPLES + 2 * IQ_BATCH_SIZE as u64;
        let mut inputs = run_samples(&mut manager, fed as usize);
        assert!(
            manager.dropped_iq_batches() > 0,
            "the stalled thread's queue is full"
        );

        drop(gate_sender);
        manager.finish(&mut inputs);

        assert!(
            frame_markers(&inputs).is_empty(),
            "the watermark passed sample 1000 before the frame arrived"
        );
        assert_eq!(manager.late_voice_events(), 1);
    }

    #[test]
    fn equal_sample_inputs_release_voice_then_expiry_then_grant() {
        let mut manager = drop_when_lagging_manager();
        manager.sample_count = 100;
        let low = Frequency::from_hz(852_000_000);
        let high = Frequency::from_hz(852_006_250);
        // Held in the reverse of release order.
        manager.pending.push(PendingInput {
            sample_index: 100,
            input: CallInput::Grant(explicit_grant(low, 300)),
        });
        manager.pending.push(PendingInput {
            sample_index: 100,
            input: CallInput::Expired(high),
        });
        manager.accept_message(event_message(100, frame_event(high, 2)));
        manager.accept_message(event_message(100, frame_event(low, 1)));
        manager.accept_message(event_message(99, frame_event(high, 3)));

        let mut inputs = Vec::new();
        manager.release_ready(&mut inputs);

        assert_eq!(
            input_labels(&inputs),
            [
                "voice 3",
                "voice 1",
                "voice 2",
                "expired 852006250",
                "grant 300"
            ],
            "by sample, then voice, expiry, grant, then frequency"
        );
    }

    #[test]
    fn grants_after_a_lossless_sync_apply_at_once() {
        let mut manager = fake_manager();
        let frequency = Frequency::from_hz(852_000_000);
        let out_of_band = Frequency::from_hz(852_100_000);
        insert_fake_channel(&mut manager, frequency, true, None);
        let mut inputs = run_samples(&mut manager, 1000);

        let ready = manager.handle_grants(&[explicit_grant(frequency, 100)]);
        assert!(ready.is_empty(), "held until the next sync");
        manager.sync(&mut inputs);
        assert_eq!(input_labels(&inputs), ["grant 100"]);

        let grants = [
            explicit_grant(frequency, 200),
            explicit_grant(out_of_band, 300),
        ];
        let ready = manager.handle_grants(&grants);
        assert_eq!(ready, [explicit_grant(frequency, 200)]);
        assert!(manager.pending.is_empty(), "no pipeline, so not held");
    }

    #[test]
    fn drop_when_lagging_polls_voice_threads_once_per_batch() {
        let mut manager = drop_when_lagging_manager();
        let frequency = Frequency::from_hz(852_000_000);
        let sender = manager.message_sender.clone();
        run_samples(&mut manager, IQ_BATCH_SIZE + 1);
        let sample_index = IQ_BATCH_SIZE as u64 + 1;
        sender
            .send(event_message(sample_index, frame_event(frequency, 7)))
            .unwrap();

        let mut inputs = run_samples(&mut manager, IQ_BATCH_SIZE - 2);
        assert!(inputs.is_empty());
        assert_eq!(manager.message_receiver.len(), 1, "not polled mid-batch");

        manager.process_sample(Complex::new(0.0, 0.0), &mut inputs);
        assert_eq!(frame_markers(&inputs), [(852_000_000, 7)], "polled");
    }

    /// Wideband samples between scripted voice frames in the benchmark:
    /// 20 ms at 2.4 MS/s.
    const BENCH_FRAME_SAMPLES: usize = 48_000;

    /// Benchmark: ns per `process_sample` with
    /// [`IqDelivery::DropWhenLagging`] over 10 s of 2.4 MS/s input, with
    /// four fake voice threads each sending a voice frame every 20 ms and
    /// an LDU1 NID every 9 frames.
    ///
    /// Run with `cargo test --release -p trunker --lib
    /// bench_drop_when_lagging_process_sample -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_drop_when_lagging_process_sample() {
        let mut config = make_config();
        config.iq_delivery = IqDelivery::DropWhenLagging;
        let mut manager = ChannelManager::new(config);
        let samples = 10 * config_sample_rate();
        for index in 0..4 {
            let script = (1..samples as u64)
                .step_by(BENCH_FRAME_SAMPLES)
                .enumerate()
                .map(|(n, sample)| match n % 9 {
                    0 => (sample, ldu1()),
                    _ => (sample, frame(sample as u32)),
                })
                .collect();
            let frequency = Frequency::from_hz(852_000_000 + 12_500 * index);
            insert_emitting_channel(&mut manager, frequency, script, Duration::ZERO);
        }

        let sample = Complex::new(0.1, 0.0);
        let mut inputs = Vec::new();
        let start = Instant::now();
        for _ in 0..samples {
            manager.process_sample(sample, &mut inputs);
            inputs.clear();
        }
        let elapsed = start.elapsed();
        manager.finish(&mut inputs);

        let nanos = elapsed.as_nanos() as f64 / samples as f64;
        eprintln!("process_sample: {nanos:.1} ns/sample over {samples} samples");
    }

    /// Sample rate of [`make_config`] as a sample count per second.
    fn config_sample_rate() -> usize {
        make_config().sample_rate as usize
    }
}
