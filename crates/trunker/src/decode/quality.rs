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

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::call_stream::EndedCallQuality;
use crate::decode::mos::mos_estimate;
use crate::dsp::quality::{PowerMeter, SymbolQuality};
use crate::p25::nid::DataUnit;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::Frequency;
use crate::p25::voice::control::GroupVoiceTraffic;
use crate::p25::voice::crypto::CryptoAlgorithm;
use crate::pipeline::Modulation;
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

/// Quality measurements a voice thread attaches to a voice frame or NID
/// event.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EventQuality {
    /// The frame's classification; `None` for a NID event.
    pub frame: Option<FrameQuality>,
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
        let ldus = (gap as f64 / self.samples_per_ldu).round() as u16;
        let missed = ldus.saturating_sub(1);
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
}

impl VoiceQualityTap {
    /// A tap for a channel decoded from a wideband capture at
    /// `sample_rate` hertz.
    pub fn new(sample_rate: u32) -> Self {
        Self {
            classifier: FrameClassifier::new(),
            votes: EncryptionVotes::default(),
            ldus: LduTracker::new(sample_rate),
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
        let frame = match event {
            ReceiverEvent::Nid(nid) => {
                self.ldus.on_nid(nid.data_unit, sample_index);
                None
            }
            ReceiverEvent::VoiceFrame(voice_frame) => {
                self.ldus.on_frame();
                Some(self.classify(&ReceivedFrame::from(voice_frame)))
            }
            _ => return None,
        };
        let losses = self.ldus.take_losses();
        Some(EventQuality {
            frame,
            lost_frames: losses.lost_frames,
            ldus_missed: losses.ldus_missed,
            sync_losses: losses.sync_losses,
            symbols: SymbolQuality::default(),
        })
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
    /// Frames expected but never decoded.
    pub lost: u64,
    /// FEC bit errors corrected over all decoded frames (Σ eT).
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

    /// Add another call's sums.
    pub fn merge(&mut self, other: &Self) {
        self.clean += other.clean;
        self.corrected += other.corrected;
        self.repeated += other.repeated;
        self.muted += other.muted;
        self.silence += other.silence;
        self.lost += other.lost;
        self.corrected_bits += other.corrected_bits;
        self.encrypted_frames += other.encrypted_frames;
        self.sync_losses += other.sync_losses;
        self.ldus_missed += other.ldus_missed;
        self.symbols.merge(&other.symbols);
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

    /// Frames decoded, whatever their class.
    pub fn decoded_frames(&self) -> u64 {
        self.clean + self.corrected + self.repeated + self.muted + self.silence
    }

    /// Frames expected: decoded plus lost.
    pub fn expected_frames(&self) -> u64 {
        self.decoded_frames() + self.lost
    }

    /// Frames the listener hears as damage: repeated, muted or lost.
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
    /// Mean of the estimated MOS of the channel's calls that have one
    /// ([`mos_estimate`]); `None` when none has.
    pub mos_estimate_mean: Option<f64>,
}

/// Ended calls on one voice channel.
#[derive(Debug, Clone, Copy, Default)]
struct VoiceTotals {
    /// Calls that ended.
    calls: u64,
    /// Their summed quality.
    quality: CallQuality,
    /// Sum of their estimated MOS, over the calls that have one.
    mos_sum: f64,
    /// Calls with an estimated MOS.
    mos_calls: u64,
}

impl VoiceTotals {
    /// Mean estimated MOS of the calls that have one.
    fn mos_mean(&self) -> Option<f64> {
        (self.mos_calls > 0).then(|| self.mos_sum / self.mos_calls as f64)
    }
}

/// Voice quality per channel and per stats interval, for `--quality`.
#[derive(Debug)]
pub struct QualityTally {
    modulation: Modulation,
    /// Calls ended per voice channel, and their summed quality.
    voice: BTreeMap<Frequency, VoiceTotals>,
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
        let totals = self.voice.entry(ended.frequency).or_default();
        totals.calls += 1;
        totals.quality.merge(&ended.quality);
        if let Some(mos) = mos_estimate(&ended.quality) {
            totals.mos_sum += mos;
            totals.mos_calls += 1;
        }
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
            let totals = self.voice.get(&frequency).copied().unwrap_or_default();
            ChannelQuality {
                frequency,
                role: ChannelRole::Voice,
                calls: totals.calls,
                quality: totals.quality,
                idle_power: idle_power.get(&frequency).copied().unwrap_or_default(),
                carrier_offset_hz: None,
                mos_estimate_mean: totals.mos_mean(),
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
                    mos_estimate_mean: None,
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
    use crate::p25::voice::frame::VoiceFrame;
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
    fn channel_mos_is_the_mean_over_calls_with_an_estimate() {
        let mut tally = QualityTally::new(Modulation::Cqpsk);
        let mut clean = CallQuality::default();
        clean.add(&frame_quality(FrameClass::Clean, 0));
        let mut muted = CallQuality::default();
        muted.add(&frame_quality(FrameClass::Muted, 0));
        let mut encrypted = CallQuality::default();
        encrypted.add(&EventQuality {
            frame: Some(FrameQuality {
                class: FrameClass::Muted,
                corrected_bits: 0,
                encrypted: true,
            }),
            ..EventQuality::default()
        });
        for call in [clean, muted, encrypted, CallQuality::default()] {
            tally.note_ended_call(&ended(852_000_000, call));
        }
        let mut symbols = SymbolQuality::default();
        symbols.add(0.1, 1e-4);
        tally.note_control_symbols(Frequency::from_hz(851_500_000), &symbols, None);

        let channels = tally.channels(&BTreeMap::new());
        assert_eq!(channels[0].mos_estimate_mean, None, "control channel");
        assert_eq!(channels[1].calls, 4);
        let expected = (mos_estimate(&clean).unwrap() + 1.0) / 2.0;
        assert_eq!(channels[1].mos_estimate_mean, Some(expected));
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
