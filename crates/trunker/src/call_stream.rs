//! Call stream: turns grants and voice channel events into call lifecycle
//! events (start, audio, update, end) for downstream consumers.
//!
//! A call is announced with [`CallEvent::Started`] only when it carries
//! voice. Grants that never produce voice (late grant updates after a
//! terminator, out-of-range calls) stay silent, so consumers see exactly
//! one start and one end for every call that carried audio.
//!
//! Call boundaries follow these rules, per channel:
//!
//! - A grant or grant update with no call on the channel creates a pending
//!   call. A pending call is silently replaced by any grant for another
//!   talkgroup, and its first voice frame announces it.
//! - Grant updates may be up to a second stale, so they never change an
//!   active call. Only an initial grant can displace one: for another
//!   talkgroup, or for the same talkgroup with a known source that is
//!   neither the call's granted source nor its current source (a missed
//!   terminator followed by a new key-up).
//! - A terminator ends an active call. A terminator seen while the call is
//!   pending belongs to the transmission it displaced and is ignored.
//! - Voice on a channel with no call (hang time after a terminator) starts
//!   a call for the talkgroup most recently assigned to that channel.
//! - Voice link control (GRP_V_CH_USR, TIA-102.AABF-D §7.3.1) is
//!   authoritative for an active call: it fills in or corrects the source
//!   with [`CallEvent::Updated`], and a talkgroup mismatch displaces the
//!   call. A call keeps one talkgroup for its whole life.
//! - Only assignable unit addresses ($000001-$FFFFFB) are sources. "No
//!   unit" and the special addresses such as ALL unit ($FFFFFF) are
//!   treated as unknown, so they never become or displace a talker.
//!
//! Each call also sums the quality its voice events carry (#135); see
//! [`CallStream::drain_call_quality`].
//!
//! Encrypted calls (#161) are labelled and silent; trunker never decrypts.
//! Each channel keeps the encryption votes of its current transmission
//! ([`EncryptionVotes`]: header and ESS algorithm IDs, link control's
//! protected option), and the call's latest grant adds one vote from its
//! protected service option. The majority labels the call, so one
//! garbled ALGID does not flip it. Audio is emitted only while clear votes
//! strictly outnumber encrypted ones. Before the first vote (late entry on
//! a call whose grant carried no service options) and on a tie it is
//! held, up to [`MAX_HELD_AUDIO_FRAMES`], and released once the call
//! proves clear or dropped if it proves encrypted or ends first. A new
//! transmission (a grant for a new call, or link control displacing the
//! call) starts its votes afresh. An encrypted transmission therefore
//! produces no [`CallEvent::Audio`] unless garbled clear votes outnumber
//! its correct encrypted ones.
//!
//! Emergency and priority come from the service options of the call's
//! latest grant and of its standard group voice link control; a change of
//! the emergency or encryption label is reported with
//! [`CallEvent::Updated`].
//!
//! Inputs must be applied in sample order: every voice event earlier than
//! a grant must be handled before that grant. The channel manager releases
//! [`CallInput`]s in that order.

use std::collections::{HashMap, VecDeque};
use std::time::SystemTime;

use crate::call_tracker::{Call, CallId, CallState, CallTracker, EndReason};
use crate::channel_manager::VoiceChannelEvent;
use crate::decode::quality::{CallQuality, EncryptionVotes, FRAMES_PER_LDU};
use crate::p25::ident::IdentTable;
use crate::p25::nid::DataUnit;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::service_options::ServiceOptions;
use crate::p25::tsbk::{Tsbk, TsbkPayload};
use crate::p25::types::{ChannelNumber, Frequency, SourceId, TalkgroupId};
use crate::p25::voice::control::GroupVoiceTraffic;

/// How a grant relates to the transmission on its channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantKind {
    /// The initial channel grant sent when a unit keys up (GRP_V_CH_GRANT
    /// 0x00, or Motorola MOT_GRG_CN_GRANT 0x02/$90 for a supergroup). Not
    /// "explicit": in AABC-E that names the channel form, and the
    /// explicit GRP_V_CH_GRANT_UPDT_EXP is a [`GrantKind::Update`].
    Initial,
    /// A periodic reminder of a channel in use (GRP_V_CH_GRANT_UPDT 0x02,
    /// GRP_V_CH_GRANT_UPDT_EXP 0x03, or Motorola MOT_GRG_CN_GRANT_UPDT
    /// 0x03/$90). May arrive up to about 1 s late.
    Update,
}

/// A voice grant resolved to the frequency to listen to: the FNE transmit
/// (the SU receive) frequency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceGrant {
    /// Voice channel receive frequency.
    pub frequency: Frequency,
    /// Talkgroup the channel was granted to.
    pub talkgroup: TalkgroupId,
    /// Requesting unit; `None` when the grant type does not carry one or
    /// it is not an assignable unit address.
    pub source: Option<SourceId>,
    /// Whether this is an initial grant or a grant update.
    pub kind: GrantKind,
    /// The grant's service options (emergency, encrypted, priority...);
    /// `None` for the grant updates that carry none.
    pub service_options: Option<ServiceOptions>,
}

/// Most audio blocks held for a call whose encryption is not known yet:
/// two superframes (LDU1 + LDU2, twice), 720 ms. On late entry the first
/// vote is the LDU1's link control or, failing that, the LDU2's ESS, both
/// decoded at the end of their LDU; a second superframe covers one that
/// failed to decode. Older blocks are dropped first.
pub const MAX_HELD_AUDIO_FRAMES: usize = 4 * FRAMES_PER_LDU as usize;

/// Priority level that TIA-102.AABC-E Table 2.3.24-1 reserves; reported
/// as no priority.
const RESERVED_PRIORITY: u8 = 0;

/// One input to the [`CallStream`], as released by the channel manager in
/// sample order.
#[derive(Debug)]
pub enum CallInput {
    /// An event decoded on a voice channel.
    Voice(VoiceChannelEvent),
    /// A voice channel was torn down for inactivity.
    Expired(Frequency),
    /// An in-band grant for a channel with a running pipeline.
    Grant(VoiceGrant),
}

impl CallInput {
    /// The voice channel event, if this input is one.
    pub fn voice_event(&self) -> Option<&VoiceChannelEvent> {
        match self {
            Self::Voice(event) => Some(event),
            Self::Expired(_) | Self::Grant(_) => None,
        }
    }

    /// The voice channel frequency this input concerns.
    pub fn frequency(&self) -> Frequency {
        match self {
            Self::Voice(event) => event.frequency,
            Self::Expired(frequency) => *frequency,
            Self::Grant(grant) => grant.frequency,
        }
    }
}

/// A call began carrying voice.
#[derive(Debug, Clone)]
pub struct CallStart {
    /// Identifier shared by this call's audio, update and end events.
    pub id: CallId,
    /// Talkgroup of the call.
    pub talkgroup: TalkgroupId,
    /// Transmitting unit, if known yet.
    pub source: Option<SourceId>,
    /// Voice channel receive frequency.
    pub frequency: Frequency,
    /// Wall-clock time of the first voice frame.
    pub timestamp: SystemTime,
    /// Whether the call is labelled encrypted. Encrypted calls carry no
    /// audio; the label can change later with [`CallEvent::Updated`].
    pub encrypted: bool,
    /// Whether a grant or link control declared an emergency.
    pub emergency: bool,
    /// Service priority, 1 (lowest) to 7 (highest), when a grant or link
    /// control carried one (TIA-102.AABC-E §2.3.24).
    pub priority: Option<u8>,
    /// When the talkgroup is the supergroup of an active patch (#174),
    /// the patched talkgroups, ascending; otherwise empty. The call
    /// stream knows no patches and leaves it empty; the trunked decoder
    /// fills it in from its [`PatchTable`](crate::patch::PatchTable).
    pub patched_talkgroups: Vec<TalkgroupId>,
}

/// One 20 ms block of decoded call audio.
#[derive(Debug, Clone)]
pub struct CallAudio {
    /// Call this audio belongs to.
    pub id: CallId,
    /// Index of this audio block within the call, starting at 0.
    ///
    /// Counts only voice frames that carried audio, so sequences are
    /// gapless. Frames decoded before carrier acquisition have no audio
    /// and are not numbered.
    pub sequence: u32,
    /// PCM samples: 8 kHz mono, raw vocoder scale (typical peak ~1000).
    pub samples: Vec<f32>,
}

/// Something about an announced call changed: its transmitting unit, or
/// its emergency or encryption label. Only the changed fields are set.
///
/// A call keeps one talkgroup for its whole life, so that never changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallUpdate {
    /// The call that changed.
    pub id: CallId,
    /// New transmitting unit; always an assignable unit address.
    pub source: Option<SourceId>,
    /// New emergency label.
    pub emergency: Option<bool>,
    /// New encryption label.
    pub encrypted: Option<bool>,
}

impl CallUpdate {
    /// An update of `id` that changes nothing yet; set the changed field.
    pub fn new(id: CallId) -> Self {
        Self {
            id,
            source: None,
            emergency: None,
            encrypted: None,
        }
    }
}

/// A call that carried voice has ended.
#[derive(Debug, Clone)]
pub struct CallEnd {
    /// The call that ended.
    pub id: CallId,
    /// Why it ended.
    pub reason: EndReason,
    /// Number of voice frames the call carried (including any that
    /// carried no audio).
    pub frame_count: u32,
    /// Wall-clock time the end was detected.
    pub timestamp: SystemTime,
    /// Whether the call was labelled encrypted when it ended.
    pub encrypted: bool,
}

/// The quality of an announced call, reported when it ends.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EndedCallQuality {
    /// The call that ended.
    pub id: CallId,
    /// Voice channel receive frequency.
    pub frequency: Frequency,
    /// Talkgroup of the call.
    pub talkgroup: TalkgroupId,
    /// Transmitting unit, if known.
    pub source: Option<SourceId>,
    /// Service options of the call's latest grant, if one carried them.
    pub service_options: Option<ServiceOptions>,
    /// Quality sums over the call's voice events.
    pub quality: CallQuality,
}

/// A call lifecycle event.
#[derive(Debug, Clone)]
pub enum CallEvent {
    /// A call was announced; its audio follows.
    Started(CallStart),
    /// Decoded audio for an announced call.
    Audio(CallAudio),
    /// New information about an announced call.
    Updated(CallUpdate),
    /// End of an announced call.
    Ended(CallEnd),
}

/// Tracks calls and emits [`CallEvent`]s.
#[derive(Default)]
pub struct CallStream {
    tracker: CallTracker,
    /// Talkgroup most recently assigned to each channel. Kept when a
    /// terminator ends a call, so voice during hang time can be attributed.
    last_talkgroup: HashMap<Frequency, TalkgroupId>,
    /// Voice frames dropped because their channel had no call and no
    /// known talkgroup.
    unattributed_frames: u64,
    /// Quality of each channel's current call (pending or active).
    call_quality: HashMap<Frequency, CallQuality>,
    /// Quality of the announced calls ended since the last drain.
    ended_quality: Vec<EndedCallQuality>,
    /// Encryption votes of each channel's current transmission.
    encryption_votes: HashMap<Frequency, EncryptionVotes>,
    /// Audio of each channel's announced call, held while its encryption
    /// is unknown.
    held_audio: HashMap<Frequency, VecDeque<Vec<f32>>>,
}

impl CallStream {
    /// Create a call stream with no active calls.
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one input: a voice event, a channel expiry or a grant.
    pub fn handle_input(&mut self, input: &CallInput, out: &mut Vec<CallEvent>) {
        match input {
            CallInput::Voice(event) => self.handle_voice_event(event, out),
            CallInput::Expired(frequency) => self.handle_channel_expired(*frequency, out),
            CallInput::Grant(grant) => self.handle_grant(*grant, out),
        }
    }

    /// Handle an in-band voice grant.
    ///
    /// A grant for a pending call's talkgroup refreshes it; a grant for any
    /// other talkgroup silently replaces it. An active call ignores grant
    /// updates and is displaced only by an initial grant for another
    /// talkgroup, or for its own talkgroup with a different known source.
    /// A grant that starts or refreshes a call gives it the grant's service
    /// options, if the grant carries them.
    pub fn handle_grant(&mut self, grant: VoiceGrant, out: &mut Vec<CallEvent>) {
        let current = self
            .tracker
            .get_call(&grant.frequency)
            .map(|call| (call.state, call.talkgroup));
        match current {
            Some((CallState::Active, talkgroup)) => match grant.kind {
                GrantKind::Update => {}
                GrantKind::Initial if talkgroup == grant.talkgroup => {
                    self.initial_grant_for_active_call(grant, out);
                }
                GrantKind::Initial => self.replace_call(grant, out),
            },
            Some((_, talkgroup)) if talkgroup == grant.talkgroup => {
                self.fill_in_source(grant);
                self.set_service_options(grant);
            }
            _ => self.replace_call(grant, out),
        }
        self.refresh_labels(grant.frequency, out);
    }

    /// Handle an event from a voice channel pipeline.
    ///
    /// The event's quality counts against the call on its channel before
    /// the event is applied, so a terminator's quality belongs to the call
    /// it ends; voice that starts a call counts against the new call.
    ///
    /// The event's encryption vote, if any, counts before the event is
    /// applied, and the call's labels are brought up to date after it.
    pub fn handle_voice_event(&mut self, event: &VoiceChannelEvent, out: &mut Vec<CallEvent>) {
        let had_call = self.call_quality.contains_key(&event.frequency);
        if had_call {
            self.count_quality(event);
        }
        self.encryption_votes
            .entry(event.frequency)
            .or_default()
            .observe(&event.event);
        self.apply_voice_event(event, out);
        if !had_call {
            self.count_quality(event);
        }
        self.refresh_labels(event.frequency, out);
    }

    /// Add a voice event's quality, if it carries any, to the call on its
    /// channel, if there is one.
    fn count_quality(&mut self, event: &VoiceChannelEvent) {
        if let (Some(quality), Some(call)) =
            (event.quality, self.call_quality.get_mut(&event.frequency))
        {
            call.add(&quality);
        }
    }

    /// Apply a voice event to the call lifecycle.
    fn apply_voice_event(&mut self, event: &VoiceChannelEvent, out: &mut Vec<CallEvent>) {
        match &event.event {
            ReceiverEvent::VoiceFrame(_) => {
                self.handle_voice_frame(event.frequency, event.audio.as_ref(), out);
            }
            ReceiverEvent::Nid(nid) => {
                if let Some(reason) = terminator_reason(nid.data_unit) {
                    self.handle_terminator(event.frequency, reason, out);
                }
            }
            ReceiverEvent::LinkControl(lc) => {
                if let Some(user) = GroupVoiceTraffic::from_link_control(*lc) {
                    self.handle_link_control(event.frequency, user, out);
                    self.set_link_control_options(event.frequency, user);
                }
            }
            _ => {}
        }
    }

    /// Handle a voice channel torn down for inactivity.
    ///
    /// An announced call ends with [`EndReason::Timeout`]; a pending call
    /// ends silently. The channel's last talkgroup is forgotten.
    pub fn handle_channel_expired(&mut self, frequency: Frequency, out: &mut Vec<CallEvent>) {
        self.end_call(frequency, EndReason::Timeout, out);
        self.last_talkgroup.remove(&frequency);
        self.encryption_votes.remove(&frequency);
    }

    /// End every open call, for when the decoder stops.
    ///
    /// Announced calls end with [`EndReason::Timeout`] in the order they
    /// were created, so every [`CallEvent::Started`] is matched by a
    /// [`CallEvent::Ended`]. Pending calls end silently.
    ///
    /// There is deliberately no separate shutdown reason: to a consumer, a
    /// call cut off by shutdown is indistinguishable from one whose
    /// terminator was never received.
    pub fn finish(&mut self, out: &mut Vec<CallEvent>) {
        let mut open: Vec<(CallId, Frequency)> = self
            .tracker
            .calls()
            .map(|call| (call.id, call.frequency))
            .collect();
        open.sort_by_key(|(id, _)| id.value());
        for (_, frequency) in open {
            self.end_call(frequency, EndReason::Timeout, out);
        }
        self.last_talkgroup.clear();
        self.encryption_votes.clear();
    }

    /// Number of calls currently tracked (pending or active).
    pub fn active_call_count(&self) -> usize {
        self.tracker.active_call_count()
    }

    /// Voice frames dropped because their channel had no call and no
    /// talkgroup had ever been assigned to it.
    pub fn unattributed_frames(&self) -> u64 {
        self.unattributed_frames
    }

    /// Hand over the quality of the announced calls ended since the last
    /// drain, in the order their [`CallEvent::Ended`] events were made.
    pub fn drain_call_quality(&mut self) -> std::vec::Drain<'_, EndedCallQuality> {
        self.ended_quality.drain(..)
    }

    /// Whether any ended call's quality waits to be drained. Cheap: the
    /// decoder asks on every wideband sample.
    pub fn has_ended_call_quality(&self) -> bool {
        !self.ended_quality.is_empty()
    }

    /// An initial grant for an active call's own talkgroup.
    ///
    /// Motorola repeats the initial grant two or three times with the same
    /// source; those are refreshes, and fill in the source if the call had
    /// none. The repeats keep the grant's source even after link control
    /// has corrected the call's source, so a grant matching either one is
    /// a refresh. Any other known source means the terminator was missed
    /// and a new unit keyed up, so the call is displaced.
    fn initial_grant_for_active_call(&mut self, grant: VoiceGrant, out: &mut Vec<CallEvent>) {
        let (Some(source), Some(call)) = (grant.source, self.tracker.get_call(&grant.frequency))
        else {
            return;
        };
        match call.source.assignable() {
            None => {
                self.set_source(grant.frequency, source, out);
                self.set_granted_source(grant.frequency, source);
                self.set_service_options(grant);
            }
            Some(current) if current != source && call.granted_source != Some(source) => {
                self.replace_call(grant, out);
            }
            Some(_) => self.set_service_options(grant),
        }
    }

    /// Apply a Group Voice Channel User link control to an active call.
    ///
    /// Link control is Reed-Solomon protected and names the talkgroup and
    /// unit actually on the channel, so it is authoritative:
    /// - another talkgroup displaces the call;
    /// - an unknown or grant-only source is replaced and confirmed, with
    ///   [`CallEvent::Updated`] if it changed;
    /// - a different source after a confirmed one means the terminator was
    ///   missed and a new unit keyed up during hang time, so the call is
    ///   displaced.
    ///
    /// Pending calls and idle channels ignore link control: a TDULC's LC
    /// arrives after its terminator has already ended the call.
    fn handle_link_control(
        &mut self,
        frequency: Frequency,
        user: GroupVoiceTraffic,
        out: &mut Vec<CallEvent>,
    ) {
        let Some(call) = self
            .tracker
            .get_call(&frequency)
            .filter(|call| call.state == CallState::Active)
        else {
            return;
        };
        let (current, confirmed) = (call.source.assignable(), call.source_confirmed);
        if call.talkgroup != user.talkgroup() {
            self.restart_from_link_control(frequency, user, out);
            return;
        }
        let Some(source) = user.source() else {
            return;
        };
        match current {
            Some(current) if current == source => self.confirm_source(frequency),
            Some(_) if confirmed => self.restart_from_link_control(frequency, user, out),
            _ => {
                self.set_source(frequency, source, out);
                self.confirm_source(frequency);
            }
        }
    }

    /// Displace the call on a channel with an announced call for the link
    /// control's talkgroup and source.
    ///
    /// The displacing link control belongs to a new transmission whose
    /// header and terminator were missed, so the channel's votes, which
    /// describe the old one, start afresh with this link control's vote.
    fn restart_from_link_control(
        &mut self,
        frequency: Frequency,
        user: GroupVoiceTraffic,
        out: &mut Vec<CallEvent>,
    ) {
        self.end_call(frequency, EndReason::Displaced, out);
        let mut votes = EncryptionVotes::default();
        votes.vote(user.service_options().protected());
        self.encryption_votes.insert(frequency, votes);
        self.start_call(frequency, user.talkgroup(), user.source());
        if user.source().is_some() {
            self.confirm_source(frequency);
        }
        self.announce(frequency, out);
    }

    /// Record that link control has confirmed the channel's call source.
    fn confirm_source(&mut self, frequency: Frequency) {
        if let Some(call) = self.tracker.get_call_mut(&frequency) {
            call.source_confirmed = true;
        }
    }

    /// Record the source an initial grant named for the channel's call.
    fn set_granted_source(&mut self, frequency: Frequency, source: SourceId) {
        if let Some(call) = self.tracker.get_call_mut(&frequency) {
            call.granted_source = Some(source);
        }
    }

    /// Set an announced call's source and emit [`CallEvent::Updated`].
    fn set_source(&mut self, frequency: Frequency, source: SourceId, out: &mut Vec<CallEvent>) {
        if let Some(call) = self.tracker.get_call_mut(&frequency) {
            call.source = source;
            out.push(CallEvent::Updated(CallUpdate {
                source: Some(source),
                ..CallUpdate::new(call.id)
            }));
        }
    }

    /// Give the call on the grant's channel the grant's service options, if
    /// the grant carries them.
    fn set_service_options(&mut self, grant: VoiceGrant) {
        if let Some(options) = grant.service_options
            && let Some(call) = self.tracker.get_call_mut(&grant.frequency)
        {
            call.service_options = Some(options);
        }
    }

    /// Give an active call of the link control's talkgroup the link
    /// control's service options. Pending calls ignore link control, as
    /// in [`Self::handle_link_control`].
    ///
    /// Only the standard link control counts: as with the vendor regroup
    /// grant, the Motorola regroup link control's octet 2 has no public
    /// layout, so it raises no emergency or priority.
    fn set_link_control_options(&mut self, frequency: Frequency, user: GroupVoiceTraffic) {
        if user.is_group_regroup() {
            return;
        }
        if let Some(call) = self.tracker.get_call_mut(&frequency)
            && call.state == CallState::Active
            && call.talkgroup == user.talkgroup()
        {
            call.link_control_options = Some(user.service_options());
        }
    }

    /// Give a pending call the grant's source if it has none yet.
    fn fill_in_source(&mut self, grant: VoiceGrant) {
        if let Some(source) = grant.source
            && let Some(call) = self.tracker.get_call_mut(&grant.frequency)
            && call.source.assignable().is_none()
        {
            call.source = source;
            call.granted_source = Some(source);
        }
    }

    /// End whatever is on the grant's channel and start a pending call
    /// for the grant.
    ///
    /// A grant for a new call means a new transmission, so the channel's
    /// encryption votes, which may still hold the old one's terminator
    /// link control, start afresh.
    fn replace_call(&mut self, grant: VoiceGrant, out: &mut Vec<CallEvent>) {
        self.end_call(grant.frequency, EndReason::Displaced, out);
        self.encryption_votes.remove(&grant.frequency);
        self.start_call(grant.frequency, grant.talkgroup, grant.source);
        if let Some(source) = grant.source {
            self.set_granted_source(grant.frequency, source);
        }
        self.set_service_options(grant);
    }

    /// Start a pending call and remember its talkgroup for the channel.
    fn start_call(
        &mut self,
        frequency: Frequency,
        talkgroup: TalkgroupId,
        source: Option<SourceId>,
    ) {
        let source = source.unwrap_or(SourceId::UNKNOWN);
        self.tracker.start_call(frequency, talkgroup, source);
        self.last_talkgroup.insert(frequency, talkgroup);
        self.call_quality.insert(frequency, CallQuality::default());
    }

    /// Count a voice frame against the channel's call, announcing the
    /// call on its first frame and emitting the frame's audio.
    ///
    /// With no call on the channel, a call is started for the channel's
    /// last talkgroup, with the source unknown (it may be a new talker).
    fn handle_voice_frame(
        &mut self,
        frequency: Frequency,
        audio: Option<&Vec<f32>>,
        out: &mut Vec<CallEvent>,
    ) {
        let state = match self.tracker.get_call(&frequency) {
            Some(call) => call.state,
            None => {
                let Some(&talkgroup) = self.last_talkgroup.get(&frequency) else {
                    self.unattributed_frames += 1;
                    return;
                };
                self.start_call(frequency, talkgroup, None);
                CallState::Pending
            }
        };
        if state == CallState::Pending {
            self.announce(frequency, out);
        }
        self.tracker.count_frame(frequency);
        if let Some(samples) = audio {
            self.route_audio(frequency, samples, out);
        }
    }

    /// Emit, hold or drop a voice frame's audio by the call's encryption
    /// verdict: clear emits, encrypted drops, unknown or tied holds
    /// (bounded).
    fn route_audio(&mut self, frequency: Frequency, samples: &[f32], out: &mut Vec<CallEvent>) {
        match self.encryption_verdict(frequency) {
            Some(false) => self.emit_audio(frequency, samples.to_vec(), out),
            Some(true) => {}
            None => {
                let held = self.held_audio.entry(frequency).or_default();
                if held.len() == MAX_HELD_AUDIO_FRAMES {
                    held.pop_front();
                }
                held.push_back(samples.to_vec());
            }
        }
    }

    /// Emit one audio block for the call on a channel, numbering it.
    fn emit_audio(&mut self, frequency: Frequency, samples: Vec<f32>, out: &mut Vec<CallEvent>) {
        if let Some((id, sequence)) = self.tracker.next_audio_sequence(frequency) {
            out.push(CallEvent::Audio(CallAudio {
                id,
                sequence,
                samples,
            }));
        }
    }

    /// The encryption verdict for the call on a channel: the channel's
    /// transmission votes plus one vote from the protected option of the
    /// call's latest grant. `None` before any vote and on a tie.
    fn encryption_verdict(&self, frequency: Frequency) -> Option<bool> {
        let mut votes = self
            .encryption_votes
            .get(&frequency)
            .copied()
            .unwrap_or_default();
        if let Some(options) = self
            .tracker
            .get_call(&frequency)
            .and_then(|call| call.service_options)
        {
            votes.vote(options.protected());
        }
        votes.verdict()
    }

    /// Bring an announced call's encryption and emergency labels up to
    /// date, emitting [`CallEvent::Updated`] for each that changed, and
    /// release or drop its held audio once its encryption is known.
    fn refresh_labels(&mut self, frequency: Frequency, out: &mut Vec<CallEvent>) {
        if !self.is_active(frequency) {
            return;
        }
        if let Some(encrypted) = self.encryption_verdict(frequency) {
            self.set_encrypted(frequency, encrypted, out);
            if let Some(held) = self.held_audio.remove(&frequency)
                && !encrypted
            {
                for samples in held {
                    self.emit_audio(frequency, samples, out);
                }
            }
        }
        let emergency = self
            .tracker
            .get_call(&frequency)
            .is_some_and(call_emergency);
        self.set_emergency(frequency, emergency, out);
    }

    /// Set an announced call's encryption label, emitting an update if it
    /// changed.
    fn set_encrypted(&mut self, frequency: Frequency, encrypted: bool, out: &mut Vec<CallEvent>) {
        if let Some(call) = self.tracker.get_call_mut(&frequency)
            && call.encrypted != encrypted
        {
            call.encrypted = encrypted;
            out.push(CallEvent::Updated(CallUpdate {
                encrypted: Some(encrypted),
                ..CallUpdate::new(call.id)
            }));
        }
    }

    /// Set an announced call's emergency label, emitting an update if it
    /// changed.
    fn set_emergency(&mut self, frequency: Frequency, emergency: bool, out: &mut Vec<CallEvent>) {
        if let Some(call) = self.tracker.get_call_mut(&frequency)
            && call.emergency != emergency
        {
            call.emergency = emergency;
            out.push(CallEvent::Updated(CallUpdate {
                emergency: Some(emergency),
                ..CallUpdate::new(call.id)
            }));
        }
    }

    /// End an active call on a terminator.
    ///
    /// A pending call has carried no voice, so a terminator seen while it
    /// is pending is late and belongs to the transmission it displaced.
    fn handle_terminator(
        &mut self,
        frequency: Frequency,
        reason: EndReason,
        out: &mut Vec<CallEvent>,
    ) {
        if self.is_active(frequency) {
            self.end_call(frequency, reason, out);
        }
    }

    /// Mark the call on a channel active and emit its start event.
    ///
    /// The start carries the labels known now: encrypted only if the votes
    /// already say so (otherwise audio waits, see [`Self::route_audio`]).
    fn announce(&mut self, frequency: Frequency, out: &mut Vec<CallEvent>) {
        let encrypted = self.encryption_verdict(frequency) == Some(true);
        if let Some(call) = self.tracker.get_call_mut(&frequency) {
            call.state = CallState::Active;
            call.encrypted = encrypted;
            call.emergency = call_emergency(call);
            out.push(CallEvent::Started(call_start(call)));
        }
    }

    /// End the call on a channel, emitting an end event if it was
    /// announced. Does nothing when the channel has no call.
    fn end_call(&mut self, frequency: Frequency, reason: EndReason, out: &mut Vec<CallEvent>) {
        let announced = self.is_active(frequency);
        let quality = self.call_quality.remove(&frequency).unwrap_or_default();
        // Audio still held has no known encryption: it is never released.
        self.held_audio.remove(&frequency);
        if let Some(call) = self.tracker.remove_call(frequency)
            && announced
        {
            self.ended_quality.push(EndedCallQuality {
                id: call.id,
                frequency,
                talkgroup: call.talkgroup,
                source: call.source.assignable(),
                service_options: call.service_options,
                quality,
            });
            out.push(CallEvent::Ended(CallEnd {
                id: call.id,
                reason,
                frame_count: call.frame_count,
                timestamp: SystemTime::now(),
                encrypted: call.encrypted,
            }));
        }
    }

    /// Whether the channel carries an announced call.
    fn is_active(&self, frequency: Frequency) -> bool {
        self.tracker
            .get_call(&frequency)
            .is_some_and(|call| call.state == CallState::Active)
    }
}

/// Resolve every voice grant carried by a TSBK to the frequency to
/// listen to.
///
/// Initial grants carry the requesting unit; grant updates carry no
/// source. A Motorola supergroup grant uses the supergroup as its
/// talkgroup. An explicit channel pair (GRP_V_CH_GRANT_UPDT_EXP) is
/// followed on Channel (T), the FNE transmit (TIA-102.AABC-E §2.3.9,
/// §4.2.3). Channels missing from the identifier table are skipped, and
/// so are TDMA channels: their Phase 2 voice is not decoded.
pub fn voice_grants(tsbk: &Tsbk, ident_table: &IdentTable) -> Vec<VoiceGrant> {
    grant_assignments(&tsbk.payload)
        .into_iter()
        .filter_map(|assignment| {
            let channel = assignment.channel;
            let entry = ident_table.get(channel.identifier())?;
            // TDMA channels have a slot; Phase 2 voice is not decoded.
            if entry.slot(channel.index()).is_some() {
                return None;
            }
            Some(VoiceGrant {
                frequency: entry.receive_frequency(channel.index()),
                talkgroup: assignment.talkgroup,
                source: assignment.source,
                kind: assignment.kind,
                service_options: assignment.service_options,
            })
        })
        .collect()
}

/// A channel assignment carried by a grant, before frequency resolution.
struct GrantAssignment {
    /// The channel to listen to.
    channel: ChannelNumber,
    /// Talkgroup (or supergroup) granted the channel.
    talkgroup: TalkgroupId,
    /// Requesting unit, if the grant names an assignable one.
    source: Option<SourceId>,
    /// Initial grant or grant update.
    kind: GrantKind,
    /// Service options, if the grant carries them.
    service_options: Option<ServiceOptions>,
}

impl GrantAssignment {
    /// A grant update's assignment: no source and no service options.
    fn update(channel: ChannelNumber, talkgroup: TalkgroupId) -> Self {
        Self {
            channel,
            talkgroup,
            source: None,
            kind: GrantKind::Update,
            service_options: None,
        }
    }
}

/// The channel assignments a TSBK payload carries; empty for non-grants.
fn grant_assignments(payload: &TsbkPayload) -> Vec<GrantAssignment> {
    match payload {
        TsbkPayload::GroupVoiceChannelGrant {
            service_options,
            channel,
            talkgroup,
            source,
        } => vec![GrantAssignment {
            channel: *channel,
            talkgroup: *talkgroup,
            source: source.assignable(),
            kind: GrantKind::Initial,
            service_options: Some(*service_options),
        }],
        // The vendor regroup grant's octet 2 has no public layout, so it
        // gives the call no service options.
        TsbkPayload::MotorolaGroupRegroupChannelGrant {
            channel,
            supergroup,
            source,
            ..
        } => vec![GrantAssignment {
            channel: *channel,
            talkgroup: *supergroup,
            source: source.assignable(),
            kind: GrantKind::Initial,
            service_options: None,
        }],
        TsbkPayload::GroupVoiceChannelGrantUpdate {
            channel_a,
            talkgroup_a,
            channel_b,
            talkgroup_b,
        }
        | TsbkPayload::MotorolaGroupRegroupChannelGrantUpdate {
            channel_a,
            supergroup_a: talkgroup_a,
            channel_b,
            supergroup_b: talkgroup_b,
        } => vec![
            GrantAssignment::update(*channel_a, *talkgroup_a),
            GrantAssignment::update(*channel_b, *talkgroup_b),
        ],
        TsbkPayload::GroupVoiceChannelGrantUpdateExplicit {
            service_options,
            transmit_channel,
            talkgroup,
            ..
        } => vec![GrantAssignment {
            service_options: Some(*service_options),
            ..GrantAssignment::update(*transmit_channel, *talkgroup)
        }],
        _ => Vec::new(),
    }
}

/// The end reason for a terminator data unit, or `None` for any other.
fn terminator_reason(data_unit: DataUnit) -> Option<EndReason> {
    match data_unit {
        DataUnit::VoiceSimpleTerminator => Some(EndReason::SimpleTerminator),
        DataUnit::VoiceLcTerminator => Some(EndReason::LcTerminator),
        _ => None,
    }
}

/// Build the start event for a call that just became active, with the
/// labels already set on it.
fn call_start(call: &Call) -> CallStart {
    CallStart {
        id: call.id,
        talkgroup: call.talkgroup,
        source: call.source.assignable(),
        frequency: call.frequency,
        timestamp: SystemTime::now(),
        encrypted: call.encrypted,
        emergency: call.emergency,
        priority: call_priority(call),
        patched_talkgroups: Vec::new(),
    }
}

/// Whether a call is an emergency: the service options of its latest grant
/// or its link control declare one (TIA-102.AABC-E §2.3.24).
fn call_emergency(call: &Call) -> bool {
    [call.service_options, call.link_control_options]
        .iter()
        .flatten()
        .any(|options| options.emergency())
}

/// A call's priority from the service options of its latest grant, else
/// its link control (TIA-102.AABC-E §2.3.24); the reserved priority 0 and
/// no options at all give `None`.
fn call_priority(call: &Call) -> Option<u8> {
    call.service_options
        .or(call.link_control_options)
        .map(|options| options.priority())
        .filter(|&priority| priority != RESERVED_PRIORITY)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::quality::{EventQuality, FillFrames, FrameQuality};
    use crate::p25::ident::ChannelType;
    use crate::p25::nid::NetworkId;
    use crate::p25::tsbk::{TsbkHeader, TsbkOpcode};
    use crate::p25::types::Nac;
    use crate::p25::voice::control::LinkControlFields;
    use crate::p25::voice::crypto::CryptoControlFields;
    use crate::p25::voice::frame::VoiceFrame;
    use crate::p25::voice::header::VoiceHeaderFields;
    use crate::vocoder::FrameClass;

    const FREQUENCY_HZ: u64 = 851_062_500;

    fn frequency() -> Frequency {
        Frequency::from_hz(FREQUENCY_HZ)
    }

    /// Service options of a clear, non-emergency call at the default
    /// priority 4, as GRP_V_CH_GRANT carries them.
    const CLEAR_OPTIONS: u8 = 0x04;

    /// An initial grant on the test frequency for a clear call; source 0
    /// means none.
    fn grant(talkgroup: u16, source: u32) -> VoiceGrant {
        VoiceGrant {
            frequency: frequency(),
            talkgroup: TalkgroupId::new(talkgroup),
            source: SourceId::new(source).assignable(),
            kind: GrantKind::Initial,
            service_options: Some(ServiceOptions::new(CLEAR_OPTIONS)),
        }
    }

    /// A grant update on the test frequency: no source, no service
    /// options.
    fn update(talkgroup: u16) -> VoiceGrant {
        VoiceGrant {
            kind: GrantKind::Update,
            service_options: None,
            ..grant(talkgroup, 0)
        }
    }

    fn voice_event(event: ReceiverEvent, audio: Option<Vec<f32>>) -> VoiceChannelEvent {
        VoiceChannelEvent {
            frequency: frequency(),
            // Stale spawn-time values the call stream must not use.
            talkgroup: TalkgroupId::new(999),
            source: SourceId::new(999),
            nac: Nac::new(0x5FC),
            event,
            audio,
            quality: None,
        }
    }

    fn voice_frame(audio: Option<Vec<f32>>) -> VoiceChannelEvent {
        let frame = VoiceFrame {
            chunks: [0; 8],
            errors: [0; 7],
        };
        voice_event(ReceiverEvent::VoiceFrame(frame), audio)
    }

    fn frame_with_audio() -> VoiceChannelEvent {
        voice_frame(Some(vec![0.5; 160]))
    }

    fn nid(data_unit: DataUnit) -> VoiceChannelEvent {
        voice_event(
            ReceiverEvent::Nid(NetworkId {
                access_code: Nac::new(0x5FC),
                data_unit,
                integrity_ok: true,
            }),
            None,
        )
    }

    fn terminator() -> VoiceChannelEvent {
        nid(DataUnit::VoiceSimpleTerminator)
    }

    /// ALGID of a clear transmission (TIA-102.AABF).
    const ALGID_CLEAR: u8 = 0x80;
    /// ALGID of AES-256 (TIA-102.AABF).
    const ALGID_AES: u8 = 0x84;

    /// A voice header (HDU) naming `algorithm`.
    fn header(algorithm: u8) -> VoiceChannelEvent {
        let mut bytes = [0u8; 15];
        bytes[10] = algorithm;
        voice_event(
            ReceiverEvent::VoiceHeader(VoiceHeaderFields::new(bytes)),
            None,
        )
    }

    /// The header of a clear transmission: its encryption vote lets a
    /// call with no grant options carry audio at once.
    fn clear_header() -> VoiceChannelEvent {
        header(ALGID_CLEAR)
    }

    /// An LDU2 encryption sync naming `algorithm`.
    fn crypto(algorithm: u8) -> VoiceChannelEvent {
        let mut bytes = [0u8; 12];
        bytes[9] = algorithm;
        voice_event(
            ReceiverEvent::CryptoControl(CryptoControlFields::new(bytes)),
            None,
        )
    }

    /// A link control word with the given octet 0 and MFID.
    fn raw_link_control(
        octet_0: u8,
        manufacturer: u8,
        talkgroup: u16,
        source: u32,
    ) -> VoiceChannelEvent {
        let [_, s2, s1, s0] = source.to_be_bytes();
        let [t1, t0] = talkgroup.to_be_bytes();
        let bytes = [octet_0, manufacturer, 0, 0, t1, t0, s2, s1, s0];
        voice_event(
            ReceiverEvent::LinkControl(LinkControlFields::new(bytes)),
            None,
        )
    }

    /// A standard Group Voice Channel User link control.
    fn link_control(talkgroup: u16, source: u32) -> VoiceChannelEvent {
        raw_link_control(0x00, 0x00, talkgroup, source)
    }

    /// Start a call on the test frequency and feed it `frames` voice frames.
    fn active_call(stream: &mut CallStream, frames: usize) -> Vec<CallEvent> {
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 4242), &mut out);
        for _ in 0..frames {
            stream.handle_voice_event(&frame_with_audio(), &mut out);
        }
        out
    }

    /// One compact line per event, for whole-sequence assertions.
    fn describe(events: &[CallEvent]) -> Vec<String> {
        events
            .iter()
            .map(|event| match event {
                CallEvent::Started(start) => format!(
                    "start {} tg{} src{}{}{}",
                    start.id.value(),
                    start.talkgroup.value(),
                    start.source.map_or("-".into(), |s| s.value().to_string()),
                    if start.encrypted { " encrypted" } else { "" },
                    if start.emergency { " emergency" } else { "" },
                ),
                CallEvent::Audio(audio) => {
                    format!("audio {} #{}", audio.id.value(), audio.sequence)
                }
                CallEvent::Updated(update) => {
                    let mut line = format!("update {}", update.id.value());
                    if let Some(source) = update.source {
                        line += &format!(" src{}", source.value());
                    }
                    if let Some(emergency) = update.emergency {
                        line += &format!(" emergency={emergency}");
                    }
                    if let Some(encrypted) = update.encrypted {
                        line += &format!(" encrypted={encrypted}");
                    }
                    line
                }
                CallEvent::Ended(end) => format!(
                    "end {} {:?} frames{}",
                    end.id.value(),
                    end.reason,
                    end.frame_count
                ),
            })
            .collect()
    }

    /// Check the call event contract: per id, one Started before any Audio
    /// or Updated, exactly one Ended, nothing after Ended, ids increasing.
    fn assert_call_invariants(events: &[CallEvent]) {
        let mut state: HashMap<CallId, &str> = HashMap::new();
        let mut last_started: Option<u64> = None;
        for event in events {
            match event {
                CallEvent::Started(start) => {
                    assert!(state.insert(start.id, "started").is_none(), "{event:?}");
                    let id = start.id.value();
                    assert!(last_started.is_none_or(|last| id > last), "{event:?}");
                    last_started = Some(id);
                }
                CallEvent::Audio(CallAudio { id, .. })
                | CallEvent::Updated(CallUpdate { id, .. }) => {
                    assert_eq!(state.get(id), Some(&"started"), "{event:?}");
                }
                CallEvent::Ended(end) => {
                    assert_eq!(state.insert(end.id, "ended"), Some("started"), "{event:?}");
                }
            }
        }
        assert!(
            state.values().all(|s| *s == "ended"),
            "every announced call must end: {state:?}"
        );
    }

    // -- Inputs released by the channel manager --

    #[test]
    fn handle_input_routes_grant_voice_and_expiry() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        let inputs = [
            CallInput::Grant(grant(100, 4242)),
            CallInput::Voice(frame_with_audio()),
            CallInput::Expired(frequency()),
            // The expiry forgot the talkgroup, so this frame has no call.
            CallInput::Voice(frame_with_audio()),
        ];
        for input in &inputs {
            stream.handle_input(input, &mut out);
        }

        assert_eq!(
            describe(&out),
            [
                "start 1 tg100 src4242",
                "audio 1 #0",
                "end 1 Timeout frames1"
            ]
        );
        assert_eq!(stream.unattributed_frames(), 1);
    }

    #[test]
    fn call_input_exposes_voice_event_and_frequency() {
        let other = Frequency::from_hz(FREQUENCY_HZ + 12_500);
        let voice = CallInput::Voice(terminator());
        let expired = CallInput::Expired(other);
        let granted = CallInput::Grant(update(200));

        assert!(voice.voice_event().is_some());
        assert!(expired.voice_event().is_none());
        assert!(granted.voice_event().is_none());
        assert_eq!(
            [voice.frequency(), expired.frequency(), granted.frequency()],
            [frequency(), other, frequency()]
        );
    }

    // -- Row a: no call + grant or update creates a pending call --

    #[test]
    fn grant_alone_emits_nothing() {
        let mut stream = CallStream::new();
        assert!(active_call(&mut stream, 0).is_empty());
        assert_eq!(stream.active_call_count(), 1);
    }

    #[test]
    fn update_creates_pending_call_with_unknown_source() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(update(100), &mut out);
        assert!(out.is_empty());
        stream.handle_voice_event(&clear_header(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(describe(&out), ["start 1 tg100 src-", "audio 1 #0"]);
    }

    // -- Row b: pending + grant for its talkgroup refreshes --

    #[test]
    fn pending_refresh_fills_in_missing_source() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(update(100), &mut out);
        stream.handle_grant(grant(100, 4242), &mut out);
        stream.handle_grant(grant(100, 7), &mut out); // source already known
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(describe(&out), ["start 1 tg100 src4242", "audio 1 #0"]);
    }

    // -- Row c: pending + grant for another talkgroup replaces silently --

    #[test]
    fn pending_call_is_silently_replaced() {
        for replacement in [grant(200, 7), update(200)] {
            let mut stream = CallStream::new();
            let mut out = Vec::new();
            stream.handle_grant(grant(100, 4242), &mut out);
            stream.handle_grant(replacement, &mut out);
            stream.handle_voice_event(&clear_header(), &mut out);
            stream.handle_voice_event(&frame_with_audio(), &mut out);
            let source = if replacement.kind == GrantKind::Initial {
                "7"
            } else {
                "-"
            };
            assert_eq!(
                describe(&out),
                [format!("start 2 tg200 src{source}"), "audio 2 #0".into()]
            );
        }
    }

    // -- Row d: active + update for its talkgroup refreshes --

    #[test]
    fn update_for_active_talkgroup_is_a_refresh() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_grant(update(100), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(describe(&out), ["audio 1 #1"]);
    }

    // -- Row e: active + update for another talkgroup is stale --

    #[test]
    fn stale_update_does_not_displace_active_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_grant(update(200), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            ["audio 1 #1"],
            "audio stays on talkgroup 100"
        );

        // The stale update did not relabel the channel either.
        stream.handle_voice_event(&terminator(), &mut out);
        stream.handle_voice_event(&clear_header(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out)[1..],
            [
                "end 1 SimpleTerminator frames2",
                "start 2 tg100 src-",
                "audio 2 #0"
            ]
        );
    }

    // -- Row f: active + initial grant for its talkgroup, same source --

    #[test]
    fn repeat_initial_grant_is_a_refresh() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_grant(grant(100, 4242), &mut out);
        stream.handle_grant(grant(100, 0), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(describe(&out), ["audio 1 #1"], "no restart, no update");
    }

    #[test]
    fn initial_grant_fills_in_unknown_source_with_update() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(update(100), &mut out);
        stream.handle_voice_event(&clear_header(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_grant(grant(100, 4242), &mut out);
        stream.handle_grant(grant(100, 4242), &mut out); // no change, no update
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "start 1 tg100 src-",
                "audio 1 #0",
                "update 1 src4242",
                "audio 1 #1"
            ]
        );
    }

    // -- Row g: active + initial grant, same talkgroup, new source --

    #[test]
    fn initial_grant_with_new_source_starts_new_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 2);
        out.clear();
        stream.handle_grant(grant(100, 7), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "end 1 Displaced frames2",
                "start 2 tg100 src7",
                "audio 2 #0"
            ]
        );
    }

    #[test]
    fn repeat_grant_after_link_control_correction_is_a_refresh() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        stream.handle_voice_event(&link_control(100, 55), &mut out); // corrects
        out.clear();
        stream.handle_grant(grant(100, 4242), &mut out); // repeat of initial grant
        stream.handle_grant(grant(100, 55), &mut out); // names the LC source
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(describe(&out), ["audio 1 #1"], "one transmission, one call");
    }

    #[test]
    fn grant_with_new_source_displaces_link_control_confirmed_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 2);
        stream.handle_voice_event(&link_control(100, 55), &mut out); // confirms 55
        out.clear();
        stream.handle_grant(grant(100, 77), &mut out); // neither 4242 nor 55
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "end 1 Displaced frames2",
                "start 2 tg100 src77",
                "audio 2 #0"
            ],
            "missed terminator, new key-up"
        );
    }

    #[test]
    fn granted_source_filled_in_later_is_remembered() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(update(100), &mut out);
        stream.handle_grant(grant(100, 4242), &mut out); // fills in pending call
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&link_control(100, 55), &mut out);
        stream.handle_grant(grant(100, 4242), &mut out); // repeat
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "start 1 tg100 src4242",
                "audio 1 #0",
                "update 1 src55",
                "audio 1 #1"
            ]
        );
    }

    // -- Row h: active + initial grant for another talkgroup --

    #[test]
    fn grant_for_new_talkgroup_displaces_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_grant(grant(200, 7), &mut out);
        assert_eq!(describe(&out), ["end 1 Displaced frames1"], "ends at grant");
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(describe(&out)[1..], ["start 2 tg200 src7", "audio 2 #0"]);
    }

    // -- Rows i and j: voice frames --

    #[test]
    fn first_frame_emits_start_then_audio() {
        let mut stream = CallStream::new();
        let events = active_call(&mut stream, 1);

        let [CallEvent::Started(start), CallEvent::Audio(audio)] = events.as_slice() else {
            panic!("expected Started, Audio: {events:?}");
        };
        assert_eq!(start.talkgroup, TalkgroupId::new(100));
        assert_eq!(start.source, Some(SourceId::new(4242)));
        assert_eq!(start.frequency, frequency());
        assert_eq!(audio.id, start.id);
        assert_eq!(audio.sequence, 0);
        assert_eq!(audio.samples.len(), 160);
    }

    #[test]
    fn audio_sequence_increments_and_start_is_sent_once() {
        let mut stream = CallStream::new();
        let events = active_call(&mut stream, 3);
        assert_eq!(
            describe(&events),
            [
                "start 1 tg100 src4242",
                "audio 1 #0",
                "audio 1 #1",
                "audio 1 #2"
            ]
        );
    }

    #[test]
    fn frame_without_audio_still_announces_call() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 4242), &mut out);
        stream.handle_voice_event(&voice_frame(None), &mut out);
        assert_eq!(describe(&out), ["start 1 tg100 src4242"]);
    }

    #[test]
    fn audio_sequence_contiguous_when_early_frames_lack_audio() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 4242), &mut out);
        stream.handle_voice_event(&voice_frame(None), &mut out);
        stream.handle_voice_event(&voice_frame(None), &mut out);
        for _ in 0..3 {
            stream.handle_voice_event(&frame_with_audio(), &mut out);
        }
        stream.handle_voice_event(&terminator(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "start 1 tg100 src4242",
                "audio 1 #0",
                "audio 1 #1",
                "audio 1 #2",
                "end 1 SimpleTerminator frames5"
            ],
            "sequence counts audio frames, frame_count counts every frame"
        );
    }

    // -- Row k: voice with no call starts one for the last talkgroup --

    #[test]
    fn voice_after_terminator_starts_hang_time_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        stream.handle_voice_event(&terminator(), &mut out);
        out.clear();
        stream.handle_voice_event(&clear_header(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            ["start 2 tg100 src-", "audio 2 #0", "audio 2 #1"],
            "new id, source unknown (may be a new talker)"
        );
        assert_eq!(stream.unattributed_frames(), 0);
    }

    // -- Row k2: voice on a channel never assigned a talkgroup --

    #[test]
    fn voice_with_no_known_talkgroup_is_dropped_and_counted() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&voice_frame(None), &mut out);
        assert!(out.is_empty());
        assert_eq!(stream.unattributed_frames(), 2);
        assert_eq!(stream.active_call_count(), 0);
    }

    // -- Row l: active + terminator --

    #[test]
    fn terminators_end_announced_call() {
        let cases = [
            (DataUnit::VoiceSimpleTerminator, EndReason::SimpleTerminator),
            (DataUnit::VoiceLcTerminator, EndReason::LcTerminator),
        ];
        for (data_unit, reason) in cases {
            let mut stream = CallStream::new();
            let mut out = active_call(&mut stream, 2);
            out.clear();
            stream.handle_voice_event(&nid(data_unit), &mut out);
            stream.handle_voice_event(&nid(data_unit), &mut out); // repeat: no-op
            assert_eq!(describe(&out), [format!("end 1 {reason:?} frames2")]);
        }
    }

    #[test]
    fn non_terminator_nid_does_not_end_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_voice_event(&nid(DataUnit::VoiceLcFrameGroup), &mut out);
        assert!(out.is_empty());
        assert_eq!(stream.active_call_count(), 1);
    }

    // -- Row m: pending + terminator is a late terminator --

    #[test]
    fn late_terminator_does_not_end_pending_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        stream.handle_grant(grant(200, 7), &mut out); // displaces 100
        stream.handle_voice_event(&terminator(), &mut out); // from 100, queued
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "start 1 tg100 src4242",
                "audio 1 #0",
                "end 1 Displaced frames1",
                "start 2 tg200 src7",
                "audio 2 #0"
            ]
        );
        stream.finish(&mut out);
        assert_call_invariants(&out);
    }

    #[test]
    fn terminator_for_silent_call_emits_nothing() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 0);
        stream.handle_voice_event(&terminator(), &mut out);
        assert!(out.is_empty());
        assert_eq!(stream.active_call_count(), 1, "pending call survives");
    }

    // -- Row n: no call + terminator --

    #[test]
    fn terminator_on_idle_channel_is_a_no_op() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_voice_event(&terminator(), &mut out);
        assert!(out.is_empty());
        assert_eq!(stream.active_call_count(), 0);
    }

    // -- Row o: active + link control for its talkgroup --

    #[test]
    fn link_control_fills_in_unknown_source() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(update(100), &mut out);
        stream.handle_voice_event(&clear_header(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&link_control(100, 55), &mut out);
        stream.handle_voice_event(&link_control(100, 55), &mut out); // repeat
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "start 1 tg100 src-",
                "audio 1 #0",
                "update 1 src55",
                "audio 1 #1"
            ]
        );
    }

    #[test]
    fn link_control_corrects_grant_source() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_voice_event(&link_control(100, 55), &mut out);
        assert_eq!(describe(&out), ["update 1 src55"]);
    }

    #[test]
    fn link_control_confirming_grant_source_emits_nothing() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_voice_event(&link_control(100, 4242), &mut out);
        stream.handle_voice_event(&link_control(100, 0), &mut out); // unassigned
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn new_source_after_confirmed_source_starts_new_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 2);
        stream.handle_voice_event(&link_control(100, 4242), &mut out); // confirms
        out.clear();
        stream.handle_voice_event(&link_control(100, 77), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "end 1 Displaced frames2",
                "start 2 tg100 src77",
                "audio 2 #0"
            ],
            "missed terminator, new talker during hang time"
        );
    }

    #[test]
    fn special_unit_address_in_link_control_is_not_a_source() {
        // SRRCS 851.800 MHz: a group regroup call whose LC names ALL unit
        // ($FFFFFF), then the real talker, within one transmission.
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(update(3705), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&raw_link_control(0x00, 0x90, 3705, 0xFF_FFFF), &mut out);
        stream.handle_voice_event(&raw_link_control(0x00, 0x90, 3705, 1002), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "start 1 tg3705 src-",
                "audio 1 #0",
                "update 1 src1002",
                "audio 1 #1"
            ],
            "no Displaced split, no ALL-unit talker"
        );
    }

    #[test]
    fn special_unit_addresses_never_become_sources() {
        for special in [0xFF_FFFC, 0xFF_FFFD, 0xFF_FFFE, 0xFF_FFFF] {
            let mut stream = CallStream::new();
            let mut out = Vec::new();
            stream.handle_grant(grant(100, special), &mut out);
            stream.handle_voice_event(&frame_with_audio(), &mut out);
            stream.handle_voice_event(&link_control(100, special), &mut out);
            stream.handle_voice_event(&link_control(100, 77), &mut out);
            assert_eq!(
                describe(&out),
                ["start 1 tg100 src-", "audio 1 #0", "update 1 src77"],
                "{special:#X}"
            );
        }
    }

    // -- Row p: active + link control for another talkgroup --

    #[test]
    fn link_control_talkgroup_mismatch_displaces_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_voice_event(&link_control(200, 9), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_grant(update(100), &mut out); // stale, ignored
        stream.handle_voice_event(&link_control(200, 9), &mut out); // confirms
        stream.handle_voice_event(&terminator(), &mut out);
        stream.handle_voice_event(&clear_header(), &mut out); // hang time
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "end 1 Displaced frames1",
                "start 2 tg200 src9",
                "audio 2 #0",
                "end 2 SimpleTerminator frames1",
                "start 3 tg200 src-",
                "audio 3 #0"
            ],
            "the link control talkgroup becomes the channel's talkgroup"
        );
    }

    #[test]
    fn call_started_by_link_control_ends_even_without_frames() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        stream.handle_voice_event(&link_control(200, 0), &mut out);
        stream.handle_channel_expired(frequency(), &mut out);
        assert_eq!(
            describe(&out)[2..],
            [
                "end 1 Displaced frames1",
                "start 2 tg200 src-",
                "end 2 Timeout frames0"
            ]
        );
        assert_call_invariants(&out);
    }

    #[test]
    fn motorola_supergroup_link_control_is_authoritative() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_voice_event(&raw_link_control(0x00, 0x90, 0x2D01, 9), &mut out);
        assert_eq!(
            describe(&out),
            ["end 1 Displaced frames1", "start 2 tg11521 src9"]
        );
    }

    #[test]
    fn rejected_link_control_changes_nothing() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        for (octet_0, manufacturer) in [(0x80, 0x00), (0x42, 0x00), (0x00, 0xA4)] {
            stream.handle_voice_event(&raw_link_control(octet_0, manufacturer, 200, 9), &mut out);
        }
        stream.handle_voice_event(&link_control(0, 9), &mut out); // talkgroup 0
        assert!(out.is_empty(), "{out:?}");
    }

    // -- Row q: pending or idle + link control --

    #[test]
    fn link_control_ignored_without_active_call() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_voice_event(&link_control(200, 9), &mut out); // idle
        assert_eq!(stream.active_call_count(), 0);
        stream.handle_grant(grant(100, 4242), &mut out);
        stream.handle_voice_event(&link_control(200, 9), &mut out); // pending
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(describe(&out), ["start 1 tg100 src4242", "audio 1 #0"]);
    }

    #[test]
    fn link_control_after_lc_terminator_is_ignored() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_voice_event(&nid(DataUnit::VoiceLcTerminator), &mut out);
        stream.handle_voice_event(&link_control(100, 55), &mut out); // TDULC's LC
        assert_eq!(describe(&out), ["end 1 LcTerminator frames1"]);
    }

    // -- Row r: channel expired --

    #[test]
    fn channel_expiry_ends_call_with_timeout() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_channel_expired(frequency(), &mut out);
        assert_eq!(describe(&out), ["end 1 Timeout frames1"]);
    }

    #[test]
    fn channel_expiry_forgets_last_talkgroup() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        stream.handle_voice_event(&terminator(), &mut out);
        out.clear();
        stream.handle_channel_expired(frequency(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert!(out.is_empty(), "no hang-time call after expiry: {out:?}");
        assert_eq!(stream.unattributed_frames(), 1);
    }

    #[test]
    fn expiry_of_pending_or_unknown_channel_emits_nothing() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_channel_expired(frequency(), &mut out);
        active_call(&mut stream, 0);
        stream.handle_channel_expired(frequency(), &mut out);
        assert!(out.is_empty());
        assert_eq!(stream.active_call_count(), 0);
    }

    // -- Row s: finish --

    #[test]
    fn shutdown_ends_open_calls() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 2);
        let second = VoiceGrant {
            frequency: Frequency::from_hz(FREQUENCY_HZ + 12_500),
            ..grant(300, 0)
        };
        // A pending call that never carried voice ends silently.
        stream.handle_grant(second, &mut out);
        out.clear();

        stream.finish(&mut out);

        assert_eq!(describe(&out), ["end 1 Timeout frames2"]);
        assert_eq!(stream.active_call_count(), 0);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(out.len(), 1, "finish forgets last talkgroups");
    }

    // -- Voice quality (#135) --

    /// `event` carrying the quality of one frame of class `class` (or of
    /// no frame), with `lost` frames lost.
    fn with_quality(
        mut event: VoiceChannelEvent,
        class: Option<FrameClass>,
        lost: u16,
    ) -> VoiceChannelEvent {
        event.quality = Some(EventQuality {
            frame: class.map(|class| FrameQuality {
                class,
                corrected_bits: 0,
                encrypted: false,
            }),
            lost_frames: lost,
            ..EventQuality::default()
        });
        event
    }

    fn clean_frame() -> VoiceChannelEvent {
        with_quality(frame_with_audio(), Some(FrameClass::Clean), 0)
    }

    #[test]
    fn ended_call_quality_includes_the_terminator_losses() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 4242), &mut out);
        stream.handle_voice_event(&clean_frame(), &mut out);
        stream.handle_voice_event(&clean_frame(), &mut out);
        assert!(!stream.has_ended_call_quality(), "the call is still on");
        stream.handle_voice_event(&with_quality(terminator(), None, 7), &mut out);
        assert!(stream.has_ended_call_quality());

        let ended: Vec<_> = stream.drain_call_quality().collect();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].id, CallId::new(1));
        assert_eq!(ended[0].talkgroup, TalkgroupId::new(100));
        assert_eq!(ended[0].source, Some(SourceId::new(4242)));
        assert_eq!((ended[0].quality.clean, ended[0].quality.lost), (2, 7));
        assert!(!stream.has_ended_call_quality());
        assert_eq!(stream.drain_call_quality().count(), 0, "drained once");
    }

    /// The terminator's proven fill (#221) reaches the call it ends: the
    /// call counts quality before the terminator ends it.
    #[test]
    fn ended_call_quality_includes_the_terminator_fill() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 4242), &mut out);
        stream.handle_voice_event(&clean_frame(), &mut out);
        for _ in 0..3 {
            let repeated = with_quality(frame_with_audio(), Some(FrameClass::Repeated), 0);
            stream.handle_voice_event(&repeated, &mut out);
        }
        let mut end = with_quality(terminator(), None, 0);
        if let Some(quality) = &mut end.quality {
            quality.fill = FillFrames {
                repeated: 3,
                ..FillFrames::default()
            };
        }
        stream.handle_voice_event(&end, &mut out);

        let ended: Vec<_> = stream.drain_call_quality().collect();
        assert_eq!(ended.len(), 1);
        let quality = &ended[0].quality;
        assert_eq!((quality.clean, quality.repeated, quality.fill), (1, 0, 3));
    }

    #[test]
    fn hang_time_call_counts_its_first_frame() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        stream.handle_voice_event(&terminator(), &mut out);
        stream.drain_call_quality().for_each(drop);
        stream.handle_voice_event(&clean_frame(), &mut out);
        stream.finish(&mut out);

        let ended: Vec<_> = stream.drain_call_quality().collect();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].id, CallId::new(2));
        assert_eq!(ended[0].quality.clean, 1, "the frame that started the call");
    }

    #[test]
    fn silent_or_unattributed_calls_report_no_quality() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_voice_event(&clean_frame(), &mut out); // no talkgroup
        stream.handle_grant(grant(100, 4242), &mut out);
        stream.handle_grant(grant(200, 7), &mut out); // displaces a silent call
        stream.finish(&mut out);
        assert_eq!(stream.drain_call_quality().count(), 0);
    }

    #[test]
    fn ended_call_quality_is_in_end_order() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        stream.handle_grant(grant(200, 7), &mut out);
        stream.handle_voice_event(&clean_frame(), &mut out);
        stream.finish(&mut out);
        let ids: Vec<CallId> = stream.drain_call_quality().map(|c| c.id).collect();
        assert_eq!(ids, [CallId::new(1), CallId::new(2)]);
    }

    #[test]
    fn call_event_invariants_hold_across_lifecycle() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 2);
        stream.handle_grant(update(500), &mut out); // stale, ignored
        stream.handle_grant(grant(200, 7), &mut out); // displaces
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&terminator(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out); // hang time
        stream.handle_grant(grant(200, 8), &mut out); // fills in source
        stream.handle_grant(grant(200, 9), &mut out); // new talker
        stream.handle_voice_event(&terminator(), &mut out); // late, pending
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_grant(update(300), &mut out); // stale, ignored
        stream.finish(&mut out);

        assert_call_invariants(&out);
        let starts: Vec<String> = describe(&out)
            .into_iter()
            .filter(|line| line.starts_with("start"))
            .collect();
        assert_eq!(
            starts,
            [
                "start 1 tg100 src4242",
                "start 2 tg200 src7",
                "start 3 tg200 src-",
                "start 4 tg200 src9"
            ]
        );
        assert!(describe(&out).contains(&"update 3 src8".to_string()));
    }

    // -- service options --

    /// An initial grant on the test frequency with service options.
    fn grant_with_options(talkgroup: u16, source: u32, options: u8) -> VoiceGrant {
        VoiceGrant {
            service_options: Some(ServiceOptions::new(options)),
            ..grant(talkgroup, source)
        }
    }

    /// End the call on the test frequency and return the service options
    /// of every call that has ended, in end order.
    fn ended_options(stream: &mut CallStream) -> Vec<Option<u8>> {
        stream.handle_voice_event(&terminator(), &mut Vec::new());
        stream
            .drain_call_quality()
            .map(|ended| ended.service_options.map(ServiceOptions::raw))
            .collect()
    }

    #[test]
    fn ended_call_carries_the_grant_service_options() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant_with_options(100, 4242, 0xC4), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(ended_options(&mut stream), [Some(0xC4)]);
    }

    #[test]
    fn call_from_a_grant_update_has_no_service_options() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(update(100), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(ended_options(&mut stream), [None]);
    }

    #[test]
    fn options_less_update_keeps_a_pending_calls_options() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant_with_options(100, 4242, 0x84), &mut out);
        stream.handle_grant(update(100), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(ended_options(&mut stream), [Some(0x84)]);
    }

    #[test]
    fn repeated_grant_refreshes_an_active_calls_options() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant_with_options(100, 4242, 0x04), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        // A repeat of the grant now flags an emergency.
        stream.handle_grant(grant_with_options(100, 4242, 0x84), &mut out);
        assert_eq!(ended_options(&mut stream), [Some(0x84)]);
    }

    #[test]
    fn displacing_grant_brings_its_own_options() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        stream.handle_grant(grant_with_options(200, 7, 0x44), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            ended_options(&mut stream),
            [Some(CLEAR_OPTIONS), Some(0x44)]
        );
    }

    // -- Encrypted calls (#161): labelled, silent, never decrypted --

    /// Service options of an encrypted (protected) call at priority 4.
    const ENCRYPTED_OPTIONS: u8 = 0x44;
    /// Service options of an emergency call at priority 4.
    const EMERGENCY_OPTIONS: u8 = 0x84;

    /// Audio events among `events`.
    fn audio_count(events: &[CallEvent]) -> usize {
        events
            .iter()
            .filter(|event| matches!(event, CallEvent::Audio(_)))
            .count()
    }

    #[test]
    fn encrypted_call_is_labelled_and_carries_no_audio() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant_with_options(100, 1001, ENCRYPTED_OPTIONS), &mut out);
        stream.handle_voice_event(&header(ALGID_AES), &mut out);
        for _ in 0..FRAMES_PER_LDU {
            stream.handle_voice_event(&frame_with_audio(), &mut out);
        }
        stream.handle_voice_event(&crypto(ALGID_AES), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&terminator(), &mut out);

        assert_eq!(
            describe(&out),
            [
                "start 1 tg100 src1001 encrypted",
                "end 1 SimpleTerminator frames10"
            ]
        );
        let Some(CallEvent::Ended(end)) = out.last() else {
            panic!("{out:?}");
        };
        assert!(end.encrypted);
    }

    #[test]
    fn encrypted_grant_silences_late_entry_before_any_in_band_vote() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant_with_options(100, 1001, ENCRYPTED_OPTIONS), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&crypto(ALGID_AES), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(describe(&out), ["start 1 tg100 src1001 encrypted"]);
    }

    #[test]
    fn clear_call_is_unchanged() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 1001), &mut out);
        stream.handle_voice_event(&clear_header(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&crypto(ALGID_CLEAR), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&terminator(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "start 1 tg100 src1001",
                "audio 1 #0",
                "audio 1 #1",
                "end 1 SimpleTerminator frames2"
            ]
        );
    }

    #[test]
    fn one_flipped_algid_in_an_ldu2_does_not_mute_a_clear_call() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 1001), &mut out);
        stream.handle_voice_event(&clear_header(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&crypto(ALGID_AES), &mut out); // garbled ESS
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            ["start 1 tg100 src1001", "audio 1 #0", "audio 1 #1"]
        );
    }

    #[test]
    fn late_entry_audio_waits_for_the_first_vote_then_flows_in_order() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(update(100), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(describe(&out), ["start 1 tg100 src-"], "held");

        // The LDU1's link control names a clear call.
        stream.handle_voice_event(&link_control(100, 1001), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "start 1 tg100 src-",
                "update 1 src1001",
                "audio 1 #0",
                "audio 1 #1",
                "audio 1 #2"
            ]
        );
    }

    #[test]
    fn late_entry_encrypted_call_drops_its_held_audio() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(update(100), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&crypto(ALGID_AES), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&terminator(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "start 1 tg100 src-",
                "update 1 encrypted=true",
                "end 1 SimpleTerminator frames2"
            ]
        );
        assert!(matches!(out.last(), Some(CallEvent::Ended(end)) if end.encrypted));
    }

    #[test]
    fn audio_held_past_the_limit_keeps_the_newest_blocks() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(update(100), &mut out);
        for _ in 0..MAX_HELD_AUDIO_FRAMES + 3 {
            stream.handle_voice_event(&frame_with_audio(), &mut out);
        }
        assert_eq!(audio_count(&out), 0);
        stream.handle_voice_event(&crypto(ALGID_CLEAR), &mut out);
        assert_eq!(audio_count(&out), MAX_HELD_AUDIO_FRAMES);
        let Some(CallEvent::Audio(last)) = out.last() else {
            panic!("{out:?}");
        };
        assert_eq!(last.sequence as usize, MAX_HELD_AUDIO_FRAMES - 1, "gapless");
    }

    #[test]
    fn audio_still_held_when_the_call_ends_is_never_released() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(update(100), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&terminator(), &mut out);
        // The next transmission's clear header must not release it.
        stream.handle_voice_event(&clear_header(), &mut out);
        assert_eq!(
            describe(&out),
            ["start 1 tg100 src-", "end 1 SimpleTerminator frames1"]
        );
    }

    #[test]
    fn a_new_grant_does_not_inherit_the_old_transmissions_votes() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant_with_options(100, 1001, ENCRYPTED_OPTIONS), &mut out);
        stream.handle_voice_event(&header(ALGID_AES), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        out.clear();
        // Missed terminator: a clear call is granted on the channel.
        stream.handle_grant(grant(200, 1002), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "end 1 Displaced frames1",
                "start 2 tg200 src1002",
                "audio 2 #0"
            ]
        );
    }

    /// A standard GRP_V_CH_USR link control with service options.
    fn link_control_with_options(talkgroup: u16, source: u32, options: u8) -> VoiceChannelEvent {
        let [_, s2, s1, s0] = source.to_be_bytes();
        let [t1, t0] = talkgroup.to_be_bytes();
        let bytes = [0x00, 0x00, options, 0, t1, t0, s2, s1, s0];
        voice_event(
            ReceiverEvent::LinkControl(LinkControlFields::new(bytes)),
            None,
        )
    }

    /// Feed `superframes` of a transmission whose link control and ESS
    /// all say `encrypted`, one voice frame each.
    fn long_transmission(stream: &mut CallStream, superframes: usize, encrypted: bool) {
        let (options, algorithm) = if encrypted {
            (ENCRYPTED_OPTIONS, ALGID_AES)
        } else {
            (CLEAR_OPTIONS, ALGID_CLEAR)
        };
        let mut out = Vec::new();
        for _ in 0..superframes {
            stream.handle_voice_event(&frame_with_audio(), &mut out);
            stream.handle_voice_event(&link_control_with_options(100, 1001, options), &mut out);
            stream.handle_voice_event(&crypto(algorithm), &mut out);
        }
    }

    #[test]
    fn link_control_displacing_a_clear_call_does_not_inherit_its_votes() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 1001), &mut out);
        stream.handle_voice_event(&clear_header(), &mut out);
        long_transmission(&mut stream, 40, false);
        out.clear();
        // Terminator and header missed: an encrypted talkgroup keys up.
        let displacing = link_control_with_options(200, 1002, ENCRYPTED_OPTIONS);
        stream.handle_voice_event(&displacing, &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "end 1 Displaced frames40",
                "start 2 tg200 src1002 encrypted"
            ]
        );
    }

    #[test]
    fn link_control_displacing_an_encrypted_call_does_not_inherit_its_votes() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant_with_options(100, 1001, ENCRYPTED_OPTIONS), &mut out);
        stream.handle_voice_event(&header(ALGID_AES), &mut out);
        long_transmission(&mut stream, 40, true);
        out.clear();
        stream.handle_voice_event(&link_control(200, 1002), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "end 1 Displaced frames40",
                "start 2 tg200 src1002",
                "audio 2 #0"
            ]
        );
    }

    #[test]
    fn a_tie_holds_audio_a_clear_grant_and_an_encrypted_header() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 1001), &mut out);
        stream.handle_voice_event(&header(ALGID_AES), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&crypto(ALGID_AES), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&terminator(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "start 1 tg100 src1001",
                "update 1 encrypted=true",
                "end 1 SimpleTerminator frames3"
            ]
        );
    }

    #[test]
    fn a_tie_broken_clear_releases_the_held_audio_in_order() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant(100, 1001), &mut out);
        stream.handle_voice_event(&header(ALGID_AES), &mut out); // garbled
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        stream.handle_voice_event(&link_control(100, 1001), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            ["start 1 tg100 src1001", "audio 1 #0", "audio 1 #1"]
        );
    }

    #[test]
    fn a_terminators_clear_link_control_does_not_release_late_entry_encrypted_audio() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        stream.handle_voice_event(&nid(DataUnit::VoiceLcTerminator), &mut out);
        stream.handle_voice_event(&link_control(100, 4242), &mut out); // TDULC
        out.clear();
        // Late entry on an encrypted transmission: no grant, no header.
        stream.handle_voice_event(&nid(DataUnit::VoiceLcFrameGroup), &mut out);
        for _ in 0..FRAMES_PER_LDU {
            stream.handle_voice_event(&frame_with_audio(), &mut out);
        }
        let ldu1 = link_control_with_options(100, 1003, ENCRYPTED_OPTIONS);
        stream.handle_voice_event(&ldu1, &mut out);
        stream.handle_voice_event(&nid(DataUnit::VoiceCcFrameGroup), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        assert_eq!(
            describe(&out),
            [
                "start 2 tg100 src-",
                "update 2 src1003",
                "update 2 encrypted=true"
            ]
        );
    }

    // -- Emergency and priority --

    #[test]
    fn start_carries_the_grant_emergency_and_priority() {
        let mut stream = CallStream::new();
        let mut out = Vec::new();
        stream.handle_grant(grant_with_options(100, 1001, EMERGENCY_OPTIONS), &mut out);
        stream.handle_voice_event(&frame_with_audio(), &mut out);
        let Some(CallEvent::Started(start)) = out.first() else {
            panic!("{out:?}");
        };
        assert!(start.emergency);
        assert!(!start.encrypted);
        assert_eq!(start.priority, Some(4));
    }

    #[test]
    fn reserved_or_missing_priority_is_none() {
        for options in [None, Some(ServiceOptions::new(0x00))] {
            let mut stream = CallStream::new();
            let mut out = Vec::new();
            let granted = VoiceGrant {
                service_options: options,
                ..grant(100, 1001)
            };
            stream.handle_grant(granted, &mut out);
            stream.handle_voice_event(&clear_header(), &mut out);
            stream.handle_voice_event(&frame_with_audio(), &mut out);
            let Some(CallEvent::Started(start)) = out.first() else {
                panic!("{out:?}");
            };
            assert_eq!(start.priority, None, "{options:?}");
        }
    }

    #[test]
    fn emergency_declared_mid_call_is_an_update() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        stream.handle_grant(grant_with_options(100, 4242, EMERGENCY_OPTIONS), &mut out);
        stream.handle_grant(grant_with_options(100, 4242, EMERGENCY_OPTIONS), &mut out);
        stream.handle_grant(grant(100, 4242), &mut out);
        assert_eq!(
            describe(&out),
            ["update 1 emergency=true", "update 1 emergency=false"],
            "one update per change"
        );
    }

    #[test]
    fn link_control_emergency_marks_the_call() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        // GRP_V_CH_USR for the call's talkgroup 100 and source 4242
        // (0x001092), with service options 0x84: emergency, priority 4.
        let lc = LinkControlFields::new([0x00, 0x00, EMERGENCY_OPTIONS, 0, 0, 100, 0, 0x10, 0x92]);
        stream.handle_voice_event(&voice_event(ReceiverEvent::LinkControl(lc), None), &mut out);
        assert_eq!(describe(&out), ["update 1 emergency=true"]);
    }

    #[test]
    fn regroup_link_control_raises_no_emergency() {
        let mut stream = CallStream::new();
        let mut out = active_call(&mut stream, 1);
        out.clear();
        // Motorola $90 GRP_V_CH_USR for the call's talkgroup and source:
        // its octet 2 has no public layout.
        let lc = LinkControlFields::new([0x00, 0x90, EMERGENCY_OPTIONS, 0, 0, 100, 0, 0x10, 0x92]);
        stream.handle_voice_event(&voice_event(ReceiverEvent::LinkControl(lc), None), &mut out);
        assert!(out.is_empty(), "{:?}", describe(&out));
    }

    // -- voice_grants --

    /// Channel 9 on identifier 6 resolves to `FREQUENCY_HZ`.
    const KNOWN_CHANNEL: u16 = 0x6009;
    /// Identifier 7 is absent from the test table.
    const UNKNOWN_CHANNEL: u16 = 0x7009;
    /// Channel 18 on identifier 2, a 2-slot TDMA identifier: slot 0 of
    /// the carrier at `FREQUENCY_HZ`.
    const TDMA_CHANNEL: u16 = 0x2012;

    /// The default service options SRRCS grants carry (priority 4).
    const DEFAULT_OPTIONS: ServiceOptions = ServiceOptions::new(0x04);

    fn ident_table() -> IdentTable {
        let mut table = IdentTable::new();
        table.update(&tsbk(TsbkPayload::IdentifierUpdate {
            identifier: 6,
            bandwidth: Some(12_500),
            transmit_offset: Some(-45_000_000),
            channel_spacing: 6_250,
            base_frequency: 851_006_250,
            channel_type: None,
        }));
        table.update(&tsbk(TsbkPayload::IdentifierUpdate {
            identifier: 2,
            bandwidth: Some(12_500),
            transmit_offset: Some(-45_000_000),
            channel_spacing: 6_250,
            base_frequency: 851_006_250,
            channel_type: Some(ChannelType::new(0b0011)),
        }));
        table
    }

    /// An initial grant as `voice_grants` resolves it, with options.
    fn resolved_grant(talkgroup: u16, source: u32, options: ServiceOptions) -> VoiceGrant {
        VoiceGrant {
            service_options: Some(options),
            ..grant(talkgroup, source)
        }
    }

    fn tsbk(payload: TsbkPayload) -> Tsbk {
        Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                // voice_grants reads only the payload.
                opcode: TsbkOpcode::Unknown(0),
                manufacturer_id: 0,
            },
            payload,
        }
    }

    fn initial_grant_payload(source: u32) -> TsbkPayload {
        TsbkPayload::GroupVoiceChannelGrant {
            service_options: DEFAULT_OPTIONS,
            channel: ChannelNumber::new(KNOWN_CHANNEL),
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(source),
        }
    }

    #[test]
    fn voice_grants_keeps_grant_source() {
        let grants = voice_grants(&tsbk(initial_grant_payload(4242)), &ident_table());
        assert_eq!(grants, [resolved_grant(100, 4242, DEFAULT_OPTIONS)]);
    }

    #[test]
    fn voice_grants_keeps_emergency_and_encrypted_options() {
        let payload = TsbkPayload::GroupVoiceChannelGrant {
            service_options: ServiceOptions::new(0xC4),
            channel: ChannelNumber::new(KNOWN_CHANNEL),
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(4242),
        };
        let grants = voice_grants(&tsbk(payload), &ident_table());
        let options = grants[0].service_options.expect("grant options");
        assert!(options.emergency());
        assert!(options.protected());
    }

    #[test]
    fn voice_grants_skips_tdma_channels() {
        let payload = TsbkPayload::GroupVoiceChannelGrant {
            service_options: DEFAULT_OPTIONS,
            channel: ChannelNumber::new(TDMA_CHANNEL),
            talkgroup: TalkgroupId::new(100),
            source: SourceId::new(4242),
        };
        assert!(voice_grants(&tsbk(payload), &ident_table()).is_empty());
        let both = TsbkPayload::GroupVoiceChannelGrantUpdate {
            channel_a: ChannelNumber::new(TDMA_CHANNEL),
            talkgroup_a: TalkgroupId::new(100),
            channel_b: ChannelNumber::new(KNOWN_CHANNEL),
            talkgroup_b: TalkgroupId::new(200),
        };
        assert_eq!(voice_grants(&tsbk(both), &ident_table()), [update(200)]);
    }

    #[test]
    fn voice_grants_unassigned_or_special_source_is_none() {
        for source in [0, 0xFF_FFFC, 0xFF_FFFF] {
            let grants = voice_grants(&tsbk(initial_grant_payload(source)), &ident_table());
            assert_eq!(grants[0].source, None, "{source:#X}");
            assert_eq!(grants[0].kind, GrantKind::Initial);
        }
    }

    #[test]
    fn voice_grants_update_skips_unresolvable_half() {
        let grants = voice_grants(
            &tsbk(TsbkPayload::GroupVoiceChannelGrantUpdate {
                channel_a: ChannelNumber::new(UNKNOWN_CHANNEL),
                talkgroup_a: TalkgroupId::new(100),
                channel_b: ChannelNumber::new(KNOWN_CHANNEL),
                talkgroup_b: TalkgroupId::new(200),
            }),
            &ident_table(),
        );
        assert_eq!(grants, [update(200)], "updates carry no source");
    }

    fn explicit_update(transmit: u16, receive: u16) -> TsbkPayload {
        TsbkPayload::GroupVoiceChannelGrantUpdateExplicit {
            service_options: ServiceOptions::new(0x84),
            transmit_channel: ChannelNumber::new(transmit),
            receive_channel: ChannelNumber::new(receive),
            talkgroup: TalkgroupId::new(300),
        }
    }

    #[test]
    fn voice_grants_explicit_update_follows_fne_transmit_channel() {
        // Channel (T) is the FNE transmit, the channel to listen to;
        // Channel (R) is the uplink (AABC-E §2.3.9, §4.2.3).
        let grants = voice_grants(
            &tsbk(explicit_update(KNOWN_CHANNEL, UNKNOWN_CHANNEL)),
            &ident_table(),
        );
        let expected = VoiceGrant {
            service_options: Some(ServiceOptions::new(0x84)),
            ..update(300)
        };
        assert_eq!(grants, [expected]);
        assert!(grants[0].service_options.unwrap().emergency());
    }

    #[test]
    fn voice_grants_explicit_update_never_tunes_channel_r() {
        let grants = voice_grants(
            &tsbk(explicit_update(UNKNOWN_CHANNEL, KNOWN_CHANNEL)),
            &ident_table(),
        );
        assert!(grants.is_empty(), "Channel (T) is unresolvable");
    }

    #[test]
    fn voice_grants_explicit_update_with_implicit_channel_r() {
        // Channel (R) = $FFFF is implicit pairing, not an invalid grant.
        let grants = voice_grants(
            &tsbk(explicit_update(
                KNOWN_CHANNEL,
                ChannelNumber::IMPLICIT.value(),
            )),
            &ident_table(),
        );
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].frequency, frequency());
    }

    #[test]
    fn voice_grants_ignores_non_grant_payloads() {
        let grants = voice_grants(&tsbk(TsbkPayload::Unknown { data: [0; 8] }), &ident_table());
        assert!(grants.is_empty());
    }

    #[test]
    fn voice_grants_motorola_grant_is_initial_for_supergroup() {
        let grants = voice_grants(
            &tsbk(TsbkPayload::MotorolaGroupRegroupChannelGrant {
                service_options: 0,
                channel: ChannelNumber::new(KNOWN_CHANNEL),
                supergroup: TalkgroupId::new(100),
                source: SourceId::new(4242),
            }),
            &ident_table(),
        );
        // The vendor octet has no public layout, so the call gets no options.
        assert_eq!(
            grants,
            [VoiceGrant {
                service_options: None,
                ..grant(100, 4242)
            }]
        );
    }

    #[test]
    fn voice_grants_motorola_grant_special_source_is_none() {
        let grants = voice_grants(
            &tsbk(TsbkPayload::MotorolaGroupRegroupChannelGrant {
                service_options: 0,
                channel: ChannelNumber::new(KNOWN_CHANNEL),
                supergroup: TalkgroupId::new(100),
                source: SourceId::new(0xFF_FFFF),
            }),
            &ident_table(),
        );
        assert_eq!(
            grants,
            [VoiceGrant {
                service_options: None,
                ..grant(100, 0)
            }]
        );
    }

    #[test]
    fn voice_grants_motorola_grant_unresolvable_channel_is_skipped() {
        let grants = voice_grants(
            &tsbk(TsbkPayload::MotorolaGroupRegroupChannelGrant {
                service_options: 0,
                channel: ChannelNumber::new(UNKNOWN_CHANNEL),
                supergroup: TalkgroupId::new(100),
                source: SourceId::new(4242),
            }),
            &ident_table(),
        );
        assert!(grants.is_empty());
    }

    #[test]
    fn voice_grants_motorola_update_gives_both_halves() {
        let grants = voice_grants(
            &tsbk(TsbkPayload::MotorolaGroupRegroupChannelGrantUpdate {
                channel_a: ChannelNumber::new(KNOWN_CHANNEL),
                supergroup_a: TalkgroupId::new(3705),
                channel_b: ChannelNumber::new(UNKNOWN_CHANNEL),
                supergroup_b: TalkgroupId::new(3706),
            }),
            &ident_table(),
        );
        assert_eq!(grants, [update(3705)], "unresolvable half skipped");

        let both = voice_grants(
            &tsbk(TsbkPayload::MotorolaGroupRegroupChannelGrantUpdate {
                channel_a: ChannelNumber::new(KNOWN_CHANNEL),
                supergroup_a: TalkgroupId::new(3705),
                channel_b: ChannelNumber::new(KNOWN_CHANNEL),
                supergroup_b: TalkgroupId::new(3705),
            }),
            &ident_table(),
        );
        assert_eq!(both, [update(3705), update(3705)]);
    }

    #[test]
    fn voice_grants_motorola_regroup_add_carries_no_grant() {
        let grants = voice_grants(
            &tsbk(TsbkPayload::MotorolaGroupRegroupAdd {
                supergroup: TalkgroupId::new(3705),
                talkgroups: [TalkgroupId::new(3707); 3],
            }),
            &ident_table(),
        );
        assert!(grants.is_empty());
    }
}
