//! The decode thread's side of the signal feed (design §3, §4).
//!
//! [`SignalFeed`] runs on the decode thread. Once per channelizer block it
//! looks for new subscribers (one atomic load), and while anyone
//! subscribes it measures the band's spectrum, keeps the channels'
//! per-second records and builds the feed's messages on the stream clock:
//! a spectrum row every 200 ms, the inspected channels every 250 ms, and
//! the tables every second. It never writes to the decoder's output and
//! never takes from the pipelines' sums. While a shadow receiver session
//! is on the control channel, it runs the shadow pair beside the control
//! channel's receiver (voice channels run theirs on their own threads).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use num_complex::Complex;
use trunker_wire::{
    ChannelRole, ChannelRow, FrameCounts, FrameStrip as WireFrameStrip, InspectState,
    InvestigateBuffer, KnobValue, LogEntry, LogKind, LoopProfile, ReceiverStrip, ShadowInspect,
    ShadowState, SignalInspect, SignalModulation, SignalTable, SignalWindow, SpectrumRow,
    SyncReadout,
};

use crate::call_stream::CallInput;
use crate::channel_manager::{ChannelManager, VoiceChannelEvent};
use crate::dsp::channelizer::Channelizer;
use crate::dsp::quality::SymbolQuality;
use crate::investigate::InvestigateHandle;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::{Frequency, Nac, TalkgroupId};
use crate::p25::voice::crypto::CryptoAlgorithm;
use crate::pipeline::{ChannelPipeline, Modulation};
use crate::sdr::sample_source::SdrStatsHandles;
use crate::signal::SignalOutput;
use crate::signal::control::{ShadowSpec, SignalControl};
use crate::signal::history::{ChannelSecond, History, ReceiverCounts, Role, Second, Window};
use crate::signal::log::{ReceiverLog, entry};
use crate::signal::probe::{ScopeData, SignalProbe, round};
use crate::signal::shadow::{LiveReceiver, ShadowPair, ShadowReport};
use crate::signal::spectrum::{BLOCK_STRIDE, BandSpectrum, ROW_INTERVAL_MS};
use crate::signal::strip::FrameStrip;

/// Milliseconds between inspect events.
const INSPECT_INTERVAL_MS: u32 = 250;

/// Most rows of a table.
const MAX_ROWS: usize = 64;

/// The LO correction is logged when it moves this far, in ppm.
const LO_LOG_STEP_PPM: f64 = 0.05;

/// What the decoder shows the feed once a block.
pub(crate) struct ReceiverView<'a> {
    /// Wideband samples so far: the stream clock.
    pub sample_count: u64,
    /// The control channel receiver's frequency.
    pub cc_frequency: Frequency,
    /// Control channel receivers built before this one: each tune builds
    /// a fresh receiver, so this tells them apart, even on one frequency.
    pub cc_tune: u64,
    /// Whether the control channel is locked.
    pub cc_locked: bool,
    /// The NAC of the site the follower follows, once it has locked.
    pub cc_nac: Option<Nac>,
    /// The control channel receiver's pipeline.
    pub cc_pipeline: &'a ChannelPipeline,
    /// The control channel carrier's offset from its nominal frequency
    /// (the tap's LO correction plus the AFC's), hertz, once known.
    pub cc_offset_hz: Option<f64>,
    /// Every control channel candidate.
    pub candidates: &'a [Frequency],
    /// The voice channels.
    pub manager: &'a ChannelManager,
    /// The radio's counters, when live.
    pub sdr: Option<&'a SdrStatsHandles>,
    /// The investigate buffer, when on.
    pub investigate: Option<&'a InvestigateHandle>,
}

/// The inspected control channel receiver's probe, and the shadow pair
/// beside it while a session is on the channel.
pub(crate) struct CcProbe {
    /// The receiver's tune.
    tune: u64,
    /// The probe the receiver runs its samples through.
    pub probe: SignalProbe,
    shadow: Option<ShadowPair>,
}

/// What an inspected channel shows: its state, loops, what its probe
/// gathered, its lock, and its shadow's report.
struct Inspected {
    state: InspectState,
    profile: LoopProfile,
    data: ScopeData,
    sync: Option<SyncReadout>,
    shadow: Option<ShadowReport>,
}

/// Cumulative counters as last read, so each second gets the change.
#[derive(Debug, Default)]
struct Baselines {
    /// The control channel receiver's tune, symbol sums and sync resets.
    cc: Option<(u64, SymbolQuality, u64)>,
    overflows: u64,
    adc_overloads: u64,
    dropped_iq_batches: u64,
    dropped_calls: u64,
    lo_ppm: Option<f64>,
}

/// The stream clock's next deadlines, in wideband samples.
#[derive(Debug)]
struct Clock {
    samples_per_ms: f64,
    next_row: u64,
    next_inspect: u64,
    next_second: u64,
    /// Index of the second being measured.
    second: u64,
}

impl Clock {
    fn new(sample_rate: u32) -> Self {
        let samples_per_ms = f64::from(sample_rate) / 1_000.0;
        Self {
            samples_per_ms,
            next_row: Self::interval(samples_per_ms, ROW_INTERVAL_MS),
            next_inspect: Self::interval(samples_per_ms, INSPECT_INTERVAL_MS),
            next_second: u64::from(sample_rate),
            second: 0,
        }
    }

    /// `ms` in wideband samples: exact, the rate being a multiple of 24 kHz.
    fn interval(samples_per_ms: f64, ms: u32) -> u64 {
        (samples_per_ms * f64::from(ms)) as u64
    }

    fn stream_ms(&self, sample: u64) -> u64 {
        (sample as f64 / self.samples_per_ms) as u64
    }
}

/// Whether `deadline` has come at `now`; if so it moves on by `step`.
fn due(deadline: &mut u64, now: u64, step: u64) -> bool {
    if now < *deadline {
        return false;
    }
    *deadline += step;
    true
}

/// The signal feed on the decode thread.
pub(crate) struct SignalFeed {
    control: Arc<SignalControl>,
    modulation: Modulation,
    generation: Option<u64>,
    windows: BTreeSet<SignalWindow>,
    inspected: BTreeMap<Frequency, BTreeSet<SignalWindow>>,
    spectrum: BandSpectrum,
    blocks: u64,
    clock: Clock,
    history: History,
    current: BTreeMap<Frequency, ChannelSecond>,
    /// The inspected control channel's probe and shadow pair.
    cc_probe: Option<CcProbe>,
    /// The shadow receiver session, as of the last refresh.
    shadow: Option<Arc<ShadowSpec>>,
    /// Each inspected voice channel's sync losses since its receiver (or
    /// the inspection) started.
    voice_losses: BTreeMap<Frequency, u64>,
    strips: BTreeMap<Frequency, FrameStrip>,
    /// Frame counts per window and channel, from the latest second.
    frame_counts: BTreeMap<(SignalWindow, Frequency), FrameCounts>,
    frames_due: bool,
    baselines: Baselines,
    log: ReceiverLog,
    log_entries: Vec<LogEntry>,
    /// Each voice channel's call, and whether it was labelled encrypted.
    calls: BTreeMap<Frequency, (TalkgroupId, bool)>,
    outputs: Vec<SignalOutput>,
}

impl SignalFeed {
    /// The feed of `control` for a decode of `modulation`.
    pub(crate) fn new(control: Arc<SignalControl>, modulation: Modulation) -> Self {
        let setup = control.setup();
        let clock = Clock::new(setup.sample_rate);
        let started = trunker_wire::LogEntry {
            frequency_hz: Some(setup.center.hz()),
            ..entry(LogKind::Started, 0)
        };
        let spectrum = BandSpectrum::new(control.layout().clone());
        Self {
            control,
            modulation,
            generation: None,
            windows: BTreeSet::new(),
            inspected: BTreeMap::new(),
            spectrum,
            blocks: 0,
            clock,
            history: History::default(),
            current: BTreeMap::new(),
            cc_probe: None,
            shadow: None,
            voice_losses: BTreeMap::new(),
            strips: BTreeMap::new(),
            frame_counts: BTreeMap::new(),
            frames_due: false,
            baselines: Baselines::default(),
            log: ReceiverLog::default(),
            log_entries: vec![started],
            calls: BTreeMap::new(),
            outputs: Vec::new(),
        }
    }

    fn is_active(&self) -> bool {
        !self.windows.is_empty()
    }

    /// The messages built since the last drain.
    pub(crate) fn drain(&mut self) -> std::vec::Drain<'_, SignalOutput> {
        self.outputs.drain(..)
    }

    /// Run the feed for the block `channelizer` just completed.
    pub(crate) fn on_block(&mut self, channelizer: &Channelizer, view: &ReceiverView<'_>) {
        self.refresh();
        self.blocks += 1;
        if self.is_active() && self.blocks.is_multiple_of(BLOCK_STRIDE) {
            self.spectrum.add_block(channelizer.last_spectrum());
        }
        let now = view.sample_count;
        // The row first: a second's last row ends where the second does,
        // so the second's spectrum covers the same span as its symbols.
        let step = Clock::interval(self.clock.samples_per_ms, ROW_INTERVAL_MS);
        if due(&mut self.clock.next_row, now, step) {
            self.emit_row(now);
        }
        let second = u64::from(self.control.setup().sample_rate);
        if due(&mut self.clock.next_second, now, second) {
            self.end_second(view);
        }
        let step = Clock::interval(self.clock.samples_per_ms, INSPECT_INTERVAL_MS);
        if due(&mut self.clock.next_inspect, now, step) && self.is_active() {
            self.emit_inspects(view);
        }
        self.flush_log();
    }

    /// Read the subscribers again if they changed.
    fn refresh(&mut self) {
        let generation = self.control.generation();
        if self.generation == Some(generation) {
            return;
        }
        self.generation = Some(generation);
        self.windows.clear();
        self.inspected.clear();
        for choice in self.control.choices() {
            self.windows.insert(choice.window);
            if let Some(frequency) = choice.inspect {
                self.inspected
                    .entry(frequency)
                    .or_default()
                    .insert(choice.window);
            }
        }
        let inspected: Vec<Frequency> = self.inspected.keys().copied().collect();
        self.shadow = self.control.shadow_spec();
        self.control.inspect_only(&inspected, self.shadow.as_ref());
        self.strips
            .retain(|frequency, _| inspected.contains(frequency));
        self.voice_losses
            .retain(|frequency, _| inspected.contains(frequency));
        if !self.is_active() {
            self.spectrum.clear();
            self.current.clear();
            self.history = History::default();
            self.cc_probe = None;
        }
    }

    /// The probe the control channel receiver `live` of `tune` runs this
    /// block's samples through, if it is inspected, with the shadow pair
    /// of a session on it (a new one starts at wideband sample
    /// `epoch_sample`, the block's first IF sample); give it back with
    /// [`return_cc_probe`](Self::return_cc_probe).
    pub(crate) fn take_cc_probe(
        &mut self,
        live: &LiveReceiver<'_>,
        tune: u64,
        epoch_sample: u64,
    ) -> Option<CcProbe> {
        // A subscriber's choice holds from this block on, so a session
        // opened before the receiver started shadows it in lockstep.
        self.refresh();
        if !self.inspected.contains_key(&live.frequency) {
            self.cc_probe = None;
            return None;
        }
        let mut probe = match self.cc_probe.take() {
            Some(probe) if probe.tune == tune => probe,
            _ => CcProbe {
                tune,
                probe: SignalProbe::new(self.modulation),
                shadow: None,
            },
        };
        let existing = probe.shadow.take();
        probe.shadow =
            ShadowPair::keep_or_build(existing, self.shadow.as_ref(), live, epoch_sample);
        Some(probe)
    }

    /// Give back the control channel's probe after its receiver ran
    /// `samples`, the first at wideband sample `first`, `stride` apart:
    /// the shadow pair runs them too.
    pub(crate) fn return_cc_probe(
        &mut self,
        mut probe: CcProbe,
        samples: &[Complex<f32>],
        first: u64,
        stride: u64,
    ) {
        if let Some(pair) = probe.shadow.as_mut() {
            pair.run(samples, first, stride);
        }
        self.cc_probe = Some(probe);
    }

    /// Note a TSBK the control channel receiver at `frequency` decoded
    /// (#274), before the follower filters it.
    pub(crate) fn note_tsbk(&mut self, frequency: Frequency) {
        if self.is_active() {
            self.current.entry(frequency).or_default().tsbks += 1;
        }
    }

    /// Note a control channel CRC failure.
    pub(crate) fn note_crc_failure(&mut self, frequency: Frequency) {
        if self.is_active() {
            self.current.entry(frequency).or_default().crc_failures += 1;
        }
    }

    /// Note a control channel acquired (`lost` false) or lost.
    pub(crate) fn note_control_channel(&mut self, frequency: Frequency, lost: bool, sample: u64) {
        let kind = if lost {
            LogKind::CcLost
        } else {
            LogKind::CcAcquired
        };
        if lost && self.is_active() {
            self.current
                .entry(frequency)
                .or_default()
                .quality
                .sync_losses += 1;
        }
        self.log(LogEntry {
            frequency_hz: Some(frequency.hz()),
            ..entry(kind, self.clock.stream_ms(sample))
        });
    }

    /// Take the voice events of a step into the records, the strips and
    /// the log.
    pub(crate) fn observe_voice(&mut self, inputs: &[CallInput], sample: u64) {
        for event in inputs.iter().filter_map(CallInput::voice_event) {
            self.observe_voice_event(event, sample);
        }
    }

    fn observe_voice_event(&mut self, event: &VoiceChannelEvent, sample: u64) {
        let frequency = event.frequency;
        let algorithm = match &event.event {
            ReceiverEvent::VoiceHeader(header) => Some(header.algorithm()),
            ReceiverEvent::CryptoControl(crypto) => Some(crypto.algorithm()),
            _ => None,
        }
        .filter(|algorithm| *algorithm != CryptoAlgorithm::Unencrypted)
        .map(CryptoAlgorithm::id);
        if self.is_active() {
            let record = self.current.entry(frequency).or_default();
            record.talkgroup = Some(event.talkgroup);
            record.algorithm_id = algorithm.or(record.algorithm_id);
            if let Some(quality) = &event.quality {
                record.add_voice(quality);
                if let Some(strip) = self.strip(frequency) {
                    strip.observe(quality);
                }
                if self.inspected.contains_key(&frequency) {
                    *self.voice_losses.entry(frequency).or_default() +=
                        u64::from(quality.sync_losses);
                }
            }
        }
        let Some(quality) = &event.quality else {
            return;
        };
        let stream_ms = self.clock.stream_ms(sample);
        if quality.sync_losses > 0 {
            self.log(LogEntry {
                frequency_hz: Some(frequency.hz()),
                count: Some(u32::from(quality.ldus_missed.max(1))),
                ..entry(LogKind::VoiceSyncLost, stream_ms)
            });
        }
        if let Some(frame) = quality.frame {
            self.note_call(event, frame.encrypted, algorithm, stream_ms);
        }
    }

    /// The frame strip of an inspected voice channel.
    fn strip(&mut self, frequency: Frequency) -> Option<&mut FrameStrip> {
        self.inspected
            .contains_key(&frequency)
            .then(|| self.strips.entry(frequency).or_default())
    }

    /// Log a call on a voice channel when it is first seen encrypted.
    fn note_call(
        &mut self,
        event: &VoiceChannelEvent,
        encrypted: bool,
        algorithm: Option<u8>,
        stream_ms: u64,
    ) {
        let call = (event.talkgroup, encrypted);
        if self.calls.insert(event.frequency, call) == Some(call) || !encrypted {
            return;
        }
        self.log(LogEntry {
            frequency_hz: Some(event.frequency.hz()),
            talkgroup: Some(u32::from(event.talkgroup.value())),
            algorithm_id: algorithm,
            ..entry(LogKind::EncryptedCall, stream_ms)
        });
    }

    fn log(&mut self, entry: LogEntry) {
        self.log_entries.extend(self.log.note(entry));
    }

    /// Keep the log entries made since the last flush, and send them.
    fn flush_log(&mut self) {
        if self.log_entries.is_empty() {
            return;
        }
        let entries = std::mem::take(&mut self.log_entries);
        self.control.record(&entries);
        if self.is_active() {
            self.outputs.push(SignalOutput::Log(entries));
        }
    }

    fn emit_row(&mut self, now: u64) {
        if !self.is_active() {
            return;
        }
        if let Some(levels) = self.spectrum.take_row() {
            self.outputs.push(SignalOutput::Spectrum(SpectrumRow {
                stream_ms: self.clock.stream_ms(now),
                levels,
            }));
        }
    }

    /// Close the second: log what changed, and while active keep its
    /// records and send the tables.
    fn end_second(&mut self, view: &ReceiverView<'_>) {
        let stream_ms = self.clock.stream_ms(view.sample_count);
        let control = self.control_second(view, stream_ms);
        let receiver = self.receiver_second(view, stream_ms);
        let index = self.clock.second;
        self.clock.second += 1;
        if !self.is_active() {
            return;
        }
        let mut channels = std::mem::take(&mut self.current);
        self.fill_roles(&mut channels, view, control);
        self.measure_spectra(&mut channels, view);
        self.history.push(index, Second { receiver, channels });
        self.emit_tables(view, index, stream_ms);
    }

    /// The control channel's second: its symbols and sync resets since
    /// the last, read without taking them. A receiver new since then
    /// counts from its start.
    fn control_second(&mut self, view: &ReceiverView<'_>, stream_ms: u64) -> ChannelSecond {
        let frequency = view.cc_frequency;
        let symbols = *view.cc_pipeline.symbol_quality();
        let resets = view.cc_pipeline.sync_timeout_resets();
        let (new_symbols, new_resets) = match self.baselines.cc {
            Some((tune, seen, seen_resets)) if tune == view.cc_tune => {
                (symbols.since(&seen), resets.saturating_sub(seen_resets))
            }
            _ => (symbols, resets),
        };
        self.baselines.cc = Some((view.cc_tune, symbols, resets));
        if new_resets > 0 {
            self.log(LogEntry {
                frequency_hz: Some(frequency.hz()),
                count: Some(new_resets as u32),
                ..entry(LogKind::CcSyncReset, stream_ms)
            });
        }
        let mut second = ChannelSecond {
            role: Some(Role::Control),
            locked: view.cc_locked,
            ..ChannelSecond::default()
        };
        second.add_symbols(&new_symbols);
        second.quality.sync_losses += new_resets;
        if let Some(offset) = view.cc_offset_hz {
            second.offset_hz.add(offset);
        }
        second
    }

    /// The receiver's counts over the second, and the log of the LO
    /// correction and the voice channel cap.
    fn receiver_second(&mut self, view: &ReceiverView<'_>, stream_ms: u64) -> ReceiverCounts {
        let manager = view.manager;
        let base = &mut self.baselines;
        let delta =
            |seen: &mut u64, value: u64| value.saturating_sub(std::mem::replace(seen, value));
        let counts = ReceiverCounts {
            sdr_overflows: view.sdr.map(|sdr| {
                delta(
                    &mut base.overflows,
                    sdr.overflow_count.load(Ordering::Relaxed),
                )
            }),
            adc_overloads: view
                .sdr
                .and_then(|sdr| sdr.adc_overload_count.as_ref())
                .map(|count| delta(&mut base.adc_overloads, count.load(Ordering::Relaxed))),
            dropped_iq_batches: delta(&mut base.dropped_iq_batches, manager.dropped_iq_batches()),
        };
        let dropped_calls = delta(&mut base.dropped_calls, manager.dropped_calls());
        if dropped_calls > 0 {
            self.log(LogEntry {
                count: Some(dropped_calls as u32),
                ..entry(LogKind::VoiceCap, stream_ms)
            });
        }
        let ppm = manager.lo_error().map(|lo| lo.ppm());
        if let Some(ppm) = ppm
            && self
                .baselines
                .lo_ppm
                .is_none_or(|logged| (ppm - logged).abs() >= LO_LOG_STEP_PPM)
        {
            self.baselines.lo_ppm = Some(ppm);
            self.log(LogEntry {
                ppm: round(Some(ppm), 1_000.0),
                ..entry(LogKind::LoCorrection, stream_ms)
            });
        }
        counts
    }

    /// Give every channel of the second its role: the control channel
    /// (with `control`'s sums), the alternates, the voice channels.
    fn fill_roles(
        &self,
        channels: &mut BTreeMap<Frequency, ChannelSecond>,
        view: &ReceiverView<'_>,
        control: ChannelSecond,
    ) {
        let record = channels.entry(view.cc_frequency).or_default();
        let crc_failures = record.crc_failures;
        let sync_losses = record.quality.sync_losses;
        let tsbks = record.tsbks;
        *record = control;
        record.crc_failures += crc_failures;
        record.quality.sync_losses += sync_losses;
        record.tsbks += tsbks;
        for &alternate in view.candidates {
            if alternate != view.cc_frequency && self.control.in_band(alternate) {
                channels.entry(alternate).or_default().role = Some(Role::Alternate);
            }
        }
        for frequency in view.manager.active_frequencies() {
            channels.entry(frequency).or_default().role = Some(Role::Voice);
        }
        channels.retain(|_, record| record.role.is_some());
    }

    /// Measure every channel of the second in its spectrum.
    fn measure_spectra(
        &mut self,
        channels: &mut BTreeMap<Frequency, ChannelSecond>,
        view: &ReceiverView<'_>,
    ) {
        let Some(spectrum) = self.spectrum.take_second() else {
            return;
        };
        let center = self.control.setup().center.hz() as f64;
        let lo_error = view.manager.lo_error();
        let offset = |frequency: Frequency| {
            frequency.hz() as f64 - center + lo_error.map_or(0.0, |lo| lo.offset_hz(frequency))
        };
        let offsets: Vec<f64> = channels
            .keys()
            .map(|&frequency| offset(frequency))
            .collect();
        for (frequency, record) in channels.iter_mut() {
            record.spectral = Some(spectrum.measure(offset(*frequency), &offsets));
        }
    }

    /// A table per window in use, and the frame counts of each.
    fn emit_tables(&mut self, view: &ReceiverView<'_>, index: u64, stream_ms: u64) {
        self.frame_counts.clear();
        for window_kind in self.windows.clone() {
            let window = self.history.window(index, window_kind.seconds());
            for (frequency, sums) in &window.channels {
                if self.inspected.contains_key(frequency) {
                    self.frame_counts
                        .insert((window_kind, *frequency), sums.frame_counts());
                }
            }
            let table = SignalTable {
                stream_ms,
                window: window_kind,
                coverage_s: window.coverage,
                receiver: self.receiver_strip(view, &window),
                rows: self.rows(view, &window),
            };
            self.outputs.push(SignalOutput::Table(table));
        }
        self.frames_due = true;
    }

    fn receiver_strip(&self, view: &ReceiverView<'_>, window: &Window) -> ReceiverStrip {
        ReceiverStrip {
            sdr_overflows: window.receiver.sdr_overflows,
            adc_overloads: window.receiver.adc_overloads,
            dropped_iq_batches: window.receiver.dropped_iq_batches,
            lo_ppm: round(view.manager.lo_error().map(|lo| lo.ppm()), 1_000.0),
            investigate: view.investigate.map(|investigate| InvestigateBuffer {
                window_s: investigate.window_seconds(),
                memory_bytes: investigate.memory_bytes() as u64,
            }),
            voice_channels: view.manager.active_channel_count() as u32,
        }
    }

    /// The table's rows: every channel heard in the window and every one
    /// with a receiver now, in frequency order.
    fn rows(&self, view: &ReceiverView<'_>, window: &Window) -> Vec<ChannelRow> {
        let active = view.manager.active_frequencies();
        let mut frequencies: BTreeSet<Frequency> = window.channels.keys().copied().collect();
        frequencies.insert(view.cc_frequency);
        frequencies.extend(active.iter().copied());
        let empty = Default::default();
        let lo_error = view.manager.lo_error();
        frequencies
            .into_iter()
            .take(MAX_ROWS)
            .map(|frequency| {
                let sums = window.channels.get(&frequency).unwrap_or(&empty);
                let role = if frequency == view.cc_frequency {
                    ChannelRole::Control
                } else if active.contains(&frequency) {
                    ChannelRole::Voice
                } else if sums.role == Some(Role::Voice) {
                    ChannelRole::VoiceIdle
                } else {
                    ChannelRole::AlternateControl
                };
                let lo_offset_hz = lo_error.map_or(0.0, |lo| lo.offset_hz(frequency));
                let row = sums.row(frequency, role, self.modulation, lo_offset_hz);
                ChannelRow {
                    nac: view
                        .cc_nac
                        .filter(|_| role == ChannelRole::Control)
                        .map(Nac::value),
                    ..row
                }
            })
            .collect()
    }

    /// An inspect event per inspected channel; once a second, a voice
    /// channel's carries its frame strip, one per window.
    fn emit_inspects(&mut self, view: &ReceiverView<'_>) {
        let frames_due = std::mem::take(&mut self.frames_due);
        let stream_ms = self.clock.stream_ms(view.sample_count);
        let inspected: Vec<(Frequency, BTreeSet<SignalWindow>)> = self
            .inspected
            .iter()
            .map(|(frequency, windows)| (*frequency, windows.clone()))
            .collect();
        for (frequency, windows) in inspected {
            let Inspected {
                state,
                profile,
                data,
                sync,
                shadow,
            } = self.scope_data(view, frequency);
            let inspect = SignalInspect {
                stream_ms,
                frequency_hz: frequency.hz(),
                state,
                profile,
                modulation: match self.modulation {
                    Modulation::Cqpsk => SignalModulation::Cqpsk,
                    Modulation::C4fm => SignalModulation::C4fm,
                },
                readouts: data.loops.readouts(),
                constellation: data.points.into_iter().collect(),
                eye: data.traces.into_iter().collect(),
                frames: None,
                sync,
                shadow: self.shadow_inspect(frequency, state, shadow).map(Box::new),
            };
            if frames_due && profile == LoopProfile::Voice {
                self.push_with_frames(frequency, &windows, &inspect);
            } else {
                self.outputs.push(SignalOutput::Inspect {
                    window: None,
                    inspect: Box::new(inspect),
                });
            }
        }
    }

    /// Push `inspect` once per window in `windows`, each with the voice
    /// channel's frame strip and that window's counts.
    fn push_with_frames(
        &mut self,
        frequency: Frequency,
        windows: &BTreeSet<SignalWindow>,
        inspect: &SignalInspect,
    ) {
        let cells = self
            .strips
            .get(&frequency)
            .map(FrameStrip::cells)
            .unwrap_or_default();
        for &window in windows {
            let counts = self
                .frame_counts
                .get(&(window, frequency))
                .cloned()
                .unwrap_or_default();
            let frames = WireFrameStrip {
                cells: cells.clone(),
                counts,
            };
            self.outputs.push(SignalOutput::Inspect {
                window: Some(window),
                inspect: Box::new(SignalInspect {
                    frames: Some(frames),
                    ..inspect.clone()
                }),
            });
        }
    }

    /// What the inspected channel at `frequency` gathered, and its state.
    fn scope_data(&mut self, view: &ReceiverView<'_>, frequency: Frequency) -> Inspected {
        if frequency == view.cc_frequency {
            let probe = self
                .cc_probe
                .as_mut()
                .filter(|probe| probe.tune == view.cc_tune);
            return Inspected::control(probe);
        }
        if view.manager.is_channel_active(frequency) {
            let scope = self.control.scope(frequency);
            let data = scope.take();
            let losses = self.voice_losses.get(&frequency).copied().unwrap_or(0);
            let sync = data.sync.map(|sync| SyncReadout { losses, ..sync });
            return Inspected {
                state: InspectState::Receiving,
                profile: LoopProfile::Voice,
                data,
                sync,
                shadow: scope.take_shadow(),
            };
        }
        self.voice_losses.remove(&frequency);
        Inspected {
            state: InspectState::NoReceiver,
            profile: LoopProfile::Voice,
            data: ScopeData::default(),
            sync: None,
            shadow: None,
        }
    }

    /// The shadow receiver of the channel at `frequency` in `state`, from
    /// its pair's `report`, if a session is on the channel.
    fn shadow_inspect(
        &self,
        frequency: Frequency,
        state: InspectState,
        report: Option<ShadowReport>,
    ) -> Option<ShadowInspect> {
        let spec = self
            .shadow
            .as_ref()
            .filter(|spec| spec.frequency == frequency)?;
        let overrides = spec.overrides.iter().map(|set| set.wire()).collect();
        let report = report.filter(|report| report.generation == spec.generation);
        let Some(report) = report.filter(|_| state == InspectState::Receiving) else {
            return Some(waiting_shadow(state, overrides));
        };
        let samples_per_ms = self.clock.samples_per_ms;
        let compare = report.compare(self.modulation, samples_per_ms);
        let state = if report.shadow.acquired_sample.is_some() {
            ShadowState::Receiving
        } else {
            ShadowState::Acquiring
        };
        Some(ShadowInspect {
            state,
            overrides,
            epoch_ms: Some(self.clock.stream_ms(report.epoch_sample)),
            readouts: report.data.loops.readouts(),
            constellation: report.data.points.into_iter().collect(),
            eye: report.data.traces.into_iter().collect(),
            sync: Some(report.sync),
            compare: Some(compare),
        })
    }
}

/// A shadow receiver with nothing to report yet: its chains are being
/// built beside the channel's receiver (`acquiring`), or the channel, in
/// `state`, has none (`no_receiver`).
fn waiting_shadow(state: InspectState, overrides: Vec<KnobValue>) -> ShadowInspect {
    ShadowInspect {
        state: match state {
            InspectState::Receiving => ShadowState::Acquiring,
            _ => ShadowState::NoReceiver,
        },
        overrides,
        epoch_ms: None,
        readouts: Default::default(),
        constellation: Vec::new(),
        eye: Vec::new(),
        sync: None,
        compare: None,
    }
}

impl Inspected {
    /// The control channel's, from its receiver's `probe`: what it
    /// gathered, its lock, and its shadow pair's report.
    fn control(probe: Option<&mut CcProbe>) -> Self {
        let mut inspected = Self {
            state: InspectState::Receiving,
            profile: LoopProfile::Control,
            data: ScopeData::default(),
            sync: None,
            shadow: None,
        };
        if let Some(probe) = probe {
            inspected.data = probe.probe.take();
            inspected.sync = Some(probe.probe.lock_state());
            inspected.shadow = probe.shadow.as_mut().map(ShadowPair::report);
        }
        inspected
    }
}

#[cfg(test)]
mod tests {
    use num_complex::Complex;
    use trunker_wire::SignalEvent;

    use super::*;
    use crate::channel_manager::{ChannelManagerConfig, IqDelivery};
    use crate::decode::quality::{CallQuality, EventQuality, FrameQuality};
    use crate::p25::nid::NidIntegrityPolicy;
    use crate::pipeline::PipelineConfig;
    use crate::pipeline::tests::{cqpsk_pipeline, synthetic_frames};
    use crate::sdr::passband::Passband;
    use crate::signal::SignalSubscription;
    use crate::signal::control::SignalSetup;
    use crate::vocoder::FrameClass;

    /// Wideband rate of the tests.
    const RATE: u32 = 96_000;
    const CENTER: u64 = 851_000_000;
    const CONTROL: Frequency = Frequency::from_hz(CENTER - 12_500);
    const ALTERNATE: Frequency = Frequency::from_hz(CENTER + 12_500);
    const IDLE_VOICE: Frequency = Frequency::from_hz(CENTER + 25_000);
    /// Beyond the usable band at [`RATE`].
    const FAR: Frequency = Frequency::from_hz(CENTER + 60_000);
    /// The followed site's NAC.
    const NAC: u16 = 0x293;

    /// What the decoder shows the feed: the channel manager and the
    /// control channel receiver.
    struct Decoder {
        manager: ChannelManager,
        cc_pipeline: ChannelPipeline,
        cc_tune: u64,
        cc_offset_hz: Option<f64>,
    }

    impl Decoder {
        fn view(&self) -> ReceiverView<'_> {
            ReceiverView {
                sample_count: self.manager.sample_count(),
                cc_frequency: CONTROL,
                cc_tune: self.cc_tune,
                cc_locked: true,
                cc_nac: Some(Nac::new(NAC)),
                cc_pipeline: &self.cc_pipeline,
                cc_offset_hz: self.cc_offset_hz,
                candidates: &[CONTROL, ALTERNATE, FAR],
                manager: &self.manager,
                sdr: None,
                investigate: None,
            }
        }
    }

    /// A feed with a decoder to watch.
    struct Harness {
        control: Arc<SignalControl>,
        feed: SignalFeed,
        decoder: Decoder,
        outputs: Vec<SignalOutput>,
    }

    impl Harness {
        fn new() -> Self {
            let control = Arc::new(
                SignalControl::new(SignalSetup {
                    system: "srrcs".into(),
                    device: "file".into(),
                    sample_rate: RATE,
                    center: Frequency::from_hz(CENTER),
                    passband: Passband::Flat,
                    modulation: Modulation::Cqpsk,
                })
                .unwrap(),
            );
            let manager = ChannelManager::new(ChannelManagerConfig {
                center_frequency: Frequency::from_hz(CENTER),
                sample_rate: RATE,
                call_timeout_seconds: 3.0,
                modulation: Modulation::Cqpsk,
                nid_integrity: NidIntegrityPolicy::default(),
                decode_audio: false,
                max_channels: None,
                iq_delivery: IqDelivery::Lossless,
                passband: Passband::Flat,
            })
            .unwrap();
            let cc_pipeline = ChannelPipeline::for_channelizer(PipelineConfig {
                sample_rate: RATE,
                modulation: Modulation::Cqpsk,
                nid_integrity: NidIntegrityPolicy::default(),
                sync_timeout_samples: None,
            })
            .unwrap();
            Self {
                feed: SignalFeed::new(Arc::clone(&control), Modulation::Cqpsk),
                control,
                decoder: Decoder {
                    manager,
                    cc_pipeline,
                    cc_tune: 0,
                    cc_offset_hz: None,
                },
                outputs: Vec::new(),
            }
        }

        /// Run the feed over `samples`, keeping its outputs.
        fn run(&mut self, samples: impl IntoIterator<Item = Complex<f32>>) {
            let mut inputs = Vec::new();
            for sample in samples {
                self.decoder.manager.process_sample(sample, &mut inputs);
                inputs.clear();
                if let Some(channelizer) = self.decoder.manager.completed_block() {
                    self.feed.on_block(channelizer, &self.decoder.view());
                    self.outputs.extend(self.feed.drain());
                }
            }
        }

        fn subscribe(
            &self,
            window: SignalWindow,
            inspect: Option<Frequency>,
        ) -> SignalSubscription {
            self.control
                .subscribe(window, inspect.map(Frequency::hz))
                .subscription
                .unwrap()
        }

        fn tables(&self) -> Vec<&SignalTable> {
            self.outputs
                .iter()
                .filter_map(|output| match output {
                    SignalOutput::Table(table) => Some(table),
                    _ => None,
                })
                .collect()
        }
    }

    /// `seconds` of a tone of power `dbfs` at `offset_hz` from the centre,
    /// switched on at `on_s` seconds.
    fn gated_tone(offset_hz: f64, dbfs: f64, on_s: f64, seconds: f64) -> Vec<Complex<f32>> {
        let amplitude = 10f64.powf(dbfs / 20.0) as f32;
        let rate = f64::from(RATE);
        (0..(seconds * rate) as usize)
            .map(|n| {
                if (n as f64) < on_s * rate {
                    return Complex::default();
                }
                let phase = std::f64::consts::TAU * offset_hz * n as f64 / rate;
                Complex::from_polar(amplitude, phase as f32)
            })
            .collect()
    }

    /// The power of the channel at `frequency` in `table`.
    fn table_power(table: &SignalTable, frequency: Frequency) -> Option<f64> {
        let row = table
            .rows
            .iter()
            .find(|row| row.frequency_hz == frequency.hz());
        row?.power_dbfs
    }

    /// A carrier keyed on exactly at a second boundary reads its whole
    /// power in that second and none in the one before: a second's
    /// spectrum covers the same span as its records.
    #[test]
    fn a_seconds_spectrum_covers_that_second() {
        let mut harness = Harness::new();
        let _subscription = harness.subscribe(SignalWindow::ThirtySeconds, None);
        let offset = ALTERNATE.hz() as f64 - CENTER as f64;
        harness.run(gated_tone(offset, -30.0, 1.0, 2.1));
        let tables = harness.tables();
        assert_eq!(tables.len(), 2);
        let before = table_power(tables[0], ALTERNATE);
        assert!(before.is_none_or(|db| db < -100.0), "{before:?}");
        // The newest second alone.
        let window = harness.feed.history.window(1, 1);
        let row = window.channels[&ALTERNATE].row(
            ALTERNATE,
            ChannelRole::AlternateControl,
            Modulation::Cqpsk,
            0.0,
        );
        let on = row.power_dbfs.unwrap();
        assert!((on + 30.0).abs() < 0.2, "{on} dBFS");
    }

    /// A control channel pipeline that has decided `frames` copies of the
    /// synthetic frames.
    fn pipeline_with_symbols(frames: usize) -> ChannelPipeline {
        let mut pipeline = cqpsk_pipeline(None);
        for _ in 0..frames {
            for sample in synthetic_frames() {
                pipeline.process_sample(sample);
            }
        }
        pipeline
    }

    /// Each tune builds a fresh receiver, so a control channel second
    /// counts the new receiver's symbols from its start, even back on the
    /// same frequency, and never less the old receiver's sums.
    #[test]
    fn a_new_control_channel_receiver_counts_from_its_start() {
        let Harness {
            mut feed,
            mut decoder,
            ..
        } = Harness::new();
        decoder.cc_pipeline = pipeline_with_symbols(1);
        let first = decoder.cc_pipeline.symbol_quality().symbols();
        assert!(first > 0);
        let second = feed.control_second(&decoder.view(), 0);
        assert_eq!(second.quality.symbols.symbols(), first);

        decoder.cc_pipeline = pipeline_with_symbols(2);
        decoder.cc_tune = 1;
        let both = decoder.cc_pipeline.symbol_quality().symbols();
        assert!(both > first);
        let second = feed.control_second(&decoder.view(), 1_000);
        assert_eq!(second.quality.symbols.symbols(), both, "from its start");
        let second = feed.control_second(&decoder.view(), 2_000);
        assert_eq!(second.quality.symbols.symbols(), 0, "nothing new");
    }

    /// The control channel keeps the CRC failures and sync losses noted
    /// during its second; the alternates in band get their role; records
    /// of channels that are none of these are dropped. In the table, a
    /// voice channel heard but no longer running is idle, and the control
    /// channel row alone carries the followed NAC, once there is one.
    #[test]
    fn channels_get_their_roles() {
        let harness = Harness::new();
        let mut channels = BTreeMap::new();
        let sync_losses = |count| CallQuality {
            sync_losses: count,
            ..CallQuality::default()
        };
        let noted = ChannelSecond {
            crc_failures: 2,
            quality: sync_losses(1),
            tsbks: 40,
            ..ChannelSecond::default()
        };
        channels.insert(CONTROL, noted);
        channels.insert(IDLE_VOICE, ChannelSecond::default());
        let control = ChannelSecond {
            role: Some(Role::Control),
            quality: sync_losses(3),
            ..ChannelSecond::default()
        };
        let view = harness.decoder.view();
        harness.feed.fill_roles(&mut channels, &view, control);
        let roles: Vec<(Frequency, Option<Role>)> = channels
            .iter()
            .map(|(frequency, record)| (*frequency, record.role))
            .collect();
        assert_eq!(
            roles,
            [
                (CONTROL, Some(Role::Control)),
                (ALTERNATE, Some(Role::Alternate))
            ]
        );
        assert_eq!(channels[&CONTROL].crc_failures, 2);
        assert_eq!(channels[&CONTROL].quality.sync_losses, 4);
        assert_eq!(channels[&CONTROL].tsbks, 40, "#274");

        let mut voice = ChannelSecond::default();
        voice.add_voice(&EventQuality {
            frame: Some(FrameQuality {
                class: FrameClass::Clean,
                corrected_bits: 0,
                encrypted: false,
            }),
            ..EventQuality::default()
        });
        channels.insert(IDLE_VOICE, voice);
        let mut history = History::default();
        history.push(
            0,
            Second {
                receiver: ReceiverCounts::default(),
                channels,
            },
        );
        let window = history.window(0, 30);
        let rows = harness.feed.rows(&view, &window);
        let roles: Vec<(u64, ChannelRole, Option<u16>)> = rows
            .iter()
            .map(|row| (row.frequency_hz, row.role, row.nac))
            .collect();
        assert_eq!(
            roles,
            [
                (CONTROL.hz(), ChannelRole::Control, Some(NAC)),
                (ALTERNATE.hz(), ChannelRole::AlternateControl, None),
                (IDLE_VOICE.hz(), ChannelRole::VoiceIdle, None),
            ],
            "the followed NAC on the control row alone (#280)"
        );
        let unlocked = ReceiverView {
            cc_nac: None,
            ..view
        };
        let rows = harness.feed.rows(&unlocked, &window);
        assert!(rows.iter().all(|row| row.nac.is_none()), "never locked");
    }

    /// Subscribers on two windows inspecting one voice channel: an
    /// inspect event four times a second, and once a second one per
    /// window carrying the frame strip and that window's counts.
    #[test]
    fn frames_go_once_a_second_to_each_window() {
        let mut harness = Harness::new();
        let _short = harness.subscribe(SignalWindow::ThirtySeconds, Some(IDLE_VOICE));
        let _long = harness.subscribe(SignalWindow::FiveMinutes, Some(IDLE_VOICE));
        harness.run(gated_tone(0.0, -60.0, 0.0, 2.1));
        let mut plain = 0;
        let mut with_frames = BTreeMap::<SignalWindow, u32>::new();
        for output in &harness.outputs {
            let SignalOutput::Inspect { window, inspect } = output else {
                continue;
            };
            assert_eq!(inspect.frequency_hz, IDLE_VOICE.hz());
            assert_eq!(inspect.state, InspectState::NoReceiver);
            match window {
                Some(window) => {
                    assert!(inspect.frames.is_some());
                    *with_frames.entry(*window).or_default() += 1;
                }
                None => plain += 1,
            }
        }
        let windows = [SignalWindow::ThirtySeconds, SignalWindow::FiveMinutes];
        assert_eq!(with_frames, windows.map(|window| (window, 2)).into());
        // 8 inspect times in 2.1 s, two of them with frames.
        assert_eq!(plain, 6);
    }

    /// The feed measures only while someone subscribes: when the last
    /// subscriber leaves it forgets its records, and a new one starts
    /// from nothing. Only the log goes on.
    #[test]
    fn records_are_kept_only_while_subscribed() {
        let mut harness = Harness::new();
        let tone = || gated_tone(0.0, -60.0, 0.0, 1.05);
        let subscription = harness.subscribe(SignalWindow::ThirtySeconds, None);
        harness.run(tone());
        assert_eq!(harness.tables().len(), 1);
        drop(subscription);
        harness.outputs.clear();
        harness.run(tone());
        assert!(harness.outputs.is_empty(), "{:?}", harness.outputs);
        assert_eq!(harness.feed.history.window(u64::MAX, 3_600).coverage, 0);

        let subscribed = harness.control.subscribe(SignalWindow::ThirtySeconds, None);
        assert!(matches!(subscribed.replies[0], SignalEvent::Info(_)));
        harness.run(tone());
        let tables = harness.tables();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].coverage_s, 1, "a fresh start");
    }

    /// The table's offset is the carrier's from its nominal frequency
    /// less the LO correction now: about 0 on the control channel, whose
    /// offset the correction comes from.
    #[test]
    fn the_offset_is_read_against_the_lo_correction() {
        let mut harness = Harness::new();
        let lo = crate::dsp::afc::LoError::from_offset(452.0, CONTROL).unwrap();
        harness.decoder.manager.set_lo_error(lo);
        harness.decoder.cc_offset_hz = Some(452.0);
        let _subscription = harness.subscribe(SignalWindow::ThirtySeconds, None);
        harness.run(gated_tone(0.0, -60.0, 0.0, 1.05));
        let tables = harness.tables();
        let row = tables[0]
            .rows
            .iter()
            .find(|row| row.frequency_hz == CONTROL.hz())
            .unwrap();
        assert_eq!(row.offset_hz, Some(0.0));
    }
}
