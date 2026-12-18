//! The probe's [`Probe`]: writes the taps asked for and feeds `--stats`.

use std::path::Path;

use anyhow::{Result, bail};
use num_complex::Complex;
use serde_json::{Value, json};

use super::pulse::{CarrierTrack, PulseCollector, PulseUnit, PulseWriter, SymbolRecord, fit_pulse};
use super::stats::Stats;
use super::taps::{EventTap, StreamTap, TapId};
use crate::dsp::afc::rotation_per_symbol;
use crate::dsp::agc::Agc;
use crate::dsp::costas::CostasLoop;
use crate::dsp::gardner::GardnerTed;
use crate::dsp::probe::{Probe, SyncTap};
use crate::dsp::quality::level_error;
use crate::p25::consts::SYMBOL_RATE;
use crate::p25::error::P25Error;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::types::Dibit;
use crate::pipeline::CHANNEL_RATE;

/// Nominal samples per symbol, for the omega deviation.
const NOMINAL_OMEGA: f64 = CHANNEL_RATE as f64 / SYMBOL_RATE as f64;

/// The open stream taps.
#[derive(Default)]
struct Streams {
    if_tap: Option<StreamTap>,
    agc: Option<StreamTap>,
    rx_filter: Option<StreamTap>,
    gardner: Option<StreamTap>,
    carrier: Option<StreamTap>,
    slicer: Option<StreamTap>,
    c4fm: Option<StreamTap>,
}

/// The pulse tap: framing TSDUs, and their output.
struct PulseTap {
    collector: PulseCollector,
    writer: PulseWriter,
}

/// Records the taps and statistics of one probe run.
pub struct Recorder {
    /// IF samples seen.
    if_count: u64,
    /// Symbols decided.
    symbol_count: u64,
    streams: Streams,
    sync: Option<EventTap>,
    framing: Option<EventTap>,
    pulse: Option<PulseTap>,
    stats: Option<Stats>,
    /// `probe_stats` lines of finished seconds, not yet printed.
    lines: Vec<Value>,
    /// IF instant of the symbol being decided (from the Gardner tap).
    symbol_if_time: f64,
    /// Carrier rotation (AFC offset plus Costas phase) after the symbol
    /// being decided, in radians per symbol.
    symbol_carrier_rotation: f32,
    /// How pulse fits remove the carrier.
    track: CarrierTrack,
}

impl Recorder {
    /// A recorder writing `taps` into `dir`, and keeping statistics if
    /// `stats`; pulse fits remove the carrier with `track`.
    pub fn new(
        dir: Option<&Path>,
        taps: &[TapId],
        stats: bool,
        track: CarrierTrack,
    ) -> Result<Self> {
        let mut recorder = Self {
            if_count: 0,
            symbol_count: 0,
            streams: Streams::default(),
            sync: None,
            framing: None,
            pulse: None,
            stats: stats.then(Stats::default),
            lines: Vec::new(),
            symbol_if_time: 0.0,
            symbol_carrier_rotation: 0.0,
            track,
        };
        if taps.is_empty() {
            return Ok(recorder);
        }
        let Some(dir) = dir else {
            bail!("--tap needs --tap-dir DIR to write into");
        };
        for &tap in taps {
            recorder.open(dir, tap)?;
        }
        Ok(recorder)
    }

    /// Open `tap` in `dir`.
    fn open(&mut self, dir: &Path, tap: TapId) -> Result<()> {
        let stream = || StreamTap::create(dir, tap).map(Some);
        match tap {
            TapId::If => self.streams.if_tap = stream()?,
            TapId::Agc => self.streams.agc = stream()?,
            TapId::RxFilter => self.streams.rx_filter = stream()?,
            TapId::Gardner => self.streams.gardner = stream()?,
            TapId::Carrier => self.streams.carrier = stream()?,
            TapId::Slicer => self.streams.slicer = stream()?,
            TapId::C4fm => self.streams.c4fm = stream()?,
            TapId::Sync => self.sync = Some(EventTap::create(dir, tap)?),
            TapId::Framing => self.framing = Some(EventTap::create(dir, tap)?),
            TapId::Pulse => {
                self.pulse = Some(PulseTap {
                    collector: PulseCollector::default(),
                    writer: PulseWriter::create(dir)?,
                })
            }
        }
        Ok(())
    }

    /// The `probe_stats` lines of seconds finished since the last call.
    pub fn take_lines(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.lines)
    }

    /// Note a pipeline event: framing tap and statistics.
    pub fn note_event(&mut self, event: &ReceiverEvent) {
        let detail = describe_event(event);
        if let Some(stats) = self.stats.as_mut() {
            let interval = &mut stats.current;
            match event {
                ReceiverEvent::Nid(nid) if nid.integrity_ok => interval.nids += 1,
                ReceiverEvent::Nid(_) | ReceiverEvent::Error(P25Error::NidRejected { .. }) => {
                    interval.nid_failures += 1
                }
                ReceiverEvent::Tsbk(_) => interval.tsbks += 1,
                ReceiverEvent::VoiceFrame(frame) => interval
                    .voice_frame_errors
                    .add(frame.errors.iter().sum::<usize>() as f64),
                _ => {}
            }
        }
        self.framing_event(detail);
    }

    /// Note changes of the pipeline's framing counters since the last
    /// call: coasts, rejected coasts and sync-timeout resets.
    pub fn note_counters(&mut self, coasts: u64, rejected: u64, resets: u64) {
        if let Some(stats) = self.stats.as_mut() {
            stats.current.coasts += coasts;
            stats.current.coasts_rejected += rejected;
            stats.current.sync_timeout_resets += resets;
        }
        for (count, name) in [
            (coasts, "coast"),
            (rejected, "coast_rejected"),
            (resets, "sync_timeout_reset"),
        ] {
            for _ in 0..count {
                self.framing_event(json!({"event": name}));
            }
        }
    }

    /// Write one framing event, stamped with the IF sample and symbol.
    fn framing_event(&mut self, mut event: Value) {
        let Some(tap) = self.framing.as_mut() else {
            return;
        };
        if let Some(object) = event.as_object_mut() {
            object.insert("if_index".to_string(), json!(self.if_count));
            object.insert("symbol".to_string(), json!(self.symbol_count));
        }
        tap.write(&event);
    }

    /// The `probe_summary` lines for the whole run (with `--stats`).
    pub fn summary(&mut self) -> Vec<Value> {
        self.stats.as_mut().map(Stats::summary).unwrap_or_default()
    }

    /// Flush every tap and write the stream headers, each with `extra`
    /// (and TP1 with `if_header` instead, its clip sidecar).
    pub fn finish(self, extra: &Value, if_header: Value) -> Result<()> {
        let streams = self.streams;
        if let Some(tap) = streams.if_tap {
            tap.finish(if_header)?;
        }
        let symbol_rate = json!({"rate_hz": f64::from(CHANNEL_RATE) / NOMINAL_OMEGA});
        let if_rate = json!({"rate_hz": CHANNEL_RATE});
        for (tap, rate) in [
            (streams.agc, &if_rate),
            (streams.rx_filter, &if_rate),
            (streams.c4fm, &if_rate),
            (streams.gardner, &symbol_rate),
            (streams.carrier, &symbol_rate),
            (streams.slicer, &symbol_rate),
        ] {
            if let Some(tap) = tap {
                let mut header = extra.clone();
                if let (Some(header), Some(rate)) = (header.as_object_mut(), rate.as_object()) {
                    header.extend(rate.clone());
                }
                tap.finish(header)?;
            }
        }
        for tap in [self.sync, self.framing].into_iter().flatten() {
            tap.finish()?;
        }
        if let Some(pulse) = self.pulse {
            pulse.writer.finish()?;
        }
        Ok(())
    }

    /// Fit and write a finished pulse unit.
    fn pulse_unit(&mut self, unit: &PulseUnit) {
        let fit = fit_pulse(unit, self.track).ok();
        if let Some(pulse) = self.pulse.as_mut()
            && let Err(error) = pulse.writer.write(unit, fit.as_ref())
        {
            tracing::warn!(%error, "cannot write the pulse tap");
        }
        if let (Some(stats), Some(fit)) = (self.stats.as_mut(), fit) {
            stats.current.pulses.push(fit);
        }
    }
}

/// A receiver event as a framing tap record.
fn describe_event(event: &ReceiverEvent) -> Value {
    match event {
        ReceiverEvent::Nid(nid) => json!({"event": "nid", "nac": nid.access_code.value(),
            "duid": nid.data_unit.to_bits(), "integrity_ok": nid.integrity_ok}),
        ReceiverEvent::Tsbk(tsbk) => json!({"event": "tsbk", "opcode": tsbk.header.opcode.raw(),
            "last_block": tsbk.header.last_block}),
        ReceiverEvent::VoiceFrame(frame) => json!({"event": "voice_frame", "errors": frame.errors}),
        ReceiverEvent::LinkControl(_) => json!({"event": "link_control"}),
        ReceiverEvent::CryptoControl(_) => json!({"event": "crypto_control"}),
        ReceiverEvent::VoiceHeader(_) => json!({"event": "voice_header"}),
        ReceiverEvent::DataFragment(_) => json!({"event": "data_fragment"}),
        ReceiverEvent::Error(error) => json!({"event": "error", "message": error.to_string()}),
    }
}

impl Probe for Recorder {
    fn if_sample(&mut self, sample: Complex<f32>) {
        if let Some(tap) = self.streams.if_tap.as_mut() {
            tap.f32(sample.re).f32(sample.im).end();
        }
        if let Some(stats) = self.stats.as_mut() {
            stats.current.if_power.add(f64::from(sample.norm_sqr()));
        }
        let unit = self
            .pulse
            .as_mut()
            .and_then(|pulse| pulse.collector.if_sample(sample));
        if let Some(unit) = unit {
            self.pulse_unit(&unit);
        }
        self.if_count += 1;
        if self.if_count.is_multiple_of(u64::from(CHANNEL_RATE))
            && let Some(stats) = self.stats.as_mut()
        {
            self.lines.extend(stats.end_second());
        }
    }

    fn agc(&mut self, output: Complex<f32>, agc: &Agc) {
        if let Some(tap) = self.streams.agc.as_mut() {
            tap.f32(output.re).f32(output.im).f32(agc.gain()).end();
        }
        if let Some(stats) = self.stats.as_mut() {
            stats
                .current
                .agc_gain_db
                .add(20.0 * f64::from(agc.gain()).log10());
            stats
                .current
                .agc_output_power
                .add(f64::from(output.norm_sqr()));
        }
    }

    fn rx_filter(&mut self, output: Complex<f32>) {
        if let Some(tap) = self.streams.rx_filter.as_mut() {
            tap.f32(output.re).f32(output.im).end();
        }
    }

    fn gardner(&mut self, gardner: &GardnerTed, if_delay: f32) {
        // The newest IF sample is the last one counted.
        self.symbol_if_time = self.if_count as f64 - 1.0 - f64::from(if_delay);
        if let Some(tap) = self.streams.gardner.as_mut() {
            let symbol = gardner.last_symbol();
            tap.f64(self.symbol_if_time)
                .f32(symbol.re)
                .f32(symbol.im)
                .f32(gardner.last_fraction())
                .f32(gardner.omega())
                .f32(gardner.last_raw_error())
                .f32(gardner.last_error())
                .end();
        }
        if let Some(stats) = self.stats.as_mut() {
            let error = gardner.last_error();
            stats.current.gardner_error.add(f64::from(error));
            if error.abs() >= gardner.error_clip() {
                stats.current.gardner_clipped += 1;
            }
            stats
                .current
                .omega_deviation
                .add(f64::from(gardner.omega()) - NOMINAL_OMEGA);
        }
    }

    fn carrier(&mut self, product: Complex<f32>, costas: &CostasLoop, afc_offset_hz: f64) {
        // The whole rotation per symbol: the AFC's offset plus what the
        // Costas loop holds.
        let rotation = f64::from(costas.phase()) + rotation_per_symbol(afc_offset_hz);
        self.symbol_carrier_rotation = rotation as f32;
        if let Some(tap) = self.streams.carrier.as_mut() {
            tap.f32(product.re)
                .f32(product.im)
                .f32(costas.phase())
                .f32(costas.frequency())
                .f32(costas.last_error())
                .f32(afc_offset_hz as f32)
                .end();
        }
        if let Some(stats) = self.stats.as_mut() {
            stats.current.carrier_rotation.add(rotation);
            stats
                .current
                .costas_detector
                .add(f64::from(costas.last_error()));
        }
    }

    fn c4fm(&mut self, discriminator: f32, baseband: f32) {
        if let Some(tap) = self.streams.c4fm.as_mut() {
            tap.f32(discriminator).f32(baseband).end();
        }
    }

    fn slicer(&mut self, level: f32, dibit: Dibit) {
        if let Some(tap) = self.streams.slicer.as_mut() {
            tap.f32(level).u8(dibit.bits()).end();
        }
        if let Some(stats) = self.stats.as_mut() {
            stats.current.level_error.add(f64::from(level_error(level)));
        }
        if let Some(pulse) = self.pulse.as_mut() {
            pulse.collector.symbol(SymbolRecord {
                dibit,
                if_time: self.symbol_if_time,
                carrier_rotation: self.symbol_carrier_rotation,
            });
        }
        self.symbol_count += 1;
    }

    fn sync(&mut self, sync: &SyncTap) {
        if let Some(tap) = self.sync.as_mut() {
            let (upper, mid, lower) = sync.thresholds;
            tap.write(
                &json!({"if_index": self.if_count, "symbol": self.symbol_count,
                "bit_errors": sync.bit_errors, "upper": upper, "mid": mid, "lower": lower,
                "spacing_symbols": sync.spacing_symbols, "ignored": sync.ignored}),
            );
        }
        if let Some(stats) = self.stats.as_mut() {
            stats
                .current
                .sync_bit_errors
                .add(f64::from(sync.bit_errors));
            stats.current.syncs_ignored += u64::from(sync.ignored);
        }
        if let Some(pulse) = self.pulse.as_mut()
            && !sync.ignored
        {
            pulse.collector.sync();
        }
    }
}
