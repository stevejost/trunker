//! The signal debugger's messages (#203): an admin diagnostic behind a
//! hidden engine flag.
//!
//! A client sends [`Command::SignalSubscribe`](crate::Command) and gets
//! [`SignalEvent`]s (kind 6, JSON) and [`SignalData`] (kind 7, binary):
//!
//! - `info` (or `refused`) in reply to each subscribe, then the receiver
//!   log's backlog;
//! - a spectrum row 5 times a second ([`SpectrumRow`], binary);
//! - a channel `table` once a second, for the subscribed window;
//! - for an inspected channel, an `inspect` event 4 times a second, with
//!   the loop readouts, constellation points and eye traces, and once a
//!   second the voice frame strip;
//! - `log` entries as they happen.
//!
//! A subscriber inspecting a channel may also tune a **shadow receiver**
//! there ([`Command::SignalTune`](crate::Command)): a second receive chain,
//! fed the live receiver's samples, built with the knobs changed, beside a
//! reference twin built without. Listeners keep the live receiver. The
//! reply is `shadow` (or `refused`); the inspect events then carry the
//! shadow's readouts and its comparison with the twin.
//!
//! A server sends nothing of this unless a client subscribes. Every number
//! is rounded at the source (dB and hertz to 0.1, percentages to 0.01).
//! No message carries a unit ID, and an encrypted call is only labelled.

use serde::{Deserialize, Serialize};

use crate::WireError;

/// Subtype byte of a spectrum row in a [`SignalData`] payload.
pub const SIGNAL_DATA_SPECTRUM: u8 = 1;

/// Size of the subtype byte at the start of a signal data payload.
const SUBTYPE_BYTES: usize = 1;

/// Size of the stream time after the subtype, in bytes.
const STREAM_MS_BYTES: usize = 8;

/// Size of the fixed signal data header: subtype + stream time.
const SIGNAL_DATA_HEADER_BYTES: usize = SUBTYPE_BYTES + STREAM_MS_BYTES;

/// Constellation scale for CQPSK: a point is drawn at the square root of
/// the differential product's magnitude (the geometric mean of two
/// symbols' amplitudes, so linear in amplitude), and a point of the
/// running mean of that root is this far from the origin.
pub const CONSTELLATION_UNIT: i8 = 64;

/// Constellation scale for C4FM: I is this many units per soft level
/// (±3 at ±63), and Q is 0.
pub const C4FM_LEVEL_UNIT: i8 = 21;

/// Eye trace scale: units per soft level (±4 at ±124).
pub const EYE_UNITS_PER_LEVEL: i8 = 31;

/// IF samples in one eye trace (24 kHz, 5 per symbol): the decision
/// sample and five either side.
pub const EYE_SAMPLES_PER_TRACE: u8 = 11;

/// The span a subscriber's table and frame counts cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum SignalWindow {
    /// The last 30 seconds.
    #[serde(rename = "30s")]
    ThirtySeconds,
    /// The last 5 minutes.
    #[serde(rename = "5m")]
    FiveMinutes,
    /// The last hour.
    #[serde(rename = "1h")]
    OneHour,
}

impl SignalWindow {
    /// Every window, shortest first.
    pub const ALL: [Self; 3] = [Self::ThirtySeconds, Self::FiveMinutes, Self::OneHour];

    /// The window's length in seconds.
    pub fn seconds(self) -> u32 {
        match self {
            Self::ThirtySeconds => 30,
            Self::FiveMinutes => 300,
            Self::OneHour => 3_600,
        }
    }
}

/// Why a `signal_subscribe` was refused, in whole or in part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SignalRefusal {
    /// The server runs without the signal feed.
    NotEnabled,
    /// The server already has as many signal subscribers as it serves.
    Busy,
    /// The frequency to inspect lies outside the usable band; the band
    /// feed continues without inspection.
    OutOfBand,
    /// A tune from a connection with no subscription, or one that
    /// inspects no channel.
    NoInspection,
    /// A tune of a parameter that is no knob for the decode's modulation.
    UnknownParam,
    /// A tune outside the knob's range, not a number, a fraction for a
    /// whole-number knob, or inconsistent with the other knobs.
    OutOfRange,
    /// A tune while another connection owns the shadow receiver.
    ShadowBusy,
    /// A reason this version does not know. Servers never send it.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// A server-to-client signal debugger event (kind 6).
///
/// An event type added by a later revision deserializes as
/// [`SignalEvent::Unknown`], which clients ignore.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SignalEvent {
    /// The reply to an accepted `signal_subscribe`: what the feed covers.
    /// Feed messages before it belong to no subscription the client knows
    /// of yet, and are ignored.
    Info(SignalInfo),
    /// The reply to a refused `signal_subscribe`, or one whose inspection
    /// was refused.
    Refused {
        /// Why.
        reason: SignalRefusal,
    },
    /// The channel table over the subscriber's window, once a second.
    Table(SignalTable),
    /// The inspected channel, four times a second.
    Inspect(SignalInspect),
    /// Receiver log entries: the backlog after `info`, then new ones.
    Log {
        /// Entries, oldest first.
        entries: Vec<LogEntry>,
    },
    /// The reply to an accepted `signal_tune` or `signal_tune_reset`.
    Shadow(ShadowSession),
    /// An event type this version does not know. Servers never send it.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// What the signal feed covers, sent in reply to a subscribe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SignalInfo {
    /// The window the subscription asked for.
    pub window: SignalWindow,
    /// The operator-assigned system name (`--system`), as in call events:
    /// a signal-only connection gets no call events to learn it from.
    /// Empty from servers before #280.
    #[serde(default)]
    pub system: String,
    /// The radio's driver and model, or `"file"`. Never a path or a serial
    /// number.
    pub device: String,
    /// Complex samples per second.
    pub sample_rate_hz: u32,
    /// The radio's centre frequency in hertz.
    #[cfg_attr(test, ts(as = "crate::typescript::Frequency"))]
    pub center_hz: u64,
    /// The spectrum rows' axis.
    pub spectrum: SpectrumAxis,
    /// The inspected frequency, if the subscription inspects one.
    #[cfg_attr(test, ts(as = "Option<crate::typescript::Frequency>"))]
    pub inspect_hz: Option<u64>,
    /// The shadow receiver's knobs, for the decode's modulation; absent
    /// from servers that cannot tune.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub knobs: Option<KnobSet>,
}

/// The shadow receiver's knobs, per loop profile: the same knobs, but the
/// live values differ, and some apply to one profile only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct KnobSet {
    /// The knobs of a control channel's receiver.
    pub control: Vec<Knob>,
    /// The knobs of a voice channel's receiver.
    pub voice: Vec<Knob>,
}

/// One knob of the shadow receiver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Knob {
    /// The receiver parameter's key (`p25 debug params`), sent back in
    /// `signal_tune`.
    pub param: String,
    /// What it does, with its unit.
    pub doc: String,
    /// The values it takes.
    pub kind: KnobKind,
    /// The live receiver's value.
    pub live: f64,
    /// Smallest value accepted.
    pub min: f64,
    /// Largest value accepted.
    pub max: f64,
    /// How a slider should map the range.
    pub scale: KnobScale,
    /// Whether it acts only while the receiver acquires (before its first
    /// frame sync, or after a restart): judge it by `acquired_ms`, not by
    /// steady-state figures.
    pub acquisition: bool,
}

/// What values a knob takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum KnobKind {
    /// Any number in range.
    Real,
    /// A whole number in range.
    Integer,
    /// 0 (off) or 1 (on).
    Flag,
    /// A kind this version does not know.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// How a knob's range maps onto a slider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum KnobScale {
    /// Evenly.
    Linear,
    /// Logarithmically (the minimum is above 0).
    Log,
    /// A scale this version does not know.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// A knob set to a value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct KnobValue {
    /// The knob's registry key.
    pub param: String,
    /// The value it is set to.
    pub value: f64,
}

/// The shadow receiver session after a tune or a reset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ShadowSession {
    /// The channel the shadow receiver runs on.
    #[cfg_attr(test, ts(as = "crate::typescript::Frequency"))]
    pub frequency_hz: u64,
    /// The knobs set, in registry order; every other knob is live.
    pub overrides: Vec<KnobValue>,
    /// Whether the session is open: false after a reset.
    pub active: bool,
}

/// The frequency and level axes of every spectrum row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SpectrumAxis {
    /// Lower edge of the first column, in hertz on the radio's nominal
    /// axis (no LO correction).
    pub first_hz: f64,
    /// Width of each column in hertz.
    pub column_hz: f64,
    /// Columns in each row.
    pub columns: u32,
    /// PSD of level 0, in dBFS/Hz (0 dBFS is `|x|²` of 1.0).
    pub min_dbfs_hz: f64,
    /// dB per level step.
    pub step_db: f64,
    /// Milliseconds of signal each row averages.
    pub interval_ms: u32,
}

/// The channel table over a window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SignalTable {
    /// Stream time of the table's end, in milliseconds since the decode
    /// began.
    pub stream_ms: u64,
    /// The window the figures cover.
    pub window: SignalWindow,
    /// Seconds of the window actually measured: the feed measures only
    /// while someone subscribes.
    pub coverage_s: u32,
    /// The receiver's health over the window.
    pub receiver: ReceiverStrip,
    /// One row per channel the engine knows in the band.
    pub rows: Vec<ChannelRow>,
}

/// The receiver's health over a window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReceiverStrip {
    /// Overflow events of the radio (samples lost before the decoder);
    /// `null` for a file.
    pub sdr_overflows: Option<u64>,
    /// ADC overload events; `null` where the source does not report them.
    pub adc_overloads: Option<u64>,
    /// IQ batches dropped for voice threads that fell behind.
    pub dropped_iq_batches: u64,
    /// The LO correction measured on the control channel, in ppm.
    pub lo_ppm: Option<f64>,
    /// The investigate buffer, when it is on.
    pub investigate: Option<InvestigateBuffer>,
    /// Voice channel receivers running now.
    pub voice_channels: u32,
}

/// The investigate buffer's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct InvestigateBuffer {
    /// Seconds of signal it keeps.
    pub window_s: u32,
    /// Bytes it holds now.
    pub memory_bytes: u64,
}

/// What a channel is to the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ChannelRole {
    /// The control channel followed.
    Control,
    /// Another control channel the site announces.
    AlternateControl,
    /// A voice channel with a receiver running.
    Voice,
    /// A voice channel heard within the window, with no receiver now.
    VoiceIdle,
    /// A role this version does not know.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// One channel's figures over a window. Spectral figures average the
/// seconds the channel was on (see the field docs); the others sum every
/// second measured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ChannelRow {
    /// Channel frequency in hertz.
    #[cfg_attr(test, ts(as = "crate::typescript::Frequency"))]
    pub frequency_hz: u64,
    /// What the channel is.
    pub role: ChannelRole,
    /// The voice channel's latest talkgroup.
    #[cfg_attr(test, ts(as = "Option<crate::typescript::TalkgroupId>"))]
    pub talkgroup: Option<u32>,
    /// Whether the voice channel's latest call is labelled encrypted.
    /// trunker never decrypts.
    pub encrypted: bool,
    /// The encrypted call's algorithm ID (TIA-102.BAAC), once known.
    pub algorithm_id: Option<u8>,
    /// Seconds the channel was on: the control channel while locked, an
    /// alternate always, a voice channel with at least 45 of 50 frames.
    pub on_s: u32,
    /// Power within ±6 kHz of the carrier, signal plus noise, in dBFS.
    pub power_dbfs: Option<f64>,
    /// Es/N0 from the spectrum, in dB; `null` unless a carrier is
    /// detected (its power at least the noise in its band).
    pub snr_db: Option<f64>,
    /// Modulation error ratio from the decisions, in dB. CQPSK: the
    /// Es/N0-equivalent of the phase error (the demodulator's own floor
    /// removed, at most 40 dB), so it reads above −EVM in dB. C4FM: −EVM
    /// in dB of the discriminator output, not Es/N0-referred.
    pub mer_db: Option<f64>,
    /// RMS phase error of the CQPSK decisions, in degrees.
    pub phase_error_deg: Option<f64>,
    /// RMS error vector magnitude, in percent.
    pub evm_pct: Option<f64>,
    /// Voice frames repeated, muted or lost, in percent of those expected.
    pub impaired_pct: Option<f64>,
    /// Voice frames expected (decoded and lost).
    pub frames: u64,
    /// Voice transmissions that missed an LDU, or control channel sync
    /// resets and losses.
    pub sync_losses: u64,
    /// Mean carrier offset from the channel's nominal frequency less the
    /// current LO correction, in hertz: how far the transmitter is off,
    /// comparable between rows. The LO correction is measured on the
    /// control channel, so it reads about 0 there.
    pub offset_hz: Option<f64>,
    /// FEC bit errors corrected per minute of voice.
    pub corrected_bits_per_min: Option<f64>,
    /// Control channel CRC failures.
    pub crc_failures: u64,
    /// TSBKs the control channel receiver decoded (CRC good) over the
    /// window, before the follower's filtering; control channel rows only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tsbks: Option<u64>,
    /// TSBKs per second over the seconds the follower was locked on the
    /// channel; control channel rows only, once it was locked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tsbk_per_s: Option<f64>,
    /// The network access code (the NID's NAC, TIA-102.BAAA-B §7.5) of the
    /// control channel the follower locked on, 12 bits; the control
    /// channel row only, once the follower has locked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub nac: Option<u16>,
}

/// Whether an inspected frequency has a receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum InspectState {
    /// A receiver runs on the channel.
    Receiving,
    /// No receiver runs on the channel now (an idle voice channel, an
    /// alternate control channel).
    NoReceiver,
    /// A state this version does not know.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// Which tracking loops a receiver runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum LoopProfile {
    /// The control channel's loops.
    Control,
    /// The voice channels' slower loops (#201).
    Voice,
    /// A profile this version does not know.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// The modulation a receiver demodulates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SignalModulation {
    /// CQPSK (π/4-DQPSK).
    Cqpsk,
    /// C4FM.
    C4fm,
    /// A modulation this version does not know.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// The inspected channel over the last 250 ms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SignalInspect {
    /// Stream time of the interval's end, in milliseconds.
    pub stream_ms: u64,
    /// The inspected frequency in hertz.
    #[cfg_attr(test, ts(as = "crate::typescript::Frequency"))]
    pub frequency_hz: u64,
    /// Whether a receiver runs there.
    pub state: InspectState,
    /// The receiver's tracking loops.
    pub profile: LoopProfile,
    /// The receiver's modulation.
    pub modulation: SignalModulation,
    /// Loop readouts; `null` for a loop the modulation lacks or a quiet
    /// interval.
    pub readouts: LoopReadouts,
    /// Decision points, `[I, Q]`, newest last (see [`CONSTELLATION_UNIT`]
    /// and [`C4FM_LEVEL_UNIT`]).
    pub constellation: Vec<[i8; 2]>,
    /// Eye traces, newest last.
    pub eye: Vec<EyeTrace>,
    /// The voice frame strip, once a second on a voice channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub frames: Option<FrameStrip>,
    /// The receiver's symbol framing, while a receiver runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub sync: Option<SyncReadout>,
    /// The shadow receiver, while a session is on the channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub shadow: Option<Box<ShadowInspect>>,
}

/// A receiver's symbol framing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SyncReadout {
    /// Whether it decided a data symbol within the last 100 ms.
    pub state: SyncState,
    /// Losses since the receiver (or the inspection) started: on a
    /// control channel, falls from locked to searching; on a voice
    /// channel, transmissions that missed an LDU.
    pub losses: u64,
}

/// Whether a receiver is inside data units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncState {
    /// A data symbol within the last 100 ms.
    Locked,
    /// None: no signal, sync lost, or a voice channel between
    /// transmissions.
    Searching,
    /// A state this version does not know.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// Where the shadow receiver is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ShadowState {
    /// Built; no NID accepted yet.
    Acquiring,
    /// It has accepted a NID.
    Receiving,
    /// No live receiver runs on the channel, so neither does the shadow.
    NoReceiver,
    /// A state this version does not know.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// The shadow receiver of the inspected channel over the last 250 ms,
/// and its totals since it started.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ShadowInspect {
    /// Where it is.
    pub state: ShadowState,
    /// The knobs set; every other knob is live.
    pub overrides: Vec<KnobValue>,
    /// Stream time the shadow and its reference twin started, in
    /// milliseconds; `null` with no receiver.
    pub epoch_ms: Option<u64>,
    /// The shadow's loop readouts (as the live ones).
    pub readouts: LoopReadouts,
    /// The shadow's decision points (as the live ones).
    pub constellation: Vec<[i8; 2]>,
    /// The shadow's eye traces (as the live ones).
    pub eye: Vec<EyeTrace>,
    /// The shadow's symbol framing.
    pub sync: Option<SyncReadout>,
    /// Totals of the reference twin and the shadow since the epoch.
    pub compare: Option<ShadowCompare>,
}

/// The shadow against its reference twin: two receivers started on the
/// same sample with the same seed, the twin with the live knobs. With no
/// knob changed they are equal; started with the live receiver, the twin
/// equals it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ShadowCompare {
    /// Seconds of signal since the epoch.
    pub span_s: f64,
    /// The twin, with the live knobs.
    pub reference: CompareSide,
    /// The shadow, with the session's knobs.
    pub shadow: CompareSide,
}

/// One receiver's totals since the epoch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CompareSide {
    /// Milliseconds from the epoch to its first NID accepted; `null`
    /// before.
    pub acquired_ms: Option<u64>,
    /// Data symbols decided.
    pub symbols: u64,
    /// Modulation error ratio, in dB, as the table's; `null` under 1,000
    /// symbols, and on the shadow while a receive filter knob is set
    /// (the CQPSK figure is calibrated for the default filter).
    pub mer_db: Option<f64>,
    /// RMS phase error of the CQPSK decisions, in degrees.
    pub phase_error_deg: Option<f64>,
    /// Voice frame classes; `null` on a control channel.
    pub frames: Option<FrameCounts>,
    /// Losses, as the inspect event's `sync.losses`.
    pub sync_losses: u64,
    /// TSBKs decoded (CRC good); `null` on a voice channel.
    pub tsbks: Option<u64>,
    /// TSBK CRC failures; `null` on a voice channel.
    pub crc_failures: Option<u64>,
}

/// The inspected receiver's loops, averaged over the interval.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct LoopReadouts {
    /// AGC gain in dB (CQPSK).
    pub agc_gain_db: Option<f64>,
    /// Carrier offset the AFC removes, in hertz (CQPSK).
    pub afc_offset_hz: Option<f64>,
    /// Residual carrier the Costas loop holds, in hertz (CQPSK).
    pub carrier_residual_hz: Option<f64>,
    /// Whole carrier estimate: AFC plus residual, in hertz (CQPSK).
    pub carrier_hz: Option<f64>,
    /// RMS of the timing detector's output, in percent of a symbol at
    /// the detector's slope (CQPSK). Mostly the detector's own pattern
    /// noise at correct timing: not timing jitter.
    pub timing_detector_rms_pct: Option<f64>,
    /// Symbols whose timing error hit the clip, in percent (CQPSK).
    pub timing_clipped_pct: Option<f64>,
    /// Mean differential product magnitude against the nominal pulse's,
    /// in dB (CQPSK).
    pub symbol_level_db: Option<f64>,
    /// Carrier offset from the slicer's centre, in hertz (C4FM).
    pub c4fm_offset_hz: Option<f64>,
    /// Outer symbol deviation from the slicer's thresholds, in hertz
    /// (C4FM; nominal 1800).
    pub c4fm_deviation_hz: Option<f64>,
}

/// One eye trace: [`EYE_SAMPLES_PER_TRACE`] IF samples around a decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct EyeTrace {
    /// The decision instant's offset from the centre sample, in 1/100
    /// IF sample.
    pub offset: i8,
    /// The samples, [`EYE_UNITS_PER_LEVEL`] per level.
    pub samples: Vec<i8>,
}

/// A voice channel's recent frames and its frame counts over the window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct FrameStrip {
    /// The last frames, oldest first (at most 144).
    pub cells: Vec<FrameCell>,
    /// Frame counts over the subscriber's window.
    pub counts: FrameCounts,
}

/// What became of one voice frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum FrameCell {
    /// Decoded with no bit errors.
    Clean,
    /// Decoded with corrected bit errors.
    Corrected,
    /// Repeated by the vocoder.
    Repeated,
    /// Muted by the vocoder.
    Muted,
    /// Silence sent by the encoder.
    Silence,
    /// The transmitter's end-of-transmission fill.
    Fill,
    /// The transmitter's fill vector in place of voice.
    SourceErasure,
    /// Expected but never decoded.
    Lost,
    /// In a transmission labelled encrypted: nothing else is shown.
    Encrypted,
    /// A class this version does not know.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// Voice frame counts over a window. `encrypted` counts frames also
/// counted in their class.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct FrameCounts {
    /// Decoded with no bit errors.
    pub clean: u64,
    /// Decoded with corrected bit errors.
    pub corrected: u64,
    /// Repeated.
    pub repeated: u64,
    /// Muted.
    pub muted: u64,
    /// Silence.
    pub silence: u64,
    /// End-of-transmission fill.
    pub fill: u64,
    /// Source erasures.
    pub source_erasure: u64,
    /// Lost.
    pub lost: u64,
    /// In transmissions labelled encrypted.
    pub encrypted: u64,
}

/// What a receiver log entry records. Receiver events only: nothing from a
/// user's library, and no unit IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum LogKind {
    /// The decoder started (`frequency_hz` is the centre).
    Started,
    /// A control channel was acquired.
    CcAcquired,
    /// The followed control channel went quiet.
    CcLost,
    /// The control channel's demodulator restarted after a sync timeout.
    CcSyncReset,
    /// A voice transmission missed LDUs (`count`).
    VoiceSyncLost,
    /// The LO correction moved (`ppm`).
    LoCorrection,
    /// A call was labelled encrypted (`talkgroup`, `algorithm_id`).
    EncryptedCall,
    /// Calls not decoded at the voice channel cap (`count`).
    VoiceCap,
    /// A kind this version does not know.
    #[serde(other)]
    #[cfg_attr(test, ts(skip))]
    Unknown,
}

/// One receiver log entry. Within 10 s, repeats of a kind on a channel are
/// summed into the next entry's `count`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct LogEntry {
    /// Wall-clock time in milliseconds since the Unix epoch.
    #[cfg_attr(test, ts(as = "crate::typescript::TimestampMs"))]
    pub timestamp_ms: u64,
    /// Stream time in milliseconds since the decode began.
    pub stream_ms: u64,
    /// What happened.
    pub kind: LogKind,
    /// The channel, where there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(as = "Option<crate::typescript::Frequency>", optional))]
    pub frequency_hz: Option<u64>,
    /// The talkgroup, for an encrypted call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(as = "Option<crate::typescript::TalkgroupId>", optional))]
    pub talkgroup: Option<u32>,
    /// The algorithm ID, for an encrypted call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub algorithm_id: Option<u8>,
    /// How many times it happened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub count: Option<u32>,
    /// The LO correction, in ppm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub ppm: Option<f64>,
}

/// A spectrum row: the band's power spectral density over the last
/// interval, one byte per column (see [`SpectrumAxis`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SpectrumRow {
    /// Stream time of the row's end, in milliseconds.
    pub stream_ms: u64,
    /// One level per column: `min_dbfs_hz + step_db · level`.
    #[cfg_attr(test, ts(type = "Uint8Array"))]
    pub levels: Vec<u8>,
}

/// A signal data payload (kind 7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalData {
    /// A spectrum row.
    Spectrum(SpectrumRow),
    /// A subtype this version does not know; receivers skip it.
    Unknown {
        /// The subtype byte.
        subtype: u8,
    },
}

impl SpectrumRow {
    /// Encode as a signal data payload: subtype, stream time, levels.
    pub fn to_payload(&self) -> Vec<u8> {
        let mut payload = Vec::with_capacity(SIGNAL_DATA_HEADER_BYTES + self.levels.len());
        payload.push(SIGNAL_DATA_SPECTRUM);
        payload.extend_from_slice(&self.stream_ms.to_be_bytes());
        payload.extend_from_slice(&self.levels);
        payload
    }
}

impl SignalData {
    /// Decode a signal data payload. Every payload starts with the subtype
    /// and the stream time, so even an unknown subtype must hold both.
    pub fn from_payload(payload: &[u8]) -> Result<Self, WireError> {
        let too_short = || WireError::SignalDataTooShort {
            length: payload.len(),
            minimum: SIGNAL_DATA_HEADER_BYTES,
        };
        let (&[subtype], rest) = payload
            .split_first_chunk::<SUBTYPE_BYTES>()
            .ok_or_else(too_short)?;
        let (stream_ms, body) = rest
            .split_first_chunk::<STREAM_MS_BYTES>()
            .ok_or_else(too_short)?;
        Ok(match subtype {
            SIGNAL_DATA_SPECTRUM => Self::Spectrum(SpectrumRow {
                stream_ms: u64::from_be_bytes(*stream_ms),
                levels: body.to_vec(),
            }),
            subtype => Self::Unknown { subtype },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Command;

    #[test]
    fn subscribe_round_trips_with_and_without_inspection() {
        for inspect_hz in [Some(852_737_500), None] {
            let command = Command::SignalSubscribe {
                window: SignalWindow::FiveMinutes,
                inspect_hz,
            };
            let json = serde_json::to_string(&command).unwrap();
            assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), command);
        }
        let json = serde_json::to_string(&Command::SignalSubscribe {
            window: SignalWindow::ThirtySeconds,
            inspect_hz: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"signal_subscribe","window":"30s"}"#);
        let unsubscribe = serde_json::to_string(&Command::SignalUnsubscribe).unwrap();
        assert_eq!(unsubscribe, r#"{"type":"signal_unsubscribe"}"#);
    }

    #[test]
    fn tune_commands_round_trip() {
        let tune = Command::SignalTune {
            param: "gardner.gain_mu".into(),
            value: 0.006,
        };
        let json = serde_json::to_string(&tune).unwrap();
        assert_eq!(
            json,
            r#"{"type":"signal_tune","param":"gardner.gain_mu","value":0.006}"#
        );
        assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), tune);
        let reset = serde_json::to_string(&Command::SignalTuneReset).unwrap();
        assert_eq!(reset, r#"{"type":"signal_tune_reset"}"#);
    }

    /// An `info`, `inspect` and table row from a server before the shadow
    /// receiver (#203) and #274 still parse, with nothing to tune and no
    /// readouts of either.
    #[test]
    fn the_older_shapes_parse() {
        let info: SignalEvent = serde_json::from_value(serde_json::json!({
            "type": "info", "window": "30s", "device": "file", "sample_rate_hz": 96000,
            "center_hz": 851000000, "inspect_hz": null,
            "spectrum": {"first_hz": 0.0, "column_hz": 1.0, "columns": 1,
                         "min_dbfs_hz": -150.0, "step_db": 0.5, "interval_ms": 200}
        }))
        .unwrap();
        let SignalEvent::Info(info) = info else {
            panic!("{info:?}");
        };
        assert_eq!((info.knobs, info.system.as_str()), (None, ""));
        let inspect: SignalInspect = serde_json::from_value(serde_json::json!({
            "stream_ms": 0, "frequency_hz": 851012500, "state": "receiving",
            "profile": "voice", "modulation": "cqpsk", "readouts": {},
            "constellation": [], "eye": []
        }))
        .unwrap();
        assert_eq!((inspect.sync, inspect.shadow), (None, None));
        let row: ChannelRow = serde_json::from_value(serde_json::json!({
            "frequency_hz": 851012500, "role": "control", "talkgroup": null,
            "encrypted": false, "algorithm_id": null, "on_s": 1, "power_dbfs": null,
            "snr_db": null, "mer_db": null, "phase_error_deg": null, "evm_pct": null,
            "impaired_pct": null, "frames": 0, "sync_losses": 0, "offset_hz": null,
            "corrected_bits_per_min": null, "crc_failures": 0
        }))
        .unwrap();
        assert_eq!((row.tsbks, row.tsbk_per_s, row.nac), (None, None, None));
    }

    #[test]
    fn a_newer_command_is_unknown() {
        let command: Command = serde_json::from_str(r#"{"type":"tune","knob":3}"#).unwrap();
        assert_eq!(command, Command::Unknown);
    }

    #[test]
    fn windows_are_named_by_their_span() {
        let names: Vec<String> = SignalWindow::ALL
            .iter()
            .map(|window| serde_json::to_string(window).unwrap())
            .collect();
        assert_eq!(names, [r#""30s""#, r#""5m""#, r#""1h""#]);
        assert_eq!(SignalWindow::OneHour.seconds(), 3_600);
    }

    #[test]
    fn a_newer_event_type_and_reason_are_unknown() {
        let event: SignalEvent = serde_json::from_str(r#"{"type":"knobs","list":[]}"#).unwrap();
        assert_eq!(event, SignalEvent::Unknown);
        let refused: SignalEvent =
            serde_json::from_str(r#"{"type":"refused","reason":"maintenance"}"#).unwrap();
        assert_eq!(
            refused,
            SignalEvent::Refused {
                reason: SignalRefusal::Unknown
            }
        );
    }

    #[test]
    fn refused_names_its_reason() {
        let json = serde_json::to_string(&SignalEvent::Refused {
            reason: SignalRefusal::OutOfBand,
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"refused","reason":"out_of_band"}"#);
    }

    #[test]
    fn log_entries_leave_out_what_they_lack() {
        let entry = LogEntry {
            timestamp_ms: 1,
            stream_ms: 2,
            kind: LogKind::CcSyncReset,
            frequency_hz: Some(851_012_500),
            talkgroup: None,
            algorithm_id: None,
            count: None,
            ppm: None,
        };
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"timestamp_ms": 1, "stream_ms": 2, "kind": "cc_sync_reset",
                               "frequency_hz": 851_012_500u64})
        );
        assert_eq!(serde_json::from_value::<LogEntry>(json).unwrap(), entry);
    }

    #[test]
    fn spectrum_row_round_trips() {
        let row = SpectrumRow {
            stream_ms: 0x0102_0304_0506_0708,
            levels: vec![0, 128, 255],
        };
        let payload = row.to_payload();
        assert_eq!(payload[0], SIGNAL_DATA_SPECTRUM);
        assert_eq!(&payload[1..9], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(
            SignalData::from_payload(&payload).unwrap(),
            SignalData::Spectrum(row)
        );
    }

    #[test]
    fn an_unknown_subtype_is_skipped_and_a_short_payload_rejected() {
        let mut payload = vec![9];
        payload.extend_from_slice(&5u64.to_be_bytes());
        payload.push(1);
        assert_eq!(
            SignalData::from_payload(&payload).unwrap(),
            SignalData::Unknown { subtype: 9 }
        );
        for length in [0, 1, 8] {
            assert!(matches!(
                SignalData::from_payload(&payload[..length]),
                Err(WireError::SignalDataTooShort { minimum: 9, .. })
            ));
        }
    }
}
