//! Per-second channel records and their window aggregates (design §3.2).
//!
//! A record holds a channel's sums for one second, sparse: only channels
//! with something measured that second. Window figures are ratios of
//! sums over the window's records, never means of dB.

use std::collections::{BTreeMap, VecDeque};

use trunker_wire::{ChannelRole, ChannelRow, FrameCounts};

use crate::debug::probe::stats::Moments;
use crate::decode::quality::{CallQuality, EventQuality, FillFrames};
use crate::dsp::quality::{SymbolMetrics, SymbolQuality};
use crate::p25::consts::SYMBOL_RATE;
use crate::p25::types::{Frequency, TalkgroupId};
use crate::pipeline::Modulation;
use crate::signal::probe::round;
use crate::signal::spectrum::Spectral;

/// Seconds of records kept: the longest window.
pub(crate) const HISTORY_SECONDS: usize = 3_600;

/// A voice second counts as on with at least this many of its 50 frames
/// expected (decoded or lost): key-up and de-key seconds are partly off.
const VOICE_ON_FRAMES: u64 = 45;

/// Fewest symbols for a modulation error figure.
pub(crate) const MIN_MER_SYMBOLS: u64 = 1_000;

/// What a channel was in a second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// The control channel followed.
    Control,
    /// An announced control channel not followed.
    Alternate,
    /// A voice channel.
    Voice,
}

/// One channel's sums over one second.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ChannelSecond {
    /// What the channel was; `None` until known.
    pub role: Option<Role>,
    /// Spectral power and noise; `None` without a spectrum.
    pub spectral: Option<Spectral>,
    /// Whether the control channel was locked (control channels only).
    pub locked: bool,
    /// Voice frame classes with the fill and source erasure moves not
    /// applied, the symbols (both roles), and sync losses (both roles).
    pub quality: CallQuality,
    /// Frames proven to be the end-of-transmission fill.
    pub fill: FillFrames,
    /// Frames proven to be source erasures.
    pub source_erasure: FillFrames,
    /// Carrier offset from the channel's nominal frequency (the tap's LO
    /// correction plus what the AFC removes), hertz.
    pub offset_hz: Moments,
    /// Control channel CRC failures.
    pub crc_failures: u64,
    /// TSBKs the control channel receiver decoded (#274).
    pub tsbks: u64,
    /// The voice channel's latest talkgroup.
    pub talkgroup: Option<TalkgroupId>,
    /// Whether its latest frame was in an encrypted transmission.
    pub encrypted: bool,
    /// The encrypted call's algorithm ID, once its crypto fields named it.
    pub algorithm_id: Option<u8>,
}

impl ChannelSecond {
    /// Add a voice event's quality.
    pub(crate) fn add_voice(&mut self, quality: &EventQuality) {
        self.role = Some(Role::Voice);
        self.quality.add_counts(quality);
        self.fill.merge(&quality.fill);
        self.source_erasure.merge(&quality.source_erasure);
        if let Some(offset) = quality.carrier_offset_hz {
            self.offset_hz.add(offset);
        }
        if let Some(frame) = quality.frame {
            self.encrypted = frame.encrypted;
        }
    }

    /// Add control channel symbols.
    pub(crate) fn add_symbols(&mut self, symbols: &SymbolQuality) {
        self.quality.symbols.merge(symbols);
    }

    /// Whether the channel was on: the control channel while locked, an
    /// alternate always, a voice channel with nearly every frame.
    fn is_on(&self) -> bool {
        match self.role {
            Some(Role::Control) => self.locked,
            Some(Role::Alternate) => true,
            Some(Role::Voice) => self.quality.expected_frames() >= VOICE_ON_FRAMES,
            None => false,
        }
    }
}

/// The receiver's counts over a second or a window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReceiverCounts {
    /// Radio overflow events; `None` for a file.
    pub sdr_overflows: Option<u64>,
    /// ADC overloads; `None` where the source does not count them.
    pub adc_overloads: Option<u64>,
    /// IQ batches dropped for voice threads that fell behind.
    pub dropped_iq_batches: u64,
}

impl ReceiverCounts {
    fn add(&mut self, other: &Self) {
        let sum = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
        };
        self.sdr_overflows = sum(self.sdr_overflows, other.sdr_overflows);
        self.adc_overloads = sum(self.adc_overloads, other.adc_overloads);
        self.dropped_iq_batches += other.dropped_iq_batches;
    }
}

/// One second's records.
#[derive(Debug, Clone, Default)]
pub(crate) struct Second {
    /// The receiver's counts.
    pub receiver: ReceiverCounts,
    /// Each channel's sums.
    pub channels: BTreeMap<Frequency, ChannelSecond>,
}

/// A window's sums.
#[derive(Debug, Default)]
pub(crate) struct Window {
    /// Seconds of the window measured.
    pub coverage: u32,
    /// The receiver's counts.
    pub receiver: ReceiverCounts,
    /// Each channel's sums.
    pub channels: BTreeMap<Frequency, WindowSums>,
}

/// The seconds measured, by index.
#[derive(Debug, Default)]
pub(crate) struct History {
    seconds: VecDeque<(u64, Second)>,
}

impl History {
    /// Keep second `index`'s records.
    pub(crate) fn push(&mut self, index: u64, second: Second) {
        self.seconds.push_back((index, second));
        if self.seconds.len() > HISTORY_SECONDS {
            self.seconds.pop_front();
        }
    }

    /// The window of `seconds` up to second `now`.
    pub(crate) fn window(&self, now: u64, seconds: u32) -> Window {
        let first = now.saturating_sub(u64::from(seconds) - 1);
        let mut window = Window::default();
        for (_, second) in self.seconds.iter().filter(|(index, _)| *index >= first) {
            window.coverage += 1;
            window.receiver.add(&second.receiver);
            for (frequency, record) in &second.channels {
                window.channels.entry(*frequency).or_default().add(record);
            }
        }
        window
    }
}

/// A channel's sums over a window.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct WindowSums {
    /// The newest record's role.
    pub role: Option<Role>,
    quality: CallQuality,
    fill: FillFrames,
    source_erasure: FillFrames,
    offset_hz: Moments,
    crc_failures: u64,
    /// TSBKs, and of them those of the seconds the control channel was
    /// locked, and those seconds. A second counts as locked by its state
    /// when it closes, so around an acquisition or a retune the rate
    /// reads a little off (a partial second counts whole, or a second
    /// that lost lock drops its TSBKs).
    tsbks: u64,
    locked_tsbks: u64,
    locked_seconds: u32,
    /// Seconds on, and of those with a noise density, Σ power, ΣC, ΣN0
    /// and Σ N0·band (the noise in the power's band).
    on_seconds: u32,
    power: f64,
    carrier: f64,
    noise_density: f64,
    noise_in_band: f64,
    noise_seconds: u32,
    /// Seconds with voice frames expected.
    voice_seconds: u32,
    talkgroup: Option<TalkgroupId>,
    encrypted: bool,
    algorithm_id: Option<u8>,
}

impl WindowSums {
    fn add(&mut self, record: &ChannelSecond) {
        self.role = record.role.or(self.role);
        self.quality.merge(&record.quality);
        self.fill.merge(&record.fill);
        self.source_erasure.merge(&record.source_erasure);
        self.offset_hz.merge(&record.offset_hz);
        self.crc_failures += record.crc_failures;
        self.tsbks += record.tsbks;
        if record.role == Some(Role::Control) && record.locked {
            self.locked_tsbks += record.tsbks;
            self.locked_seconds += 1;
        }
        self.voice_seconds += u32::from(record.quality.expected_frames() > 0);
        if record.talkgroup.is_some() {
            self.talkgroup = record.talkgroup;
            self.encrypted = record.encrypted;
            self.algorithm_id = record.algorithm_id.or(self.algorithm_id);
        }
        let Some(spectral) = record.spectral.filter(|_| record.is_on()) else {
            return;
        };
        self.on_seconds += 1;
        self.power += spectral.power;
        if let (Some(density), Some(carrier)) = (spectral.noise_density, spectral.carrier_power()) {
            self.carrier += carrier;
            self.noise_density += density;
            self.noise_in_band += density * spectral.band_hz;
            self.noise_seconds += 1;
        }
    }

    /// The voice frame classes, the fill and source erasure moves applied.
    pub(crate) fn frames(&self) -> CallQuality {
        let mut quality = self.quality;
        quality.apply_moves(&self.fill, &self.source_erasure);
        quality
    }

    /// The frame counts of the window.
    pub(crate) fn frame_counts(&self) -> FrameCounts {
        let quality = self.frames();
        FrameCounts {
            clean: quality.clean,
            corrected: quality.corrected,
            repeated: quality.repeated,
            muted: quality.muted,
            silence: quality.silence,
            fill: quality.fill,
            source_erasure: quality.source_erasure,
            lost: quality.lost,
            encrypted: quality.encrypted_frames,
        }
    }

    /// The window's row for the channel at `frequency` in `role`, its
    /// offset read against `lo_offset_hz`, the LO correction there now.
    pub(crate) fn row(
        &self,
        frequency: Frequency,
        role: ChannelRole,
        modulation: Modulation,
        lo_offset_hz: f64,
    ) -> ChannelRow {
        let quality = self.frames();
        let metrics = if quality.symbols.symbols() >= MIN_MER_SYMBOLS {
            quality.symbols.metrics(modulation)
        } else {
            SymbolMetrics::default()
        };
        let mer_db = match modulation {
            Modulation::Cqpsk => metrics.snr_est_db,
            Modulation::C4fm => metrics.evm_db.map(|db| -db),
        };
        let voice = self.role == Some(Role::Voice);
        let control = role == ChannelRole::Control;
        let minutes = f64::from(self.voice_seconds) / 60.0;
        let tsbk_per_s = (control && self.locked_seconds > 0)
            .then(|| self.locked_tsbks as f64 / f64::from(self.locked_seconds));
        ChannelRow {
            frequency_hz: frequency.hz(),
            role,
            talkgroup: self.talkgroup.map(|talkgroup| u32::from(talkgroup.value())),
            encrypted: self.encrypted,
            algorithm_id: self.algorithm_id.filter(|_| self.encrypted),
            on_s: self.on_seconds,
            power_dbfs: round(self.power_dbfs(), 10.0),
            snr_db: round(self.snr_db(), 10.0),
            mer_db: round(mer_db, 10.0),
            phase_error_deg: round(metrics.phase_error_rms_deg, 10.0),
            evm_pct: round(metrics.evm_pct, 100.0),
            impaired_pct: round(quality.impaired_pct().filter(|_| voice), 100.0),
            frames: quality.expected_frames(),
            sync_losses: quality.sync_losses,
            offset_hz: round(self.offset_hz.mean().map(|hz| hz - lo_offset_hz), 10.0),
            corrected_bits_per_min: round(
                (voice && minutes > 0.0).then(|| quality.corrected_bits as f64 / minutes),
                10.0,
            ),
            crc_failures: self.crc_failures,
            tsbks: control.then_some(self.tsbks),
            tsbk_per_s: round(tsbk_per_s, 10.0),
            nac: None,
        }
    }

    /// Mean power over the seconds on, dBFS.
    fn power_dbfs(&self) -> Option<f64> {
        let mean = self.power / f64::from(self.on_seconds.max(1));
        (self.on_seconds > 0 && mean > 0.0).then(|| 10.0 * mean.log10())
    }

    /// Es/N0 over the seconds on: ΣC / (ΣN0 · 4800 Hz), dB. `None`
    /// unless a carrier is detected, ΣC at least the noise in its band:
    /// with no carrier, C = P − N0·B is only the estimators' noise and
    /// bias, which would read as an SNR of about −10 dB.
    fn snr_db(&self) -> Option<f64> {
        let detected = self.carrier > 0.0 && self.carrier >= self.noise_in_band;
        (self.noise_seconds > 0 && detected && self.noise_density > 0.0)
            .then(|| 10.0 * (self.carrier / (self.noise_density * f64::from(SYMBOL_RATE))).log10())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::quality::FrameQuality;
    use crate::vocoder::FrameClass;

    fn voice_second(frames: u64, class: FrameClass) -> ChannelSecond {
        let mut second = ChannelSecond::default();
        let event = EventQuality {
            frame: Some(FrameQuality {
                class,
                corrected_bits: 2,
                encrypted: false,
            }),
            ..EventQuality::default()
        };
        for _ in 0..frames {
            second.add_voice(&event);
        }
        second.talkgroup = Some(TalkgroupId::new(1001));
        second
    }

    fn spectral(power: f64, density: f64) -> Spectral {
        Spectral {
            power,
            noise_density: Some(density),
            band_hz: 12_000.0,
        }
    }

    const VOICE: Frequency = Frequency::from_hz(851_025_000);

    fn second(record: ChannelSecond) -> Second {
        Second {
            receiver: ReceiverCounts {
                sdr_overflows: Some(1),
                adc_overloads: None,
                dropped_iq_batches: 2,
            },
            channels: BTreeMap::from([(VOICE, record)]),
        }
    }

    #[test]
    fn window_figures_are_ratios_of_sums_over_the_seconds_on() {
        let mut history = History::default();
        let carriers = [1e-6, 4e-6];
        for (index, carrier) in carriers.iter().enumerate() {
            let mut second = voice_second(50, FrameClass::Clean);
            let density = 1e-12;
            second.spectral = Some(spectral(carrier + density * 12_000.0, density));
            history.push(index as u64, super::tests::second(second));
        }
        // A de-key second: too few frames to be on, so no spectral figure.
        let mut tail = voice_second(10, FrameClass::Clean);
        tail.spectral = Some(spectral(1.0, 1.0));
        history.push(2, second(tail));

        let window = history.window(2, 30);
        assert_eq!(window.coverage, 3);
        assert_eq!(window.receiver.sdr_overflows, Some(3));
        assert_eq!(window.receiver.adc_overloads, None);
        assert_eq!(window.receiver.dropped_iq_batches, 6);
        let sums = &window.channels[&VOICE];
        let expected = 10.0 * (5e-6_f64 / (2e-12 * 4_800.0)).log10();
        assert!((sums.snr_db().unwrap() - expected).abs() < 1e-9);
        let row = sums.row(VOICE, ChannelRole::Voice, Modulation::Cqpsk, 0.0);
        assert_eq!(row.on_s, 2);
        assert_eq!(row.frames, 110);
        assert_eq!(row.talkgroup, Some(1001));
        // 220 bits over 3 seconds with voice.
        assert_eq!(row.corrected_bits_per_min, Some(4_400.0));
    }

    /// #274: a control row counts its TSBKs, and its rate over the
    /// seconds the channel was locked only; a voice row has neither.
    #[test]
    fn control_rows_count_tsbks_per_locked_second() {
        let mut history = History::default();
        for (index, (locked, tsbks)) in [(true, 40), (true, 42), (false, 3)].into_iter().enumerate()
        {
            let record = ChannelSecond {
                role: Some(Role::Control),
                locked,
                tsbks,
                ..ChannelSecond::default()
            };
            history.push(index as u64, second(record));
        }
        let window = history.window(2, 30);
        let row = window.channels[&VOICE].row(VOICE, ChannelRole::Control, Modulation::Cqpsk, 0.0);
        assert_eq!(row.tsbks, Some(85));
        assert_eq!(row.tsbk_per_s, Some(41.0));
        let unlocked = ChannelSecond {
            role: Some(Role::Control),
            tsbks: 5,
            ..ChannelSecond::default()
        };
        let mut history = History::default();
        history.push(0, second(unlocked));
        let row = history.window(0, 30).channels[&VOICE].row(
            VOICE,
            ChannelRole::Control,
            Modulation::Cqpsk,
            0.0,
        );
        assert_eq!((row.tsbks, row.tsbk_per_s), (Some(5), None));
        let mut history = History::default();
        history.push(0, second(voice_second(50, FrameClass::Clean)));
        let row = history.window(0, 30).channels[&VOICE].row(
            VOICE,
            ChannelRole::Voice,
            Modulation::Cqpsk,
            0.0,
        );
        assert_eq!((row.tsbks, row.tsbk_per_s), (None, None));
    }

    #[test]
    fn window_edges_and_gaps() {
        let mut history = History::default();
        for index in [0, 1, 5, 6] {
            history.push(index, second(voice_second(50, FrameClass::Clean)));
        }
        let window = history.window(6, 2);
        assert_eq!(window.coverage, 2);
        assert_eq!(window.channels[&VOICE].frames().clean, 100);
        assert_eq!(history.window(6, 30).coverage, 4);
        let window = history.window(20, 5);
        assert_eq!(window.coverage, 0);
        assert!(window.channels.is_empty());
    }

    #[test]
    fn a_fill_moved_across_seconds_takes_the_frames_it_counted() {
        let mut history = History::default();
        history.push(0, second(voice_second(3, FrameClass::Repeated)));
        let mut terminator = ChannelSecond::default();
        terminator.add_voice(&EventQuality {
            fill: FillFrames {
                repeated: 3,
                corrected_bits: 6,
                ..FillFrames::default()
            },
            ..EventQuality::default()
        });
        history.push(1, second(terminator));
        let channels = history.window(1, 30).channels;
        let counts = channels[&VOICE].frame_counts();
        assert_eq!((counts.repeated, counts.fill), (0, 3));
        assert_eq!(channels[&VOICE].frames().corrected_bits, 0);
    }

    #[test]
    fn mer_is_the_symbol_quality_metric_of_the_window() {
        let mut history = History::default();
        let mut all = SymbolQuality::default();
        for index in 0..3 {
            let mut symbols = SymbolQuality::default();
            for n in 0..700 {
                let error = 0.05 * f32::from(((n + index) % 7) as u8) - 0.15;
                symbols.add(error, 1e-4);
            }
            all.merge(&symbols);
            let mut second = ChannelSecond {
                role: Some(Role::Control),
                locked: true,
                ..ChannelSecond::default()
            };
            second.add_symbols(&symbols);
            history.push(index, super::tests::second(second));
        }
        let channels = history.window(2, 30).channels;
        let row = channels[&VOICE].row(VOICE, ChannelRole::Control, Modulation::Cqpsk, 0.0);
        let metrics = all.metrics(Modulation::Cqpsk);
        assert_eq!(row.mer_db, round(metrics.snr_est_db, 10.0));
        assert_eq!(row.evm_pct, round(metrics.evm_pct, 100.0));
        assert_eq!(
            row.phase_error_deg,
            round(metrics.phase_error_rms_deg, 10.0)
        );
        let one = history.window(2, 1).channels;
        let row = one[&VOICE].row(VOICE, ChannelRole::Control, Modulation::Cqpsk, 0.0);
        assert_eq!(row.mer_db, None, "700 symbols are too few");
    }

    /// With no carrier, C = P − N0·B is the estimators' noise: no SNR
    /// until the carrier is at least the noise in its band.
    #[test]
    fn noise_alone_has_no_snr() {
        let density = 1e-12;
        let snr = |carrier: f64| {
            let mut record = ChannelSecond {
                role: Some(Role::Alternate),
                ..ChannelSecond::default()
            };
            let in_band = density * 12_000.0;
            record.spectral = Some(spectral(in_band * (1.0 + carrier), density));
            let mut history = History::default();
            history.push(0, second(record));
            history.window(0, 30).channels[&VOICE].snr_db()
        };
        assert_eq!(snr(0.0), None, "noise alone");
        assert_eq!(snr(0.1), None, "C/N of −10 dB");
        let expected = 10.0 * (12_000.0 / 4_800.0f64).log10();
        assert!((snr(1.0).unwrap() - expected).abs() < 1e-9, "C/N of 0 dB");
    }

    /// The ring keeps the last hour: the longest window covers 3,600
    /// seconds, the oldest dropped.
    #[test]
    fn the_ring_keeps_an_hour() {
        let mut history = History::default();
        let seconds = HISTORY_SECONDS as u64;
        for index in 0..=seconds {
            history.push(index, second(voice_second(50, FrameClass::Clean)));
        }
        let window = history.window(seconds, 3_600);
        assert_eq!(window.coverage, 3_600);
        assert_eq!(window.channels[&VOICE].frames().clean, 50 * 3_600);
        assert_eq!(history.window(seconds, 300).coverage, 300);
    }
}
