//! Voice quality measurement (#135): per frame, per call and per channel.
//!
//! The data path follows the decoder's sample-ordered event release, so
//! every figure is deterministic on file input:
//!
//! 1. Each voice thread owns a [`VoiceQualityTap`]. It classifies every
//!    voice frame ([`FrameClassifier`]), counts the frames that should have
//!    arrived but did not (lost), and attaches an [`EventQuality`] to each
//!    voice frame and NID event, with the pipeline's symbol quality since
//!    the previous one.
//! 2. The call stream sums the event qualities of each call into a
//!    [`CallQuality`] and reports it when the call ends.
//! 3. The trunked decoder sums ended calls per channel ([`QualityTally`])
//!    for the end-of-run channel summary, and the event qualities per
//!    stats interval for the `quality:` part of the stats line.
//!
//! The counters always run; `--quality` only decides whether anything is
//! printed.
//!
//! # The transmitter's end-of-transmission fill (#221)
//!
//! A transmitter completes the last LDU of a transmission with silence
//! (TIA-102.BAAA-B §7.2.3). SRRCS often uses fixed vectors for it
//! ([`TRANSMITTER_FILL_VECTORS`](crate::p25::voice::frame::TRANSMITTER_FILL_VECTORS)),
//! and the `FC0` one has an invalid b0, so the classifier counts it as
//! repeated, as a loss. Those frames are not speech and not damage, so the
//! tap moves them to a `fill` count, out of every other figure, once they
//! are proven to be the fill: a run of fill vectors in a clear
//! transmission that ends at the ninth frame of a complete LDU, directly
//! followed by a terminator. Only the run's part in that last LDU is the
//! fill. Until then they count as classified, so a run the proof does not
//! reach (a missed LDU, no terminator, a part in an earlier LDU) stays
//! repeated or silence, as before.
//!
//! # Source erasures (#224)
//!
//! SRRCS also sends the `FC0` vector in the middle of a transmission, in
//! place of voice frames: single frames and short runs between clean
//! frames. The receiver got every bit of them, so they are no RF loss,
//! and the listener gets no voice in their place. A run of `FC0` frames,
//! in one LDU or across LDUs, that a clean frame with a pitch b0 directly
//! follows in the same transmission moves from `repeated` to a
//! `source_erasure` count: out of the RF figures (`impaired_pct`), still
//! loss in `mos_estimate`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::call_stream::EndedCallQuality;
use crate::dsp::quality::{PowerMeter, SymbolQuality};
use crate::p25::nid::{DataUnit, NetworkId};
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::Frequency;
use crate::p25::voice::control::GroupVoiceTraffic;
use crate::p25::voice::crypto::CryptoAlgorithm;
use crate::p25::voice::frame::{FC0_FILL, VoiceFrame};
use crate::pipeline::Modulation;
use crate::vocoder::descramble::Bootstrap;
use crate::vocoder::{FrameClass, FrameClassifier, ReceivedFrame};

/// IMBE voice frames per LDU1 or LDU2 (TIA-102.BAAA).
pub const FRAMES_PER_LDU: u16 = 9;

/// Duration of one LDU in seconds: 9 frames of 20 ms.
const LDU_SECONDS: f64 = 0.18;

/// Longest gap between the NIDs of two LDUs of one transmission, in
/// seconds. After a longer gap the next LDU starts a new transmission.
const MAX_LDU_GAP_SECONDS: f64 = 1.0;

/// FEC-protected coded bits per IMBE frame: four Golay (23,12) and three
/// Hamming (15,11) codewords, 4 × 23 + 3 × 15.
pub const PROTECTED_BITS_PER_FRAME: u64 = 4 * 23 + 3 * 15;

/// Fewest expected frames a channel needs in a stats interval to be
/// named the worst channel on the stats line.
const MIN_WORST_CHANNEL_FRAMES: u64 = 100;

/// The classification of one decoded voice frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameQuality {
    /// What the vocoder does with the frame.
    pub class: FrameClass,
    /// FEC bit errors corrected in the frame (eT), capped at 255.
    pub corrected_bits: u8,
    /// Whether the transmission counted as encrypted when it arrived.
    pub encrypted: bool,
}

/// Frames already counted that turned out to be the transmitter's fill
/// vectors, the end-of-transmission fill (#221) or a source erasure
/// (#224), by the class they were counted in.
///
/// An exact fill vector in a clear transmission can only be classified
/// repeated (b0 = 252, or too many errors), muted or silence (b0 = 216).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FillFrames {
    /// Fill frames counted as repeated.
    pub repeated: u16,
    /// Fill frames counted as muted.
    pub muted: u16,
    /// Fill frames counted as silence.
    pub silence: u16,
    /// Bit errors corrected in the fill frames.
    pub corrected_bits: u16,
}

impl FillFrames {
    /// Add a frame to the run. Returns `false`, counting nothing, for a
    /// class a fill frame cannot have. In a clear transmission the
    /// classifier never makes a fill vector clean or corrected (`FC0`'s b0
    /// is invalid, `D80`'s is silence), so that arm only guards against a
    /// change to the classifier.
    fn add(&mut self, frame: &FrameQuality) -> bool {
        let count = match frame.class {
            FrameClass::Repeated => &mut self.repeated,
            FrameClass::Muted => &mut self.muted,
            FrameClass::Silence => &mut self.silence,
            FrameClass::Clean | FrameClass::Corrected => return false,
        };
        *count = count.saturating_add(1);
        self.corrected_bits = self
            .corrected_bits
            .saturating_add(u16::from(frame.corrected_bits));
        true
    }

    /// Add another run's frames. The sums saturate: a run that crosses
    /// LDUs has no length limit, and a short count only leaves frames
    /// counted as they were.
    pub(crate) fn merge(&mut self, other: &Self) {
        self.repeated = self.repeated.saturating_add(other.repeated);
        self.muted = self.muted.saturating_add(other.muted);
        self.silence = self.silence.saturating_add(other.silence);
        self.corrected_bits = self.corrected_bits.saturating_add(other.corrected_bits);
    }
}

/// A run of fill vectors ending at the last frame received, in complete
/// LDUs received back to back, not yet proven to be the
/// end-of-transmission fill or a source erasure.
#[derive(Debug, Clone, Copy)]
struct FillRun {
    /// The run's frames in the LDU being received, as they were counted.
    frames: FillFrames,
    /// The classifier before the first of `frames`: a proven run does not
    /// count towards the error rate εR.
    classifier: FrameClassifier,
    /// Once the run has crossed an LDU NID: its frames in earlier LDUs,
    /// and the classifier before its first frame. Only a source erasure
    /// can claim them; the end-of-transmission fill completes the last
    /// LDU (BAAA-B §7.2.3), so it is `frames` alone.
    earlier: Option<(FillFrames, FrameClassifier)>,
    /// Every frame of the run is the `FC0` vector (none is `D80`).
    fc0_only: bool,
}

impl FillRun {
    /// Carry the run on into the next LDU, whose first frame `classifier`
    /// is before.
    fn enter_next_ldu(&mut self, classifier: FrameClassifier) {
        let (earlier, _) = self
            .earlier
            .get_or_insert((FillFrames::default(), self.classifier));
        earlier.merge(&self.frames);
        self.frames = FillFrames::default();
        self.classifier = classifier;
    }

    /// The whole run, through every LDU it crossed, and the classifier
    /// before its first frame.
    fn whole(&self) -> (FillFrames, FrameClassifier) {
        match self.earlier {
            Some((mut frames, classifier)) => {
                frames.merge(&self.frames);
                (frames, classifier)
            }
            None => (self.frames, self.classifier),
        }
    }
}

/// Quality measurements a voice thread attaches to a voice frame or NID
/// event.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EventQuality {
    /// The frame's classification; `None` for a NID event.
    pub frame: Option<FrameQuality>,
    /// Frames counted earlier that this event (a terminator NID) proved to
    /// be the end-of-transmission fill: they move from their classes to
    /// the fill count.
    pub fill: FillFrames,
    /// Frames counted earlier that this event (a clean voice frame)
    /// proved to be a source erasure (#224): they move from their classes
    /// to the source erasure count.
    pub source_erasure: FillFrames,
    /// Voice frames expected but never decoded, found since the previous
    /// report: missed LDUs and frames missing from decoded LDUs.
    pub lost_frames: u16,
    /// LDUs missed within a transmission, found since the previous report.
    pub ldus_missed: u16,
    /// Transmissions that missed at least one LDU, found since the
    /// previous report (0 or 1).
    pub sync_losses: u16,
    /// Symbols demodulated since the previous report.
    pub symbols: SymbolQuality,
    /// The carrier's offset from the channel's nominal frequency, in
    /// hertz: the tap's LO correction plus what the AFC removes, once it
    /// is settled (see
    /// [`ChannelPipeline::carrier_offset_hz`](crate::pipeline::ChannelPipeline::carrier_offset_hz));
    /// for the signal feed, never in any output.
    pub carrier_offset_hz: Option<f64>,
}

/// Lost frames found but not yet reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Losses {
    lost_frames: u16,
    ldus_missed: u16,
    sync_losses: u16,
}

/// Finds the voice frames of a transmission that never decoded.
///
/// A frame is lost when its LDU was missed altogether (a gap between two
/// LDU NIDs of one transmission longer than one LDU), or when its LDU
/// synced but decoded fewer than 9 frames (a failed Golay decode, or sync
/// lost in the middle of the LDU).
#[derive(Debug)]
struct LduTracker {
    /// Wideband samples per LDU (180 ms).
    samples_per_ldu: f64,
    /// Wideband samples in [`MAX_LDU_GAP_SECONDS`].
    max_gap_samples: u64,
    /// Wideband sample of the last LDU NID of the current transmission.
    last_ldu_sample: Option<u64>,
    /// Frames decoded in the LDU being received, if one is.
    frames_in_ldu: Option<u16>,
    /// Whether the current transmission has already missed an LDU.
    transmission_lost_sync: bool,
    /// Losses not yet reported.
    pending: Losses,
}

impl LduTracker {
    fn new(sample_rate: u32) -> Self {
        let sample_rate = f64::from(sample_rate);
        Self {
            samples_per_ldu: sample_rate * LDU_SECONDS,
            max_gap_samples: (sample_rate * MAX_LDU_GAP_SECONDS) as u64,
            last_ldu_sample: None,
            frames_in_ldu: None,
            transmission_lost_sync: false,
            pending: Losses::default(),
        }
    }

    /// A NID for `data_unit` was decoded at wideband sample `sample`: it
    /// ends the LDU being received, and an LDU NID starts the next one.
    fn on_nid(&mut self, data_unit: DataUnit, sample: u64) {
        self.close_ldu();
        match data_unit {
            DataUnit::VoiceLcFrameGroup | DataUnit::VoiceCcFrameGroup => {
                self.count_missed_ldus(sample);
                self.last_ldu_sample = Some(sample);
                self.frames_in_ldu = Some(0);
            }
            DataUnit::VoiceHeader
            | DataUnit::VoiceSimpleTerminator
            | DataUnit::VoiceLcTerminator => self.end_transmission(),
            _ => {}
        }
    }

    /// A voice frame of the current LDU was decoded.
    fn on_frame(&mut self) {
        if let Some(frames) = self.frames_in_ldu.as_mut() {
            *frames += 1;
        }
    }

    /// Count the frames the LDU being received did not decode: those
    /// that failed their FEC decode, and those after sync was lost.
    fn close_ldu(&mut self) {
        if let Some(frames) = self.frames_in_ldu.take() {
            self.pending.lost_frames += FRAMES_PER_LDU.saturating_sub(frames);
        }
    }

    /// Count the LDUs missed between the last LDU NID and one at `sample`.
    fn count_missed_ldus(&mut self, sample: u64) {
        let Some(last) = self.last_ldu_sample else {
            return;
        };
        let gap = sample.saturating_sub(last);
        if gap >= self.max_gap_samples {
            self.end_transmission();
            return;
        }
        let missed = self.ldu_periods(gap).saturating_sub(1);
        if missed == 0 {
            return;
        }
        self.pending.ldus_missed += missed;
        self.pending.lost_frames += missed * FRAMES_PER_LDU;
        if !self.transmission_lost_sync {
            self.transmission_lost_sync = true;
            self.pending.sync_losses += 1;
        }
    }

    /// LDU periods (180 ms) in `gap` samples, rounded.
    fn ldu_periods(&self, gap: u64) -> u16 {
        (gap as f64 / self.samples_per_ldu).round() as u16
    }

    /// Whether the LDU being received decoded all 9 frames, and a data
    /// unit at `sample` directly follows it, with no LDU missed between.
    fn ldu_complete_before(&self, sample: u64) -> bool {
        self.frames_in_ldu == Some(FRAMES_PER_LDU)
            && self
                .last_ldu_sample
                .is_some_and(|last| self.ldu_periods(sample.saturating_sub(last)) <= 1)
    }

    /// Forget the current transmission (at a header or terminator).
    fn end_transmission(&mut self) {
        self.last_ldu_sample = None;
        self.transmission_lost_sync = false;
    }

    fn take_losses(&mut self) -> Losses {
        std::mem::take(&mut self.pending)
    }
}

/// Encryption votes of the current transmission on one voice channel.
///
/// The header's algorithm, the LDU2 encryption sync's algorithm and the
/// link control's protected service option each vote. A single vote is
/// not trusted: on a weak channel a garbled ESS can decode as any
/// algorithm. A NID that does not continue a voice superframe (HDU,
/// terminators, anything else) starts a new transmission and clears the
/// votes. The link control after a terminator NID is the TDULC's, which
/// describes the transmission that just ended, so it does not vote. The
/// voice thread's quality tap and the call stream both run one per channel
/// over the same events (#161).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncryptionVotes {
    encrypted: u16,
    clear: u16,
    /// The last NID was a terminator.
    after_terminator: bool,
}

impl EncryptionVotes {
    /// Count one vote.
    pub fn vote(&mut self, encrypted: bool) {
        if encrypted {
            self.encrypted = self.encrypted.saturating_add(1);
        } else {
            self.clear = self.clear.saturating_add(1);
        }
    }

    /// Apply a voice channel event: a NID outside a voice superframe
    /// clears the votes, and a header, ESS or group voice link control
    /// votes, except a terminator's link control. Other events change
    /// nothing.
    pub fn observe(&mut self, event: &ReceiverEvent) {
        match event {
            ReceiverEvent::Nid(nid) => {
                if !matches!(
                    nid.data_unit,
                    DataUnit::VoiceLcFrameGroup | DataUnit::VoiceCcFrameGroup
                ) {
                    *self = Self::default();
                }
                self.after_terminator = matches!(
                    nid.data_unit,
                    DataUnit::VoiceSimpleTerminator | DataUnit::VoiceLcTerminator
                );
            }
            ReceiverEvent::VoiceHeader(header) => self.vote(is_encrypting(header.algorithm())),
            ReceiverEvent::CryptoControl(crypto) => self.vote(is_encrypting(crypto.algorithm())),
            ReceiverEvent::LinkControl(lc) => {
                if let Some(user) = GroupVoiceTraffic::from_link_control(*lc)
                    && !self.after_terminator
                {
                    self.vote(user.service_options().protected());
                }
            }
            _ => {}
        }
    }

    /// Whether most votes say encrypted (no votes: clear).
    pub fn is_encrypted(&self) -> bool {
        self.encrypted > self.clear
    }

    /// The strict-majority verdict for gating audio: `Some(true)` when
    /// encrypted votes outnumber clear ones, `Some(false)` when clear votes
    /// outnumber encrypted ones, and `None` before any vote or on a tie.
    ///
    /// Unlike [`Self::is_encrypted`], which labels frame quality, a tie is
    /// not clear: one disagreeing vote must never release audio of an
    /// encrypted transmission (#161), so callers hold audio until the tie
    /// breaks.
    pub fn verdict(&self) -> Option<bool> {
        match self.encrypted.cmp(&self.clear) {
            std::cmp::Ordering::Greater => Some(true),
            std::cmp::Ordering::Less => Some(false),
            std::cmp::Ordering::Equal => None,
        }
    }
}

/// Whether a crypto algorithm encrypts: anything but ALGID 0x80
/// (TIA-102.AABF), including Accordion (0x00) and unknown values.
fn is_encrypting(algorithm: CryptoAlgorithm) -> bool {
    !matches!(algorithm, CryptoAlgorithm::Unencrypted)
}

/// The quality measurement a voice thread runs on its channel's events.
#[derive(Debug)]
pub struct VoiceQualityTap {
    classifier: FrameClassifier,
    votes: EncryptionVotes,
    ldus: LduTracker,
    /// Fill vectors ending the LDU being received, if any.
    fill_run: Option<FillRun>,
}

impl VoiceQualityTap {
    /// A tap for a channel decoded from a wideband capture at
    /// `sample_rate` hertz.
    pub fn new(sample_rate: u32) -> Self {
        Self {
            classifier: FrameClassifier::new(),
            votes: EncryptionVotes::default(),
            ldus: LduTracker::new(sample_rate),
            fill_run: None,
        }
    }

    /// Observe a pipeline event completed at wideband sample
    /// `sample_index`.
    ///
    /// Returns the quality to attach for a voice frame or a NID, with
    /// `symbols` left empty for the caller to fill in; `None` for any
    /// other event.
    pub fn observe(&mut self, event: &ReceiverEvent, sample_index: u64) -> Option<EventQuality> {
        self.votes.observe(event);
        let (frame, fill, source_erasure) = match event {
            ReceiverEvent::Nid(nid) => {
                let fill = self.proven_fill(nid, sample_index);
                self.ldus.on_nid(nid.data_unit, sample_index);
                (None, fill, FillFrames::default())
            }
            ReceiverEvent::VoiceFrame(voice_frame) => {
                self.ldus.on_frame();
                let source_erasure = self.proven_source_erasure(voice_frame);
                let before = self.classifier;
                let quality = self.classify(&ReceivedFrame::from(voice_frame));
                self.track_fill(voice_frame, &quality, before);
                (Some(quality), FillFrames::default(), source_erasure)
            }
            _ => return None,
        };
        let losses = self.ldus.take_losses();
        Some(EventQuality {
            frame,
            fill,
            source_erasure,
            lost_frames: losses.lost_frames,
            ldus_missed: losses.ldus_missed,
            sync_losses: losses.sync_losses,
            symbols: SymbolQuality::default(),
            carrier_offset_hz: None,
        })
    }

    /// Extend the run of fill vectors with a frame just classified, or end
    /// the run if the frame cannot be part of one: speech, an encrypted
    /// transmission (whose b0 is ciphertext), or no LDU to place it in.
    /// `before` is the classifier before the frame.
    fn track_fill(&mut self, frame: &VoiceFrame, quality: &FrameQuality, before: FrameClassifier) {
        let candidate =
            frame.is_transmitter_fill() && !quality.encrypted && self.ldus.frames_in_ldu.is_some();
        if !candidate {
            self.fill_run = None;
            return;
        }
        let run = self.fill_run.get_or_insert(FillRun {
            frames: FillFrames::default(),
            classifier: before,
            earlier: None,
            fc0_only: true,
        });
        run.fc0_only &= frame.chunks == FC0_FILL;
        if !run.frames.add(quality) {
            self.fill_run = None;
        }
    }

    /// The fill run before `nid`, at wideband sample `sample`, if `nid`
    /// proves it the end-of-transmission fill. Every NID that follows a
    /// run must have decoded, and the run's LDU must have decoded all 9
    /// frames (so the run reaches the ninth) and directly precede it.
    /// Then an LDU NID carries the run on into its LDU, for a source
    /// erasure to claim. A terminator proves the run's part in the last
    /// LDU the fill and leaves the error rate where it was before that
    /// part; a part in earlier LDUs stays as counted, as BAAA-B §7.2.3
    /// fills only the last LDU. Any other NID ends the run as it was
    /// counted.
    fn proven_fill(&mut self, nid: &NetworkId, sample: u64) -> FillFrames {
        let Some(mut run) = self.fill_run.take() else {
            return FillFrames::default();
        };
        if !(nid.integrity_ok && self.ldus.ldu_complete_before(sample)) {
            return FillFrames::default();
        }
        match nid.data_unit {
            DataUnit::VoiceLcFrameGroup | DataUnit::VoiceCcFrameGroup => {
                run.enter_next_ldu(self.classifier);
                self.fill_run = Some(run);
                FillFrames::default()
            }
            DataUnit::VoiceSimpleTerminator | DataUnit::VoiceLcTerminator => {
                self.classifier = run.classifier;
                run.frames
            }
            _ => FillFrames::default(),
        }
    }

    /// The fill run before `frame`, if `frame` proves it a source erasure
    /// (#224): every frame of the run is `FC0`, and `frame` is a clean
    /// voice frame (a pitch b0, as the IMBE silence frame has too, and no
    /// corrected bits) in the same clear transmission, so the
    /// transmission went on after the run. The whole run counts, through
    /// every LDU it crossed. A proven run leaves the error rate where it
    /// was before the run, for `frame` to be classified with. Any other
    /// frame that is not fill ends the run as it was counted.
    fn proven_source_erasure(&mut self, frame: &VoiceFrame) -> FillFrames {
        if frame.is_transmitter_fill() {
            return FillFrames::default();
        }
        let Some(run) = self.fill_run.take() else {
            return FillFrames::default();
        };
        let clean_speech = frame.total_errors() == 0
            && matches!(Bootstrap::new(&frame.chunks), Bootstrap::Period(_));
        if !(run.fc0_only && clean_speech && !self.votes.is_encrypted()) {
            return FillFrames::default();
        }
        let (frames, classifier) = run.whole();
        self.classifier = classifier;
        frames
    }

    fn classify(&mut self, frame: &ReceivedFrame) -> FrameQuality {
        let encrypted = self.votes.is_encrypted();
        let corrected: usize = frame.errors.iter().sum();
        FrameQuality {
            class: self.classifier.classify(frame, encrypted),
            corrected_bits: u8::try_from(corrected).unwrap_or(u8::MAX),
            encrypted,
        }
    }
}

/// Quality sums of a call, or of every call on a channel.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CallQuality {
    /// Frames decoded with no bit errors.
    pub clean: u64,
    /// Frames decoded with corrected bit errors.
    pub corrected: u64,
    /// Frames the vocoder repeats.
    pub repeated: u64,
    /// Frames the vocoder mutes.
    pub muted: u64,
    /// Silence frames sent by the encoder.
    pub silence: u64,
    /// The transmitter's end-of-transmission fill (#221): decoded, but in
    /// no other count, so not in the decoded or expected frames.
    pub fill: u64,
    /// The transmitter's `FC0` vector in place of voice, with a clean
    /// voice frame after it (#224): decoded and expected, received as
    /// sent, but no voice for the listener. In no class, and not impaired.
    pub source_erasure: u64,
    /// Frames expected but never decoded.
    pub lost: u64,
    /// FEC bit errors corrected over the decoded frames (Σ eT), fill and
    /// source erasures excluded: their corrected bits are the vector's
    /// own, not channel errors.
    pub corrected_bits: u64,
    /// Decoded frames that arrived while their transmission counted as
    /// encrypted.
    pub encrypted_frames: u64,
    /// Transmissions that missed at least one LDU.
    pub sync_losses: u64,
    /// LDUs missed within transmissions.
    pub ldus_missed: u64,
    /// Demodulated symbols.
    pub symbols: SymbolQuality,
}

impl CallQuality {
    /// Add an event's measurements.
    pub fn add(&mut self, event: &EventQuality) {
        self.add_counts(event);
        self.apply_moves(&event.fill, &event.source_erasure);
    }

    /// Add an event's measurements, but not its moves of frames proven
    /// to be fill or source erasures: a caller that splits a call into
    /// spans keeps those apart and applies them with
    /// [`apply_moves`](Self::apply_moves) once the spans are merged, so
    /// a run that crosses spans moves the frames it counted.
    pub(crate) fn add_counts(&mut self, event: &EventQuality) {
        if let Some(frame) = event.frame {
            *self.class_count(frame.class) += 1;
            self.corrected_bits += u64::from(frame.corrected_bits);
            self.encrypted_frames += u64::from(frame.encrypted);
        }
        self.lost += u64::from(event.lost_frames);
        self.ldus_missed += u64::from(event.ldus_missed);
        self.sync_losses += u64::from(event.sync_losses);
        self.symbols.merge(&event.symbols);
    }

    /// Move frames proven to be the end-of-transmission fill and source
    /// erasures out of the classes they were counted in.
    pub(crate) fn apply_moves(&mut self, fill: &FillFrames, source_erasure: &FillFrames) {
        self.fill += self.take_counted(fill);
        self.source_erasure += self.take_counted(source_erasure);
    }

    /// Add another call's sums.
    pub fn merge(&mut self, other: &Self) {
        self.clean += other.clean;
        self.corrected += other.corrected;
        self.repeated += other.repeated;
        self.muted += other.muted;
        self.silence += other.silence;
        self.fill += other.fill;
        self.source_erasure += other.source_erasure;
        self.lost += other.lost;
        self.corrected_bits += other.corrected_bits;
        self.encrypted_frames += other.encrypted_frames;
        self.sync_losses += other.sync_losses;
        self.ldus_missed += other.ldus_missed;
        self.symbols.merge(&other.symbols);
    }

    /// Take frames proven to be fill vectors out of the classes they were
    /// counted in, and their corrected bits out of `corrected_bits`;
    /// returns the frames taken. Only frames these sums hold can be
    /// taken, so the counts never go negative. A stats interval (or, in
    /// principle, a call) that begins inside a run holds only part of it,
    /// and then this can take frames of the same class that are not the
    /// run's: a real repeat counted earlier in the interval. In practice
    /// that touches only the stats line's `quality:` part, as a call holds
    /// its whole run.
    fn take_counted(&mut self, frames: &FillFrames) -> u64 {
        let mut taken = 0;
        for (count, run_frames) in [
            (&mut self.repeated, frames.repeated),
            (&mut self.muted, frames.muted),
            (&mut self.silence, frames.silence),
        ] {
            let moved = u64::from(run_frames).min(*count);
            *count -= moved;
            taken += moved;
        }
        self.corrected_bits = self
            .corrected_bits
            .saturating_sub(u64::from(frames.corrected_bits));
        taken
    }

    fn class_count(&mut self, class: FrameClass) -> &mut u64 {
        match class {
            FrameClass::Clean => &mut self.clean,
            FrameClass::Corrected => &mut self.corrected,
            FrameClass::Repeated => &mut self.repeated,
            FrameClass::Muted => &mut self.muted,
            FrameClass::Silence => &mut self.silence,
        }
    }

    /// Frames decoded, whatever their class, and source erasures; the
    /// fill excepted.
    pub fn decoded_frames(&self) -> u64 {
        self.clean
            + self.corrected
            + self.repeated
            + self.muted
            + self.silence
            + self.source_erasure
    }

    /// Frames expected: decoded plus lost.
    pub fn expected_frames(&self) -> u64 {
        self.decoded_frames() + self.lost
    }

    /// Frames the receive path damaged or lost: repeated, muted or lost.
    /// Source erasures arrived as sent, so they are not impaired.
    pub fn impaired_frames(&self) -> u64 {
        self.repeated + self.muted + self.lost
    }

    /// Whether most decoded frames arrived in encrypted transmissions.
    pub fn is_encrypted(&self) -> bool {
        self.encrypted_frames * 2 > self.decoded_frames()
    }

    /// Percentage of expected frames that are impaired, or `None` with no
    /// frames expected.
    pub fn impaired_pct(&self) -> Option<f64> {
        percent(self.impaired_frames(), self.expected_frames())
    }

    /// Percentage of expected frames whose speech the listener does not
    /// hear: the impaired frames and the source erasures. `None` with no
    /// frames expected.
    pub fn speech_loss_pct(&self) -> Option<f64> {
        percent(
            self.impaired_frames() + self.source_erasure,
            self.expected_frames(),
        )
    }
}

/// `part` as a percentage of `whole`, or `None` when `whole` is 0.
pub fn percent(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| 100.0 * part as f64 / whole as f64)
}

/// What a channel carried in a decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChannelRole {
    /// A voice channel.
    Voice,
    /// A control channel.
    Control,
}

impl ChannelRole {
    /// The role's name in JSON and the summary table.
    pub fn name(self) -> &'static str {
        match self {
            Self::Voice => "voice",
            Self::Control => "control",
        }
    }
}

/// One channel's quality over a whole decode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelQuality {
    /// Channel frequency.
    pub frequency: Frequency,
    /// Voice or control channel.
    pub role: ChannelRole,
    /// Calls that ended on the channel (0 for a control channel).
    pub calls: u64,
    /// Sums over those calls (symbols only, for a control channel).
    pub quality: CallQuality,
    /// Power while the voice channel was idle (voice channels only).
    pub idle_power: PowerMeter,
    /// A control channel's carrier offset from its nominal frequency at
    /// the end of the run, in hertz, once its AFC knew it (#162); `None`
    /// for voice channels and C4FM.
    pub carrier_offset_hz: Option<f64>,
}

/// Voice quality per channel and per stats interval, for `--quality`.
#[derive(Debug)]
pub struct QualityTally {
    modulation: Modulation,
    /// Calls ended per voice channel, and their summed quality.
    voice: BTreeMap<Frequency, (u64, CallQuality)>,
    /// Symbols decoded per control channel, and its latest known carrier
    /// offset in hertz.
    control: BTreeMap<Frequency, (SymbolQuality, Option<f64>)>,
    /// Voice quality per channel since the last stats line.
    interval: BTreeMap<Frequency, CallQuality>,
}

impl QualityTally {
    /// An empty tally for a decode of `modulation`.
    pub fn new(modulation: Modulation) -> Self {
        Self {
            modulation,
            voice: BTreeMap::new(),
            control: BTreeMap::new(),
            interval: BTreeMap::new(),
        }
    }

    /// The modulation the figures are derived for.
    pub fn modulation(&self) -> Modulation {
        self.modulation
    }

    /// Count a voice event's quality in the current stats interval.
    pub fn note_voice_event(&mut self, frequency: Frequency, quality: &EventQuality) {
        self.interval.entry(frequency).or_default().add(quality);
    }

    /// Add an ended call to its channel's totals.
    pub fn note_ended_call(&mut self, ended: &EndedCallQuality) {
        let (calls, quality) = self.voice.entry(ended.frequency).or_default();
        *calls += 1;
        quality.merge(&ended.quality);
    }

    /// Add symbols decoded on the control channel at `frequency`, and
    /// note its carrier offset in hertz, if known.
    pub fn note_control_symbols(
        &mut self,
        frequency: Frequency,
        symbols: &SymbolQuality,
        carrier_offset_hz: Option<f64>,
    ) {
        let (total, offset) = self.control.entry(frequency).or_default();
        total.merge(symbols);
        if carrier_offset_hz.is_some() {
            *offset = carrier_offset_hz;
        }
    }

    /// The stats line suffix for the interval since the last call, which
    /// starts a new interval:
    /// ` quality: vf=812 impaired=4.2% snr=13.8dB worst=852.7375/18.3%`.
    pub fn stats_suffix(&mut self) -> String {
        let interval = std::mem::take(&mut self.interval);
        let mut total = CallQuality::default();
        for quality in interval.values() {
            total.merge(quality);
        }
        let worst = interval
            .iter()
            .filter(|(_, quality)| quality.expected_frames() >= MIN_WORST_CHANNEL_FRAMES)
            .filter_map(|(frequency, quality)| Some((*frequency, quality.impaired_pct()?)))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        let snr = total.symbols.metrics(self.modulation).snr_est_db;
        let mut suffix = format!(" quality: vf={}", total.decoded_frames());
        let _ = write!(
            suffix,
            " impaired={}",
            format_option(total.impaired_pct(), "%")
        );
        let _ = write!(suffix, " snr={}", format_option(snr, "dB"));
        match worst {
            Some((frequency, impaired)) => {
                let _ = write!(suffix, " worst={}/{impaired:.1}%", frequency.mhz());
            }
            None => suffix.push_str(" worst=-"),
        }
        suffix
    }

    /// Every channel's quality, by frequency then role (voice first):
    /// voice channels with an ended call or idle power, and control
    /// channels.
    pub fn channels(&self, idle_power: &BTreeMap<Frequency, PowerMeter>) -> Vec<ChannelQuality> {
        let voice_frequencies: BTreeSet<Frequency> = self
            .voice
            .keys()
            .chain(idle_power.keys())
            .copied()
            .collect();
        let voice = voice_frequencies.into_iter().map(|frequency| {
            let (calls, quality) = self.voice.get(&frequency).copied().unwrap_or_default();
            ChannelQuality {
                frequency,
                role: ChannelRole::Voice,
                calls,
                quality,
                idle_power: idle_power.get(&frequency).copied().unwrap_or_default(),
                carrier_offset_hz: None,
            }
        });
        let control =
            self.control.iter().map(
                |(&frequency, &(symbols, carrier_offset_hz))| ChannelQuality {
                    frequency,
                    role: ChannelRole::Control,
                    calls: 0,
                    quality: CallQuality {
                        symbols,
                        ..CallQuality::default()
                    },
                    idle_power: PowerMeter::default(),
                    carrier_offset_hz,
                },
            );
        let mut channels: Vec<ChannelQuality> = voice.chain(control).collect();
        channels.sort_by_key(|channel| (channel.frequency, channel.role));
        channels
    }

    /// A table of the channel summaries for the end of a stats-mode run.
    pub fn summary_table(&self, idle_power: &BTreeMap<Frequency, PowerMeter>) -> String {
        let mut table = String::from(
            "quality summary:\n  frequency  role     calls  frames  clean%  corr%   rep%  mute%  \
             lost%  impaired%  evm_db  snr_db  power_dbfs  idle_dbfs\n",
        );
        for channel in self.channels(idle_power) {
            let quality = &channel.quality;
            let expected = quality.expected_frames();
            let pct = |count| format_option(percent(count, expected), "");
            let metrics = quality.symbols.metrics(self.modulation);
            let _ = writeln!(
                table,
                "  {:<9}  {:<7}  {:>5}  {:>6}  {:>6}  {:>5}  {:>5}  {:>5}  {:>5}  {:>9}  {:>6}  {:>6}  {:>10}  {:>9}",
                channel.frequency.mhz(),
                channel.role.name(),
                channel.calls,
                expected,
                pct(quality.clean),
                pct(quality.corrected),
                pct(quality.repeated),
                pct(quality.muted),
                pct(quality.lost),
                format_option(quality.impaired_pct(), ""),
                format_option(metrics.evm_db, ""),
                format_option(metrics.snr_est_db, ""),
                format_option(metrics.power_dbfs, ""),
                format_option(channel.idle_power.dbfs(), ""),
            );
        }
        table
    }
}

/// A figure with one decimal and a unit, or `-` when there is none.
fn format_option(value: Option<f64>, unit: &str) -> String {
    value.map_or_else(|| "-".to_string(), |value| format!("{value:.1}{unit}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_tracker::CallId;
    use crate::p25::nid::NetworkId;
    use crate::p25::types::{Nac, TalkgroupId};
    use crate::p25::voice::control::LinkControlFields;
    use crate::p25::voice::crypto::CryptoControlFields;
    use crate::p25::voice::frame::{D80_FILL, FC0_FILL};
    use crate::p25::voice::header::VoiceHeaderFields;

    /// A sample rate where one LDU (180 ms) is 900 samples and 1 s is 5,000.
    const SAMPLE_RATE: u32 = 5_000;
    const LDU: u64 = 900;

    fn nid(data_unit: DataUnit) -> ReceiverEvent {
        ReceiverEvent::Nid(NetworkId {
            access_code: Nac::new(0x5FC),
            data_unit,
            integrity_ok: true,
        })
    }

    /// A clean voice frame with b0 = 100 and `errors` corrected bits in u_6.
    fn voice_frame(errors: usize) -> ReceiverEvent {
        ReceiverEvent::VoiceFrame(VoiceFrame {
            chunks: [100 >> 2 << 6, 0, 0, 0, 0, 0, 0, 0],
            errors: [0, 0, 0, 0, 0, 0, errors],
        })
    }

    /// A voice frame whose b0 (255) is invalid unless the call is encrypted.
    fn invalid_b0_frame() -> ReceiverEvent {
        ReceiverEvent::VoiceFrame(VoiceFrame {
            chunks: [0xFC0, 0, 0, 0, 0, 0, 0, 0b110],
            errors: [0; 7],
        })
    }

    /// Feed one LDU at `sample`: its NID and `frames` voice frames.
    fn feed_ldu(tap: &mut VoiceQualityTap, sample: u64, frames: usize) -> Vec<EventQuality> {
        let mut qualities = Vec::new();
        qualities.extend(tap.observe(&nid(DataUnit::VoiceLcFrameGroup), sample));
        for _ in 0..frames {
            qualities.extend(tap.observe(&voice_frame(0), sample));
        }
        qualities
    }

    fn total(qualities: &[EventQuality]) -> CallQuality {
        let mut call = CallQuality::default();
        for quality in qualities {
            call.add(quality);
        }
        call
    }

    #[test]
    fn ldu_spacing_is_180_ms() {
        let tracker = LduTracker::new(SAMPLE_RATE);
        assert_eq!(tracker.samples_per_ldu, LDU as f64);
        assert_eq!(tracker.max_gap_samples, 5_000);
    }

    #[test]
    fn complete_back_to_back_ldus_lose_nothing() {
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        let mut qualities = Vec::new();
        for ldu in 0..4 {
            qualities.extend(feed_ldu(&mut tap, ldu * LDU, 9));
        }
        qualities.extend(tap.observe(&nid(DataUnit::VoiceSimpleTerminator), 4 * LDU));
        let call = total(&qualities);
        assert_eq!(call.clean, 36);
        assert_eq!(call.lost, 0);
        assert_eq!(call.sync_losses, 0);
    }

    #[test]
    fn frames_missing_from_an_ldu_are_lost_at_its_end() {
        for end in [DataUnit::VoiceCcFrameGroup, DataUnit::VoiceSimpleTerminator] {
            let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
            feed_ldu(&mut tap, 0, 7);
            let at_end = tap.observe(&nid(end), LDU).unwrap();
            assert_eq!(at_end.lost_frames, 2, "{end:?}");
            assert_eq!(at_end.frame, None);
            assert_eq!(at_end.sync_losses, 0, "the LDU itself synced");
        }
    }

    #[test]
    fn missed_ldus_are_lost_and_counted_once_per_transmission() {
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        let mut qualities = feed_ldu(&mut tap, 0, 9);
        // Two LDUs missed, then one, in the same transmission.
        qualities.extend(feed_ldu(&mut tap, 3 * LDU, 9));
        qualities.extend(feed_ldu(&mut tap, 5 * LDU, 9));
        let call = total(&qualities);
        assert_eq!(call.ldus_missed, 3);
        assert_eq!(call.lost, 27);
        assert_eq!(call.sync_losses, 1);
        // A new transmission can lose sync again.
        tap.observe(&nid(DataUnit::VoiceSimpleTerminator), 6 * LDU);
        feed_ldu(&mut tap, 10 * LDU, 9);
        let later = feed_ldu(&mut tap, 12 * LDU, 9);
        assert_eq!(total(&later).sync_losses, 1);
    }

    #[test]
    fn a_long_gap_starts_a_new_transmission() {
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        feed_ldu(&mut tap, 0, 9);
        // 1 s = 5,000 samples: not a missed run of LDUs.
        let later = feed_ldu(&mut tap, 5_000, 9);
        assert_eq!(total(&later).lost, 0);
        // Just under 1 s is: round(4999 / 900) - 1 = 5 LDUs.
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        feed_ldu(&mut tap, 0, 9);
        let later = feed_ldu(&mut tap, 4_999, 9);
        assert_eq!(total(&later).ldus_missed, 5);
    }

    #[test]
    fn a_header_or_terminator_ends_the_transmission() {
        for boundary in [
            DataUnit::VoiceHeader,
            DataUnit::VoiceSimpleTerminator,
            DataUnit::VoiceLcTerminator,
        ] {
            let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
            feed_ldu(&mut tap, 0, 9);
            tap.observe(&nid(boundary), LDU);
            let next = feed_ldu(&mut tap, 3 * LDU, 9);
            assert_eq!(total(&next).lost, 0, "{boundary:?}");
        }
    }

    #[test]
    fn other_events_carry_no_quality() {
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        assert_eq!(tap.observe(&ReceiverEvent::DataFragment(0), 0), None);
    }

    #[test]
    fn frames_report_their_class_and_corrected_bits() {
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        let quality = tap.observe(&voice_frame(3), 0).unwrap();
        let frame = quality.frame.unwrap();
        assert_eq!(frame.class, FrameClass::Corrected);
        assert_eq!(frame.corrected_bits, 3);
        assert!(!frame.encrypted);
    }

    fn header(algorithm: u8) -> ReceiverEvent {
        let mut bytes = [0u8; 15];
        bytes[10] = algorithm;
        ReceiverEvent::VoiceHeader(VoiceHeaderFields::new(bytes))
    }

    fn crypto(algorithm: u8) -> ReceiverEvent {
        let mut bytes = [0u8; 12];
        bytes[9] = algorithm;
        ReceiverEvent::CryptoControl(CryptoControlFields::new(bytes))
    }

    /// A GRP_V_CH_USR link control for synthetic talkgroup 4101 and unit
    /// 1001, protected or not (service options P bit, $40).
    fn group_voice_link_control(protected: bool) -> ReceiverEvent {
        let options = if protected { 0x40 } else { 0x00 };
        let [t1, t0] = 4101_u16.to_be_bytes();
        let [_, s2, s1, s0] = 1001_u32.to_be_bytes();
        ReceiverEvent::LinkControl(LinkControlFields::new([
            0x00, 0x00, options, 0, t1, t0, s2, s1, s0,
        ]))
    }

    #[test]
    fn encrypted_transmission_skips_the_b0_rules() {
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        tap.observe(&nid(DataUnit::VoiceHeader), 0);
        tap.observe(&header(0x84), 0);
        let frame = tap.observe(&invalid_b0_frame(), 0).unwrap().frame.unwrap();
        assert!(frame.encrypted);
        assert_eq!(frame.class, FrameClass::Clean);
    }

    #[test]
    fn clear_transmission_repeats_invalid_b0() {
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        tap.observe(&header(0x80), 0);
        let frame = tap.observe(&invalid_b0_frame(), 0).unwrap().frame.unwrap();
        assert!(!frame.encrypted);
        assert_eq!(frame.class, FrameClass::Repeated);
    }

    #[test]
    fn one_garbled_vote_does_not_outvote_the_others() {
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        tap.observe(&header(0x80), 0);
        tap.observe(&crypto(0x80), 0);
        tap.observe(&crypto(0x00), 0);
        let frame = tap.observe(&voice_frame(0), 0).unwrap().frame.unwrap();
        assert!(!frame.encrypted);
    }

    #[test]
    fn verdict_is_none_until_the_first_vote_and_on_a_tie() {
        let mut votes = EncryptionVotes::default();
        assert_eq!(votes.verdict(), None);
        votes.observe(&crypto(0x84));
        assert_eq!(votes.verdict(), Some(true));
        votes.observe(&header(0x80));
        assert_eq!(votes.verdict(), None, "a tie is undecided");
        assert!(!votes.is_encrypted(), "a tie is clear for quality");
        votes.observe(&header(0x80));
        assert_eq!(votes.verdict(), Some(false));
        votes.observe(&nid(DataUnit::VoiceLcFrameGroup));
        assert_eq!(votes.verdict(), Some(false), "an LDU continues the votes");
        votes.observe(&nid(DataUnit::VoiceLcTerminator));
        assert_eq!(votes.verdict(), None, "a terminator clears them");
    }

    #[test]
    fn a_terminators_link_control_does_not_vote() {
        let mut votes = EncryptionVotes::default();
        votes.observe(&nid(DataUnit::VoiceLcTerminator));
        votes.observe(&group_voice_link_control(false));
        assert_eq!(votes.verdict(), None, "the TDULC describes the old call");
        votes.observe(&nid(DataUnit::VoiceLcFrameGroup));
        votes.observe(&group_voice_link_control(true));
        assert_eq!(votes.verdict(), Some(true), "an LDU1's link control votes");
    }

    #[test]
    fn accordion_and_unknown_algorithms_count_as_encrypted() {
        for algorithm in [0x00, 0x37, 0xFF] {
            let mut votes = EncryptionVotes::default();
            votes.observe(&crypto(algorithm));
            assert_eq!(votes.verdict(), Some(true), "ALGID 0x{algorithm:02X}");
        }
    }

    /// Pins down a known limit: on late entry (no header), an encrypted
    /// transmission's first LDU is classified before any vote arrives,
    /// so its frames count as clear. The LDU2's ESS then votes.
    #[test]
    fn late_entry_counts_frames_before_the_first_vote_as_clear() {
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        tap.observe(&nid(DataUnit::VoiceLcFrameGroup), 0);
        let early = tap.observe(&invalid_b0_frame(), 0).unwrap().frame.unwrap();
        assert!(!early.encrypted);
        assert_eq!(early.class, FrameClass::Repeated);

        tap.observe(&nid(DataUnit::VoiceCcFrameGroup), LDU);
        tap.observe(&crypto(0x84), LDU);
        let later = tap
            .observe(&invalid_b0_frame(), LDU)
            .unwrap()
            .frame
            .unwrap();
        assert!(later.encrypted);
        assert_eq!(later.class, FrameClass::Clean);
    }

    #[test]
    fn votes_reset_at_a_terminator() {
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        tap.observe(&header(0x84), 0);
        tap.observe(&nid(DataUnit::VoiceSimpleTerminator), 0);
        let frame = tap.observe(&voice_frame(0), 0).unwrap().frame.unwrap();
        assert!(!frame.encrypted);
    }

    #[test]
    fn crypto_test_helper_sets_the_algorithm() {
        let ReceiverEvent::CryptoControl(fields) = crypto(0x84) else {
            unreachable!()
        };
        assert!(is_encrypting(fields.algorithm()));
    }

    // -- The end-of-transmission fill (#221) --

    /// The `FC0` fill as received: every word at its correction limit.
    fn fc0_fill() -> ReceiverEvent {
        ReceiverEvent::VoiceFrame(VoiceFrame {
            chunks: FC0_FILL,
            errors: [3, 3, 3, 3, 1, 1, 1],
        })
    }

    /// The `D80` fill (b0 = 216) as received: no errors.
    fn d80_fill() -> ReceiverEvent {
        ReceiverEvent::VoiceFrame(VoiceFrame {
            chunks: D80_FILL,
            errors: [0; 7],
        })
    }

    /// Feed `transmission`: a header, then per LDU at 0, LDU, 2·LDU... its
    /// NID and the frames listed, then a terminator NID one LDU after the
    /// last LDU. Returns the summed quality and the tap.
    fn feed_transmission(
        ldus: &[Vec<ReceiverEvent>],
        terminator: DataUnit,
    ) -> (CallQuality, VoiceQualityTap) {
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        let mut qualities = Vec::new();
        qualities.extend(tap.observe(&nid(DataUnit::VoiceHeader), 0));
        tap.observe(&header(0x80), 0);
        let mut sample = 0;
        for (index, frames) in ldus.iter().enumerate() {
            sample = LDU * (index as u64 + 1);
            qualities.extend(tap.observe(&nid(DataUnit::VoiceLcFrameGroup), sample));
            for frame in frames {
                qualities.extend(tap.observe(frame, sample));
            }
        }
        qualities.extend(tap.observe(&nid(terminator), sample + LDU));
        (total(&qualities), tap)
    }

    /// An LDU of `speech` voice frames and then `fill` FC0 frames.
    fn ldu_ending_in_fill(speech: usize, fill: usize) -> Vec<ReceiverEvent> {
        let mut frames: Vec<_> = (0..speech).map(|_| voice_frame(0)).collect();
        frames.extend((0..fill).map(|_| fc0_fill()));
        frames
    }

    #[test]
    fn a_fill_run_ending_the_last_ldu_before_a_terminator_is_fill() {
        for terminator in [DataUnit::VoiceSimpleTerminator, DataUnit::VoiceLcTerminator] {
            let ldus = [ldu_ending_in_fill(9, 0), ldu_ending_in_fill(5, 4)];
            let (call, _) = feed_transmission(&ldus, terminator);
            assert_eq!(call.fill, 4, "{terminator:?}");
            assert_eq!(call.repeated, 0);
            assert_eq!(call.clean, 14);
            assert_eq!(call.decoded_frames(), 14);
            assert_eq!(call.expected_frames(), 14);
            assert_eq!(call.impaired_pct(), Some(0.0));
            assert_eq!(call.corrected_bits, 0, "the fill's 15 bits each go too");
        }
    }

    #[test]
    fn d80_then_fc0_and_a_whole_ldu_of_fill_are_fill() {
        let mut d80_then_fc0 = ldu_ending_in_fill(4, 3);
        d80_then_fc0.splice(4..4, [d80_fill(), d80_fill()]);
        let (call, _) = feed_transmission(
            &[ldu_ending_in_fill(9, 0), d80_then_fc0],
            DataUnit::VoiceSimpleTerminator,
        );
        assert_eq!((call.fill, call.silence, call.repeated), (5, 0, 0));
        assert_eq!(call.decoded_frames(), 13);

        let (call, _) = feed_transmission(
            &[ldu_ending_in_fill(9, 0), ldu_ending_in_fill(0, 9)],
            DataUnit::VoiceSimpleTerminator,
        );
        assert_eq!((call.fill, call.decoded_frames()), (9, 9));
    }

    #[test]
    fn only_the_last_ldus_part_of_a_fill_run_is_fill() {
        // BAAA-B §7.2.3 fills the last LDU: the 4 frames ending the LDU
        // before it stay repeated, and in εR.
        let (call, tap) = feed_transmission(
            &[ldu_ending_in_fill(5, 4), ldu_ending_in_fill(0, 9)],
            DataUnit::VoiceLcTerminator,
        );
        assert_eq!((call.fill, call.repeated, call.decoded_frames()), (9, 4, 9));
        let (_, tail_only) =
            feed_transmission(&[ldu_ending_in_fill(5, 4)], DataUnit::VoiceCcFrameGroup);
        assert!(tap.classifier.error_rate() > 0.0);
        assert_eq!(
            tap.classifier.error_rate(),
            tail_only.classifier.error_rate()
        );
    }

    #[test]
    fn a_source_erasure_may_span_ldus() {
        let (call, tap) = feed_transmission(
            &[
                ldu_ending_in_fill(6, 3),
                ldu_ending_in_fill(0, 9),
                ldu_ending_in_fill(9, 0),
            ],
            DataUnit::VoiceSimpleTerminator,
        );
        assert_eq!((call.fill, call.repeated, call.source_erasure), (0, 0, 12));
        assert_eq!(call.corrected_bits, 0);
        assert_eq!(tap.classifier.error_rate(), 0.0, "εR as before the run");
    }

    #[test]
    fn a_proven_fill_leaves_the_error_rate_as_before_the_run() {
        let (_, speech_only) = feed_transmission(
            &[ldu_ending_in_fill(9, 0), ldu_ending_in_fill(5, 0)],
            DataUnit::VoiceSimpleTerminator,
        );
        let (_, with_fill) = feed_transmission(
            &[ldu_ending_in_fill(9, 0), ldu_ending_in_fill(5, 4)],
            DataUnit::VoiceSimpleTerminator,
        );
        assert_eq!(speech_only.classifier.error_rate(), 0.0);
        assert_eq!(with_fill.classifier.error_rate(), 0.0);
    }

    #[test]
    fn muted_fill_moves_to_fill_and_restores_the_error_rate() {
        // Speech with 20 corrected bits a frame (e0 = 0, so never
        // repeated) drives εR over 0.0875, so a D80 is muted, not silence.
        let noisy = || -> Vec<ReceiverEvent> { (0..9).map(|_| voice_frame(20)).collect() };
        let speech_end = || -> Vec<ReceiverEvent> { (0..5).map(|_| voice_frame(20)).collect() };
        let mut fill_ldu = speech_end();
        fill_ldu.extend([d80_fill(), d80_fill(), fc0_fill(), fc0_fill()]);
        let ldus = [noisy(), noisy(), noisy(), fill_ldu];

        let (counted, _) = feed_transmission(&ldus, DataUnit::VoiceCcFrameGroup);
        let (call, tap) = feed_transmission(&ldus, DataUnit::VoiceSimpleTerminator);
        assert_eq!((counted.fill, call.fill), (0, 4));
        assert_eq!(call.muted, counted.muted - 2, "the two D80 were muted");
        assert_eq!(call.repeated, counted.repeated - 2);
        assert_eq!(call.silence, counted.silence);

        let (_, speech_only) = feed_transmission(
            &[noisy(), noisy(), noisy(), speech_end()],
            DataUnit::VoiceSimpleTerminator,
        );
        let before_run = speech_only.classifier.error_rate();
        assert!(before_run > 0.0875, "εR {before_run}");
        assert_eq!(tap.classifier.error_rate(), before_run);
    }

    // -- Source erasures (#224) --

    #[test]
    fn fc0_followed_by_clean_speech_is_a_source_erasure() {
        // Mid-LDU, and at an LDU's end with the next LDU's speech after it.
        let mut mid_ldu = ldu_ending_in_fill(3, 3);
        mid_ldu.extend((0..3).map(|_| voice_frame(0)));
        for ldus in [
            vec![mid_ldu, ldu_ending_in_fill(9, 0)],
            vec![ldu_ending_in_fill(6, 3), ldu_ending_in_fill(9, 0)],
        ] {
            let (call, tap) = feed_transmission(&ldus, DataUnit::VoiceSimpleTerminator);
            assert_eq!((call.fill, call.repeated, call.source_erasure), (0, 0, 3));
            assert_eq!((call.decoded_frames(), call.expected_frames()), (18, 18));
            assert_eq!(call.impaired_pct(), Some(0.0), "not RF loss");
            assert_eq!(call.speech_loss_pct(), Some(100.0 * 3.0 / 18.0));
            assert_eq!(call.corrected_bits, 0, "the vector's 15 bits each go");
            assert_eq!(tap.classifier.error_rate(), 0.0, "εR as before the run");
        }
    }

    /// An LDU of 3 speech frames, 3 `FC0` frames, `next`, then speech.
    fn fc0_run_then(next: ReceiverEvent) -> Vec<Vec<ReceiverEvent>> {
        let mut ldu = ldu_ending_in_fill(3, 3);
        ldu.push(next);
        ldu.extend((0..2).map(|_| voice_frame(0)));
        vec![ldu]
    }

    #[test]
    fn fc0_before_anything_but_clean_speech_stays_repeated() {
        // Corrected speech; a silence b0 (217) that is not the D80
        // vector; an invalid b0, as a fill frame noise turned into
        // another vector would decode.
        let silence_217 = ReceiverEvent::VoiceFrame(VoiceFrame {
            chunks: [0xD80, 0, 0, 0, 0, 0, 0, 0b010],
            errors: [0; 7],
        });
        for (next, name) in [
            (voice_frame(1), "corrected"),
            (silence_217, "silence"),
            (invalid_b0_frame(), "invalid b0"),
        ] {
            let (call, tap) =
                feed_transmission(&fc0_run_then(next), DataUnit::VoiceSimpleTerminator);
            assert_eq!(call.source_erasure, 0, "{name}");
            assert!(call.repeated >= 3, "{name}");
            assert!(
                tap.classifier.error_rate() > 0.0,
                "{name}: the run counted in εR"
            );
        }
    }

    #[test]
    fn a_run_with_d80_stays_as_counted_before_speech() {
        // D80 is a silence frame, not an erasure: its run is not one.
        let mut ldu = ldu_ending_in_fill(3, 0);
        ldu.extend([d80_fill(), fc0_fill(), fc0_fill()]);
        ldu.extend((0..3).map(|_| voice_frame(0)));
        let (call, _) = feed_transmission(&[ldu], DataUnit::VoiceSimpleTerminator);
        assert_eq!(
            (call.source_erasure, call.repeated, call.silence),
            (0, 2, 1)
        );
    }

    #[test]
    fn fc0_before_a_lost_frame_or_a_missed_ldu_stays_repeated() {
        // The run's LDU decoded 8 frames: one may sit between run and speech.
        let (call, _) = feed_transmission(
            &[ldu_ending_in_fill(4, 4), ldu_ending_in_fill(9, 0)],
            DataUnit::VoiceSimpleTerminator,
        );
        assert_eq!((call.source_erasure, call.repeated), (0, 4));

        // An LDU was missed between the run and the speech.
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        let mut qualities = feed_ldu(&mut tap, 0, 6);
        for _ in 0..3 {
            qualities.extend(tap.observe(&fc0_fill(), 0));
        }
        qualities.extend(feed_ldu(&mut tap, 2 * LDU, 9));
        let call = total(&qualities);
        assert_eq!((call.source_erasure, call.repeated, call.lost), (0, 3, 9));

        // A NID between run and speech that did not decode, or that is a
        // header's: the speech may be another transmission's.
        let mut garbled_ldu = nid(DataUnit::VoiceLcFrameGroup);
        if let ReceiverEvent::Nid(nid) = &mut garbled_ldu {
            nid.integrity_ok = false;
        }
        for (next, name) in [
            (garbled_ldu, "garbled LDU"),
            (nid(DataUnit::VoiceHeader), "HDU"),
        ] {
            let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
            tap.observe(&header(0x80), 0);
            let mut qualities = feed_ldu(&mut tap, LDU, 6);
            for _ in 0..3 {
                qualities.extend(tap.observe(&fc0_fill(), LDU));
            }
            qualities.extend(tap.observe(&next, 2 * LDU));
            for _ in 0..9 {
                qualities.extend(tap.observe(&voice_frame(0), 2 * LDU));
            }
            let call = total(&qualities);
            assert_eq!((call.source_erasure, call.repeated), (0, 3), "{name}");
        }
    }

    #[test]
    fn fc0_before_speech_the_votes_call_encrypted_stays_repeated() {
        // The run forms in a clear transmission; two encrypted ESS votes
        // after it outvote the header before the next speech frame. The
        // same with clear votes is a source erasure.
        for (algorithm, erasures) in [(0x84, 0), (0x80, 3)] {
            let mut ldu = ldu_ending_in_fill(6, 3);
            ldu.extend([crypto(algorithm), crypto(algorithm)]);
            let (call, _) = feed_transmission(
                &[ldu, ldu_ending_in_fill(9, 0)],
                DataUnit::VoiceSimpleTerminator,
            );
            assert_eq!(call.source_erasure, erasures, "{algorithm:#x}");
            assert_eq!(call.repeated, 3 - erasures, "{algorithm:#x}");
        }
    }

    #[test]
    fn fill_without_a_proven_end_stays_repeated() {
        // The LDU after the fill was missed before the terminator.
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        let mut qualities = feed_ldu(&mut tap, 0, 5);
        for _ in 0..4 {
            qualities.extend(tap.observe(&fc0_fill(), 0));
        }
        qualities.extend(tap.observe(&nid(DataUnit::VoiceSimpleTerminator), 2 * LDU));
        assert_eq!((total(&qualities).fill, total(&qualities).repeated), (0, 4));

        // A terminator NID that did not decode.
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        let mut qualities = feed_ldu(&mut tap, 0, 5);
        for _ in 0..4 {
            qualities.extend(tap.observe(&fc0_fill(), 0));
        }
        let mut garbled = nid(DataUnit::VoiceSimpleTerminator);
        if let ReceiverEvent::Nid(nid) = &mut garbled {
            nid.integrity_ok = false;
        }
        qualities.extend(tap.observe(&garbled, LDU));
        assert_eq!(total(&qualities).fill, 0);

        // The next NID is an LDU's or a header's.
        for next in [DataUnit::VoiceCcFrameGroup, DataUnit::VoiceHeader] {
            let (call, _) = feed_transmission(&[ldu_ending_in_fill(5, 4)], next);
            assert_eq!((call.fill, call.repeated), (0, 4), "{next:?}");
        }
    }

    #[test]
    fn fill_in_an_incomplete_ldu_stays_repeated() {
        // 8 of 9 frames decoded: the run may not end at the ninth.
        let (call, _) =
            feed_transmission(&[ldu_ending_in_fill(4, 4)], DataUnit::VoiceSimpleTerminator);
        assert_eq!((call.fill, call.repeated, call.lost), (0, 4, 1));
    }

    #[test]
    fn a_run_split_by_another_frame_counts_only_its_last_part() {
        // A noisy fill frame decodes to another vector and splits the run.
        let mut split = ldu_ending_in_fill(2, 3);
        split.extend([invalid_b0_frame(), fc0_fill(), fc0_fill(), fc0_fill()]);
        let (call, _) = feed_transmission(&[split], DataUnit::VoiceSimpleTerminator);
        assert_eq!((call.fill, call.repeated), (3, 4));
    }

    #[test]
    fn fill_outside_an_ldu_or_in_an_encrypted_transmission_is_not_fill() {
        // No LDU NID before the frames: their position is unknown.
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        let mut qualities = Vec::new();
        for _ in 0..9 {
            qualities.extend(tap.observe(&fc0_fill(), 0));
        }
        qualities.extend(tap.observe(&nid(DataUnit::VoiceSimpleTerminator), LDU));
        assert_eq!(total(&qualities).fill, 0);

        // Encrypted: b0 is ciphertext.
        let mut tap = VoiceQualityTap::new(SAMPLE_RATE);
        tap.observe(&nid(DataUnit::VoiceHeader), 0);
        tap.observe(&header(0x84), 0);
        let mut qualities = feed_ldu(&mut tap, LDU, 5);
        for _ in 0..4 {
            qualities.extend(tap.observe(&fc0_fill(), LDU));
        }
        qualities.extend(tap.observe(&voice_frame(0), LDU));
        qualities.extend(tap.observe(&nid(DataUnit::VoiceSimpleTerminator), 2 * LDU));
        let call = total(&qualities);
        assert_eq!((call.fill, call.encrypted_frames), (0, 10));
        assert_eq!(call.source_erasure, 0);
    }

    #[test]
    fn a_source_erasure_moves_its_frames_and_bits() {
        let mut call = CallQuality::default();
        call.add(&frame_quality(FrameClass::Clean, 0));
        call.add(&frame_quality(FrameClass::Repeated, 15));
        call.add(&EventQuality {
            source_erasure: FillFrames {
                repeated: 1,
                corrected_bits: 15,
                ..FillFrames::default()
            },
            ..frame_quality(FrameClass::Clean, 0)
        });
        assert_eq!((call.clean, call.repeated, call.source_erasure), (2, 0, 1));
        assert_eq!((call.decoded_frames(), call.corrected_bits), (3, 0));
        assert_eq!(call.impaired_pct(), Some(0.0));
        assert_eq!(call.speech_loss_pct(), Some(100.0 / 3.0));
        let mut doubled = call;
        doubled.merge(&call);
        assert_eq!(doubled.source_erasure, 2);
    }

    #[test]
    fn moving_fill_never_takes_more_than_was_counted() {
        // A stats interval that begins inside a run holds only part of it.
        let mut interval = CallQuality::default();
        interval.add(&frame_quality(FrameClass::Repeated, 15));
        interval.add(&EventQuality {
            fill: FillFrames {
                repeated: 3,
                muted: 0,
                silence: 1,
                corrected_bits: 45,
            },
            ..EventQuality::default()
        });
        assert_eq!(
            (interval.repeated, interval.silence, interval.fill),
            (0, 0, 1)
        );
        assert_eq!(interval.corrected_bits, 0);
    }

    fn frame_quality(class: FrameClass, corrected_bits: u8) -> EventQuality {
        EventQuality {
            frame: Some(FrameQuality {
                class,
                corrected_bits,
                encrypted: false,
            }),
            ..EventQuality::default()
        }
    }

    #[test]
    fn call_quality_counts_classes_and_percentages() {
        let mut call = CallQuality::default();
        call.add(&frame_quality(FrameClass::Clean, 0));
        call.add(&frame_quality(FrameClass::Corrected, 4));
        call.add(&frame_quality(FrameClass::Repeated, 12));
        call.add(&frame_quality(FrameClass::Muted, 1));
        call.add(&frame_quality(FrameClass::Silence, 0));
        call.add(&EventQuality {
            lost_frames: 5,
            ldus_missed: 0,
            ..EventQuality::default()
        });
        assert_eq!(call.decoded_frames(), 5);
        assert_eq!(call.expected_frames(), 10);
        assert_eq!(call.impaired_frames(), 7);
        assert_eq!(call.impaired_pct(), Some(70.0));
        assert_eq!(call.corrected_bits, 17);
        assert!(!call.is_encrypted());

        let mut doubled = call;
        doubled.merge(&call);
        assert_eq!(doubled.expected_frames(), 20);
        assert_eq!(doubled.corrected_bits, 34);
    }

    #[test]
    fn empty_call_quality_has_no_percentages() {
        let call = CallQuality::default();
        assert_eq!(call.impaired_pct(), None);
        assert_eq!(percent(1, 0), None);
    }

    #[test]
    fn a_call_is_encrypted_when_most_frames_are() {
        let mut call = CallQuality::default();
        let encrypted = EventQuality {
            frame: Some(FrameQuality {
                class: FrameClass::Clean,
                corrected_bits: 0,
                encrypted: true,
            }),
            ..EventQuality::default()
        };
        call.add(&encrypted);
        call.add(&frame_quality(FrameClass::Clean, 0));
        assert!(!call.is_encrypted(), "a tie is clear");
        call.add(&encrypted);
        assert!(call.is_encrypted());
    }

    fn ended(frequency_hz: u64, quality: CallQuality) -> EndedCallQuality {
        EndedCallQuality {
            id: CallId::new(1),
            frequency: Frequency::from_hz(frequency_hz),
            talkgroup: TalkgroupId::new(100),
            source: None,
            service_options: None,
            quality,
        }
    }

    #[test]
    fn channels_are_sorted_with_calls_idle_power_and_control() {
        let mut tally = QualityTally::new(Modulation::Cqpsk);
        let mut call = CallQuality::default();
        call.add(&frame_quality(FrameClass::Clean, 0));
        tally.note_ended_call(&ended(852_000_000, call));
        tally.note_ended_call(&ended(852_000_000, call));
        let mut symbols = SymbolQuality::default();
        symbols.add(0.1, 1e-4);
        tally.note_control_symbols(Frequency::from_hz(851_500_000), &symbols, Some(440.0));
        tally.note_control_symbols(Frequency::from_hz(851_500_000), &symbols, None);
        let mut idle = BTreeMap::new();
        let mut meter = PowerMeter::default();
        meter.add(1e-6);
        idle.insert(Frequency::from_hz(853_000_000), meter);

        let channels = tally.channels(&idle);
        let summary: Vec<(u64, ChannelRole, u64)> = channels
            .iter()
            .map(|c| (c.frequency.hz(), c.role, c.calls))
            .collect();
        assert_eq!(
            summary,
            vec![
                (851_500_000, ChannelRole::Control, 0),
                (852_000_000, ChannelRole::Voice, 2),
                (853_000_000, ChannelRole::Voice, 0),
            ]
        );
        assert_eq!(channels[0].quality.symbols.symbols(), 2);
        assert_eq!(
            channels[0].carrier_offset_hz,
            Some(440.0),
            "the last known offset"
        );
        assert_eq!(channels[1].quality.clean, 2);
        assert_eq!(channels[1].carrier_offset_hz, None);
        assert_eq!(channels[2].idle_power.samples(), 1);
    }

    #[test]
    fn stats_suffix_names_the_worst_busy_channel_and_resets() {
        let mut tally = QualityTally::new(Modulation::Cqpsk);
        let good = Frequency::from_hz(851_000_000);
        let bad = Frequency::from_hz(852_737_500);
        let quiet = Frequency::from_hz(853_000_000);
        for _ in 0..100 {
            tally.note_voice_event(good, &frame_quality(FrameClass::Clean, 0));
            tally.note_voice_event(bad, &frame_quality(FrameClass::Repeated, 12));
        }
        // Worse, but too few frames to be named.
        tally.note_voice_event(quiet, &frame_quality(FrameClass::Repeated, 12));
        let suffix = tally.stats_suffix();
        assert_eq!(
            suffix,
            " quality: vf=201 impaired=50.2% snr=- worst=852.7375/100.0%"
        );
        assert_eq!(
            tally.stats_suffix(),
            " quality: vf=0 impaired=- snr=- worst=-"
        );
    }

    #[test]
    fn summary_table_has_a_row_per_channel() {
        let mut tally = QualityTally::new(Modulation::C4fm);
        let mut call = CallQuality::default();
        call.add(&frame_quality(FrameClass::Clean, 0));
        tally.note_ended_call(&ended(852_000_000, call));
        let table = tally.summary_table(&BTreeMap::new());
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[2].contains("852"), "{table}");
        assert!(lines[2].contains("voice"), "{table}");
        assert!(lines[2].contains("100.0"), "{table}");
    }
}
