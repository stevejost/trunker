//! The decode thread's side of the signal feed (design §3, §4).
//!
//! [`SignalFeed`] runs on the decode thread. Once per channelizer block it
//! looks for new subscribers (one atomic load), and while anyone
//! subscribes it measures the band's spectrum, keeps the channels'
//! per-second records and builds the feed's messages on the stream clock:
//! a spectrum row every 200 ms, the inspected channels every 250 ms, and
//! the tables every second. It never writes to the decoder's output and
//! never takes from the pipelines' sums.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use trunker_wire::{
    ChannelRole, ChannelRow, FrameCounts, FrameStrip as WireFrameStrip, InspectState,
    InvestigateBuffer, LogEntry, LogKind, LoopProfile, ReceiverStrip, SignalInspect,
    SignalModulation, SignalTable, SignalWindow, SpectrumRow,
};

use crate::call_stream::CallInput;
use crate::channel_manager::{ChannelManager, VoiceChannelEvent};
use crate::dsp::channelizer::Channelizer;
use crate::dsp::quality::SymbolQuality;
use crate::investigate::InvestigateHandle;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::{Frequency, TalkgroupId};
use crate::p25::voice::crypto::CryptoAlgorithm;
use crate::pipeline::{ChannelPipeline, Modulation};
use crate::sdr::sample_source::SdrStatsHandles;
use crate::signal::SignalOutput;
use crate::signal::control::SignalControl;
use crate::signal::history::{ChannelSecond, History, ReceiverCounts, Role, Second, Window};
use crate::signal::log::{ReceiverLog, entry};
use crate::signal::probe::{ScopeData, SignalProbe, round};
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
    /// Whether the control channel is locked.
    pub cc_locked: bool,
    /// The control channel receiver's pipeline.
    pub cc_pipeline: &'a ChannelPipeline,
    /// Every control channel candidate.
    pub candidates: &'a [Frequency],
    /// The voice channels.
    pub manager: &'a ChannelManager,
    /// The radio's counters, when live.
    pub sdr: Option<&'a SdrStatsHandles>,
    /// The investigate buffer, when on.
    pub investigate: Option<&'a InvestigateHandle>,
}

/// Cumulative counters as last read, so each second gets the change.
#[derive(Debug, Default)]
struct Baselines {
    cc: Option<(Frequency, SymbolQuality, u64)>,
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
    cc_probe: Option<(Frequency, SignalProbe)>,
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
        let second = u64::from(self.control.setup().sample_rate);
        if due(&mut self.clock.next_second, now, second) {
            self.end_second(view);
        }
        let step = Clock::interval(self.clock.samples_per_ms, ROW_INTERVAL_MS);
        if due(&mut self.clock.next_row, now, step) {
            self.emit_row(now);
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
        self.control.inspect_only(&inspected);
        self.strips
            .retain(|frequency, _| inspected.contains(frequency));
        if !self.is_active() {
            self.spectrum.clear();
            self.current.clear();
            self.cc_probe = None;
        }
    }

    /// The probe the control channel at `frequency` runs this block's
    /// samples through, if it is inspected; give it back with
    /// [`return_cc_probe`](Self::return_cc_probe).
    pub(crate) fn take_cc_probe(&mut self, frequency: Frequency) -> Option<SignalProbe> {
        if !self.inspected.contains_key(&frequency) {
            self.cc_probe = None;
            return None;
        }
        match self.cc_probe.take() {
            Some((tuned, probe)) if tuned == frequency => Some(probe),
            _ => Some(SignalProbe::new(self.modulation)),
        }
    }

    /// Give back the control channel's probe.
    pub(crate) fn return_cc_probe(&mut self, frequency: Frequency, probe: SignalProbe) {
        self.cc_probe = Some((frequency, probe));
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
    /// the last, read without taking them.
    fn control_second(&mut self, view: &ReceiverView<'_>, stream_ms: u64) -> ChannelSecond {
        let frequency = view.cc_frequency;
        let symbols = *view.cc_pipeline.symbol_quality();
        let resets = view.cc_pipeline.sync_timeout_resets();
        let (new_symbols, new_resets) = match self.baselines.cc {
            Some((tuned, seen, seen_resets)) if tuned == frequency => {
                (symbols.since(&seen), resets.saturating_sub(seen_resets))
            }
            _ => (symbols, resets),
        };
        self.baselines.cc = Some((frequency, symbols, resets));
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
        if let Some(offset) = view.cc_pipeline.carrier_offset_hz() {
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
        *record = control;
        record.crc_failures += crc_failures;
        record.quality.sync_losses += sync_losses;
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
                sums.row(frequency, role, self.modulation)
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
            let (state, profile, data) = self.scope_data(view, frequency);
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
            };
            if frames_due && profile == LoopProfile::Voice {
                self.push_with_frames(frequency, &windows, &inspect);
            } else {
                self.outputs.push(SignalOutput::Inspect {
                    window: None,
                    inspect,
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
                inspect: SignalInspect {
                    frames: Some(frames),
                    ..inspect.clone()
                },
            });
        }
    }

    /// What the inspected channel at `frequency` gathered, and its state.
    fn scope_data(
        &mut self,
        view: &ReceiverView<'_>,
        frequency: Frequency,
    ) -> (InspectState, LoopProfile, ScopeData) {
        if frequency == view.cc_frequency {
            let data = match &mut self.cc_probe {
                Some((tuned, probe)) if *tuned == frequency => probe.take(),
                _ => ScopeData::default(),
            };
            return (InspectState::Receiving, LoopProfile::Control, data);
        }
        if view.manager.is_channel_active(frequency) {
            let data = self.control.scope(frequency).take();
            return (InspectState::Receiving, LoopProfile::Voice, data);
        }
        (
            InspectState::NoReceiver,
            LoopProfile::Voice,
            ScopeData::default(),
        )
    }
}
