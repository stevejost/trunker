//! Motorola supergroup patches (#174): which talkgroups are patched
//! together, so calls on a supergroup can be labelled with its members.
//!
//! A Motorola system patches talkgroups into a supergroup with
//! MOT_GRG_ADD_CMD (0x00/$90), then grants the patched calls to the
//! supergroup. No public text defines these vendor messages; what follows
//! is measured on SRRCS:
//!
//! - an active patch is re-announced about 1.4 times a second;
//! - each announcement lists some or all of the members in its three
//!   slots, repeating an ID to fill the unused ones, so a member can be
//!   missing from any single announcement;
//! - the supergroup ID is one of the members.
//!
//! - while a patch is announced, calls on its supergroup are granted with
//!   the Motorola supergroup grants (MOT_GRG_CN_GRANT, _UPDT); after it
//!   is torn down, the supergroup ID is granted with the standard group
//!   grants again.
//!
//! A patch's members are therefore the union of the talkgroups announced
//! within [`PATCH_EXPIRY`]. A patch not re-announced for that long ends
//! ([`PatchEvent::Ended`]) with the members it had. A member drops out
//! ([`PatchEvent::Updated`]) when the patch is re-announced without it for
//! that long, so a patch that goes silent ends whole instead of shedding
//! members first.
//!
//! A patch also ends at once when its supergroup ID is granted with a
//! standard group grant (GRP_V_CH_GRANT, _UPDT or _UPDT_EXP, MFID $00):
//! that is a plain call on the talkgroup, so the patch is gone, and
//! labelling the call with the old members would be wrong.
//!
//! The delete command (MOT_GRG_DEL_CMD, 0x01/$90) takes the talkgroups in
//! its slots out of the patch, which ends when none are left. It has been
//! seen only on RUSH, ending two one-talkgroup regroupings of 4013, each
//! time three copies naming 4013 in every slot, 0.3 to 0.5 s after the
//! last announcement and before standard grants of 4013 (#174). Partial
//! deletes have not been observed.
//!
//! Time is the stream's own clock (seconds of signal since the decode
//! began), never the wall clock, so a file decodes to the same events
//! every time. Patches age only while the control channel is heard:
//! [`PatchTable::renew`] gives every patch a fresh window when the decoder
//! re-acquires a control channel, so an outage alone never ends a patch.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::p25::tsbk::{Tsbk, TsbkPayload};
use crate::p25::types::TalkgroupId;

/// How long a patch, or one of its members, lasts without being
/// re-announced.
///
/// Measured on SRRCS (#174): over a 2 h control channel capture each
/// active patch was re-announced about 1.4 times a second, with a median
/// gap of 1 s and a longest gap of 9 s. The longest gap between
/// announcements of one member was measured on the gold recordings only:
/// 2.2 s. 30 s is over three times the longest gap, so a patch outlives a
/// burst of lost TSBKs, yet one that has gone ends within half a minute.
///
/// The 2 h capture held no delete command; RUSH holds two (see the module
/// docs). Delete commands and standard grants end patches as soon as they
/// are heard; expiry ends the rest.
pub const PATCH_EXPIRY: Duration = Duration::from_secs(30);

/// The null talkgroup address, "no group", which is never a patch member
/// (TIA-102.AABC-E: talkgroup address $0000).
const NULL_TALKGROUP: u16 = 0x0000;

/// A change to the patch table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchEvent {
    /// A supergroup was announced that was not active.
    Started(PatchChange),
    /// An active patch gained or lost members.
    Updated(PatchChange),
    /// A patch was not re-announced within [`PATCH_EXPIRY`], a delete
    /// command took out its last members, its supergroup was granted with
    /// a standard group grant, or the decoder stopped. Carries the members
    /// it last had.
    Ended(PatchChange),
}

impl PatchEvent {
    /// The change the event carries.
    pub fn change(&self) -> &PatchChange {
        match self {
            Self::Started(change) | Self::Updated(change) | Self::Ended(change) => change,
        }
    }

    /// The event's name in JSON lines and wire events: `patch_started`,
    /// `patch_updated` or `patch_ended`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Started(_) => "patch_started",
            Self::Updated(_) => "patch_updated",
            Self::Ended(_) => "patch_ended",
        }
    }
}

/// A patch as one [`PatchEvent`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchChange {
    /// The supergroup the patch's calls are granted to.
    pub supergroup: TalkgroupId,
    /// The patched talkgroups, ascending and without repeats.
    pub members: Vec<TalkgroupId>,
    /// When the change was seen: time since the decode began, on the
    /// stream's sample clock.
    pub stream_time: Duration,
}

/// One active patch.
#[derive(Debug, Default)]
struct ActivePatch {
    /// Each member and when it was last announced.
    members: BTreeMap<TalkgroupId, Duration>,
    /// When the patch was last announced.
    last_announced: Duration,
}

impl ActivePatch {
    /// The members, ascending.
    fn member_list(&self) -> Vec<TalkgroupId> {
        self.members.keys().copied().collect()
    }
}

/// The active supergroup patches and their members.
///
/// Feed it every control channel TSBK with [`on_tsbk`](Self::on_tsbk);
/// look up a call's patch with [`members`](Self::members).
#[derive(Debug, Default)]
pub struct PatchTable {
    patches: BTreeMap<TalkgroupId, ActivePatch>,
}

impl PatchTable {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Take a control channel TSBK decoded at `now`: first expire what has
    /// not been re-announced, then apply the TSBK if it is a
    /// MOT_GRG_ADD_CMD, a MOT_GRG_DEL_CMD or a standard group grant.
    /// Changes are pushed to `out` in that order.
    pub fn on_tsbk(&mut self, tsbk: &Tsbk, now: Duration, out: &mut Vec<PatchEvent>) {
        self.expire(now, out);
        match tsbk.payload {
            TsbkPayload::MotorolaGroupRegroupAdd {
                supergroup,
                talkgroups,
            } => self.announce(supergroup, &talkgroups, now, out),
            TsbkPayload::MotorolaGroupRegroupDelete {
                supergroup,
                talkgroups,
            } => self.delete(supergroup, &talkgroups, now, out),
            TsbkPayload::GroupVoiceChannelGrant { talkgroup, .. }
            | TsbkPayload::GroupVoiceChannelGrantUpdateExplicit { talkgroup, .. } => {
                self.standard_grant(talkgroup, now, out);
            }
            TsbkPayload::GroupVoiceChannelGrantUpdate {
                talkgroup_a,
                talkgroup_b,
                ..
            } => {
                self.standard_grant(talkgroup_a, now, out);
                self.standard_grant(talkgroup_b, now, out);
            }
            _ => {}
        }
    }

    /// Apply a standard group grant (MFID $00) of `talkgroup` at `now`:
    /// if `talkgroup` is an active supergroup, the system is granting it
    /// as a plain talkgroup again, so its patch ends.
    pub fn standard_grant(
        &mut self,
        talkgroup: TalkgroupId,
        now: Duration,
        out: &mut Vec<PatchEvent>,
    ) {
        if let Some(patch) = self.patches.remove(&talkgroup) {
            out.push(PatchEvent::Ended(PatchChange {
                supergroup: talkgroup,
                members: patch.member_list(),
                stream_time: now,
            }));
        }
    }

    /// Apply a delete command (MOT_GRG_DEL_CMD) of `supergroup` with the
    /// talkgroups of its slots, at `now`: take them out of the patch, and
    /// end the patch, with the members it had, when none are left. Null
    /// talkgroups are ignored; a delete for a supergroup that is not
    /// active, such as a repeat of one already applied, changes nothing.
    pub fn delete(
        &mut self,
        supergroup: TalkgroupId,
        talkgroups: &[TalkgroupId],
        now: Duration,
        out: &mut Vec<PatchEvent>,
    ) {
        let Some(patch) = self.patches.get_mut(&supergroup) else {
            return;
        };
        let before = patch.member_list();
        for talkgroup in talkgroups {
            patch.members.remove(talkgroup);
        }
        if patch.members.is_empty() {
            self.patches.remove(&supergroup);
            out.push(PatchEvent::Ended(PatchChange {
                supergroup,
                members: before,
                stream_time: now,
            }));
        } else if patch.members.len() != before.len() {
            out.push(PatchEvent::Updated(PatchChange {
                supergroup,
                members: patch.member_list(),
                stream_time: now,
            }));
        }
    }

    /// Apply one announcement (MOT_GRG_ADD_CMD) of `supergroup` with the
    /// talkgroups of its slots, at `now`.
    ///
    /// Starts the patch if it is not active. Otherwise refreshes it, adds
    /// any new member and drops every member not announced within
    /// [`PATCH_EXPIRY`]. Null talkgroups in the slots are ignored; an
    /// announcement with no other talkgroup, or of the null supergroup,
    /// changes nothing.
    pub fn announce(
        &mut self,
        supergroup: TalkgroupId,
        talkgroups: &[TalkgroupId],
        now: Duration,
        out: &mut Vec<PatchEvent>,
    ) {
        let is_member = |talkgroup: &&TalkgroupId| talkgroup.value() != NULL_TALKGROUP;
        if supergroup.value() == NULL_TALKGROUP || !talkgroups.iter().any(|tg| is_member(&tg)) {
            return;
        }
        let started = !self.patches.contains_key(&supergroup);
        let patch = self.patches.entry(supergroup).or_default();
        patch.last_announced = now;
        let before = patch.member_list();
        for &talkgroup in talkgroups.iter().filter(is_member) {
            patch.members.insert(talkgroup, now);
        }
        patch.members.retain(|_, &mut seen| !is_stale(seen, now));
        let members = patch.member_list();
        let changed = members != before;
        let change = PatchChange {
            supergroup,
            members,
            stream_time: now,
        };
        if started {
            out.push(PatchEvent::Started(change));
        } else if changed {
            out.push(PatchEvent::Updated(change));
        }
    }

    /// End every patch not announced within [`PATCH_EXPIRY`] before `now`,
    /// in supergroup order.
    pub fn expire(&mut self, now: Duration, out: &mut Vec<PatchEvent>) {
        self.patches.retain(|&supergroup, patch| {
            if !is_stale(patch.last_announced, now) {
                return true;
            }
            out.push(PatchEvent::Ended(PatchChange {
                supergroup,
                members: patch.member_list(),
                stream_time: now,
            }));
            false
        });
    }

    /// Restart every patch's and member's expiry window at `now`.
    ///
    /// For when the decoder acquires a control channel after losing one:
    /// no announcement could be heard in between, so the outage must not
    /// count against the patches.
    pub fn renew(&mut self, now: Duration) {
        for patch in self.patches.values_mut() {
            patch.last_announced = now;
            for seen in patch.members.values_mut() {
                *seen = now;
            }
        }
    }

    /// End every patch, in supergroup order, for when the decoder stops.
    pub fn finish(&mut self, now: Duration, out: &mut Vec<PatchEvent>) {
        for (supergroup, patch) in std::mem::take(&mut self.patches) {
            out.push(PatchEvent::Ended(PatchChange {
                supergroup,
                members: patch.member_list(),
                stream_time: now,
            }));
        }
    }

    /// The members of the active patch whose supergroup is `talkgroup`,
    /// ascending; empty when `talkgroup` is not an active supergroup.
    pub fn members(&self, talkgroup: TalkgroupId) -> Vec<TalkgroupId> {
        self.patches
            .get(&talkgroup)
            .map(ActivePatch::member_list)
            .unwrap_or_default()
    }

    /// Number of active patches.
    pub fn len(&self) -> usize {
        self.patches.len()
    }

    /// Whether no patch is active.
    pub fn is_empty(&self) -> bool {
        self.patches.is_empty()
    }
}

/// Whether something last announced at `seen` has gone unannounced for
/// longer than [`PATCH_EXPIRY`] at `now`.
fn is_stale(seen: Duration, now: Duration) -> bool {
    now.saturating_sub(seen) > PATCH_EXPIRY
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::consts::{MFID_MOTOROLA, MFID_STANDARD};
    use crate::p25::service_options::ServiceOptions;
    use crate::p25::tsbk::{TsbkHeader, TsbkOpcode};
    use crate::p25::types::{ChannelNumber, SourceId};

    fn tg(id: u16) -> TalkgroupId {
        TalkgroupId::new(id)
    }

    fn tgs(ids: &[u16]) -> Vec<TalkgroupId> {
        ids.iter().copied().map(tg).collect()
    }

    fn at(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    fn change(supergroup: u16, members: &[u16], seconds: f64) -> PatchChange {
        PatchChange {
            supergroup: tg(supergroup),
            members: tgs(members),
            stream_time: at(seconds),
        }
    }

    /// Announce `slots` for `supergroup` at `seconds` and return the
    /// events.
    fn announce(
        table: &mut PatchTable,
        supergroup: u16,
        slots: [u16; 3],
        seconds: f64,
    ) -> Vec<PatchEvent> {
        let mut out = Vec::new();
        table.on_tsbk(&add_cmd(supergroup, slots), at(seconds), &mut out);
        out
    }

    /// Take a TSBK that is not a patch announcement at `seconds`.
    fn other_tsbk(table: &mut PatchTable, seconds: f64) -> Vec<PatchEvent> {
        let mut out = Vec::new();
        table.on_tsbk(&unknown_tsbk(), at(seconds), &mut out);
        out
    }

    /// A Motorola TSBK this decoder does not know.
    fn unknown_tsbk() -> Tsbk {
        Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                opcode: TsbkOpcode::GroupVoiceChannelGrant,
                manufacturer_id: MFID_MOTOROLA,
            },
            payload: TsbkPayload::Unknown { data: [0; 8] },
        }
    }

    /// A MOT_GRG_ADD_CMD for `supergroup` with `slots`.
    fn add_cmd(supergroup: u16, slots: [u16; 3]) -> Tsbk {
        Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                // Raw opcode 0x00; under MFID $90 it is MOT_GRG_ADD_CMD.
                opcode: TsbkOpcode::GroupVoiceChannelGrant,
                manufacturer_id: MFID_MOTOROLA,
            },
            payload: TsbkPayload::MotorolaGroupRegroupAdd {
                supergroup: tg(supergroup),
                talkgroups: slots.map(tg),
            },
        }
    }

    /// Take a TSBK with `payload` and `manufacturer_id` at `seconds`.
    fn take(
        table: &mut PatchTable,
        manufacturer_id: u8,
        payload: TsbkPayload,
        seconds: f64,
    ) -> Vec<PatchEvent> {
        let tsbk = Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                opcode: TsbkOpcode::GroupVoiceChannelGrant,
                manufacturer_id,
            },
            payload,
        };
        let mut out = Vec::new();
        table.on_tsbk(&tsbk, at(seconds), &mut out);
        out
    }

    /// A standard GRP_V_CH_GRANT of `talkgroup`, with a synthetic source.
    fn standard_grant(talkgroup: u16) -> TsbkPayload {
        TsbkPayload::GroupVoiceChannelGrant {
            service_options: ServiceOptions::new(0),
            channel: ChannelNumber::new(0x1001),
            talkgroup: tg(talkgroup),
            source: SourceId::new(1_000_001),
        }
    }

    #[test]
    fn a_standard_grant_of_the_supergroup_ends_the_patch() {
        let mut table = PatchTable::new();
        announce(&mut table, 3571, [3565, 3565, 3571], 0.0);
        announce(&mut table, 3705, [3707, 3707, 3705], 0.0);
        // A standard grant of a member, not a supergroup: no change.
        assert!(take(&mut table, MFID_STANDARD, standard_grant(3565), 1.0).is_empty());
        let ended = take(&mut table, MFID_STANDARD, standard_grant(3571), 2.0);
        assert_eq!(ended, [PatchEvent::Ended(change(3571, &[3565, 3571], 2.0))]);
        assert!(table.members(tg(3571)).is_empty());
        assert_eq!(table.members(tg(3705)), tgs(&[3705, 3707]));
        // Announced again: a new patch.
        let events = announce(&mut table, 3571, [3565, 3565, 3571], 3.0);
        assert_eq!(
            events,
            [PatchEvent::Started(change(3571, &[3565, 3571], 3.0))]
        );
    }

    #[test]
    fn standard_grant_updates_end_the_patches_they_name() {
        let mut table = PatchTable::new();
        announce(&mut table, 3327, [3327, 3327, 3329], 0.0);
        announce(&mut table, 3705, [3707, 3707, 3705], 0.0);
        announce(&mut table, 4013, [4013, 4013, 4013], 0.0);
        let update = TsbkPayload::GroupVoiceChannelGrantUpdate {
            channel_a: ChannelNumber::new(0x1001),
            talkgroup_a: tg(3705),
            channel_b: ChannelNumber::new(0x1002),
            talkgroup_b: tg(3327),
        };
        let ended = take(&mut table, MFID_STANDARD, update, 1.0);
        assert_eq!(
            ended,
            [
                PatchEvent::Ended(change(3705, &[3705, 3707], 1.0)),
                PatchEvent::Ended(change(3327, &[3327, 3329], 1.0)),
            ]
        );
        let explicit = TsbkPayload::GroupVoiceChannelGrantUpdateExplicit {
            service_options: ServiceOptions::new(0),
            transmit_channel: ChannelNumber::new(0x1001),
            receive_channel: ChannelNumber::new(0xFFFF),
            talkgroup: tg(4013),
        };
        let ended = take(&mut table, MFID_STANDARD, explicit, 2.0);
        assert_eq!(ended, [PatchEvent::Ended(change(4013, &[4013], 2.0))]);
        assert!(table.is_empty());
    }

    /// A MOT_GRG_DEL_CMD payload for `supergroup` with `slots`.
    fn delete_cmd(supergroup: u16, slots: [u16; 3]) -> TsbkPayload {
        TsbkPayload::MotorolaGroupRegroupDelete {
            supergroup: tg(supergroup),
            talkgroups: slots.map(tg),
        }
    }

    #[test]
    fn a_delete_naming_every_member_ends_the_patch_once() {
        // As on RUSH: three copies naming the one-member supergroup 4013.
        let mut table = PatchTable::new();
        announce(&mut table, 4013, [4013, 4013, 4013], 0.0);
        announce(&mut table, 3705, [3707, 3707, 3705], 0.0);
        let ended = take(&mut table, MFID_MOTOROLA, delete_cmd(4013, [4013; 3]), 8.0);
        assert_eq!(ended, [PatchEvent::Ended(change(4013, &[4013], 8.0))]);
        for seconds in [8.1, 8.2] {
            let repeat = take(
                &mut table,
                MFID_MOTOROLA,
                delete_cmd(4013, [4013; 3]),
                seconds,
            );
            assert!(repeat.is_empty(), "a repeated delete changes nothing");
        }
        assert_eq!(table.members(tg(3705)), tgs(&[3705, 3707]));
        let events = announce(&mut table, 4013, [4013, 4013, 4013], 9.0);
        assert_eq!(events, [PatchEvent::Started(change(4013, &[4013], 9.0))]);
    }

    #[test]
    fn a_delete_of_some_members_updates_the_patch() {
        let mut table = PatchTable::new();
        announce(&mut table, 3571, [3565, 3567, 3571], 0.0);
        let updated = take(
            &mut table,
            MFID_MOTOROLA,
            delete_cmd(3571, [3567, 3567, 0]),
            1.0,
        );
        assert_eq!(
            updated,
            [PatchEvent::Updated(change(3571, &[3565, 3571], 1.0))]
        );
        let ended = take(
            &mut table,
            MFID_MOTOROLA,
            delete_cmd(3571, [3565, 3571, 3571]),
            2.0,
        );
        assert_eq!(ended, [PatchEvent::Ended(change(3571, &[3565, 3571], 2.0))]);
    }

    #[test]
    fn a_delete_of_an_inactive_supergroup_or_of_non_members_changes_nothing() {
        let mut table = PatchTable::new();
        assert!(take(&mut table, MFID_MOTOROLA, delete_cmd(4013, [4013; 3]), 0.0).is_empty());
        announce(&mut table, 3705, [3707, 3707, 3705], 0.0);
        assert!(
            take(
                &mut table,
                MFID_MOTOROLA,
                delete_cmd(3705, [3709, 0, 3709]),
                1.0
            )
            .is_empty()
        );
        assert_eq!(table.members(tg(3705)), tgs(&[3705, 3707]));
    }

    #[test]
    fn supergroup_grants_keep_the_patch() {
        let mut table = PatchTable::new();
        announce(&mut table, 3571, [3565, 3565, 3571], 0.0);
        let grant = TsbkPayload::MotorolaGroupRegroupChannelGrant {
            service_options: 0,
            channel: ChannelNumber::new(0x1001),
            supergroup: tg(3571),
            source: SourceId::new(1_000_001),
        };
        assert!(take(&mut table, MFID_MOTOROLA, grant, 1.0).is_empty());
        let update = TsbkPayload::MotorolaGroupRegroupChannelGrantUpdate {
            channel_a: ChannelNumber::new(0x1001),
            supergroup_a: tg(3571),
            channel_b: ChannelNumber::new(0x1002),
            supergroup_b: tg(3571),
        };
        assert!(take(&mut table, MFID_MOTOROLA, update, 2.0).is_empty());
        assert_eq!(table.members(tg(3571)), tgs(&[3565, 3571]));
    }

    #[test]
    fn first_announcement_starts_the_patch_with_sorted_members() {
        let mut table = PatchTable::new();
        let events = announce(&mut table, 3571, [3571, 3571, 3565], 1.0);
        assert_eq!(
            events,
            [PatchEvent::Started(change(3571, &[3565, 3571], 1.0))]
        );
        assert_eq!(table.members(tg(3571)), tgs(&[3565, 3571]));
        assert!(
            table.members(tg(3565)).is_empty(),
            "a member is not a supergroup"
        );
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn subset_announcements_accumulate() {
        let mut table = PatchTable::new();
        let started = announce(&mut table, 3327, [3327, 3327, 3327], 0.0);
        assert_eq!(started, [PatchEvent::Started(change(3327, &[3327], 0.0))]);
        let grew = announce(&mut table, 3327, [3329, 3329, 3329], 0.7);
        assert_eq!(
            grew,
            [PatchEvent::Updated(change(3327, &[3327, 3329], 0.7))]
        );
        // Either member alone, or both: nothing new, no event.
        assert!(announce(&mut table, 3327, [3329, 3329, 3327], 1.4).is_empty());
        assert!(announce(&mut table, 3327, [3327, 3327, 3327], 2.1).is_empty());
        assert_eq!(table.members(tg(3327)), tgs(&[3327, 3329]));
    }

    #[test]
    fn member_not_reannounced_drops_out() {
        let mut table = PatchTable::new();
        announce(&mut table, 3705, [3707, 3707, 3705], 0.0);
        // Only 3705 is announced from now on.
        assert!(announce(&mut table, 3705, [3705, 3705, 3705], 20.0).is_empty());
        assert!(announce(&mut table, 3705, [3705, 3705, 3705], 30.0).is_empty());
        assert!(
            other_tsbk(&mut table, 30.4).is_empty(),
            "only announcements drop members"
        );
        let dropped = announce(&mut table, 3705, [3705, 3705, 3705], 30.5);
        assert_eq!(dropped, [PatchEvent::Updated(change(3705, &[3705], 30.5))]);
        assert_eq!(table.members(tg(3705)), tgs(&[3705]));
    }

    #[test]
    fn patch_not_reannounced_ends_on_the_next_tsbk_after_the_window() {
        let mut table = PatchTable::new();
        announce(&mut table, 3571, [3565, 3565, 3571], 0.0);
        announce(&mut table, 3571, [3565, 3565, 3571], 9.0);
        assert!(other_tsbk(&mut table, 39.0).is_empty());
        let ended = other_tsbk(&mut table, 39.1);
        assert_eq!(
            ended,
            [PatchEvent::Ended(change(3571, &[3565, 3571], 39.1))]
        );
        assert!(table.is_empty());
        assert!(table.members(tg(3571)).is_empty());
    }

    #[test]
    fn announcement_after_expiry_restarts_the_patch() {
        let mut table = PatchTable::new();
        announce(&mut table, 4013, [4013, 4013, 4013], 0.0);
        let events = announce(&mut table, 4013, [4013, 4013, 4013], 76.0);
        assert_eq!(
            events,
            [
                PatchEvent::Ended(change(4013, &[4013], 76.0)),
                PatchEvent::Started(change(4013, &[4013], 76.0)),
            ]
        );
        assert_eq!(table.members(tg(4013)), tgs(&[4013]));
    }

    #[test]
    fn patches_are_independent_and_report_in_supergroup_order() {
        let mut table = PatchTable::new();
        announce(&mut table, 3705, [3707, 3707, 3705], 0.0);
        announce(&mut table, 3327, [3327, 3327, 3329], 0.1);
        announce(&mut table, 3571, [3565, 3565, 3571], 20.0);
        let ended = other_tsbk(&mut table, 31.0);
        assert_eq!(
            ended,
            [
                PatchEvent::Ended(change(3327, &[3327, 3329], 31.0)),
                PatchEvent::Ended(change(3705, &[3705, 3707], 31.0)),
            ]
        );
        assert_eq!(table.members(tg(3571)), tgs(&[3565, 3571]));
    }

    #[test]
    fn null_talkgroups_are_never_members() {
        let mut table = PatchTable::new();
        let events = announce(&mut table, 3327, [0, 3329, 0], 0.0);
        assert_eq!(events, [PatchEvent::Started(change(3327, &[3329], 0.0))]);
        assert!(announce(&mut table, 3327, [0, 0, 0], 1.0).is_empty());
        assert!(announce(&mut table, 0, [3329, 3329, 3329], 1.0).is_empty());
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn an_all_null_announcement_does_not_refresh_the_patch() {
        let mut table = PatchTable::new();
        announce(&mut table, 3327, [3327, 3327, 3329], 0.0);
        announce(&mut table, 3327, [0, 0, 0], 20.0);
        let ended = other_tsbk(&mut table, 30.5);
        assert_eq!(
            ended,
            [PatchEvent::Ended(change(3327, &[3327, 3329], 30.5))]
        );
    }

    #[test]
    fn renew_keeps_patches_through_a_control_channel_outage() {
        let mut table = PatchTable::new();
        announce(&mut table, 3327, [3327, 3327, 3329], 0.0);
        // The control channel is lost from 1 s to 100 s; nothing ages.
        table.renew(at(100.0));
        assert!(other_tsbk(&mut table, 100.1).is_empty());
        assert!(other_tsbk(&mut table, 130.0).is_empty());
        // Not re-announced within a window after re-acquisition: ends.
        let ended = other_tsbk(&mut table, 130.1);
        assert_eq!(
            ended,
            [PatchEvent::Ended(change(3327, &[3327, 3329], 130.1))]
        );
    }

    #[test]
    fn no_tsbks_means_no_expiry() {
        let mut table = PatchTable::new();
        announce(&mut table, 3327, [3327, 3327, 3329], 0.0);
        // Nothing calls on_tsbk or expire: the patch stays however long.
        assert_eq!(table.members(tg(3327)), tgs(&[3327, 3329]));
    }

    #[test]
    fn finish_ends_every_patch_in_supergroup_order() {
        let mut table = PatchTable::new();
        announce(&mut table, 3705, [3707, 3707, 3705], 0.0);
        announce(&mut table, 3327, [3327, 3327, 3329], 0.0);
        let mut out = Vec::new();
        table.finish(at(5.0), &mut out);
        assert_eq!(
            out,
            [
                PatchEvent::Ended(change(3327, &[3327, 3329], 5.0)),
                PatchEvent::Ended(change(3705, &[3705, 3707], 5.0)),
            ]
        );
        assert!(table.is_empty());
    }

    #[test]
    fn event_names_and_change() {
        let started = PatchEvent::Started(change(1, &[1], 0.0));
        assert_eq!(started.name(), "patch_started");
        assert_eq!(
            PatchEvent::Updated(change(1, &[1], 0.0)).name(),
            "patch_updated"
        );
        assert_eq!(
            PatchEvent::Ended(change(1, &[1], 0.0)).name(),
            "patch_ended"
        );
        assert_eq!(started.change().supergroup, tg(1));
    }

    /// Announcements of RUSH (2026-12-17, 304 s), times estimated from
    /// TSBK positions: the brief one-member patch 4013, announced from
    /// 19.2 s to 27.6 s and again from 103.5 s to 106.5 s, and the start
    /// of 3327, whose announcements alternate subsets of its members.
    const RUSH_ANNOUNCEMENTS: &[(f64, u16, [u16; 3])] = &[
        (0.50, 3327, [3329, 3329, 3327]),
        (1.20, 3327, [3329, 3329, 3329]),
        (1.90, 3327, [3327, 3327, 3329]),
        (2.60, 3327, [3327, 3327, 3327]),
        (19.18, 4013, [4013, 4013, 4013]),
        (19.25, 4013, [4013, 4013, 4013]),
        (19.43, 4013, [4013, 4013, 4013]),
        (19.95, 4013, [4013, 4013, 4013]),
        (20.62, 4013, [4013, 4013, 4013]),
        (21.23, 4013, [4013, 4013, 4013]),
        (21.73, 4013, [4013, 4013, 4013]),
        (23.05, 4013, [4013, 4013, 4013]),
        (23.90, 4013, [4013, 4013, 4013]),
        (24.90, 4013, [4013, 4013, 4013]),
        (25.48, 4013, [4013, 4013, 4013]),
        (26.10, 4013, [4013, 4013, 4013]),
        (27.00, 4013, [4013, 4013, 4013]),
        (27.55, 4013, [4013, 4013, 4013]),
        (103.50, 4013, [4013, 4013, 4013]),
        (103.58, 4013, [4013, 4013, 4013]),
        (103.65, 4013, [4013, 4013, 4013]),
        (104.33, 4013, [4013, 4013, 4013]),
        (105.00, 4013, [4013, 4013, 4013]),
        (106.00, 4013, [4013, 4013, 4013]),
        (106.50, 4013, [4013, 4013, 4013]),
    ];

    /// Replay [`RUSH_ANNOUNCEMENTS`] with another TSBK every 25 ms (the
    /// control channel's 40 TSBKs a second) until `end` seconds, then
    /// finish. Returns every event.
    fn replay_rush(end: f64) -> Vec<PatchEvent> {
        const TSBK_SECONDS: f64 = 0.025;
        let mut table = PatchTable::new();
        let mut out = Vec::new();
        let mut announcements = RUSH_ANNOUNCEMENTS.iter().peekable();
        let mut tick = 0u32;
        loop {
            let now = f64::from(tick) * TSBK_SECONDS;
            if now > end {
                break;
            }
            match announcements.next_if(|(seconds, ..)| *seconds <= now) {
                Some(&(_, supergroup, slots)) => {
                    table.on_tsbk(&add_cmd(supergroup, slots), at(now), &mut out);
                }
                None => table.on_tsbk(&unknown_tsbk(), at(now), &mut out),
            }
            tick += 1;
        }
        table.finish(at(end), &mut out);
        out
    }

    #[test]
    fn rush_replay_gives_the_patch_lifetimes() {
        let events = replay_rush(140.0);
        let summary: Vec<(&str, u16, Vec<u16>, u32)> = events
            .iter()
            .map(|event| {
                let change = event.change();
                (
                    event.name(),
                    change.supergroup.value(),
                    change.members.iter().map(|tg| tg.value()).collect(),
                    // Whole seconds: the 25 ms TSBK grid makes the exact
                    // tick of an expiry a matter of float rounding.
                    change.stream_time.as_secs() as u32,
                )
            })
            .collect();
        let expected: Vec<(&str, u16, Vec<u16>, u32)> = vec![
            ("patch_started", 3327, vec![3327, 3329], 0),
            ("patch_started", 4013, vec![4013], 19),
            // 3327 last announced at 2.6 s: gone 30 s later.
            ("patch_ended", 3327, vec![3327, 3329], 32),
            // 4013 last announced at 27.55 s; it ends 30 s later and
            // starts again when it is announced again.
            ("patch_ended", 4013, vec![4013], 57),
            ("patch_started", 4013, vec![4013], 103),
            ("patch_ended", 4013, vec![4013], 136),
        ];
        assert_eq!(summary, expected);
    }

    #[test]
    fn replay_is_deterministic() {
        assert_eq!(replay_rush(140.0), replay_rush(140.0));
    }
}
