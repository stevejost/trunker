//! `p25 find` (#134): find the P25 control channels in a capture or a
//! live band without knowing their frequencies.
//!
//! A scan has three steps:
//!
//! 1. **Screen.** The first [`SCREEN_SECONDS`] of signal are averaged into
//!    a power spectrum. Every channel on the [`CHANNEL_RASTER_HZ`] raster
//!    inside the usable band (the band the channel manager decodes in,
//!    #168) whose power stands [`SCREEN_THRESHOLD_DB`] over the noise floor
//!    and over both raster neighbours is a candidate, strongest first.
//! 2. **Listen.** Each candidate gets a tap of the channelizer `p25 trunk`
//!    uses and two control channel pipelines, CQPSK and C4FM, for
//!    [`LISTEN_SECONDS`], or until [`FIRST_TSBK_SECONDS`] pass without a
//!    CRC-valid TSBK on either. At most [`MAX_ACTIVE_CANDIDATES`] listen at
//!    once; the rest wait for a free slot, and any still waiting when the
//!    scan ends are logged as not checked.
//! 3. **Judge.** A candidate is a control channel only if one pipeline
//!    decoded at least [`MIN_CONTROL_TSBKS`] CRC-valid TSBKs, most of its
//!    data units were TSDUs (a voice channel sends LDUs, not a continuous
//!    TSBK stream), and its RFSS_STS_BCST and NET_STS_BCST name one site.
//!    A wrong "found" is worse than a miss, so anything less is rejected.
//!    A dedicated control channel sends TSDUs back to back (AABB-B §5);
//!    a voice channel sends none.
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
use crate::sdr::passband::{Passband, UsableBand};

/// Seconds of signal the energy screen averages before any candidate is
/// decoded. A control channel transmits continuously, so one second
/// finds it; the screen costs one FFT per frame.
pub const SCREEN_SECONDS: f64 = 1.0;

/// Widest bin of the screen's FFT, in hertz: a channel's ±4 kHz then
/// spans at least eight bins.
const SCREEN_MAX_BIN_HZ: f64 = 1_000.0;

/// Channel raster, in hertz: channel centres are whole multiples of it.
/// The 800 MHz identifiers SRRCS announces have a 6.25 kHz spacing from
/// a base of 851.00625 MHz (IDEN_UP, AABC-E §6.2.9), so every channel is
/// on it; a 12.5 kHz channelization (CAAB-C §3.2.8) sits on every other
/// raster point.
pub const CHANNEL_RASTER_HZ: u64 = 6_250;

/// Half the band a channel's power is measured over, in hertz: the
/// receive filter is flat to 4 kHz (#164), and the P25 signal falls off
/// beyond it.
const CHANNEL_POWER_HALF_WIDTH_HZ: f64 = 4_000.0;

/// How far a channel's power must stand over the noise floor to be a
/// candidate, in dB (signal plus noise over noise in the ±4 kHz band:
/// about 5 dB of SNR, below what the receivers decode reliably).
const SCREEN_THRESHOLD_DB: f64 = 6.0;

/// Most candidates listened to at once: each costs a channelizer tap and
/// two pipelines at the 24 kHz IF.
pub const MAX_ACTIVE_CANDIDATES: usize = 24;

/// Seconds a candidate is listened to. A control channel sends about 40
/// TSBKs a second; on the recordings each repeated RFSS_STS_BCST and
/// NET_STS_BCST every 0.2 to 0.7 s, so four seconds carry its identity
/// several times over.
pub const LISTEN_SECONDS: f64 = 4.0;

/// Seconds after which a candidate with no CRC-valid TSBK on either
/// pipeline gives up its slot: a cold control channel decodes its first
/// TSBK in about 0.2 s, and the pipeline's sync timeout (1 s) has retried
/// acquisition once by then.
pub const FIRST_TSBK_SECONDS: f64 = 2.0;

/// Fewest CRC-valid TSBKs (CRC-16, AABB-B §5.1) a pipeline must decode in
/// its listen for the channel to count as a control channel: half a
/// second of a control channel, and far more than a voice channel sends.
pub const MIN_CONTROL_TSBKS: u32 = 20;

/// Share of a candidate's decoded data units that its TSDUs (DUID $7,
/// BAAA-B §7.5.1, Table 18) must exceed: they must be the dominant DUID. A voice channel's are LDUs, HDUs and terminators. On
/// the recordings every control channel's share was 100% and every voice
/// channel's 0%.
const MIN_TSDU_SHARE: f64 = 0.5;

/// Seconds of signal scanned when the caller gives none: the screen and
/// two rounds of listening.
pub const DEFAULT_SCAN_SECONDS: f64 = 10.0;

/// Shortest scan, in seconds: the screen and one full listen.
pub const MIN_SCAN_SECONDS: f64 = SCREEN_SECONDS + LISTEN_SECONDS;

/// The two receive chains every candidate is listened to with. On a tie
/// in TSBKs (see [`CHAIN_TSBK_MARGIN`]) the first wins: CQPSK, whose
/// receiver also decodes C4FM transmitters (BAAA-B §8.1: one receiver is
/// compatible with both).
const CHAINS: [Modulation; 2] = [Modulation::Cqpsk, Modulation::C4fm];

/// TSBKs by which a later chain of [`CHAINS`] must beat an earlier one to
/// be reported instead: one TSDU's worth (a TSDU carries one to three
/// TSBKs, AABB-B §5, Figure 5-2). On a clean channel both chains decode nearly
/// every TSBK, and the two counts differ by when each acquired: on the
/// first 10 s of RUSH the SRRCS control channel gave 158 CQPSK and 159
/// C4FM, and two other sites tied.
const CHAIN_TSBK_MARGIN: u32 = 3;

/// Errors from setting up a scan.
#[derive(Debug, thiserror::Error)]
pub enum FindError {
    /// The scan is shorter than [`MIN_SCAN_SECONDS`].
    #[error("a scan of {seconds} s is too short: find needs at least {minimum} s")]
    ScanTooShort {
        /// Requested scan length in seconds.
        seconds: f64,
        /// Shortest scan in seconds.
        minimum: f64,
    },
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
    /// Seconds of signal to scan, at least [`MIN_SCAN_SECONDS`].
    pub scan_seconds: f64,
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
pub struct Candidate {
    /// Channel centre, on the raster.
    pub frequency: Frequency,
    /// Offset of the channel from the capture's centre, in hertz.
    pub offset_hz: f64,
    /// Power over ±4 kHz above the noise floor, in dB.
    pub level_db: f64,
}

/// The averaged power spectrum of the screen.
#[derive(Debug, Clone)]
pub struct Spectrum {
    /// Mean power per bin in FFT order: bin k is k·`bin_hz` hertz from
    /// the centre for k < N/2, (k − N)·`bin_hz` above that.
    power: Vec<f64>,
    /// Bin spacing in hertz.
    bin_hz: f64,
}

impl Spectrum {
    /// The bin nearest `offset_hz`.
    fn bin(&self, offset_hz: f64) -> usize {
        let bins = self.power.len() as i64;
        ((offset_hz / self.bin_hz).round() as i64).rem_euclid(bins) as usize
    }

    /// Mean power of the bins within `half_width_hz` of `offset_hz`.
    fn band_power(&self, offset_hz: f64, half_width_hz: f64) -> f64 {
        let half_bins = (half_width_hz / self.bin_hz).floor() as i64;
        let centre = (offset_hz / self.bin_hz).round() as i64;
        let bins = self.power.len() as i64;
        let total: f64 = (centre - half_bins..=centre + half_bins)
            .map(|k| self.power[k.rem_euclid(bins) as usize])
            .sum();
        total / (2 * half_bins + 1) as f64
    }

    /// Median bin power inside `band`: the noise floor, as long as
    /// signals fill less than half the band. A band fuller than that
    /// raises the floor, which costs candidates, never adds them.
    fn noise_floor(&self, band: &UsableBand) -> f64 {
        let edge_hz = band.max_offset_hz() + CHANNEL_POWER_HALF_WIDTH_HZ;
        let half_bins = (edge_hz / self.bin_hz).floor() as i64;
        let mut inside: Vec<f64> = (-half_bins..=half_bins)
            .map(|k| self.power[self.bin(k as f64 * self.bin_hz)])
            .collect();
        let middle = inside.len() / 2;
        let (_, median, _) = inside.select_nth_unstable_by(middle, f64::total_cmp);
        median.max(f64::MIN_POSITIVE)
    }

    /// The candidate channels of a capture centred on `center` with
    /// usable `band`, strongest first (see the module docs).
    pub fn candidates(&self, center: Frequency, band: &UsableBand) -> Vec<Candidate> {
        let floor = self.noise_floor(band);
        let level_db = |offset_hz: f64| {
            let power = self.band_power(offset_hz, CHANNEL_POWER_HALF_WIDTH_HZ);
            10.0 * (power / floor).log10()
        };
        let mut candidates: Vec<Candidate> = raster_channels(center, band)
            .into_iter()
            .filter_map(|frequency| {
                let offset_hz = frequency.hz() as f64 - center.hz() as f64;
                let level = level_db(offset_hz);
                let raster = CHANNEL_RASTER_HZ as f64;
                let peak =
                    level >= level_db(offset_hz - raster) && level > level_db(offset_hz + raster);
                (level >= SCREEN_THRESHOLD_DB && peak).then_some(Candidate {
                    frequency,
                    offset_hz,
                    level_db: level,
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
pub struct SpectrumScreen {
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
    pub fn new(sample_rate: u32) -> Self {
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
    pub fn push(&mut self, sample: Complex<f32>) {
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
    pub fn spectrum(&self) -> Spectrum {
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
pub struct Evidence {
    /// Data units whose NID decoded.
    pub nids: u32,
    /// Of those, TSDUs.
    pub tsdu_nids: u32,
    /// TSDU NIDs by NAC.
    tsdu_nacs: BTreeMap<u16, u32>,
    /// CRC-valid TSBKs.
    pub tsbks: u32,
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
    pub fn record(&mut self, event: &ReceiverEvent) {
        match event {
            ReceiverEvent::Nid(nid) if nid.integrity_ok => {
                self.nids += 1;
                if nid.data_unit == DataUnit::TrunkingSignaling {
                    self.tsdu_nids += 1;
                    *self.tsdu_nacs.entry(nid.access_code.value()).or_default() += 1;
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
        let mut frequencies: Vec<Frequency> = self
            .announcements
            .iter()
            .filter(|tsbk| announces_for(tsbk, site))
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
    /// TSDUs were not the dominant data unit: a voice channel.
    TsduNotDominant {
        /// TSDU NIDs.
        tsdu_nids: u32,
        /// All decoded NIDs.
        nids: u32,
    },
    /// No RFSS_STS_BCST, so no site to report.
    NoSiteIdentity,
    /// The RFSS_STS_BCSTs or NET_STS_BCSTs named more than one system or
    /// site.
    ConflictingIdentity,
}

impl Rejection {
    /// Short name for logs.
    pub fn name(self) -> &'static str {
        match self {
            Self::TooFewTsbks { .. } => "too few TSBKs",
            Self::TsduNotDominant { .. } => "TSDU not dominant (voice)",
            Self::NoSiteIdentity => "no RFSS_STS_BCST",
            Self::ConflictingIdentity => "conflicting site identity",
        }
    }
}

/// Decide whether `evidence` shows a control channel, and whose: see the
/// module docs for the rules.
pub fn judge(evidence: &Evidence) -> Result<SystemIdentity, Rejection> {
    if evidence.tsbks < MIN_CONTROL_TSBKS {
        return Err(Rejection::TooFewTsbks {
            tsbks: evidence.tsbks,
        });
    }
    let tsdu_share = f64::from(evidence.tsdu_nids) / f64::from(evidence.nids.max(1));
    if tsdu_share <= MIN_TSDU_SHARE {
        return Err(Rejection::TsduNotDominant {
            tsdu_nids: evidence.tsdu_nids,
            nids: evidence.nids,
        });
    }
    let nac = evidence.nac().ok_or(Rejection::TsduNotDominant {
        tsdu_nids: evidence.tsdu_nids,
        nids: evidence.nids,
    })?;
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

    /// The verdict on the chain that decoded the most TSBKs (see
    /// [`best_chain`]).
    fn conclude(&self) -> Result<FoundControlChannel, Rejection> {
        let tsbks: Vec<u32> = self
            .chains
            .iter()
            .map(|chain| chain.evidence.tsbks)
            .collect();
        let best = &self.chains[best_chain(&tsbks)];
        let identity = judge(&best.evidence)?;
        let frequency = self.candidate.frequency;
        let mut announced = best.evidence.announced(&identity.site);
        announced.retain(|&announced| announced != frequency);
        Ok(FoundControlChannel {
            frequency,
            identity,
            modulation: best.modulation,
            tsbks: best.evidence.tsbks,
            listen_seconds: self.seconds(),
            announced,
        })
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
    /// Its frequency (the raster channel listened to).
    pub frequency: Frequency,
    /// The system and site it serves.
    pub identity: SystemIdentity,
    /// The chain that decoded it (the one with more TSBKs).
    pub modulation: Modulation,
    /// CRC-valid TSBKs that chain decoded.
    pub tsbks: u32,
    /// Seconds it was listened to.
    pub listen_seconds: f64,
    /// Other control channels the site announces (RFSS_STS_BCST, SCCB,
    /// SCCB_EXP): announced, not found.
    pub announced: Vec<Frequency>,
}

/// A site found, and how to decode it with `p25 trunk`.
#[derive(Debug, Clone, PartialEq)]
pub struct SiteSuggestion {
    /// The site's system identity.
    pub identity: SystemIdentity,
    /// The modulation of its best control channel.
    pub modulation: Modulation,
    /// `--frequency` candidates: the control channels found (most TSBKs
    /// first), then the announced ones inside the usable band.
    pub frequencies: Vec<Frequency>,
}

impl SiteSuggestion {
    /// `p25 trunk` arguments for the site in a capture centred on
    /// `center`: the centre, every frequency, and the modulation when it
    /// is not trunk's default (CQPSK).
    pub fn trunk_arguments(&self, center: Frequency) -> Vec<String> {
        let mut arguments = vec!["-f".to_string(), center.hz().to_string()];
        for frequency in &self.frequencies {
            arguments.push("--frequency".to_string());
            arguments.push(frequency.hz().to_string());
        }
        if self.modulation == Modulation::C4fm {
            arguments.extend(["--modulation".to_string(), "c4fm".to_string()]);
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
    /// Candidates listened to and judged.
    pub checked: usize,
    /// Candidates still waiting when the scan ended.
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
        for other in &same_site {
            for &announced in &other.announced {
                let offset_hz = announced.hz() as f64 - center.hz() as f64;
                if band.contains(offset_hz) && !frequencies.contains(&announced) {
                    frequencies.push(announced);
                }
            }
        }
        sites.push(SiteSuggestion {
            identity: channel.identity,
            modulation: same_site[0].modulation,
            frequencies,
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
        if config.scan_seconds.is_nan() || config.scan_seconds < MIN_SCAN_SECONDS {
            return Err(FindError::ScanTooShort {
                seconds: config.scan_seconds,
                minimum: MIN_SCAN_SECONDS,
            });
        }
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

    /// Record the verdict on `probe`.
    fn judge(&mut self, probe: &Probe) {
        self.report.checked += 1;
        let frequency = probe.candidate.frequency;
        let tsbks: Vec<u32> = probe.chains.iter().map(|c| c.evidence.tsbks).collect();
        match probe.conclude() {
            Ok(found) => {
                let best = &probe.chains[best_chain(&tsbks)];
                let carrier_offset_hz = best.pipeline.carrier_offset_hz();
                let best = &best.evidence;
                let (rfss_status, network_status) = best.identity_messages();
                tracing::info!(
                    %frequency,
                    nac = %found.identity.nac,
                    modulation = ?found.modulation,
                    tsbks = ?tsbks,
                    tsdu_nids = best.tsdu_nids,
                    nids = best.nids,
                    rfss_status,
                    network_status,
                    carrier_offset_hz = ?carrier_offset_hz.map(|hz| hz.round()),
                    "control channel found"
                );
                self.found.push(found);
            }
            Err(rejection) => {
                tracing::debug!(%frequency, ?rejection, ?tsbks, "not a control channel");
                *self.report.rejections.entry(rejection.name()).or_default() += 1;
            }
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
    /// log the candidates never reached, and assemble the report.
    fn finish(mut self) -> FindReport {
        self.end_screen();
        for probe in std::mem::take(&mut self.active) {
            self.judge(&probe);
        }
        self.report.unchecked = self.queue.len();
        if self.report.unchecked > 0 {
            tracing::warn!(
                unchecked = self.report.unchecked,
                cap = self.max_active,
                "candidates not checked before the scan ended; a longer --duration checks them"
            );
        }
        let found = drop_adjacent_duplicates(std::mem::take(&mut self.found));
        self.report.sites = site_suggestions(&found, self.config.center_frequency, &self.band);
        self.report.control_channels = found;
        self.report.scanned_seconds = self.samples as f64 / f64::from(self.config.sample_rate);
        self.report
    }
}

/// Scan `samples` (wideband IQ as `config` describes) for P25 control
/// channels: [`FindConfig::scan_seconds`] of them at most, fewer if they
/// run out or `running` is cleared.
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
    let total = config.samples_in(config.scan_seconds);
    for sample in samples.take(total as usize) {
        if !running.load(Ordering::Relaxed) {
            tracing::info!("interrupted by signal");
            break;
        }
        scan.push(sample)?;
    }
    let report = scan.finish();
    tracing::info!(
        seconds = format_args!("{:.1}", report.scanned_seconds),
        candidates = report.candidates,
        checked = report.checked,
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

/// A frequency in MHz as the table prints it.
fn mhz(frequency: Frequency) -> String {
    format!("{:.5}", frequency.mhz())
}

/// Lower-case name of a modulation, as `--modulation` takes it.
pub fn modulation_name(modulation: Modulation) -> &'static str {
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
    writeln!(
        out,
        "Scanned {:.1} s around {}: {} candidates, {} checked, {} control channel(s) found.",
        report.scanned_seconds,
        mhz(center),
        report.candidates,
        report.checked,
        report.control_channels.len()
    )?;
    if report.control_channels.is_empty() {
        return Ok(());
    }
    writeln!(out)?;
    writeln!(
        out,
        "{:<15}  {:<5}  {:<7}  {:<6}  {:>4}  {:>4}  {:<10}  {:>5}",
        "Frequency MHz", "NAC", "WACN", "System", "RFSS", "Site", "Modulation", "TSBKs"
    )?;
    for channel in &report.control_channels {
        let identity = &channel.identity;
        writeln!(
            out,
            "{:<15}  {:<5}  {:<7}  {:<6}  {:>4}  {:>4}  {:<10}  {:>5}",
            mhz(channel.frequency),
            identity.nac.to_string(),
            identity
                .wacn
                .map_or("-".to_string(), |wacn| wacn.to_string()),
            identity.site.system_id.to_string(),
            identity.site.rfss_id.to_string(),
            identity.site.site_id.to_string(),
            modulation_name(channel.modulation).to_uppercase(),
            channel.tsbks
        )?;
    }
    for site in &report.sites {
        write_site(report, site, center, input_arguments, out)?;
    }
    Ok(())
}

/// The table's lines for one site: the control channels it announces
/// that were not found, and the suggested command.
fn write_site(
    report: &FindReport,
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
    let mut announced: Vec<Frequency> = report
        .control_channels
        .iter()
        .filter(|channel| channel.identity == site.identity)
        .flat_map(|channel| channel.announced.iter().copied())
        .collect();
    announced.sort();
    announced.dedup();
    announced.retain(|&frequency| {
        !report
            .control_channels
            .iter()
            .any(|channel| channel.frequency == frequency)
    });
    if !announced.is_empty() {
        let list: Vec<String> = announced.into_iter().map(mhz).collect();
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
        assert_eq!(evidence.tsdu_nids, 40);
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
        let tsdu_nids = MIN_CONTROL_TSBKS;
        assert_eq!(
            judge(&evidence),
            Err(Rejection::TsduNotDominant {
                tsdu_nids,
                nids: 2 * tsdu_nids,
            })
        );
        evidence.record(&nid(DataUnit::TrunkingSignaling, true));
        assert!(judge(&evidence).is_ok());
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
        assert_eq!((evidence.nids, evidence.tsdu_nids), (0, 0));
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

    // -- The report ------------------------------------------------------------

    fn found(hz: u64, tsbks: u32, announced: &[u64]) -> FoundControlChannel {
        FoundControlChannel {
            frequency: Frequency::from_hz(hz),
            identity: identity(),
            modulation: Modulation::Cqpsk,
            tsbks,
            listen_seconds: LISTEN_SECONDS,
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
    fn one_suggestion_per_site_lists_found_then_announced_channels_in_band() {
        let mut other = found(CENTER_HZ - 25_000, 10, &[]);
        other.identity.site.site_id = SiteId::new(SITE + 1);
        other.modulation = Modulation::C4fm;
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
                CENTER_HZ + 18_750,
                CENTER_HZ + 12_500
            ]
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
            modulation: Modulation::Cqpsk,
            frequencies: vec![Frequency::from_hz(852_350_000)],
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
        assert!(table.starts_with("Scanned 10.0 s around 852.35000: 4 candidates, 4 checked, 1 control channel(s) found."), "{table}");
        assert!(
            table
                .contains("852.35000        0x293  0xABCDE  0x123      2     7  CQPSK         157"),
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
    fn an_empty_report_is_one_line() {
        let report = FindReport {
            candidates: 2,
            checked: 2,
            scanned_seconds: 10.0,
            ..FindReport::default()
        };
        let mut out = Vec::new();
        write_table(&report, center(), &[], &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Scanned 10.0 s around 851.00000: 2 candidates, 2 checked, 0 control channel(s) found.\n"
        );
    }

    // -- The scan ----------------------------------------------------------------

    fn config(sample_rate: u32, scan_seconds: f64) -> FindConfig {
        FindConfig {
            sample_rate,
            center_frequency: center(),
            passband: Passband::Flat,
            scan_seconds,
        }
    }

    #[test]
    fn a_scan_shorter_than_a_screen_and_a_listen_is_refused() {
        for seconds in [MIN_SCAN_SECONDS - 0.1, f64::NAN] {
            let error = Scan::new(config(RATE, seconds), 1).err().unwrap();
            assert!(matches!(error, FindError::ScanTooShort { .. }), "{error}");
        }
        assert!(Scan::new(config(RATE, MIN_SCAN_SECONDS), 1).is_ok());
    }

    #[test]
    fn a_centre_below_the_band_is_refused() {
        let mut low = config(RATE, DEFAULT_SCAN_SECONDS);
        low.center_frequency = Frequency::from_hz(10_000);
        let error = Scan::new(low, 1).err().unwrap();
        assert!(
            matches!(error, FindError::CenterTooLow { center_hz: 10_000 }),
            "{error}"
        );
    }

    #[test]
    fn candidates_wait_for_a_slot_and_the_rest_are_counted_unchecked() {
        // Three carriers with no P25 on them, at 48 kHz (usable to
        // ±12.75 kHz), one slot: each gives up after FIRST_TSBK_SECONDS,
        // so the five-second scan checks two and leaves one.
        const SLOW_RATE: u32 = 48_000;
        let length = (MIN_SCAN_SECONDS * f64::from(SLOW_RATE)) as usize;
        let mut samples = noise(length, 1e-4, 9);
        for (index, offset_hz) in [-12_500.0, 0.0, 12_500.0].into_iter().enumerate() {
            let amplitude = 0.05 * (index + 1) as f32;
            for (n, sample) in samples.iter_mut().enumerate() {
                let phase = std::f64::consts::TAU * offset_hz * n as f64 / f64::from(SLOW_RATE);
                *sample += Complex::from_polar(amplitude, phase as f32);
            }
        }
        let running = AtomicBool::new(true);
        let report = scan(
            samples.into_iter(),
            config(SLOW_RATE, MIN_SCAN_SECONDS),
            1,
            &running,
        )
        .unwrap();
        assert_eq!(report.candidates, 3);
        assert_eq!((report.checked, report.unchecked), (2, 1));
        assert_eq!(report.rejections.get("too few TSBKs"), Some(&2));
        assert!(report.control_channels.is_empty());
        assert!((report.scanned_seconds - MIN_SCAN_SECONDS).abs() < 1e-9);
    }
}
