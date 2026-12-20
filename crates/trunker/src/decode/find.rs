//! `p25 find` (#134): find the P25 control channels in a capture or a
//! live band without knowing their frequencies.
//!
//! A scan has three steps:
//!
//! 1. **Screen.** The first [`SCREEN_SECONDS`] of signal are averaged into
//!    a power spectrum. A channel on the [`CHANNEL_RASTER_HZ`] raster
//!    inside the usable band (the band the channel manager decodes in,
//!    #168) is a candidate when its power over ±4 kHz stands
//!    [`SCREEN_THRESHOLD_DB`] over the noise floor and its power over
//!    ±2 kHz ([`PEAK_HALF_WIDTH_HZ`]) is a peak against both raster
//!    neighbours. Candidates are listened to strongest first.
//! 2. **Listen.** Each candidate gets a tap of the channelizer `p25 trunk`
//!    uses and two control channel pipelines, CQPSK and C4FM, for
//!    [`LISTEN_SECONDS`], or until [`FIRST_TSBK_SECONDS`] pass without a
//!    CRC-valid TSBK on either. At most [`MAX_ACTIVE_CANDIDATES`] listen at
//!    once; the rest wait for a free slot. The scan ends once every
//!    candidate is judged, or when the input ends, the user interrupts it
//!    or [`MAX_SCAN_SECONDS`] pass; a candidate not fully listened to by
//!    then is counted as not checked, unless it was already found.
//! 3. **Judge.** A candidate is a control channel only if one pipeline
//!    decoded at least [`MIN_CONTROL_TSBKS`] CRC-valid TSBKs, most of its
//!    data units were control channel ones (a voice channel sends LDUs,
//!    not a continuous TSBK stream), its RFSS_STS_BCSTs and NET_STS_BCSTs
//!    name one site, and the CQPSK receiver's carrier sits on the channel
//!    listened to ([`MAX_CARRIER_OFFSET_HZ`]). A wrong "found" is worse
//!    than a miss, so anything less is rejected. The frequency reported is
//!    the site's own control channel from its RFSS_STS_BCST when that lies
//!    within [`MAX_LO_ERROR_HZ`] of where the carrier was heard (the
//!    difference is the radio's frequency error), else the raster channel.
//!
//! Nothing here retunes a radio: the whole scan is one capture's band.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::decode::cc_follow::SiteIdentity;
use crate::dsp::channelizer::{ChannelTap, Channelizer};
use crate::p25::consts::CHANNEL_BANDWIDTH_HZ;
use crate::p25::ident::IdentTable;
use crate::p25::nid::{DataUnit, NidIntegrityPolicy};
use crate::p25::receiver::ReceiverEvent;
use crate::p25::tsbk::{Tsbk, TsbkPayload, alternate_control_channels};
use crate::p25::types::{Frequency, Nac, RfssId, SiteId, SystemId, Wacn};
use crate::params::ReceiverParams;
use crate::pipeline::{
    CC_SYNC_TIMEOUT_SAMPLES, CHANNEL_RATE, ChannelPipeline, DecimationError, Modulation,
    PipelineConfig,
};
use crate::sdr::passband::{Passband, UsableBand, near_dc};

/// Seconds of signal the energy screen averages before any candidate is
/// decoded. A control channel transmits continuously, so one second
/// finds it; the screen costs one FFT per frame.
const SCREEN_SECONDS: f64 = 1.0;

/// Widest bin of the screen's FFT, in hertz: a channel's ±4 kHz then
/// spans at least eight bins.
const SCREEN_MAX_BIN_HZ: f64 = 1_000.0;

/// Channel raster, in hertz: channel centres are whole multiples of it.
/// The 800 MHz identifiers SRRCS announces have a 6.25 kHz spacing from
/// a base of 851.00625 MHz (IDEN_UP, AABC-E §6.2.9), so every channel is
/// on it; a 12.5 kHz channelization (CAAB-C §3.2.8) sits on every other
/// raster point. A channel off this raster (some VHF channels are on a
/// 7.5 or 2.5 kHz one) is listened to at the nearest raster point, and
/// reported there unless its RFSS_STS_BCST resolves it.
const CHANNEL_RASTER_HZ: u64 = 6_250;

/// Half the band a channel's power is measured over, in hertz: the
/// receive filter is flat to 4 kHz (#164), and the P25 signal falls off
/// beyond it.
const CHANNEL_POWER_HALF_WIDTH_HZ: f64 = 4_000.0;

/// Half the band a channel's power is compared with its raster
/// neighbours' over, in hertz. Over ±4 kHz the raster point between two
/// channels 12.5 kHz apart collects both carriers' edges: on RUSH and the
/// live RTL capture a channel's ±6.25 kHz neighbours measured only 7 to
/// 13 dB under it, so a channel more than about 8 dB weaker than one
/// 12.5 kHz away was never a peak. Over ±2 kHz they measure 15 to 25 dB
/// under it.
const PEAK_HALF_WIDTH_HZ: f64 = 2_000.0;

/// Screen bins each side of 0 Hz left out of a channel's power: where
/// the receiver's own DC lands (a constant fills bins −1, 0 and +1 of a
/// Hann-windowed FFT). The channelizer removes that DC (#169) before a
/// candidate is listened to, so the screen leaves it out too.
const DC_BINS: i64 = 1;

/// How far a channel's power must stand over the noise floor to be a
/// candidate, in dB (signal plus noise over noise in the ±4 kHz band:
/// about 5 dB of SNR, below what the receivers decode reliably).
const SCREEN_THRESHOLD_DB: f64 = 6.0;

/// Most candidates listened to at once: each costs a channelizer tap and
/// two pipelines at the 24 kHz IF.
const MAX_ACTIVE_CANDIDATES: usize = 24;

/// Seconds a candidate is listened to. A control channel sends about 40
/// TSBKs a second; on the recordings each repeated RFSS_STS_BCST and
/// NET_STS_BCST every 0.2 to 0.7 s, so four seconds carry its identity
/// several times over.
const LISTEN_SECONDS: f64 = 4.0;

/// Seconds after which a candidate with no CRC-valid TSBK on either
/// pipeline gives up its slot: a cold control channel decodes its first
/// TSBK in about 0.2 s, and the pipeline's sync timeout (1 s) has retried
/// acquisition once by then.
const FIRST_TSBK_SECONDS: f64 = 2.0;

/// Longest scan, in seconds, however many candidates wait: the screen
/// and at least 14 rounds of [`MAX_ACTIVE_CANDIDATES`] listens. A scan
/// normally ends well before, once every candidate is judged.
pub const MAX_SCAN_SECONDS: f64 = 60.0;

/// Fewest CRC-valid TSBKs (CRC-16, AABB-B §5.1) a pipeline must decode in
/// its listen for the channel to count as a control channel: half a
/// second of a control channel, and far more than a voice channel sends.
pub const MIN_CONTROL_TSBKS: u32 = 20;

/// Share of a candidate's decoded data units that control channel ones
/// must exceed: TSDUs ($7) and PDUs ($C, which carry multiple block
/// trunking messages), the outbound control channel formats of AABB-B
/// §4.2. A voice channel's are HDUs, LDUs and terminators. On the
/// recordings every control channel's share was 100% and every voice
/// channel's 0%.
const MIN_CONTROL_SHARE: f64 = 0.5;

/// Largest carrier offset the CQPSK receiver may settle on for a
/// candidate to be the channel it decoded, in hertz: half a raster step.
/// Further out, its AFC (which reaches about ±12 kHz) has pulled in a
/// carrier nearer another raster channel, and the decode belongs there.
const MAX_CARRIER_OFFSET_HZ: f64 = CHANNEL_RASTER_HZ as f64 / 2.0;

/// Farthest the site's own control channel (the Channel of its
/// RFSS_STS_BCST, the site's Primary control channel, AABC-E §6.2.15.1)
/// may lie from where its carrier was heard for the difference to be
/// taken as the radio's frequency error, in hertz: four raster steps,
/// about 29 ppm at 852 MHz. A larger difference is logged, not guessed.
const MAX_LO_ERROR_HZ: f64 = 4.0 * CHANNEL_RASTER_HZ as f64;

/// The two receive chains every candidate is listened to with. On a tie
/// in TSBKs (see [`CHAIN_TSBK_MARGIN`]) the first wins: CQPSK, whose
/// receiver also decodes C4FM transmitters (BAAA-B §8.1: one receiver is
/// compatible with both).
const CHAINS: [Modulation; 2] = [Modulation::Cqpsk, Modulation::C4fm];

/// TSBKs by which a later chain of [`CHAINS`] must beat an earlier one to
/// be reported instead: one TSDU's worth (a TSDU carries one to three
/// TSBKs, AABB-B §5, Figure 5-2). On a clean channel both chains decode
/// nearly every TSBK, and the two counts differ by when each acquired:
/// on the first 10 s of RUSH the SRRCS control channel gave 158 CQPSK
/// and 159 C4FM, and two other sites tied.
const CHAIN_TSBK_MARGIN: u32 = 3;

/// Errors from setting up a scan.
#[derive(Debug, thiserror::Error)]
pub enum FindError {
    /// The centre frequency is below the capture's lowest channel.
    #[error("centre frequency {center_hz} Hz is below the band's lowest channel offset")]
    CenterTooLow {
        /// Capture centre in hertz.
        center_hz: u64,
    },
    /// The sample rate cannot be channelized to the 24 kHz IF.
    #[error(transparent)]
    Decimation(#[from] DecimationError),
}

/// What to scan.
#[derive(Debug, Clone, Copy)]
pub struct FindConfig {
    /// Input sample rate in hertz (a multiple of 24 kHz).
    pub sample_rate: u32,
    /// Centre frequency of the capture.
    pub center_frequency: Frequency,
    /// The analog filter in front of the samples (#168).
    pub passband: Passband,
}

impl FindConfig {
    /// The channels this capture can decode.
    fn usable_band(&self) -> UsableBand {
        UsableBand::new(self.sample_rate, self.passband)
    }

    /// Input samples in `seconds` of signal.
    fn samples_in(&self, seconds: f64) -> u64 {
        (seconds * f64::from(self.sample_rate)).round() as u64
    }
}

// ---------------------------------------------------------------------------
// Screen
// ---------------------------------------------------------------------------

/// A channel that stands over the noise floor: worth listening to.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Candidate {
    /// Channel centre, on the raster.
    frequency: Frequency,
    /// Offset of the channel from the capture's centre, in hertz.
    offset_hz: f64,
    /// Power over ±4 kHz above the noise floor, in dB.
    level_db: f64,
}

/// The averaged power spectrum of the screen.
#[derive(Debug, Clone)]
struct Spectrum {
    /// Mean power per bin in FFT order: bin k is k·`bin_hz` hertz from
    /// the centre for k < N/2, (k − N)·`bin_hz` above that.
    power: Vec<f64>,
    /// Bin spacing in hertz.
    bin_hz: f64,
}

impl Spectrum {
    /// Mean power of the bins within `half_width_hz` of `offset_hz`,
    /// leaving out the [`DC_BINS`] (0 if every bin is one of them).
    fn band_power(&self, offset_hz: f64, half_width_hz: f64) -> f64 {
        let half_bins = (half_width_hz / self.bin_hz).floor() as i64;
        let centre = (offset_hz / self.bin_hz).round() as i64;
        let bins = self.power.len() as i64;
        let (total, count) = (centre - half_bins..=centre + half_bins)
            .filter(|k| k.abs() > DC_BINS)
            .fold((0.0, 0_u32), |(total, count), k| {
                (total + self.power[k.rem_euclid(bins) as usize], count + 1)
            });
        if count == 0 {
            0.0
        } else {
            total / f64::from(count)
        }
    }

    /// Median bin power inside `band`: the noise floor, as long as
    /// signals fill less than half the band. A band fuller than that
    /// raises the floor, which costs candidates, never adds them.
    fn noise_floor(&self, band: &UsableBand) -> f64 {
        let edge_hz = band.max_offset_hz() + CHANNEL_POWER_HALF_WIDTH_HZ;
        let half_bins = (edge_hz / self.bin_hz).floor() as i64;
        let bins = self.power.len() as i64;
        let mut inside: Vec<f64> = (-half_bins..=half_bins)
            .map(|k| self.power[k.rem_euclid(bins) as usize])
            .collect();
        let middle = inside.len() / 2;
        let (_, median, _) = inside.select_nth_unstable_by(middle, f64::total_cmp);
        median.max(f64::MIN_POSITIVE)
    }

    /// Whether the channel `offset_hz` from the centre is a peak over
    /// ±[`PEAK_HALF_WIDTH_HZ`] against both raster neighbours (a tie
    /// goes to the lower channel).
    fn is_peak(&self, offset_hz: f64) -> bool {
        let raster = CHANNEL_RASTER_HZ as f64;
        let power = |offset_hz: f64| self.band_power(offset_hz, PEAK_HALF_WIDTH_HZ);
        let own = power(offset_hz);
        own >= power(offset_hz - raster) && own > power(offset_hz + raster)
    }

    /// The candidate channels of a capture centred on `center` with
    /// usable `band`, strongest first (see the module docs).
    fn candidates(&self, center: Frequency, band: &UsableBand) -> Vec<Candidate> {
        let floor = self.noise_floor(band);
        let mut candidates: Vec<Candidate> = raster_channels(center, band)
            .into_iter()
            .filter_map(|frequency| {
                let offset_hz = frequency.hz() as f64 - center.hz() as f64;
                let power = self.band_power(offset_hz, CHANNEL_POWER_HALF_WIDTH_HZ);
                let level_db = 10.0 * (power / floor).log10();
                (level_db >= SCREEN_THRESHOLD_DB && self.is_peak(offset_hz)).then_some(Candidate {
                    frequency,
                    offset_hz,
                    level_db,
                })
            })
            .collect();
        candidates.sort_by(|a, b| b.level_db.total_cmp(&a.level_db));
        candidates
    }
}

/// Every raster channel whose whole width lies inside `band` of a capture
/// centred on `center`, ascending.
fn raster_channels(center: Frequency, band: &UsableBand) -> Vec<Frequency> {
    let max_offset = band.max_offset_hz().max(0.0);
    let low = (center.hz() as f64 - max_offset).max(0.0);
    let high = center.hz() as f64 + max_offset;
    let first = (low / CHANNEL_RASTER_HZ as f64).ceil() as u64;
    let last = (high / CHANNEL_RASTER_HZ as f64).floor() as u64;
    (first..=last)
        .map(|k| Frequency::from_hz(k * CHANNEL_RASTER_HZ))
        .filter(|frequency| band.contains(frequency.hz() as f64 - center.hz() as f64))
        .collect()
}

/// Averages Hann-windowed FFT frames of the wideband signal into a
/// [`Spectrum`].
struct SpectrumScreen {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    frame: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    filled: usize,
    power_sum: Vec<f64>,
    frames: u64,
    bin_hz: f64,
}

impl SpectrumScreen {
    /// A screen for input at `sample_rate` hertz: frames of the smallest
    /// power of two whose bins are at most [`SCREEN_MAX_BIN_HZ`] wide.
    fn new(sample_rate: u32) -> Self {
        let length = (f64::from(sample_rate) / SCREEN_MAX_BIN_HZ).ceil().max(2.0) as usize;
        let length = length.next_power_of_two();
        let fft = FftPlanner::new().plan_fft_forward(length);
        let window = (0..length)
            .map(|n| {
                let phase = std::f64::consts::TAU * n as f64 / length as f64;
                (0.5 - 0.5 * phase.cos()) as f32
            })
            .collect();
        Self {
            scratch: vec![Complex::default(); fft.get_inplace_scratch_len()],
            fft,
            window,
            frame: vec![Complex::default(); length],
            filled: 0,
            power_sum: vec![0.0; length],
            frames: 0,
            bin_hz: f64::from(sample_rate) / length as f64,
        }
    }

    /// Add one wideband sample.
    fn push(&mut self, sample: Complex<f32>) {
        self.frame[self.filled] = sample * self.window[self.filled];
        self.filled += 1;
        if self.filled < self.frame.len() {
            return;
        }
        self.filled = 0;
        self.fft
            .process_with_scratch(&mut self.frame, &mut self.scratch);
        for (sum, bin) in self.power_sum.iter_mut().zip(&self.frame) {
            *sum += f64::from(bin.norm_sqr());
        }
        self.frames += 1;
    }

    /// The mean spectrum of the frames completed so far (all zero before
    /// the first).
    fn spectrum(&self) -> Spectrum {
        let frames = self.frames.max(1) as f64;
        Spectrum {
            power: self.power_sum.iter().map(|sum| sum / frames).collect(),
            bin_hz: self.bin_hz,
        }
    }
}

// ---------------------------------------------------------------------------
// Evidence and the verdict
// ---------------------------------------------------------------------------

/// What one pipeline decoded on a candidate.
#[derive(Debug, Clone, Default)]
struct Evidence {
    /// Data units whose NID decoded.
    nids: u32,
    /// Of those, control channel ones: TSDUs and PDUs.
    control_nids: u32,
    /// TSDU NIDs by NAC.
    tsdu_nacs: BTreeMap<u16, u32>,
    /// CRC-valid TSBKs.
    tsbks: u32,
    /// RFSS_STS_BCSTs by (system, RFSS, site).
    sites: BTreeMap<(u16, u8, u8), u32>,
    /// NET_STS_BCSTs by (WACN, system).
    networks: BTreeMap<(u32, u16), u32>,
    /// RFSS_STS_BCST, SCCB and SCCB_EXP messages, for the control channels
    /// they announce; the listen window bounds how many there are.
    announcements: Vec<Tsbk>,
    /// Channel identifiers, to resolve the announced channels.
    ident_table: IdentTable,
}

impl Evidence {
    /// Count one event of the candidate's pipeline.
    fn record(&mut self, event: &ReceiverEvent) {
        match event {
            ReceiverEvent::Nid(nid) if nid.integrity_ok => {
                self.nids += 1;
                match nid.data_unit {
                    DataUnit::TrunkingSignaling => {
                        self.control_nids += 1;
                        *self.tsdu_nacs.entry(nid.access_code.value()).or_default() += 1;
                    }
                    DataUnit::DataPacket => self.control_nids += 1,
                    _ => {}
                }
            }
            ReceiverEvent::Tsbk(tsbk) => self.record_tsbk(tsbk),
            _ => {}
        }
    }

    /// Count a CRC-valid TSBK and keep what it says about the site.
    fn record_tsbk(&mut self, tsbk: &Tsbk) {
        self.tsbks += 1;
        self.ident_table.update(tsbk);
        match &tsbk.payload {
            TsbkPayload::RfssStatusBroadcast {
                system_id,
                rfss_id,
                site_id,
                ..
            } => {
                let key = (system_id.value(), rfss_id.value(), site_id.value());
                *self.sites.entry(key).or_default() += 1;
                self.announcements.push(tsbk.clone());
            }
            TsbkPayload::NetworkStatusBroadcast {
                wacn, system_id, ..
            } => {
                *self
                    .networks
                    .entry((wacn.value(), system_id.value()))
                    .or_default() += 1;
            }
            TsbkPayload::SecondaryControlChannelBroadcast { .. }
            | TsbkPayload::SecondaryControlChannelBroadcastExplicit { .. } => {
                self.announcements.push(tsbk.clone());
            }
            _ => {}
        }
    }

    /// RFSS_STS_BCSTs and NET_STS_BCSTs decoded.
    fn identity_messages(&self) -> (u32, u32) {
        (self.sites.values().sum(), self.networks.values().sum())
    }

    /// The NAC most TSDUs carried.
    fn nac(&self) -> Option<Nac> {
        let (&nac, _) = self.tsdu_nacs.iter().max_by_key(|&(_, count)| count)?;
        Some(Nac::new(nac))
    }

    /// The control channels the site announces (RFSS_STS_BCST, and SCCB
    /// and SCCB_EXP naming `site`), resolved with the identifiers
    /// decoded, ascending and without repeats. Channels whose identifier
    /// never arrived are left out.
    fn announced(&self, site: &SiteIdentity) -> Vec<Frequency> {
        self.resolve(|tsbk| announces_for(tsbk, site))
    }

    /// The site's own (Primary) control channel from its RFSS_STS_BCSTs
    /// (AABC-E §6.2.15.1), resolved like [`Evidence::announced`].
    fn own_channels(&self) -> Vec<Frequency> {
        self.resolve(|tsbk| matches!(tsbk.payload, TsbkPayload::RfssStatusBroadcast { .. }))
    }

    /// The channels of the announcements `keep` accepts, resolved,
    /// ascending and without repeats.
    fn resolve(&self, keep: impl Fn(&Tsbk) -> bool) -> Vec<Frequency> {
        let mut frequencies: Vec<Frequency> = self
            .announcements
            .iter()
            .filter(|tsbk| keep(tsbk))
            .flat_map(|tsbk| alternate_control_channels(tsbk, &self.ident_table))
            .collect();
        frequencies.sort();
        frequencies.dedup();
        frequencies
    }
}

/// Whether an announcement TSBK names `site`: an SCCB or SCCB_EXP naming
/// its RFSS and site, or any RFSS_STS_BCST (the site's own, as the
/// verdict requires them all to agree).
fn announces_for(tsbk: &Tsbk, site: &SiteIdentity) -> bool {
    match &tsbk.payload {
        TsbkPayload::SecondaryControlChannelBroadcast {
            rfss_id, site_id, ..
        }
        | TsbkPayload::SecondaryControlChannelBroadcastExplicit {
            rfss_id, site_id, ..
        } => *rfss_id == site.rfss_id && *site_id == site.site_id,
        TsbkPayload::RfssStatusBroadcast { .. } => true,
        _ => false,
    }
}

/// The system a control channel belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemIdentity {
    /// Network access code of its TSDUs.
    pub nac: Nac,
    /// WACN from NET_STS_BCST, `None` if none was decoded.
    pub wacn: Option<Wacn>,
    /// System, RFSS and site from RFSS_STS_BCST.
    pub site: SiteIdentity,
}

/// Why a candidate is not reported as a control channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// Fewer than [`MIN_CONTROL_TSBKS`] CRC-valid TSBKs: silence, another
    /// kind of signal, a voice channel, or a channel too weak to decode.
    TooFewTsbks {
        /// CRC-valid TSBKs decoded.
        tsbks: u32,
    },
    /// Control channel data units (TSDUs and PDUs) were not the dominant
    /// ones: a voice channel.
    ControlNotDominant {
        /// TSDU and PDU NIDs.
        control_nids: u32,
        /// All decoded NIDs.
        nids: u32,
    },
    /// No single-block RFSS_STS_BCST (AABC-E §6.2.15.1), so no site to
    /// report. A site that sends only the Extended Format (a multiple
    /// block message, §6.2.15.2, used on VHF and UHF) lands here.
    NoSiteIdentity,
    /// The RFSS_STS_BCSTs or NET_STS_BCSTs named more than one system or
    /// site.
    ConflictingIdentity,
    /// The CQPSK receiver settled more than [`MAX_CARRIER_OFFSET_HZ`] off
    /// the channel: it decoded a carrier that belongs to another raster
    /// channel.
    OffChannel {
        /// Settled carrier offset, in whole hertz.
        carrier_offset_hz: i64,
    },
}

impl Rejection {
    /// Short name for logs.
    pub fn name(self) -> &'static str {
        match self {
            Self::TooFewTsbks { .. } => "too few TSBKs",
            Self::ControlNotDominant { .. } => "TSDUs not dominant (voice)",
            Self::NoSiteIdentity => "no single-block RFSS_STS_BCST",
            Self::ConflictingIdentity => "conflicting site identity",
            Self::OffChannel { .. } => "carrier off the channel",
        }
    }
}

/// Decide whether `evidence` shows a control channel, and whose: see the
/// module docs for the rules.
fn judge(evidence: &Evidence) -> Result<SystemIdentity, Rejection> {
    if evidence.tsbks < MIN_CONTROL_TSBKS {
        return Err(Rejection::TooFewTsbks {
            tsbks: evidence.tsbks,
        });
    }
    let not_dominant = Rejection::ControlNotDominant {
        control_nids: evidence.control_nids,
        nids: evidence.nids,
    };
    let control_share = f64::from(evidence.control_nids) / f64::from(evidence.nids.max(1));
    if control_share <= MIN_CONTROL_SHARE {
        return Err(not_dominant);
    }
    let nac = evidence.nac().ok_or(not_dominant)?;
    let site = only_key(&evidence.sites)?.ok_or(Rejection::NoSiteIdentity)?;
    let site = SiteIdentity {
        system_id: SystemId::new(site.0),
        rfss_id: RfssId::new(site.1),
        site_id: SiteId::new(site.2),
    };
    let wacn = match only_key(&evidence.networks)? {
        Some((wacn, system_id)) if system_id == site.system_id.value() => Some(Wacn::new(wacn)),
        Some(_) => return Err(Rejection::ConflictingIdentity),
        None => None,
    };
    Ok(SystemIdentity { nac, wacn, site })
}

/// The single key of `counts`, `None` if it is empty, and
/// [`Rejection::ConflictingIdentity`] if it has more than one.
fn only_key<K: Copy, V>(counts: &BTreeMap<K, V>) -> Result<Option<K>, Rejection> {
    let mut keys = counts.keys();
    match (keys.next(), keys.next()) {
        (None, _) => Ok(None),
        (Some(&key), None) => Ok(Some(key)),
        (Some(_), Some(_)) => Err(Rejection::ConflictingIdentity),
    }
}

/// The verdict on a candidate `listened` to, from the `evidence` of the
/// `receiver` that decoded it best and the settled carrier offset of its
/// CQPSK receiver (`None` if it never settled): see the module docs.
fn conclude(
    listened: Frequency,
    receiver: Modulation,
    evidence: &Evidence,
    carrier_offset_hz: Option<f64>,
) -> Result<FoundControlChannel, Rejection> {
    let identity = judge(evidence)?;
    if let Some(offset_hz) = carrier_offset_hz.filter(|hz| hz.abs() > MAX_CARRIER_OFFSET_HZ) {
        return Err(Rejection::OffChannel {
            carrier_offset_hz: offset_hz.round() as i64,
        });
    }
    let heard_hz = listened.hz() as f64 + carrier_offset_hz.unwrap_or(0.0);
    let frequency = site_channel_near(heard_hz, &evidence.own_channels()).unwrap_or(listened);
    let mut announced = evidence.announced(&identity.site);
    announced.retain(|&announced| announced != frequency);
    Ok(FoundControlChannel {
        frequency,
        identity,
        receiver,
        tsbks: evidence.tsbks,
        announced,
    })
}

/// The one of the site's `own_channels` nearest `heard_hz` (where its
/// carrier was heard, in the radio's frame), if it is within
/// [`MAX_LO_ERROR_HZ`].
fn site_channel_near(heard_hz: f64, own_channels: &[Frequency]) -> Option<Frequency> {
    let distance = |frequency: &Frequency| (frequency.hz() as f64 - heard_hz).abs();
    own_channels
        .iter()
        .copied()
        .filter(|frequency| distance(frequency) <= MAX_LO_ERROR_HZ)
        .min_by(|a, b| distance(a).total_cmp(&distance(b)))
}

// ---------------------------------------------------------------------------
// Listening
// ---------------------------------------------------------------------------

/// One receive chain listening to a candidate.
struct Chain {
    modulation: Modulation,
    pipeline: ChannelPipeline,
    evidence: Evidence,
}

/// A candidate being listened to.
struct Probe {
    candidate: Candidate,
    tap: ChannelTap,
    chains: Vec<Chain>,
    /// IF samples listened to so far.
    if_samples: u64,
}

impl Probe {
    /// Start listening to `candidate` from the next block of
    /// `channelizer`, with a control channel pipeline per [`CHAINS`]
    /// (the production parameters, as `p25 cc` and `p25 trunk` use).
    fn new(candidate: Candidate, channelizer: &Channelizer) -> Result<Self, DecimationError> {
        let chains = CHAINS
            .iter()
            .map(|&modulation| {
                let pipeline = ChannelPipeline::for_channelizer(PipelineConfig {
                    sample_rate: CHANNEL_RATE,
                    modulation,
                    nid_integrity: NidIntegrityPolicy::Strict,
                    sync_timeout_samples: Some(CC_SYNC_TIMEOUT_SAMPLES),
                })?;
                Ok(Chain {
                    modulation,
                    pipeline,
                    evidence: Evidence::default(),
                })
            })
            .collect::<Result<_, DecimationError>>()?;
        Ok(Self {
            candidate,
            tap: channelizer.tap(candidate.offset_hz),
            chains,
            if_samples: 0,
        })
    }

    /// Decode the candidate's IF of the block `channelizer` just
    /// completed on every chain; `if_samples` is a reusable buffer.
    fn listen(&mut self, channelizer: &Channelizer, if_samples: &mut Vec<Complex<f32>>) {
        if_samples.clear();
        self.tap.extract(channelizer, if_samples);
        for chain in &mut self.chains {
            for &sample in if_samples.iter() {
                if let Some(event) = chain.pipeline.process_sample(sample) {
                    chain.evidence.record(&event);
                }
            }
        }
        self.if_samples += if_samples.len() as u64;
    }

    /// Whether the listen is over: [`LISTEN_SECONDS`] heard, or
    /// [`FIRST_TSBK_SECONDS`] without a TSBK.
    fn is_done(&self) -> bool {
        let seconds = self.seconds();
        let silent = self.chains.iter().all(|chain| chain.evidence.tsbks == 0);
        seconds >= LISTEN_SECONDS || (silent && seconds >= FIRST_TSBK_SECONDS)
    }

    /// Seconds listened.
    fn seconds(&self) -> f64 {
        self.if_samples as f64 / f64::from(CHANNEL_RATE)
    }

    /// CRC-valid TSBKs per chain, in [`CHAINS`] order.
    fn tsbks(&self) -> Vec<u32> {
        self.chains
            .iter()
            .map(|chain| chain.evidence.tsbks)
            .collect()
    }

    /// The chain to judge (see [`best_chain`]).
    fn best(&self) -> &Chain {
        &self.chains[best_chain(&self.tsbks())]
    }

    /// The settled carrier offset of the candidate's CQPSK receiver, in
    /// hertz. It is measured whichever chain is judged: the CQPSK
    /// receiver tracks a C4FM transmitter's carrier too.
    fn carrier_offset_hz(&self) -> Option<f64> {
        self.chains
            .iter()
            .find_map(|chain| chain.pipeline.carrier_offset_hz())
    }
}

/// Warn when `found` is reported on another frequency than the raster
/// channel `listened` to (its carrier heard at `heard_hz`): the radio's
/// frequency error. Or when the site's `own_channels` (RFSS_STS_BCST)
/// name another channel than the one heard, which is not taken.
fn warn_about_frequency(
    found: &FoundControlChannel,
    listened: Frequency,
    heard_hz: f64,
    own_channels: &[Frequency],
) {
    if found.frequency != listened {
        let error_hz = heard_hz - found.frequency.hz() as f64;
        tracing::warn!(
            listened = %listened,
            site_channel = %found.frequency,
            error_hz = error_hz.round(),
            error_ppm = format_args!("{:.1}", error_hz / found.frequency.hz() as f64 * 1e6),
            "the radio's frequency is off: the site's RFSS_STS_BCST names a channel near \
             where it was heard as its control channel, and that one is reported"
        );
    } else if !own_channels.is_empty() && !own_channels.contains(&listened) {
        tracing::warn!(
            frequency = %listened,
            site_channels = ?own_channels,
            "the site's RFSS_STS_BCST names another channel as its primary control channel \
             (this may be a secondary one); reporting the channel heard"
        );
    }
}

/// Index of the chain to report among chains that decoded `tsbks`
/// TSBKs (in [`CHAINS`] order): a later chain replaces the best so far
/// only when it decoded more than [`CHAIN_TSBK_MARGIN`] more TSBKs.
fn best_chain(tsbks: &[u32]) -> usize {
    let mut best = 0;
    for (index, &count) in tsbks.iter().enumerate().skip(1) {
        if count > tsbks[best] + CHAIN_TSBK_MARGIN {
            best = index;
        }
    }
    best
}

// ---------------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------------

/// A control channel found.
#[derive(Debug, Clone, PartialEq)]
pub struct FoundControlChannel {
    /// Its frequency: the site's own control channel from its
    /// RFSS_STS_BCST when that matches where it was heard, else the
    /// raster channel listened to (see the module docs).
    pub frequency: Frequency,
    /// The system and site it serves.
    pub identity: SystemIdentity,
    /// The receiver that decoded it best (see [`best_chain`]): the
    /// `--modulation` to decode it with. This is not a measurement of
    /// the transmitter's modulation: the CQPSK receiver also decodes C4FM
    /// transmitters and wins a tie.
    pub receiver: Modulation,
    /// CRC-valid TSBKs that receiver decoded.
    pub tsbks: u32,
    /// Other control channels the site announces (RFSS_STS_BCST, SCCB,
    /// SCCB_EXP), ascending.
    pub announced: Vec<Frequency>,
}

/// A site found, and how to decode it with `p25 trunk`.
#[derive(Debug, Clone, PartialEq)]
pub struct SiteSuggestion {
    /// The site's system identity.
    pub identity: SystemIdentity,
    /// The receiver of its best control channel.
    pub receiver: Modulation,
    /// `--frequency` candidates: the control channels found (most TSBKs
    /// first), then the announced ones inside the usable band, ascending.
    pub frequencies: Vec<Frequency>,
    /// Control channels the site announces that were not found, inside
    /// the usable band or not, ascending.
    pub announced: Vec<Frequency>,
}

impl SiteSuggestion {
    /// `p25 trunk` arguments for the site in a capture centred on
    /// `center`: the centre, every frequency, and the receiver when it is
    /// not trunk's default (CQPSK).
    pub fn trunk_arguments(&self, center: Frequency) -> Vec<String> {
        let mut arguments = vec!["-f".to_string(), center.hz().to_string()];
        for frequency in &self.frequencies {
            arguments.push("--frequency".to_string());
            arguments.push(frequency.hz().to_string());
        }
        if self.receiver != Modulation::Cqpsk {
            arguments.push("--modulation".to_string());
            arguments.push(modulation_name(self.receiver).to_string());
        }
        arguments
    }
}

/// The outcome of a scan.
#[derive(Debug, Clone, Default)]
pub struct FindReport {
    /// Control channels found, ascending by frequency.
    pub control_channels: Vec<FoundControlChannel>,
    /// One per site among them, in the order of their first frequency.
    pub sites: Vec<SiteSuggestion>,
    /// Candidates the screen found.
    pub candidates: usize,
    /// Candidates listened to in full and judged (a candidate found
    /// before its listen was cut short counts here too).
    pub checked: usize,
    /// Candidates not listened to in full: still waiting, or cut short
    /// and not found, when the scan ended.
    pub unchecked: usize,
    /// Rejected candidates by reason.
    pub rejections: BTreeMap<&'static str, usize>,
    /// Seconds of signal scanned.
    pub scanned_seconds: f64,
}

impl FindReport {
    /// The site suggestion for `found`.
    pub fn site_of(&self, found: &FoundControlChannel) -> Option<&SiteSuggestion> {
        self.sites
            .iter()
            .find(|site| site.identity == found.identity)
    }
}

/// Two control channels of one site this close are one transmitter heard
/// on two raster channels, in hertz: a site never puts two control
/// channels in adjacent 12.5 kHz channels.
const ADJACENT_CHANNEL_HZ: u64 = CHANNEL_BANDWIDTH_HZ as u64;

/// Give each control channel whose decode caught no NET_STS_BCST the
/// WACN of the other channels of its site (same NAC and site), when they
/// all agree on one. NET_STS_BCST is a few percent of a control
/// channel's TSBKs, so a short or marginal decode may hold none, and a
/// site must not split in two over it.
fn fill_missing_wacns(found: &mut [FoundControlChannel]) {
    for index in 0..found.len() {
        let identity = found[index].identity;
        if identity.wacn.is_some() {
            continue;
        }
        let mut wacns = found
            .iter()
            .filter(|other| {
                other.identity.nac == identity.nac && other.identity.site == identity.site
            })
            .filter_map(|other| other.identity.wacn);
        let Some(wacn) = wacns.next() else {
            continue;
        };
        if wacns.all(|other| other == wacn) {
            found[index].identity.wacn = Some(wacn);
        }
    }
}

/// Order `found` by frequency and drop a channel of the same site within
/// [`ADJACENT_CHANNEL_HZ`] of one with more TSBKs, logging it.
fn drop_adjacent_duplicates(mut found: Vec<FoundControlChannel>) -> Vec<FoundControlChannel> {
    found.sort_by_key(|channel| std::cmp::Reverse(channel.tsbks));
    let mut kept: Vec<FoundControlChannel> = Vec::new();
    for channel in found {
        let duplicate = kept.iter().any(|other| {
            other.identity == channel.identity
                && other.frequency.hz().abs_diff(channel.frequency.hz()) <= ADJACENT_CHANNEL_HZ
        });
        if duplicate {
            tracing::warn!(
                frequency = %channel.frequency,
                "control channel next to a stronger one of the same site; dropped"
            );
        } else {
            kept.push(channel);
        }
    }
    kept.sort_by_key(|channel| channel.frequency);
    kept
}

/// One suggestion per site among `found` (ascending by frequency), with
/// the announced channels inside `band` of a capture centred on `center`.
fn site_suggestions(
    found: &[FoundControlChannel],
    center: Frequency,
    band: &UsableBand,
) -> Vec<SiteSuggestion> {
    let mut sites: Vec<SiteSuggestion> = Vec::new();
    for channel in found {
        if sites.iter().any(|site| site.identity == channel.identity) {
            continue;
        }
        let mut same_site: Vec<&FoundControlChannel> = found
            .iter()
            .filter(|other| other.identity == channel.identity)
            .collect();
        same_site.sort_by_key(|other| std::cmp::Reverse(other.tsbks));
        let mut frequencies: Vec<Frequency> =
            same_site.iter().map(|other| other.frequency).collect();
        let mut announced: Vec<Frequency> = same_site
            .iter()
            .flat_map(|other| other.announced.iter().copied())
            .filter(|frequency| !frequencies.contains(frequency))
            .collect();
        announced.sort();
        announced.dedup();
        let in_band =
            |frequency: &&Frequency| band.contains(frequency.hz() as f64 - center.hz() as f64);
        frequencies.extend(announced.iter().filter(in_band));
        sites.push(SiteSuggestion {
            identity: channel.identity,
            receiver: same_site[0].receiver,
            frequencies,
            announced,
        });
    }
    sites
}

// ---------------------------------------------------------------------------
// The scan
// ---------------------------------------------------------------------------

/// State of one scan.
struct Scan {
    config: FindConfig,
    band: UsableBand,
    channelizer: Channelizer,
    /// The energy screen, until it is done.
    screen: Option<SpectrumScreen>,
    /// Input samples the screen takes.
    screen_samples: u64,
    /// Input samples seen.
    samples: u64,
    /// Candidates waiting for a slot, strongest first.
    queue: VecDeque<Candidate>,
    /// Candidates being listened to.
    active: Vec<Probe>,
    /// Reusable IF buffer.
    if_samples: Vec<Complex<f32>>,
    /// Most candidates listened to at once.
    max_active: usize,
    /// Whether the cap on active candidates has been logged.
    cap_logged: bool,
    found: Vec<FoundControlChannel>,
    report: FindReport,
}

impl Scan {
    /// A scan of `config`'s capture, starting with the screen, listening
    /// to at most `max_active` candidates at once.
    fn new(config: FindConfig, max_active: usize) -> Result<Self, FindError> {
        let band = config.usable_band();
        if (config.center_frequency.hz() as f64) < band.max_offset_hz() {
            return Err(FindError::CenterTooLow {
                center_hz: config.center_frequency.hz(),
            });
        }
        let decimation = ReceiverParams::production().decimation;
        Ok(Self {
            channelizer: Channelizer::new(config.sample_rate, &decimation)?,
            screen: Some(SpectrumScreen::new(config.sample_rate)),
            screen_samples: config.samples_in(SCREEN_SECONDS),
            samples: 0,
            band,
            config,
            queue: VecDeque::new(),
            active: Vec::new(),
            if_samples: Vec::new(),
            max_active,
            cap_logged: false,
            found: Vec::new(),
            report: FindReport::default(),
        })
    }

    /// Feed one wideband sample.
    fn push(&mut self, sample: Complex<f32>) -> Result<(), FindError> {
        self.samples += 1;
        let block = self.channelizer.push(sample);
        if let Some(screen) = &mut self.screen {
            screen.push(sample);
            if self.samples >= self.screen_samples {
                self.end_screen();
            }
        } else if block {
            self.listen_to_block();
        }
        if block && self.screen.is_none() {
            self.admit()?;
        }
        Ok(())
    }

    /// Whether every candidate has been judged.
    fn is_finished(&self) -> bool {
        self.screen.is_none() && self.queue.is_empty() && self.active.is_empty()
    }

    /// Turn the screen's spectrum into the queue of candidates.
    fn end_screen(&mut self) {
        let Some(screen) = self.screen.take() else {
            return;
        };
        let candidates = screen
            .spectrum()
            .candidates(self.config.center_frequency, &self.band);
        tracing::info!(
            candidates = candidates.len(),
            channels = raster_channels(self.config.center_frequency, &self.band).len(),
            max_offset_hz = self.band.max_offset_hz(),
            "energy screen done"
        );
        for candidate in &candidates {
            tracing::debug!(
                frequency = %candidate.frequency,
                level_db = format_args!("{:.1}", candidate.level_db),
                "candidate"
            );
        }
        self.report.candidates = candidates.len();
        self.queue = candidates.into();
    }

    /// Run the block just completed through every active probe, and judge
    /// the probes whose listen is over.
    fn listen_to_block(&mut self) {
        for probe in &mut self.active {
            probe.listen(&self.channelizer, &mut self.if_samples);
        }
        let (done, active): (Vec<Probe>, Vec<Probe>) = std::mem::take(&mut self.active)
            .into_iter()
            .partition(Probe::is_done);
        self.active = active;
        for probe in done {
            self.judge(&probe);
        }
    }

    /// Record the verdict on `probe`. A rejection of a probe whose listen
    /// was cut short counts it as not checked: it might have passed.
    fn judge(&mut self, probe: &Probe) {
        let frequency = probe.candidate.frequency;
        let carrier_offset_hz = probe.carrier_offset_hz();
        let best = probe.best();
        match conclude(
            frequency,
            best.modulation,
            &best.evidence,
            carrier_offset_hz,
        ) {
            Ok(found) => {
                self.report.checked += 1;
                self.log_found(probe, &best.evidence, &found, carrier_offset_hz);
                self.found.push(found);
            }
            Err(rejection) if !probe.is_done() => {
                self.report.unchecked += 1;
                tracing::debug!(%frequency, ?rejection, seconds = probe.seconds(), "listen cut short");
            }
            Err(rejection) => {
                self.report.checked += 1;
                let tsbks = probe.tsbks();
                tracing::debug!(%frequency, ?rejection, ?tsbks, "not a control channel");
                *self.report.rejections.entry(rejection.name()).or_default() += 1;
            }
        }
    }

    /// Log a control channel `found` on `probe` from `evidence`, with
    /// the warnings of [`warn_about_frequency`].
    fn log_found(
        &self,
        probe: &Probe,
        evidence: &Evidence,
        found: &FoundControlChannel,
        carrier_offset_hz: Option<f64>,
    ) {
        let (rfss_status, network_status) = evidence.identity_messages();
        tracing::info!(
            frequency = %found.frequency,
            nac = %found.identity.nac,
            receiver = ?found.receiver,
            tsbks = ?probe.tsbks(),
            control_nids = evidence.control_nids,
            nids = evidence.nids,
            rfss_status,
            network_status,
            carrier_offset_hz = ?carrier_offset_hz.map(|hz| hz.round()),
            seconds = probe.seconds(),
            "control channel found"
        );
        let listened = probe.candidate.frequency;
        let heard_hz = listened.hz() as f64 + carrier_offset_hz.unwrap_or(0.0);
        warn_about_frequency(found, listened, heard_hz, &evidence.own_channels());
        if near_dc(self.config.center_frequency.hz(), found.frequency.hz()) {
            tracing::warn!(
                frequency = %found.frequency,
                "control channel on the radio's DC spike: p25 trunk decodes it better \
                 with the centre moved off it"
            );
        }
    }

    /// Start listening to waiting candidates while there is a free slot.
    fn admit(&mut self) -> Result<(), FindError> {
        while self.active.len() < self.max_active {
            let Some(candidate) = self.queue.pop_front() else {
                return Ok(());
            };
            self.active.push(Probe::new(candidate, &self.channelizer)?);
        }
        if !self.queue.is_empty() && !self.cap_logged {
            self.cap_logged = true;
            tracing::info!(
                cap = self.max_active,
                waiting = self.queue.len(),
                "more candidates than listening slots; the rest wait their turn"
            );
        }
        Ok(())
    }

    /// End the scan: judge the probes still listening on what they heard,
    /// count the candidates never reached, and assemble the report.
    fn finish(mut self) -> FindReport {
        self.end_screen();
        for probe in std::mem::take(&mut self.active) {
            self.judge(&probe);
        }
        self.report.unchecked += self.queue.len();
        if self.report.unchecked > 0 {
            tracing::warn!(
                unchecked = self.report.unchecked,
                "candidates not fully listened to: the scan ended first (the input ended, \
                 it was interrupted, or it reached its {MAX_SCAN_SECONDS} s limit)"
            );
        }
        let mut found = std::mem::take(&mut self.found);
        fill_missing_wacns(&mut found);
        let found = drop_adjacent_duplicates(found);
        self.report.sites = site_suggestions(&found, self.config.center_frequency, &self.band);
        self.report.control_channels = found;
        self.report.scanned_seconds = self.samples as f64 / f64::from(self.config.sample_rate);
        self.report
    }
}

/// Scan `samples` (wideband IQ as `config` describes) for P25 control
/// channels, until every candidate is judged, the samples run out,
/// `running` is cleared or [`MAX_SCAN_SECONDS`] pass.
pub fn find_control_channels(
    samples: impl Iterator<Item = Complex<f32>>,
    config: FindConfig,
    running: &AtomicBool,
) -> Result<FindReport, FindError> {
    scan(samples, config, MAX_ACTIVE_CANDIDATES, running)
}

/// [`find_control_channels`] listening to at most `max_active`
/// candidates at once.
fn scan(
    samples: impl Iterator<Item = Complex<f32>>,
    config: FindConfig,
    max_active: usize,
    running: &AtomicBool,
) -> Result<FindReport, FindError> {
    let mut scan = Scan::new(config, max_active)?;
    let limit = config.samples_in(MAX_SCAN_SECONDS);
    for sample in samples.take(limit as usize) {
        if !running.load(Ordering::Relaxed) {
            tracing::info!("interrupted by signal");
            break;
        }
        scan.push(sample)?;
        if scan.is_finished() {
            break;
        }
    }
    let report = scan.finish();
    tracing::info!(
        seconds = format_args!("{:.1}", report.scanned_seconds),
        candidates = report.candidates,
        checked = report.checked,
        unchecked = report.unchecked,
        found = report.control_channels.len(),
        rejected = ?report.rejections,
        "scan done"
    );
    Ok(report)
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

/// The `p25 trunk` command line that decodes `site` from a capture
/// centred on `center`: `input_arguments` (how the scan's input was
/// opened, e.g. `--input <file>`), then the site's arguments, each word
/// quoted for a POSIX shell where it needs it.
pub fn trunk_command(
    site: &SiteSuggestion,
    center: Frequency,
    input_arguments: &[String],
) -> String {
    let words = std::iter::once("p25 trunk".to_string())
        .chain(input_arguments.iter().map(|word| shell_word(word)))
        .chain(site.trunk_arguments(center));
    words.collect::<Vec<_>>().join(" ")
}

/// `word` as one POSIX shell word: as it is when it holds only characters
/// no shell treats specially, else in single quotes.
fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=,+@%".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// A channel frequency in MHz as the table prints it: five decimals
/// hold any 6.25 kHz raster channel.
fn mhz(frequency: Frequency) -> String {
    format!("{:.5}", frequency.mhz())
}

/// Lower-case name of a receiver, as `--modulation` takes it.
fn modulation_name(modulation: Modulation) -> &'static str {
    match modulation {
        Modulation::C4fm => "c4fm",
        Modulation::Cqpsk => "cqpsk",
    }
}

/// Write `report` as a readable table: a summary line, one row per
/// control channel, then per site the channels it announces and the
/// suggested `p25 trunk` command (see [`trunk_command`]).
pub fn write_table(
    report: &FindReport,
    center: Frequency,
    input_arguments: &[String],
    out: &mut impl std::io::Write,
) -> std::io::Result<()> {
    let unchecked = match report.unchecked {
        0 => String::new(),
        unchecked => format!(", {unchecked} not checked"),
    };
    writeln!(
        out,
        "Scanned {:.1} s around {:.6} MHz: {} candidates, {} checked{unchecked}, \
         {} control channel(s) found.",
        report.scanned_seconds,
        center.mhz(),
        report.candidates,
        report.checked,
        report.control_channels.len()
    )?;
    if report.control_channels.is_empty() {
        return writeln!(out, "{}", empty_hint(report));
    }
    writeln!(out)?;
    writeln!(
        out,
        "{:<15}  {:<5}  {:<7}  {:<6}  {:>4}  {:>4}  {:<8}  {:>5}",
        "Frequency MHz", "NAC", "WACN", "System", "RFSS", "Site", "Receiver", "TSBKs"
    )?;
    for channel in &report.control_channels {
        let identity = &channel.identity;
        writeln!(
            out,
            "{:<15}  {:<5}  {:<7}  {:<6}  {:>4}  {:>4}  {:<8}  {:>5}",
            mhz(channel.frequency),
            identity.nac.to_string(),
            identity
                .wacn
                .map_or("-".to_string(), |wacn| wacn.to_string()),
            identity.site.system_id.to_string(),
            identity.site.rfss_id.to_string(),
            identity.site.site_id.to_string(),
            modulation_name(channel.receiver).to_uppercase(),
            channel.tsbks
        )?;
    }
    for site in &report.sites {
        write_site(site, center, input_arguments, out)?;
    }
    Ok(())
}

/// What to try when `report` found nothing.
fn empty_hint(report: &FindReport) -> &'static str {
    if report.unchecked > 0 {
        "The scan ended before every candidate was checked (the input ended, or it was \
         interrupted): give it more signal."
    } else {
        "A control channel may lie outside the band this capture covers, or be too weak: \
         check the centre frequency (-f) and sample rate (-s)."
    }
}

/// The table's lines for one site: the control channels it announces
/// that were not found, and the suggested command.
fn write_site(
    site: &SiteSuggestion,
    center: Frequency,
    input_arguments: &[String],
    out: &mut impl std::io::Write,
) -> std::io::Result<()> {
    let identity = &site.identity.site;
    writeln!(out)?;
    writeln!(
        out,
        "System {} RFSS {} site {}:",
        identity.system_id, identity.rfss_id, identity.site_id
    )?;
    if !site.announced.is_empty() {
        let list: Vec<String> = site.announced.iter().copied().map(mhz).collect();
        writeln!(
            out,
            "  other control channels it announces (announced, not found): {} MHz",
            list.join(", ")
        )?;
    }
    writeln!(out, "  {}", trunk_command(site, center, input_arguments))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::cqpsk_mod::cqpsk_modulate;
    use crate::p25::crc::crc16;
    use crate::p25::nid::NetworkId;
    use crate::p25::tsbk;
    use crate::p25::types::Dibit;

    // -- Synthetic signals ---------------------------------------------------

    /// Sample rate of the synthetic captures: usable to ±31.75 kHz.
    const RATE: u32 = 96_000;

    /// Centre of the synthetic captures, on the raster.
    const CENTER_HZ: u64 = 851_000_000;

    /// Samples per symbol at [`RATE`].
    const SAMPLES_PER_SYMBOL: usize = 20;

    /// A xorshift generator, so the tests are deterministic.
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        /// Uniform in (0, 1].
        fn uniform(&mut self) -> f64 {
            ((self.next() >> 11) + 1) as f64 / (1u64 << 53) as f64
        }
    }

    /// `length` samples of complex Gaussian noise of power `power`.
    fn noise(length: usize, power: f64, seed: u64) -> Vec<Complex<f32>> {
        let mut random = Random(seed);
        let sigma = (power / 2.0).sqrt();
        (0..length)
            .map(|_| {
                let radius = (-2.0 * random.uniform().ln()).sqrt() * sigma;
                let phase = std::f64::consts::TAU * random.uniform();
                Complex::new((radius * phase.cos()) as f32, (radius * phase.sin()) as f32)
            })
            .collect()
    }

    /// A CQPSK signal of random dibits, `length` samples at [`RATE`],
    /// `offset_hz` from the centre, at RMS amplitude `amplitude`.
    fn cqpsk_signal(length: usize, offset_hz: f64, amplitude: f32, seed: u64) -> Vec<Complex<f32>> {
        let mut random = Random(seed);
        let dibits: Vec<Dibit> = (0..length.div_ceil(SAMPLES_PER_SYMBOL))
            .map(|_| Dibit::new((random.next() & 0x03) as u8))
            .collect();
        let baseband = cqpsk_modulate(&dibits, SAMPLES_PER_SYMBOL, 0.2);
        let power = baseband.iter().map(|x| x.norm_sqr()).sum::<f32>() / baseband.len() as f32;
        shift(&baseband[..length], offset_hz, amplitude / power.sqrt())
    }

    /// `length` samples of a tone `offset_hz` from the centre.
    fn tone(length: usize, offset_hz: f64, amplitude: f32) -> Vec<Complex<f32>> {
        shift(&vec![Complex::new(1.0, 0.0); length], offset_hz, amplitude)
    }

    /// `baseband` moved `offset_hz` from the centre and scaled.
    fn shift(baseband: &[Complex<f32>], offset_hz: f64, amplitude: f32) -> Vec<Complex<f32>> {
        baseband
            .iter()
            .enumerate()
            .map(|(n, &sample)| {
                let phase = std::f64::consts::TAU * offset_hz * n as f64 / f64::from(RATE);
                sample * Complex::from_polar(amplitude, phase as f32)
            })
            .collect()
    }

    /// The sum of `signals`.
    fn sum(signals: &[Vec<Complex<f32>>]) -> Vec<Complex<f32>> {
        (0..signals[0].len())
            .map(|n| signals.iter().map(|signal| signal[n]).sum())
            .collect()
    }

    fn band() -> UsableBand {
        UsableBand::new(RATE, Passband::Flat)
    }

    fn center() -> Frequency {
        Frequency::from_hz(CENTER_HZ)
    }

    /// The screen's candidates for `samples`.
    fn screen(samples: &[Complex<f32>]) -> Vec<Candidate> {
        let mut screen = SpectrumScreen::new(RATE);
        for &sample in samples {
            screen.push(sample);
        }
        screen.spectrum().candidates(center(), &band())
    }

    /// One second of samples.
    const SECOND: usize = RATE as usize;

    // -- Screen --------------------------------------------------------------

    #[test]
    fn raster_channels_lie_on_the_raster_inside_the_band() {
        let channels = raster_channels(center(), &band());
        // ±31.75 kHz holds the channels from −31.25 to +31.25 kHz.
        assert_eq!(channels.len(), 11);
        assert_eq!(channels[0].hz(), CENTER_HZ - 31_250);
        assert_eq!(channels[10].hz(), CENTER_HZ + 31_250);
        assert!(channels.iter().all(|f| f.hz() % CHANNEL_RASTER_HZ == 0));
    }

    #[test]
    fn the_screen_finds_a_signal_on_its_raster_channel_and_nothing_else() {
        let signal = cqpsk_signal(SECOND, 12_500.0, 0.1, 1);
        let samples = sum(&[signal, noise(SECOND, 1e-4, 2)]);
        let candidates = screen(&samples);
        assert_eq!(candidates.len(), 1, "{candidates:?}");
        assert_eq!(candidates[0].frequency.hz(), CENTER_HZ + 12_500);
        assert_eq!(candidates[0].offset_hz, 12_500.0);
        // 0.01 against 1e-4 × 8/96 of noise in ±4 kHz: about 31 dB.
        assert!(
            (candidates[0].level_db - 30.8).abs() < 1.5,
            "{candidates:?}"
        );
    }

    #[test]
    fn the_screen_finds_nothing_in_noise_or_silence() {
        assert!(screen(&noise(SECOND, 1e-4, 3)).is_empty());
        assert!(screen(&vec![Complex::default(); SECOND]).is_empty());
    }

    #[test]
    fn the_screen_orders_candidates_and_skips_channels_outside_the_band() {
        // About 11 dB over the floor in ±4 kHz.
        let weak = cqpsk_signal(SECOND, -12_500.0, 0.01, 4);
        let strong = cqpsk_signal(SECOND, 25_000.0, 0.1, 5);
        // 37.5 kHz is past the usable band's ±31.75 kHz.
        let outside = tone(SECOND, 37_500.0, 0.1);
        let samples = sum(&[weak, strong, outside, noise(SECOND, 1e-4, 6)]);
        let frequencies: Vec<u64> = screen(&samples).iter().map(|c| c.frequency.hz()).collect();
        assert_eq!(frequencies, [CENTER_HZ + 25_000, CENTER_HZ - 12_500]);
    }

    #[test]
    fn the_screen_ignores_a_signal_below_the_threshold() {
        // About 3 dB over the floor in ±4 kHz: under the 6 dB threshold.
        let faint = cqpsk_signal(SECOND, 0.0, 0.0025, 7);
        assert!(screen(&sum(&[faint, noise(SECOND, 1e-4, 8)])).is_empty());
    }

    #[test]
    fn the_screen_leaves_out_the_receivers_dc() {
        // A DC offset 30 dB over the noise in ±4 kHz, as LO leakage
        // gives: the channelizer removes it, so it is no candidate.
        let dc = vec![Complex::new(0.03, -0.02); SECOND];
        assert!(screen(&sum(&[dc.clone(), noise(SECOND, 1e-4, 10)])).is_empty());
        // A channel on the centre is still found under it.
        let signal = cqpsk_signal(SECOND, 0.0, 0.1, 11);
        let candidates = screen(&sum(&[dc, signal, noise(SECOND, 1e-4, 12)]));
        let frequencies: Vec<u64> = candidates.iter().map(|c| c.frequency.hz()).collect();
        assert_eq!(frequencies, [CENTER_HZ]);
    }

    #[test]
    fn a_weak_channel_12_5_khz_from_a_strong_one_is_a_candidate() {
        // A full raised cosine pulse (α = 1, ±4.8 kHz wide), like the
        // wide pulse SRRCS measures (#164), 15 dB under its neighbour.
        let wide = |offset_hz: f64, amplitude: f32, seed: u64| {
            let mut random = Random(seed);
            let dibits: Vec<Dibit> = (0..SECOND.div_ceil(SAMPLES_PER_SYMBOL))
                .map(|_| Dibit::new((random.next() & 0x03) as u8))
                .collect();
            let baseband = cqpsk_modulate(&dibits, SAMPLES_PER_SYMBOL, 1.0);
            let power = baseband.iter().map(|x| x.norm_sqr()).sum::<f32>() / baseband.len() as f32;
            shift(&baseband[..SECOND], offset_hz, amplitude / power.sqrt())
        };
        let strong = wide(12_500.0, 0.1, 13);
        let weak = wide(0.0, 0.1 / 10f32.powf(0.75), 14);
        let candidates = screen(&sum(&[strong, weak, noise(SECOND, 1e-6, 15)]));
        let frequencies: Vec<u64> = candidates.iter().map(|c| c.frequency.hz()).collect();
        assert_eq!(frequencies, [CENTER_HZ + 12_500, CENTER_HZ]);
    }

    // -- Evidence and the verdict ---------------------------------------------

    /// Synthetic system: NAC, WACN, system, RFSS and site.
    const NAC: u16 = 0x293;
    const WACN: u32 = 0xABCDE;
    const SYSTEM: u16 = 0x123;
    const RFSS: u8 = 2;
    const SITE: u8 = 7;

    /// Channel numbers of identifier 0 (base 851.00625 MHz, 6.25 kHz
    /// spacing): 852.35, 853.1875 and 853.875 MHz.
    const CHANNEL_852_35: u16 = 215;
    const CHANNEL_853_1875: u16 = 349;
    const CHANNEL_853_875: u16 = 459;

    /// A CRC-valid standard TSBK (last block) with `opcode` and
    /// `arguments`, parsed.
    fn tsbk(opcode: u8, arguments: [u8; 8]) -> Tsbk {
        let mut bytes = [0u8; 12];
        bytes[0] = 0x80 | opcode;
        bytes[2..10].copy_from_slice(&arguments);
        let crc = crc16(&bytes[..10]);
        bytes[10..].copy_from_slice(&crc.to_be_bytes());
        tsbk::parse(&bytes).unwrap()
    }

    /// IDEN_UP for identifier 0: 851.00625 MHz base, 6.25 kHz spacing.
    fn iden_up() -> Tsbk {
        let bandwidth: u64 = 12_500 / 125;
        let transmit_offset: u64 = 45_000_000 / 250_000;
        let spacing: u64 = 6_250 / 125;
        let base: u64 = 851_006_250 / 5;
        let fields = (bandwidth << 51) | (transmit_offset << 42) | (spacing << 32) | base;
        tsbk(0x3D, fields.to_be_bytes())
    }

    /// RFSS_STS_BCST for `system`, `rfss` and `site` on `channel`.
    fn rfss_status(system: u16, rfss: u8, site: u8, channel: u16) -> Tsbk {
        let [system_high, system_low] = system.to_be_bytes();
        let [channel_high, channel_low] = channel.to_be_bytes();
        tsbk(
            0x3A,
            [
                0,
                0x30 | system_high,
                system_low,
                rfss,
                site,
                channel_high,
                channel_low,
                0x70,
            ],
        )
    }

    /// NET_STS_BCST for `wacn` and `system`.
    fn network_status(wacn: u32, system: u16) -> Tsbk {
        let [_, wacn_high, wacn_mid, wacn_low] = (wacn << 4).to_be_bytes();
        let [system_high, system_low] = system.to_be_bytes();
        tsbk(
            0x3B,
            [
                0,
                wacn_high,
                wacn_mid,
                wacn_low | system_high,
                system_low,
                0,
                215,
                0x70,
            ],
        )
    }

    /// SCCB for `rfss` and `site` announcing two channels.
    fn sccb(rfss: u8, site: u8, first: u16, second: u16) -> Tsbk {
        let [first_high, first_low] = first.to_be_bytes();
        let [second_high, second_low] = second.to_be_bytes();
        tsbk(
            0x39,
            [
                rfss,
                site,
                first_high,
                first_low,
                0x70,
                second_high,
                second_low,
                0x70,
            ],
        )
    }

    fn nid(data_unit: DataUnit, integrity_ok: bool) -> ReceiverEvent {
        ReceiverEvent::Nid(NetworkId {
            access_code: Nac::new(NAC),
            data_unit,
            integrity_ok,
        })
    }

    /// Evidence of `tsdus` TSDUs, each with one of `messages` in turn.
    fn evidence_of(tsdus: usize, messages: &[Tsbk]) -> Evidence {
        let mut evidence = Evidence::default();
        for index in 0..tsdus {
            evidence.record(&nid(DataUnit::TrunkingSignaling, true));
            evidence.record(&ReceiverEvent::Tsbk(
                messages[index % messages.len()].clone(),
            ));
        }
        evidence
    }

    /// A control channel: identifiers, its site, its network and an SCCB.
    fn control_channel_messages() -> Vec<Tsbk> {
        vec![
            iden_up(),
            rfss_status(SYSTEM, RFSS, SITE, CHANNEL_852_35),
            network_status(WACN, SYSTEM),
            sccb(RFSS, SITE, CHANNEL_853_1875, CHANNEL_853_875),
        ]
    }

    fn site() -> SiteIdentity {
        SiteIdentity {
            system_id: SystemId::new(SYSTEM),
            rfss_id: RfssId::new(RFSS),
            site_id: SiteId::new(SITE),
        }
    }

    fn identity() -> SystemIdentity {
        SystemIdentity {
            nac: Nac::new(NAC),
            wacn: Some(Wacn::new(WACN)),
            site: site(),
        }
    }

    #[test]
    fn a_control_channel_is_judged_one_with_its_identity() {
        let evidence = evidence_of(40, &control_channel_messages());
        assert_eq!(evidence.tsbks, 40);
        assert_eq!(evidence.control_nids, 40);
        assert_eq!(judge(&evidence), Ok(identity()));
    }

    #[test]
    fn a_control_channel_without_net_sts_bcst_has_no_wacn() {
        let messages = [iden_up(), rfss_status(SYSTEM, RFSS, SITE, CHANNEL_852_35)];
        let found = judge(&evidence_of(40, &messages)).unwrap();
        assert_eq!(found.wacn, None);
        assert_eq!(found.site, site());
    }

    #[test]
    fn a_voice_channel_is_not_a_control_channel() {
        let mut evidence = Evidence::default();
        for _ in 0..50 {
            evidence.record(&nid(DataUnit::VoiceLcFrameGroup, true));
            evidence.record(&nid(DataUnit::VoiceCcFrameGroup, true));
        }
        evidence.record(&nid(DataUnit::VoiceLcTerminator, true));
        assert_eq!(judge(&evidence), Err(Rejection::TooFewTsbks { tsbks: 0 }));
    }

    #[test]
    fn tsbks_among_mostly_voice_data_units_are_not_a_control_channel() {
        // Enough TSBKs, but a voice channel's LDUs dominate.
        let mut evidence = evidence_of(MIN_CONTROL_TSBKS as usize, &control_channel_messages());
        for _ in 0..MIN_CONTROL_TSBKS {
            evidence.record(&nid(DataUnit::VoiceLcFrameGroup, true));
        }
        let control_nids = MIN_CONTROL_TSBKS;
        assert_eq!(
            judge(&evidence),
            Err(Rejection::ControlNotDominant {
                control_nids,
                nids: 2 * control_nids,
            })
        );
        evidence.record(&nid(DataUnit::TrunkingSignaling, true));
        assert!(judge(&evidence).is_ok());
    }

    #[test]
    fn pdus_count_as_control_channel_data_units() {
        // Multiple block messages (PDUs) are control channel traffic too
        // (AABB-B §4.2): TSDUs and PDUs together outweigh the voice.
        let mut evidence = evidence_of(MIN_CONTROL_TSBKS as usize, &control_channel_messages());
        for _ in 0..MIN_CONTROL_TSBKS {
            evidence.record(&nid(DataUnit::DataPacket, true));
            evidence.record(&nid(DataUnit::VoiceLcFrameGroup, true));
        }
        assert_eq!(evidence.control_nids, 2 * MIN_CONTROL_TSBKS);
        assert_eq!(judge(&evidence), Ok(identity()));
    }

    #[test]
    fn too_few_tsbks_are_not_a_control_channel() {
        let evidence = evidence_of(MIN_CONTROL_TSBKS as usize - 1, &control_channel_messages());
        assert_eq!(
            judge(&evidence),
            Err(Rejection::TooFewTsbks {
                tsbks: MIN_CONTROL_TSBKS - 1
            })
        );
    }

    #[test]
    fn nids_that_did_not_decode_are_not_counted() {
        let mut evidence = Evidence::default();
        evidence.record(&nid(DataUnit::TrunkingSignaling, false));
        evidence.record(&nid(DataUnit::VoiceLcFrameGroup, false));
        assert_eq!((evidence.nids, evidence.control_nids), (0, 0));
    }

    #[test]
    fn a_channel_without_rfss_sts_bcst_has_no_site() {
        let messages = [iden_up(), network_status(WACN, SYSTEM)];
        assert_eq!(
            judge(&evidence_of(40, &messages)),
            Err(Rejection::NoSiteIdentity)
        );
    }

    #[test]
    fn conflicting_identities_are_rejected() {
        let two_sites = [
            rfss_status(SYSTEM, RFSS, SITE, CHANNEL_852_35),
            rfss_status(SYSTEM, RFSS, SITE + 1, CHANNEL_852_35),
        ];
        assert_eq!(
            judge(&evidence_of(40, &two_sites)),
            Err(Rejection::ConflictingIdentity)
        );
        let other_system = [
            rfss_status(SYSTEM, RFSS, SITE, CHANNEL_852_35),
            network_status(WACN, SYSTEM + 1),
        ];
        assert_eq!(
            judge(&evidence_of(40, &other_system)),
            Err(Rejection::ConflictingIdentity)
        );
        let two_networks = [
            rfss_status(SYSTEM, RFSS, SITE, CHANNEL_852_35),
            network_status(WACN, SYSTEM),
            network_status(WACN + 1, SYSTEM),
        ];
        assert_eq!(
            judge(&evidence_of(40, &two_networks)),
            Err(Rejection::ConflictingIdentity)
        );
    }

    #[test]
    fn the_site_announces_its_rfss_and_sccb_channels_only() {
        let mut messages = control_channel_messages();
        // Another site's SCCB, and a channel of an identifier never sent.
        messages.push(sccb(RFSS, SITE + 1, 100, 101));
        messages.push(sccb(RFSS, SITE, 0x5001, 0));
        let evidence = evidence_of(40, &messages);
        let announced: Vec<u64> = evidence.announced(&site()).iter().map(|f| f.hz()).collect();
        assert_eq!(announced, [852_350_000, 853_187_500, 853_875_000]);
    }

    #[test]
    fn the_chain_with_more_tsbks_is_reported_beyond_the_margin() {
        assert_eq!(best_chain(&[158, 159]), 0, "a tie goes to CQPSK");
        assert_eq!(best_chain(&[156, 159]), 0, "within one TSDU is a tie");
        assert_eq!(best_chain(&[156, 160]), 1);
        assert_eq!(best_chain(&[0, 30]), 1);
        assert_eq!(best_chain(&[30, 0]), 0);
    }

    /// The site's own control channel (its RFSS_STS_BCST) in hertz.
    const OWN_HZ: u64 = 852_350_000;

    /// The verdict on [`control_channel_messages`] heard on the raster
    /// channel `listened_hz` with the carrier `carrier_offset_hz` off it.
    fn verdict(
        listened_hz: u64,
        carrier_offset_hz: Option<f64>,
    ) -> Result<FoundControlChannel, Rejection> {
        let evidence = evidence_of(40, &control_channel_messages());
        let listened = Frequency::from_hz(listened_hz);
        conclude(listened, Modulation::Cqpsk, &evidence, carrier_offset_hz)
    }

    #[test]
    fn a_carrier_off_the_channel_listened_to_is_rejected() {
        // The AFC pulled in a carrier 4 kHz away: nearer the next raster
        // channel, where it belongs.
        assert_eq!(
            verdict(OWN_HZ, Some(4_000.4)).map(|found| found.frequency),
            Err(Rejection::OffChannel {
                carrier_offset_hz: 4_000
            })
        );
        assert_eq!(
            verdict(OWN_HZ, Some(-3_200.0)).map(|found| found.frequency),
            Err(Rejection::OffChannel {
                carrier_offset_hz: -3_200
            })
        );
        assert!(verdict(OWN_HZ, Some(MAX_CARRIER_OFFSET_HZ)).is_ok());
        assert!(
            verdict(OWN_HZ, None).is_ok(),
            "never settled: not judged on it"
        );
    }

    #[test]
    fn a_channel_heard_off_its_frequency_is_reported_on_the_one_its_site_names() {
        // A radio 10 kHz high hears 852.35 MHz at 852.36, listens on the
        // 852.3625 raster point and settles 2.5 kHz under it.
        let found = verdict(OWN_HZ + 12_500, Some(-2_500.0)).unwrap();
        assert_eq!(found.frequency.hz(), OWN_HZ);
        let announced: Vec<u64> = found.announced.iter().map(|f| f.hz()).collect();
        assert_eq!(announced, [853_187_500, 853_875_000], "not its own channel");
        // Heard on the channel it names: nothing to resolve.
        assert_eq!(verdict(OWN_HZ, Some(150.0)).unwrap().frequency.hz(), OWN_HZ);
    }

    #[test]
    fn a_site_channel_too_far_from_where_it_was_heard_is_not_taken() {
        // Another channel than the one the site names, 50 kHz away: the
        // raster channel listened to is reported.
        let listened = OWN_HZ + 50_000;
        let found = verdict(listened, Some(0.0)).unwrap();
        assert_eq!(found.frequency.hz(), listened);
        let announced: Vec<u64> = found.announced.iter().map(|f| f.hz()).collect();
        assert_eq!(announced, [OWN_HZ, 853_187_500, 853_875_000]);
        // Within MAX_LO_ERROR_HZ, the nearest of several is taken.
        let own = [
            Frequency::from_hz(OWN_HZ),
            Frequency::from_hz(OWN_HZ + 25_000),
        ];
        let near = site_channel_near(OWN_HZ as f64 + 15_000.0, &own);
        assert_eq!(near, Some(Frequency::from_hz(OWN_HZ + 25_000)));
        assert_eq!(site_channel_near(OWN_HZ as f64 + 25_001.0, &own[..1]), None);
    }

    // -- The report ------------------------------------------------------------

    fn found(hz: u64, tsbks: u32, announced: &[u64]) -> FoundControlChannel {
        FoundControlChannel {
            frequency: Frequency::from_hz(hz),
            identity: identity(),
            receiver: Modulation::Cqpsk,
            tsbks,
            announced: announced.iter().map(|&hz| Frequency::from_hz(hz)).collect(),
        }
    }

    #[test]
    fn a_site_heard_on_the_neighbouring_raster_channel_is_kept_once() {
        let mut other_site = found(CENTER_HZ + 6_250, 150, &[]);
        other_site.identity.site.site_id = SiteId::new(SITE + 1);
        let kept = drop_adjacent_duplicates(vec![
            found(CENTER_HZ + 6_250, 140, &[]),
            found(CENTER_HZ, 158, &[]),
            found(CENTER_HZ - 12_500, 120, &[]),
            found(CENTER_HZ + 25_000, 100, &[]),
            other_site,
        ]);
        let kept: Vec<(u64, u32)> = kept.iter().map(|c| (c.frequency.hz(), c.tsbks)).collect();
        assert_eq!(
            kept,
            [
                (CENTER_HZ, 158),
                (CENTER_HZ + 6_250, 150),
                (CENTER_HZ + 25_000, 100)
            ]
        );
    }

    #[test]
    fn a_duplicate_that_missed_net_sts_bcst_is_still_the_same_site() {
        // The phantom on the next raster channel decoded no NET_STS_BCST.
        let mut phantom = found(CENTER_HZ + 6_250, 25, &[]);
        phantom.identity.wacn = None;
        // A channel of the same site elsewhere, also without a WACN.
        let mut other = found(CENTER_HZ + 25_000, 30, &[]);
        other.identity.wacn = None;
        let mut channels = vec![found(CENTER_HZ, 158, &[]), phantom, other];
        fill_missing_wacns(&mut channels);
        assert!(channels.iter().all(|c| c.identity == identity()));
        let kept = drop_adjacent_duplicates(channels);
        let kept: Vec<u64> = kept.iter().map(|c| c.frequency.hz()).collect();
        assert_eq!(kept, [CENTER_HZ, CENTER_HZ + 25_000]);
    }

    #[test]
    fn a_missing_wacn_is_not_filled_when_the_site_names_two() {
        let mut second = found(CENTER_HZ + 25_000, 100, &[]);
        second.identity.wacn = Some(Wacn::new(WACN + 1));
        let mut unknown = found(CENTER_HZ - 25_000, 100, &[]);
        unknown.identity.wacn = None;
        // Another NAC's channel lends nothing either.
        let mut other_nac = found(CENTER_HZ - 12_500, 100, &[]);
        other_nac.identity.nac = Nac::new(NAC + 1);
        other_nac.identity.wacn = None;
        let mut channels = vec![found(CENTER_HZ, 100, &[]), second, unknown, other_nac];
        fill_missing_wacns(&mut channels);
        assert_eq!(channels[2].identity.wacn, None);
        assert_eq!(channels[3].identity.wacn, None);
    }

    #[test]
    fn one_suggestion_per_site_lists_found_then_announced_channels_in_band() {
        let mut other = found(CENTER_HZ - 25_000, 10, &[]);
        other.identity.site.site_id = SiteId::new(SITE + 1);
        other.receiver = Modulation::C4fm;
        let channels = [
            found(
                CENTER_HZ - 12_500,
                100,
                &[CENTER_HZ + 12_500, CENTER_HZ + 500_000],
            ),
            other,
            found(
                CENTER_HZ + 25_000,
                150,
                &[CENTER_HZ - 12_500, CENTER_HZ + 18_750],
            ),
        ];
        let sites = site_suggestions(&channels, center(), &band());
        assert_eq!(sites.len(), 2);
        let frequencies: Vec<u64> = sites[0].frequencies.iter().map(|f| f.hz()).collect();
        // Found, most TSBKs first; then announced inside ±31.75 kHz.
        assert_eq!(
            frequencies,
            [
                CENTER_HZ + 25_000,
                CENTER_HZ - 12_500,
                CENTER_HZ + 12_500,
                CENTER_HZ + 18_750
            ]
        );
        // Announced and not found, in the band or not.
        let announced: Vec<u64> = sites[0].announced.iter().map(|f| f.hz()).collect();
        assert_eq!(
            announced,
            [CENTER_HZ + 12_500, CENTER_HZ + 18_750, CENTER_HZ + 500_000]
        );
        assert_eq!(
            sites[1].trunk_arguments(center()),
            [
                "-f",
                "851000000",
                "--frequency",
                "850975000",
                "--modulation",
                "c4fm"
            ]
        );
    }

    #[test]
    fn the_trunk_command_quotes_what_a_shell_would_split() {
        let site = SiteSuggestion {
            identity: identity(),
            receiver: Modulation::Cqpsk,
            frequencies: vec![Frequency::from_hz(852_350_000)],
            announced: Vec::new(),
        };
        let input = ["--input".to_string(), "my capture's.wav".to_string()];
        assert_eq!(
            trunk_command(&site, center(), &input),
            r"p25 trunk --input 'my capture'\''s.wav' -f 851000000 --frequency 852350000"
        );
        let device = ["--device".to_string(), "driver=rtlsdr,serial=1".to_string()];
        assert_eq!(
            trunk_command(&site, center(), &device),
            "p25 trunk --device driver=rtlsdr,serial=1 -f 851000000 --frequency 852350000"
        );
    }

    #[test]
    fn the_table_lists_each_channel_and_its_site() {
        let channels = vec![found(852_350_000, 157, &[853_187_500, 853_875_000])];
        let report = FindReport {
            sites: site_suggestions(&channels, Frequency::from_hz(852_350_000), &band()),
            control_channels: channels,
            candidates: 4,
            checked: 4,
            scanned_seconds: 10.0,
            ..FindReport::default()
        };
        let mut out = Vec::new();
        let input = ["--input".to_string(), "cc.iq".to_string()];
        write_table(&report, Frequency::from_hz(852_350_000), &input, &mut out).unwrap();
        let table = String::from_utf8(out).unwrap();
        assert!(
            table.starts_with(
                "Scanned 10.0 s around 852.350000 MHz: 4 candidates, 4 checked, \
                 1 control channel(s) found.\n"
            ),
            "{table}"
        );
        assert!(
            table.contains(
                "Frequency MHz    NAC    WACN     System  RFSS  Site  Receiver  TSBKs\n\
                 852.35000        0x293  0xABCDE  0x123      2     7  CQPSK       157\n"
            ),
            "{table}"
        );
        assert!(table.contains("System 0x123 RFSS 2 site 7:"), "{table}");
        assert!(
            table.contains("(announced, not found): 853.18750, 853.87500 MHz"),
            "{table}"
        );
        assert!(
            table.contains("p25 trunk --input cc.iq -f 852350000 --frequency 852350000\n"),
            "{table}"
        );
    }

    #[test]
    fn an_empty_report_is_the_summary_and_a_hint() {
        let report = FindReport {
            candidates: 2,
            checked: 2,
            scanned_seconds: 10.0,
            ..FindReport::default()
        };
        let mut out = Vec::new();
        write_table(&report, center(), &[], &mut out).unwrap();
        let table = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(
            lines[0],
            "Scanned 10.0 s around 851.000000 MHz: 2 candidates, 2 checked, 0 control channel(s) found."
        );
        assert_eq!(lines.len(), 2, "{table}");
        assert!(
            lines[1].contains("-f") && lines[1].contains("-s"),
            "{table}"
        );

        // Cut short: the summary counts what was not checked, and the
        // hint says so.
        let cut_short = FindReport {
            candidates: 4,
            unchecked: 4,
            scanned_seconds: 1.5,
            ..FindReport::default()
        };
        let mut out = Vec::new();
        write_table(&cut_short, center(), &[], &mut out).unwrap();
        let table = String::from_utf8(out).unwrap();
        assert!(
            table.starts_with(
                "Scanned 1.5 s around 851.000000 MHz: 4 candidates, 0 checked, 4 not checked, \
                 0 control channel(s) found.\n"
            ),
            "{table}"
        );
        assert!(
            table.contains("before every candidate was checked"),
            "{table}"
        );
    }

    // -- The scan ---
    fn config(sample_rate: u32) -> FindConfig {
        FindConfig {
            sample_rate,
            center_frequency: center(),
            passband: Passband::Flat,
        }
    }

    #[test]
    fn a_centre_below_the_band_is_refused() {
        let mut low = config(RATE);
        low.center_frequency = Frequency::from_hz(10_000);
        let error = Scan::new(low, 1).err().unwrap();
        assert!(
            matches!(error, FindError::CenterTooLow { center_hz: 10_000 }),
            "{error}"
        );
    }

    /// Three carriers with no P25 on them (none on 0 Hz, which the
    /// screen leaves to the DC blocker), `seconds` long.
    fn three_carriers(seconds: f64) -> (Vec<Complex<f32>>, FindConfig) {
        let length = (seconds * f64::from(RATE)) as usize;
        let mut samples = noise(length, 1e-4, 9);
        for (index, offset_hz) in [-25_000.0, -12_500.0, 12_500.0].into_iter().enumerate() {
            let amplitude = 0.05 * (index + 1) as f32;
            for (n, sample) in samples.iter_mut().enumerate() {
                let phase = std::f64::consts::TAU * offset_hz * n as f64 / f64::from(RATE);
                *sample += Complex::from_polar(amplitude, phase as f32);
            }
        }
        (samples, config(RATE))
    }

    #[test]
    fn candidates_wait_for_a_slot_and_a_scan_cut_short_counts_them_unchecked() {
        // One slot: each carrier gives up after FIRST_TSBK_SECONDS. In
        // four seconds the first is checked (1 to 3 s), the second is cut
        // short a second into its listen, and the third never starts.
        let (samples, config) = three_carriers(4.0);
        let running = AtomicBool::new(true);
        let report = scan(samples.into_iter(), config, 1, &running).unwrap();
        assert_eq!(report.candidates, 3);
        assert_eq!((report.checked, report.unchecked), (1, 2));
        assert_eq!(report.rejections.get("too few TSBKs"), Some(&1));
        assert!(report.control_channels.is_empty());
        assert!((report.scanned_seconds - 4.0).abs() < 1e-9);
    }

    #[test]
    fn a_scan_ends_once_every_candidate_is_judged() {
        // Three listens of FIRST_TSBK_SECONDS after the screen: about 7 s
        // of the 12 given.
        let (samples, config) = three_carriers(12.0);
        let running = AtomicBool::new(true);
        let report = scan(samples.into_iter(), config, 1, &running).unwrap();
        assert_eq!((report.checked, report.unchecked), (3, 0));
        let expected = SCREEN_SECONDS + 3.0 * FIRST_TSBK_SECONDS;
        assert!(
            (report.scanned_seconds - expected).abs() < 0.1,
            "{}",
            report.scanned_seconds
        );
    }

    #[test]
    fn an_interrupted_scan_reports_what_it_has() {
        let (samples, config) = three_carriers(4.0);
        let running = AtomicBool::new(false);
        let report = scan(samples.into_iter(), config, 1, &running).unwrap();
        assert_eq!(report.scanned_seconds, 0.0);
        assert_eq!((report.candidates, report.checked), (0, 0));
    }
}
