//! Control channel following within the wideband capture (#39).
//!
//! A P25 site may move its control channel between several frequencies
//! (SRRCS rotates between 852.350, 853.1875, 853.450 and 853.875 MHz).
//! [`CcFollower`] decides which candidate frequency the single control
//! channel pipeline listens to:
//!
//! - **Probing**: listen to one candidate for [`CC_PROBE_SECONDS`]; the
//!   first CRC-valid TSBK (with the followed NAC, once one is known) moves
//!   on. A silent candidate gives way to the next, wrapping round forever.
//! - **Confirming**: after a switch, TSBKs are held back until an
//!   RFSS_STS_BCST names the followed system, RFSS and site. A different
//!   site, or none within [`CC_CONFIRM_SECONDS`], rejects the candidate.
//! - **Locked**: TSBKs are decoded normally. No TSBK with the followed NAC
//!   for [`CC_LOSS_SECONDS`] loses the channel, and probing resumes after
//!   it, so the lost frequency is tried last.
//!
//! Candidates are the configured frequencies, in order, then the channels
//! the followed site announces (RFSS_STS_BCST, SCCB and SCCB_EXP), in order of first
//! appearance. Every time is counted in wideband samples, so a file and a
//! live radio behave the same. Nothing here retunes the radio: every
//! candidate must lie inside the capture's usable band (#168), the band
//! the channel manager spawns voice channels in.

use crate::p25::ident::IdentTable;
use crate::p25::tsbk::{Tsbk, TsbkPayload, alternate_control_channels};
use crate::p25::types::{Frequency, Nac, RfssId, SiteId, SystemId};
use crate::sdr::passband::{Passband, UsableBand};

/// Seconds a candidate is listened to for a first TSBK before the next is
/// tried. A cold start reaches its first TSBK in about 0.2 s.
pub const CC_PROBE_SECONDS: f64 = 1.0;

/// Seconds without a TSBK carrying the followed NAC after which a locked
/// control channel counts as lost. The longest gap on the SRRCS recording
/// is 108 ms.
pub const CC_LOSS_SECONDS: f64 = 2.0;

/// Seconds a candidate has to send an RFSS_STS_BCST naming the followed
/// site after a switch (it repeats about every 0.4 s).
pub const CC_CONFIRM_SECONDS: f64 = 2.0;

/// Errors from setting up control channel following.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum CcFollowError {
    /// Every configured control channel lies outside the usable band.
    #[error(
        "no control channel candidate within the usable band \
         ({center_hz} Hz +/- {max_offset_hz} Hz): {candidates:?} Hz"
    )]
    NoCandidateInBand {
        /// Capture center frequency in hertz.
        center_hz: u64,
        /// Largest channel-centre offset from the centre, in hertz.
        max_offset_hz: u64,
        /// The rejected candidates in hertz.
        candidates: Vec<u64>,
    },
}

/// The system, RFSS and site a control channel belongs to, from its
/// RFSS_STS_BCST.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SiteIdentity {
    /// System identifier.
    pub system_id: SystemId,
    /// RF subsystem identifier.
    pub rfss_id: RfssId,
    /// Site identifier.
    pub site_id: SiteId,
}

/// A control channel was acquired.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CcAcquired {
    /// Frequency of the acquired control channel.
    pub frequency: Frequency,
    /// Network access code being followed.
    pub nac: Nac,
    /// Site identity, or `None` until the first RFSS_STS_BCST.
    pub site: Option<SiteIdentity>,
}

/// A locked control channel went quiet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CcLost {
    /// Frequency of the lost control channel.
    pub frequency: Frequency,
    /// Seconds since its last TSBK with the followed NAC.
    pub seconds_since_tsbk: f64,
}

/// Something the decoder must act on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FollowEvent {
    /// Start a fresh control channel pipeline on this frequency.
    Tune(Frequency),
    /// A control channel was acquired; report it before its first TSBK.
    Acquired(CcAcquired),
    /// The locked control channel was lost.
    Lost(CcLost),
}

/// Follower timings, in wideband samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowTimings {
    /// Samples a candidate is probed for.
    pub probe_samples: u64,
    /// Samples without a TSBK before a locked channel is lost.
    pub loss_samples: u64,
    /// Samples a candidate has to confirm its site.
    pub confirm_samples: u64,
}

impl FollowTimings {
    /// The default timings ([`CC_PROBE_SECONDS`], [`CC_LOSS_SECONDS`],
    /// [`CC_CONFIRM_SECONDS`]) at `sample_rate` samples per second.
    pub fn at_sample_rate(sample_rate: u32) -> Self {
        let samples = |seconds: f64| (seconds * f64::from(sample_rate)) as u64;
        Self {
            probe_samples: samples(CC_PROBE_SECONDS),
            loss_samples: samples(CC_LOSS_SECONDS),
            confirm_samples: samples(CC_CONFIRM_SECONDS),
        }
    }
}

/// Where the follower is; `index` points into the candidate list and the
/// sample counts are wideband sample times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Listening to a candidate for a first TSBK.
    Probing { index: usize, since: u64 },
    /// A TSBK arrived after a switch; waiting for the site to match.
    Confirming { index: usize, since: u64 },
    /// Following the control channel.
    Locked { index: usize, last_tsbk: u64 },
}

/// What the follower knows about the followed control channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    nac: Nac,
    site: Option<SiteIdentity>,
}

/// Chooses the control channel frequency to decode and watches it.
///
/// Call [`tick`](Self::tick) once per wideband sample and
/// [`on_tsbk`](Self::on_tsbk) for every TSBK the control channel pipeline
/// decodes, then act on the [`FollowEvent`]s they push.
#[derive(Debug)]
pub struct CcFollower {
    /// Frequencies to probe, in order.
    candidates: Vec<Frequency>,
    /// Announced frequencies outside the band (warned about once).
    skipped: Vec<Frequency>,
    center_hz: f64,
    /// The offsets from the centre a candidate may lie at.
    band: UsableBand,
    sample_rate: f64,
    timings: FollowTimings,
    /// Wideband samples seen so far.
    now: u64,
    state: State,
    identity: Option<Identity>,
    /// Probes without a TSBK since the last lock.
    failed_probes: usize,
}

impl CcFollower {
    /// A follower probing the first of `candidates` (in hertz) that lies
    /// inside the usable band of a capture at `center` and `sample_rate`
    /// hertz from a source with `passband`: the band the channel manager
    /// spawns voice channels in.
    ///
    /// Candidates outside the band are skipped with a warning; if none is
    /// left this fails.
    pub fn new(
        center: Frequency,
        sample_rate: u32,
        passband: Passband,
        candidates: &[Frequency],
        timings: FollowTimings,
    ) -> Result<Self, CcFollowError> {
        let mut follower = Self {
            candidates: Vec::new(),
            skipped: Vec::new(),
            center_hz: center.hz() as f64,
            band: UsableBand::new(sample_rate, passband),
            sample_rate: f64::from(sample_rate),
            timings,
            now: 0,
            state: State::Probing { index: 0, since: 0 },
            identity: None,
            failed_probes: 0,
        };
        for &frequency in candidates {
            follower.add_candidate(frequency);
        }
        if follower.candidates.is_empty() {
            return Err(CcFollowError::NoCandidateInBand {
                center_hz: center.hz(),
                max_offset_hz: follower.band.max_offset_hz() as u64,
                candidates: candidates.iter().map(|f| f.hz()).collect(),
            });
        }
        Ok(follower)
    }

    /// The frequency the control channel pipeline should listen to.
    pub fn frequency(&self) -> Frequency {
        // `new` guarantees a candidate, and every state index is taken
        // modulo the candidate count, which never shrinks.
        self.candidates[self.index()]
    }

    /// Whether a control channel is locked and its TSBKs flow.
    pub fn is_locked(&self) -> bool {
        matches!(self.state, State::Locked { .. })
    }

    /// The NAC of the site followed: the one the first lock was on, kept
    /// for the rest of the run (a later lock must carry it); `None` until
    /// then.
    pub fn nac(&self) -> Option<Nac> {
        self.identity.map(|identity| identity.nac)
    }

    /// Wideband samples counted by [`tick`](Self::tick) so far: the
    /// stream's sample clock.
    pub fn samples_seen(&self) -> u64 {
        self.now
    }

    /// The candidate frequencies, configured then learned, in probe order.
    pub fn candidates(&self) -> &[Frequency] {
        &self.candidates
    }

    /// Count one wideband sample and act on any timeout: a silent probe
    /// moves on, an unconfirmed candidate is rejected, a quiet locked
    /// channel is lost.
    pub fn tick(&mut self, events: &mut Vec<FollowEvent>) {
        self.now += 1;
        match self.state {
            State::Probing { index, since }
                if self.elapsed(since) >= self.timings.probe_samples =>
            {
                self.probe_failed(index, events);
            }
            State::Confirming { index, since }
                if self.elapsed(since) >= self.timings.confirm_samples =>
            {
                tracing::warn!(
                    frequency = %self.candidates[index],
                    "control channel candidate sent no RFSS status in {CC_CONFIRM_SECONDS} s; \
                     rejected"
                );
                self.probe(index + 1, events);
            }
            State::Locked { index, last_tsbk }
                if self.elapsed(last_tsbk) >= self.timings.loss_samples =>
            {
                self.lose(index, last_tsbk, events);
            }
            _ => {}
        }
    }

    /// Take a TSBK decoded with `nac` on the current frequency. Returns
    /// whether the decoder should use it (output, identifiers, grants).
    ///
    /// TSBKs are used only while locked; the one that locks is used too.
    /// Channels announced by the followed site are learned as candidates
    /// once `ident_table` can resolve them.
    pub fn on_tsbk(
        &mut self,
        nac: Nac,
        tsbk: &Tsbk,
        ident_table: &IdentTable,
        events: &mut Vec<FollowEvent>,
    ) -> bool {
        if self.identity.is_some_and(|identity| identity.nac != nac) {
            return false;
        }
        match self.state {
            State::Probing { index, .. } => {
                if self.identity.is_none_or(|identity| identity.site.is_none()) {
                    self.lock(index, nac, events);
                    self.learn(tsbk, ident_table);
                    return true;
                }
                self.state = State::Confirming {
                    index,
                    since: self.now,
                };
                self.confirm(index, nac, tsbk, ident_table, events)
            }
            State::Confirming { index, .. } => self.confirm(index, nac, tsbk, ident_table, events),
            State::Locked { index, .. } => {
                self.state = State::Locked {
                    index,
                    last_tsbk: self.now,
                };
                self.learn(tsbk, ident_table);
                true
            }
        }
    }

    /// Candidate index of the current state.
    fn index(&self) -> usize {
        match self.state {
            State::Probing { index, .. }
            | State::Confirming { index, .. }
            | State::Locked { index, .. } => index,
        }
    }

    /// Samples since the sample time `since`.
    fn elapsed(&self, since: u64) -> u64 {
        self.now - since
    }

    /// Lock candidate `index`, recording `nac` on the first lock.
    fn lock(&mut self, index: usize, nac: Nac, events: &mut Vec<FollowEvent>) {
        let identity = *self.identity.get_or_insert(Identity { nac, site: None });
        self.state = State::Locked {
            index,
            last_tsbk: self.now,
        };
        self.failed_probes = 0;
        let acquired = CcAcquired {
            frequency: self.candidates[index],
            nac,
            site: identity.site,
        };
        tracing::info!(frequency = %acquired.frequency, nac = %nac, "control channel acquired");
        events.push(FollowEvent::Acquired(acquired));
    }

    /// Check a TSBK from an unconfirmed candidate: an RFSS_STS_BCST naming
    /// the followed site locks it, any other site rejects it. Returns
    /// whether the TSBK is used.
    fn confirm(
        &mut self,
        index: usize,
        nac: Nac,
        tsbk: &Tsbk,
        ident_table: &IdentTable,
        events: &mut Vec<FollowEvent>,
    ) -> bool {
        let Some(site) = announced_site(tsbk) else {
            return false;
        };
        let expected = self.identity.and_then(|identity| identity.site);
        if expected != Some(site) {
            tracing::warn!(
                frequency = %self.candidates[index],
                ?site,
                ?expected,
                "control channel candidate belongs to another site; rejected"
            );
            self.probe(index + 1, events);
            return false;
        }
        self.lock(index, nac, events);
        self.learn(tsbk, ident_table);
        true
    }

    /// Report the locked channel `index` lost and probe the others.
    fn lose(&mut self, index: usize, last_tsbk: u64, events: &mut Vec<FollowEvent>) {
        let lost = CcLost {
            frequency: self.candidates[index],
            seconds_since_tsbk: self.elapsed(last_tsbk) as f64 / self.sample_rate,
        };
        tracing::warn!(
            frequency = %lost.frequency,
            seconds_since_tsbk = lost.seconds_since_tsbk,
            "control channel lost"
        );
        events.push(FollowEvent::Lost(lost));
        self.probe(index + 1, events);
    }

    /// Candidate `index` gave no TSBK: warn once every candidate has been
    /// tried, then probe the next.
    fn probe_failed(&mut self, index: usize, events: &mut Vec<FollowEvent>) {
        self.failed_probes += 1;
        if self.failed_probes == self.candidates.len() {
            if let [only] = self.candidates.as_slice() {
                tracing::warn!("no control channel on {only}; add --frequency alternates");
            } else {
                tracing::warn!(
                    candidates = ?self.candidates.iter().map(|f| f.hz()).collect::<Vec<_>>(),
                    "no control channel on any candidate; still probing"
                );
            }
        }
        self.probe(index + 1, events);
    }

    /// Probe candidate `index` (wrapping), asking for a fresh pipeline
    /// unless it is the frequency already being decoded.
    fn probe(&mut self, index: usize, events: &mut Vec<FollowEvent>) {
        let previous = self.frequency();
        let index = index % self.candidates.len();
        self.state = State::Probing {
            index,
            since: self.now,
        };
        let frequency = self.candidates[index];
        if frequency != previous {
            tracing::info!(%frequency, "probing control channel");
            events.push(FollowEvent::Tune(frequency));
        }
    }

    /// Learn the site from the first RFSS_STS_BCST, and the control
    /// channels the followed site announces.
    fn learn(&mut self, tsbk: &Tsbk, ident_table: &IdentTable) {
        let Some(identity) = self.identity.as_mut() else {
            return;
        };
        let own_site = match &tsbk.payload {
            TsbkPayload::RfssStatusBroadcast { .. } => {
                let Some(site) = announced_site(tsbk) else {
                    return;
                };
                *identity.site.get_or_insert(site) == site
            }
            TsbkPayload::SecondaryControlChannelBroadcast {
                rfss_id, site_id, ..
            }
            | TsbkPayload::SecondaryControlChannelBroadcastExplicit {
                rfss_id, site_id, ..
            } => identity
                .site
                .is_some_and(|site| site.rfss_id == *rfss_id && site.site_id == *site_id),
            _ => return,
        };
        if own_site {
            for frequency in alternate_control_channels(tsbk, ident_table) {
                if self.add_candidate(frequency) {
                    tracing::info!(%frequency, "learned control channel candidate");
                }
            }
        }
    }

    /// Append a new candidate if it lies inside the usable band; warn
    /// once about one outside it. Returns whether it was added.
    fn add_candidate(&mut self, frequency: Frequency) -> bool {
        if self.candidates.contains(&frequency) || self.skipped.contains(&frequency) {
            return false;
        }
        let offset_hz = frequency.hz() as f64 - self.center_hz;
        if !self.band.contains(offset_hz) {
            tracing::warn!(
                %frequency,
                offset_hz,
                max_offset_hz = self.band.max_offset_hz(),
                "control channel outside the usable band; skipped"
            );
            self.skipped.push(frequency);
            return false;
        }
        self.candidates.push(frequency);
        true
    }
}

/// The site an RFSS_STS_BCST announces; `None` for any other TSBK.
fn announced_site(tsbk: &Tsbk) -> Option<SiteIdentity> {
    match tsbk.payload {
        TsbkPayload::RfssStatusBroadcast {
            system_id,
            rfss_id,
            site_id,
            ..
        } => Some(SiteIdentity {
            system_id,
            rfss_id,
            site_id,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::service_options::ServiceOptions;
    use crate::p25::tsbk::{RfssStatusFlags, SecondaryControlChannel, TsbkHeader, TsbkOpcode};
    use crate::p25::types::{
        ChannelNumber, LocationRegistrationArea, SourceId, SystemServiceClass, TalkgroupId,
    };

    /// The live SDRplay set-up: 6 MS/s around 852.453125 MHz.
    const CENTER_HZ: u64 = 852_453_125;
    const SAMPLE_RATE: u32 = 6_000_000;

    /// The four SRRCS control channels.
    const CC_852_350: u64 = 852_350_000;
    const CC_853_1875: u64 = 853_187_500;
    const CC_853_450: u64 = 853_450_000;
    const CC_853_875: u64 = 853_875_000;

    /// SRRCS identifier 6: base 851.00625 MHz, 6.25 kHz spacing.
    const IDENT_BASE_HZ: u64 = 851_006_250;
    const IDENT_SPACING_HZ: u64 = 6_250;

    const SRRCS_NAC: u16 = 0x5FC;
    const OTHER_NAC: u16 = 0x293;

    /// Backup-control-channel-only service class, as SRRCS sends it.
    const BACKUP_CC_CLASS: u8 = 0x04;

    const TIMINGS: FollowTimings = FollowTimings {
        probe_samples: 10,
        loss_samples: 20,
        confirm_samples: 15,
    };

    fn hz(frequency: u64) -> Frequency {
        Frequency::from_hz(frequency)
    }

    fn channel(frequency: u64) -> ChannelNumber {
        ChannelNumber::new(0x6000 | ((frequency - IDENT_BASE_HZ) / IDENT_SPACING_HZ) as u16)
    }

    fn tsbk(opcode: TsbkOpcode, payload: TsbkPayload) -> Tsbk {
        Tsbk {
            header: TsbkHeader {
                last_block: true,
                protected: false,
                opcode,
                manufacturer_id: 0,
            },
            payload,
        }
    }

    fn ident_table() -> IdentTable {
        let mut table = IdentTable::new();
        table.update(&tsbk(
            TsbkOpcode::IdentifierUpdate,
            TsbkPayload::IdentifierUpdate {
                identifier: 6,
                bandwidth: Some(12_500),
                transmit_offset: Some(-45_000_000),
                channel_spacing: IDENT_SPACING_HZ as u32,
                base_frequency: IDENT_BASE_HZ,
                channel_type: None,
            },
        ));
        table
    }

    fn grant() -> Tsbk {
        tsbk(
            TsbkOpcode::GroupVoiceChannelGrant,
            TsbkPayload::GroupVoiceChannelGrant {
                service_options: ServiceOptions::new(0x04),
                channel: channel(851_800_000),
                talkgroup: TalkgroupId::new(3605),
                source: SourceId::new(1234),
            },
        )
    }

    fn site(site_id: u8) -> SiteIdentity {
        SiteIdentity {
            system_id: SystemId::new(0x5F2),
            rfss_id: RfssId::new(1),
            site_id: SiteId::new(site_id),
        }
    }

    fn rfss_status(site_id: u8, control_channel: u64) -> Tsbk {
        let site = site(site_id);
        tsbk(
            TsbkOpcode::RfssStatusBroadcast,
            TsbkPayload::RfssStatusBroadcast {
                lra: LocationRegistrationArea::new(0),
                flags: RfssStatusFlags {
                    roamer_reaccess_control: false,
                    network_active: true,
                },
                system_id: site.system_id,
                rfss_id: site.rfss_id,
                site_id: site.site_id,
                channel: channel(control_channel),
                service_class: SystemServiceClass::new(0x70),
            },
        )
    }

    fn sccb(site_id: u8, slots: [(u64, u8); 2]) -> Tsbk {
        let slot = |(frequency, class): (u64, u8)| SecondaryControlChannel {
            channel: channel(frequency),
            service_class: SystemServiceClass::new(class),
        };
        tsbk(
            TsbkOpcode::SecondaryControlChannelBroadcast,
            TsbkPayload::SecondaryControlChannelBroadcast {
                rfss_id: RfssId::new(1),
                site_id: SiteId::new(site_id),
                channels: slots.map(slot),
            },
        )
    }

    /// An SCCB_EXP announcing `frequency` (Channel (R) implicit).
    fn sccb_explicit(site_id: u8, frequency: u64, class: u8) -> Tsbk {
        tsbk(
            TsbkOpcode::SecondaryControlChannelBroadcastExplicit,
            TsbkPayload::SecondaryControlChannelBroadcastExplicit {
                rfss_id: RfssId::new(1),
                site_id: SiteId::new(site_id),
                channel: SecondaryControlChannel {
                    channel: channel(frequency),
                    service_class: SystemServiceClass::new(class),
                },
                receive_channel: ChannelNumber::IMPLICIT,
            },
        )
    }

    /// A follower driven by a scripted timeline.
    struct Script {
        follower: CcFollower,
        table: IdentTable,
        events: Vec<FollowEvent>,
    }

    impl Script {
        fn new(candidates: &[u64]) -> Self {
            let candidates: Vec<Frequency> = candidates.iter().copied().map(hz).collect();
            Self {
                follower: CcFollower::new(
                    hz(CENTER_HZ),
                    SAMPLE_RATE,
                    Passband::Flat,
                    &candidates,
                    TIMINGS,
                )
                .unwrap(),
                table: ident_table(),
                events: Vec::new(),
            }
        }

        fn tick(&mut self, samples: u64) {
            for _ in 0..samples {
                self.follower.tick(&mut self.events);
            }
        }

        fn tsbk(&mut self, nac: u16, tsbk: &Tsbk) -> bool {
            self.follower
                .on_tsbk(Nac::new(nac), tsbk, &self.table, &mut self.events)
        }

        fn take(&mut self) -> Vec<FollowEvent> {
            std::mem::take(&mut self.events)
        }

        fn candidates(&self) -> Vec<u64> {
            self.follower.candidates().iter().map(|f| f.hz()).collect()
        }

        /// Lock `frequency` (the current probe) and learn the site.
        fn lock_with_site(&mut self, frequency: u64) {
            assert_eq!(self.follower.frequency(), hz(frequency));
            assert!(self.tsbk(SRRCS_NAC, &rfss_status(12, frequency)));
            assert!(self.follower.is_locked());
            self.take();
        }
    }

    fn acquired(frequency: u64, site: Option<SiteIdentity>) -> FollowEvent {
        FollowEvent::Acquired(CcAcquired {
            frequency: hz(frequency),
            nac: Nac::new(SRRCS_NAC),
            site,
        })
    }

    fn lost(frequency: u64) -> FollowEvent {
        FollowEvent::Lost(CcLost {
            frequency: hz(frequency),
            seconds_since_tsbk: TIMINGS.loss_samples as f64 / f64::from(SAMPLE_RATE),
        })
    }

    fn tune(frequency: u64) -> FollowEvent {
        FollowEvent::Tune(hz(frequency))
    }

    #[test]
    fn starts_probing_the_first_candidate() {
        let mut script = Script::new(&[CC_853_450, CC_852_350]);
        assert_eq!(script.follower.frequency(), hz(CC_853_450));
        assert!(!script.follower.is_locked());
        script.tick(TIMINGS.probe_samples - 1);
        assert!(script.take().is_empty());
    }

    #[test]
    fn first_tsbk_locks_with_the_site_unknown() {
        let mut script = Script::new(&[CC_852_350]);
        script.tick(3);
        assert_eq!(script.follower.nac(), None, "no site yet");

        assert!(script.tsbk(SRRCS_NAC, &grant()), "the locking TSBK is used");

        assert!(script.follower.is_locked());
        assert_eq!(script.follower.nac(), Some(Nac::new(SRRCS_NAC)));
        assert_eq!(script.take(), [acquired(CC_852_350, None)]);
        assert!(script.tsbk(SRRCS_NAC, &grant()));
        assert!(script.take().is_empty(), "acquired only once");
    }

    #[test]
    fn silent_candidates_give_way_in_order_and_wrap() {
        let mut script = Script::new(&[CC_853_450, CC_852_350]);
        script.tick(TIMINGS.probe_samples);
        assert_eq!(script.take(), [tune(CC_852_350)]);
        script.tick(TIMINGS.probe_samples);
        assert_eq!(script.take(), [tune(CC_853_450)]);
        assert!(!script.follower.is_locked());
    }

    #[test]
    fn single_candidate_is_reprobed_without_a_new_pipeline() {
        let mut script = Script::new(&[CC_852_350]);
        script.tick(TIMINGS.probe_samples * 3);
        assert!(script.take().is_empty());
        assert!(script.tsbk(SRRCS_NAC, &grant()));
        assert_eq!(script.take(), [acquired(CC_852_350, None)]);
    }

    #[test]
    fn tsbks_keep_a_locked_channel() {
        let mut script = Script::new(&[CC_852_350, CC_853_450]);
        assert!(script.tsbk(SRRCS_NAC, &grant()));
        script.take();
        for _ in 0..5 {
            script.tick(TIMINGS.loss_samples - 1);
            assert!(script.tsbk(SRRCS_NAC, &grant()));
        }
        assert!(script.take().is_empty());
        assert!(script.follower.is_locked());
    }

    #[test]
    fn loss_probes_the_others_and_the_lost_channel_last() {
        let mut script = Script::new(&[CC_852_350, CC_853_450, CC_853_1875]);
        script.tick(TIMINGS.probe_samples);
        assert_eq!(script.take(), [tune(CC_853_450)]);
        script.lock_with_site(CC_853_450);

        script.tick(TIMINGS.loss_samples);

        assert_eq!(script.take(), [lost(CC_853_450), tune(CC_853_1875)]);
        assert!(!script.follower.is_locked());
        script.tick(TIMINGS.probe_samples);
        assert_eq!(script.take(), [tune(CC_852_350)]);
        script.tick(TIMINGS.probe_samples);
        assert_eq!(script.take(), [tune(CC_853_450)]);
    }

    #[test]
    fn another_nac_neither_keeps_nor_acquires_a_channel() {
        let mut script = Script::new(&[CC_852_350, CC_853_450]);
        script.lock_with_site(CC_852_350);
        script.tick(TIMINGS.loss_samples - 1);

        assert!(!script.tsbk(OTHER_NAC, &grant()));
        script.tick(1);
        assert_eq!(script.take(), [lost(CC_852_350), tune(CC_853_450)]);

        assert!(!script.tsbk(OTHER_NAC, &rfss_status(12, CC_853_450)));
        assert!(!script.follower.is_locked());
        assert!(script.take().is_empty());
    }

    #[test]
    fn a_switch_is_confirmed_by_the_followed_site() {
        let mut script = Script::new(&[CC_852_350, CC_853_450]);
        script.lock_with_site(CC_852_350);
        script.tick(TIMINGS.loss_samples);
        assert_eq!(script.take(), [lost(CC_852_350), tune(CC_853_450)]);

        assert!(
            !script.tsbk(SRRCS_NAC, &grant()),
            "grants wait for the site"
        );
        assert!(!script.follower.is_locked());
        assert!(script.take().is_empty());
        assert!(script.tsbk(SRRCS_NAC, &rfss_status(12, CC_853_450)));

        assert!(script.follower.is_locked());
        assert_eq!(script.take(), [acquired(CC_853_450, Some(site(12)))]);
        assert!(script.tsbk(SRRCS_NAC, &grant()));
    }

    #[test]
    fn a_switch_to_another_site_is_rejected() {
        let mut script = Script::new(&[CC_852_350, CC_853_450, CC_853_1875]);
        script.lock_with_site(CC_852_350);
        script.tick(TIMINGS.loss_samples);
        assert_eq!(script.take(), [lost(CC_852_350), tune(CC_853_450)]);

        assert!(!script.tsbk(SRRCS_NAC, &rfss_status(13, CC_853_450)));

        assert!(!script.follower.is_locked());
        assert_eq!(script.take(), [tune(CC_853_1875)]);
    }

    #[test]
    fn a_switch_without_rfss_status_is_rejected() {
        let mut script = Script::new(&[CC_852_350, CC_853_450, CC_853_1875]);
        script.lock_with_site(CC_852_350);
        script.tick(TIMINGS.loss_samples);
        script.take();
        assert!(!script.tsbk(SRRCS_NAC, &grant()));

        script.tick(TIMINGS.confirm_samples - 1);
        assert!(script.take().is_empty());
        script.tick(1);

        assert_eq!(script.take(), [tune(CC_853_1875)]);
        assert!(!script.follower.is_locked());
    }

    #[test]
    fn a_switch_before_the_site_is_known_locks_on_the_nac() {
        let mut script = Script::new(&[CC_852_350, CC_853_450]);
        assert!(script.tsbk(SRRCS_NAC, &grant()));
        script.take();
        script.tick(TIMINGS.loss_samples);
        assert_eq!(script.take(), [lost(CC_852_350), tune(CC_853_450)]);

        assert!(script.tsbk(SRRCS_NAC, &grant()));

        assert_eq!(script.take(), [acquired(CC_853_450, None)]);
    }

    #[test]
    fn the_followed_site_announces_new_candidates() {
        let mut script = Script::new(&[CC_852_350]);
        script.lock_with_site(CC_852_350);

        script.tsbk(SRRCS_NAC, &sccb(12, [(CC_853_875, 4), (CC_853_1875, 4)]));
        script.tsbk(SRRCS_NAC, &sccb(12, [(CC_853_450, 4), (CC_853_875, 4)]));

        assert_eq!(
            script.candidates(),
            [CC_852_350, CC_853_875, CC_853_1875, CC_853_450]
        );
        assert!(script.take().is_empty(), "learning does not retune");
    }

    #[test]
    fn the_followed_site_announces_explicit_candidates() {
        let mut script = Script::new(&[CC_852_350]);
        script.lock_with_site(CC_852_350);

        script.tsbk(SRRCS_NAC, &sccb_explicit(13, CC_853_450, BACKUP_CC_CLASS));
        script.tsbk(SRRCS_NAC, &sccb_explicit(12, CC_853_1875, 0));
        assert_eq!(script.candidates(), [CC_852_350], "other site, unused slot");

        script.tsbk(SRRCS_NAC, &sccb_explicit(12, CC_853_875, BACKUP_CC_CLASS));
        assert_eq!(script.candidates(), [CC_852_350, CC_853_875]);
    }

    #[test]
    fn other_sites_and_unused_slots_announce_nothing() {
        let mut script = Script::new(&[CC_852_350]);
        script.tsbk(SRRCS_NAC, &grant());
        script.tsbk(SRRCS_NAC, &sccb(12, [(CC_853_875, BACKUP_CC_CLASS); 2]));
        assert_eq!(script.candidates(), [CC_852_350], "site not known yet");

        script.tsbk(SRRCS_NAC, &rfss_status(12, CC_852_350));
        script.tsbk(SRRCS_NAC, &sccb(13, [(CC_853_875, BACKUP_CC_CLASS); 2]));
        script.tsbk(SRRCS_NAC, &sccb(12, [(CC_853_875, 0), (CC_853_450, 0)]));
        script.tsbk(SRRCS_NAC, &rfss_status(13, CC_853_1875));

        assert_eq!(script.candidates(), [CC_852_350]);
    }

    #[test]
    fn rfss_status_adds_the_current_control_channel() {
        let mut script = Script::new(&[CC_852_350]);
        script.tsbk(SRRCS_NAC, &grant());
        script.tsbk(SRRCS_NAC, &rfss_status(12, CC_853_450));
        assert_eq!(script.candidates(), [CC_852_350, CC_853_450]);
    }

    #[test]
    fn unresolvable_announcements_wait_for_the_identifier() {
        let mut script = Script::new(&[CC_852_350]);
        script.table = IdentTable::new();
        script.lock_with_site(CC_852_350);
        script.tsbk(SRRCS_NAC, &sccb(12, [(CC_853_875, BACKUP_CC_CLASS); 2]));
        assert_eq!(script.candidates(), [CC_852_350]);

        script.table = ident_table();
        script.tsbk(SRRCS_NAC, &sccb(12, [(CC_853_875, BACKUP_CC_CLASS); 2]));
        assert_eq!(script.candidates(), [CC_852_350, CC_853_875]);
    }

    #[test]
    fn candidates_outside_the_band_are_skipped() {
        let narrow = |candidates: &[Frequency]| narrow_follower(candidates);
        let follower = narrow(&[hz(CC_853_450), hz(CC_852_350)]).unwrap();
        assert_eq!(follower.candidates(), [hz(CC_852_350)]);
        assert_eq!(follower.frequency(), hz(CC_852_350));

        let mut script = Script::new(&[CC_852_350]);
        script.follower = follower;
        script.lock_with_site(CC_852_350);
        script.tsbk(SRRCS_NAC, &sccb(12, [(CC_853_875, 4), (CC_853_1875, 4)]));
        assert_eq!(script.candidates(), [CC_852_350, CC_853_1875]);
    }

    /// A follower of a 2.4 MS/s capture around 852.35 MHz from a radio
    /// reporting no filter: candidates within ±928.75 kHz (see
    /// [`Passband::unknown`]), so 853.1875 MHz is in and 853.45 out.
    fn narrow_follower(candidates: &[Frequency]) -> Result<CcFollower, CcFollowError> {
        const RATE: u32 = 2_400_000;
        let passband = Passband::unknown(RATE);
        CcFollower::new(hz(CC_852_350), RATE, passband, candidates, TIMINGS)
    }

    #[test]
    fn no_candidate_in_the_band_is_an_error() {
        let error = narrow_follower(&[hz(CC_853_875)]).unwrap_err();
        assert_eq!(
            error,
            CcFollowError::NoCandidateInBand {
                center_hz: CC_852_350,
                max_offset_hz: 928_750,
                candidates: vec![CC_853_875],
            }
        );
        assert!(error.to_string().contains("853875000"), "{error}");

        assert!(narrow_follower(&[]).is_err());
    }

    #[test]
    fn a_flat_source_follows_a_control_channel_near_its_edge() {
        // A flat 2.4 MS/s capture around 852.35 MHz takes candidates
        // within ±943.75 kHz: 15 kHz more than a radio reporting no
        // filter, and not 853.45 MHz, 1.1 MHz off.
        const NEAR_EDGE_HZ: u64 = CC_852_350 + 937_500;
        let follower = CcFollower::new(
            hz(CC_852_350),
            2_400_000,
            Passband::Flat,
            &[hz(CC_853_450), hz(NEAR_EDGE_HZ)],
            TIMINGS,
        )
        .unwrap();
        assert_eq!(follower.candidates(), [hz(NEAR_EDGE_HZ)]);
        assert!(narrow_follower(&[hz(NEAR_EDGE_HZ)]).is_err());
    }

    #[test]
    fn duplicate_candidates_are_probed_once() {
        let script = Script::new(&[CC_852_350, CC_853_450, CC_852_350]);
        assert_eq!(script.candidates(), [CC_852_350, CC_853_450]);
    }

    #[test]
    fn default_timings_follow_the_sample_rate() {
        assert_eq!(
            FollowTimings::at_sample_rate(2_400_000),
            FollowTimings {
                probe_samples: 2_400_000,
                loss_samples: 4_800_000,
                confirm_samples: 4_800_000,
            }
        );
    }
}
