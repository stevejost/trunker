//! Wideband call-stream regression test (#93).
//!
//! Runs the first two minutes of the Sacramento SRRCS wideband capture
//! through `decode_trunked` with a collecting [`EventSink`] and checks the
//! call event contract that `p25 trunk --serve` relies on:
//!
//! - every `Started` is followed by exactly one `Ended` with the same id,
//!   including calls still open at shutdown;
//! - audio only arrives between a call's start and end, with sequences
//!   counting 0, 1, 2, ... and never exceeding the call's `frame_count`;
//! - call ids are unique;
//! - every call's talkgroup was named by a voice grant on the control channel;
//! - nearly every decoded audio frame is attributed to a call.
//!
//! The capture is git-ignored (4.5 GB), so the test is `#[ignore]`. A
//! missing capture fails the test unless `TRUNKER_ALLOW_MISSING_SAMPLES=1`
//! is set; set `TRUNKER_WIDEBAND_IQ` to read it from another path. Run with:
//!
//! ```text
//! cargo test --release -p trunker --test wideband_call_stream -- --ignored
//! ```

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use trunker::call_stream::CallEvent;
use trunker::decode::trunked::{self, TrunkedDecoderConfig};
use trunker::decode::{DecoderEvent, EventSink};
use trunker::dsp::channelizer::FrontEnd;
use trunker::output::call_writer::AudioFormat;
use trunker::p25::nid::NidIntegrityPolicy;
use trunker::p25::tsbk::TsbkPayload;
use trunker::pipeline::Modulation;
use trunker::sdr::cf32_reader::Cf32Reader;
use trunker::sdr::sample_source::SampleSource;

use common::{Sample, require_sample};

/// Wideband capture.
const WIDEBAND: Sample = Sample {
    path: "samples/iq/srrcs_wideband_852350000_2400k_cf32.iq",
    variable: "TRUNKER_WIDEBAND_IQ",
};

/// Capture sample rate in samples per second.
const SAMPLE_RATE: u32 = 2_400_000;

/// Capture center frequency (also the control channel) in hertz.
const CENTER_FREQUENCY_HZ: u64 = 852_350_000;

/// Seconds between heartbeats; heartbeats are counted in samples, so they
/// double as a deterministic clock for bounding the run.
const HEARTBEAT_SECONDS: u64 = 10;

/// Heartbeats to run before the sink asks the decoder to stop
/// (12 x 10 s = 120 s of signal).
const HEARTBEATS_TO_RUN: u32 = 12;

/// Fewest announced calls expected in the first 120 s. The full 248 s
/// capture carries about 60 calls; this guards against a silent pipeline.
const MIN_CALLS: usize = 15;

/// Fewest decoded audio frames that must be attributed to a call.
/// Frames heard after a terminator but before the next grant refresh
/// belong to no call and are expected to be dropped (a few percent).
const MIN_ATTRIBUTED_FRACTION: f64 = 0.95;

/// An SRRCS supergroup (Motorola group regroup patch). Its calls are
/// granted only by Motorola group regroup grants (MFID $90).
const SRRCS_SUPERGROUP: u16 = 3705;

/// Fewest calls whose start names a non-zero source unit. A call spawned by
/// a grant update carries no source until a grant names one. All 35 calls
/// in the first 120 s had one when this was written; before the
/// GRP_V_CH_GRANT layout fix (#107) none did.
const MIN_SOURCED_FRACTION: f64 = 0.9;

/// One call as seen through the sink.
#[derive(Debug, Default)]
struct CallRecord {
    talkgroup: u16,
    source: Option<u32>,
    audio_sequences: Vec<u32>,
    frame_count: Option<u32>,
    ended: bool,
}

/// Collects call events and checks ordering as they arrive.
#[derive(Default)]
struct CollectingSink {
    calls: HashMap<u64, CallRecord>,
    start_order: Vec<u64>,
    grant_talkgroups: HashSet<u16>,
    supergroup_grants: HashSet<u16>,
    decoded_audio_frames: usize,
    heartbeats: u32,
    violations: Vec<String>,
}

impl CollectingSink {
    fn record_call_event(&mut self, event: CallEvent) {
        match event {
            CallEvent::Started(start) => {
                let id = start.id.value();
                if self.calls.contains_key(&id) {
                    self.violations.push(format!("call {id} started twice"));
                }
                let record = CallRecord {
                    talkgroup: start.talkgroup.value(),
                    source: start.source.map(|source| source.value()),
                    ..CallRecord::default()
                };
                self.calls.insert(id, record);
                self.start_order.push(id);
            }
            CallEvent::Audio(audio) => {
                let id = audio.id.value();
                match self.calls.get_mut(&id) {
                    Some(call) if !call.ended => call.audio_sequences.push(audio.sequence),
                    Some(_) => self
                        .violations
                        .push(format!("audio for call {id} after end")),
                    None => self
                        .violations
                        .push(format!("audio for unstarted call {id}")),
                }
            }
            CallEvent::Updated(update) => {
                let id = update.id.value();
                if self.calls.get(&id).is_none_or(|call| call.ended) {
                    self.violations
                        .push(format!("update for call {id} outside start..end"));
                }
            }
            CallEvent::Ended(end) => {
                let id = end.id.value();
                match self.calls.get_mut(&id) {
                    Some(call) if !call.ended => {
                        call.ended = true;
                        call.frame_count = Some(end.frame_count);
                    }
                    Some(_) => self.violations.push(format!("call {id} ended twice")),
                    None => self
                        .violations
                        .push(format!("call {id} ended before start")),
                }
            }
        }
    }

    /// Record the talkgroup of every voice grant, read straight from the
    /// payload so this oracle shares no code with the decoder's
    /// `voice_grants`. Supergroups from Motorola grants are also kept apart.
    fn record_grant_talkgroups(&mut self, payload: &TsbkPayload) {
        let (talkgroups, supergroup) = match payload {
            TsbkPayload::GroupVoiceChannelGrant { talkgroup, .. }
            | TsbkPayload::GroupVoiceChannelGrantUpdateExplicit { talkgroup, .. } => {
                (vec![*talkgroup], false)
            }
            TsbkPayload::GroupVoiceChannelGrantUpdate {
                talkgroup_a,
                talkgroup_b,
                ..
            } => (vec![*talkgroup_a, *talkgroup_b], false),
            TsbkPayload::MotorolaGroupRegroupChannelGrant { supergroup, .. } => {
                (vec![*supergroup], true)
            }
            TsbkPayload::MotorolaGroupRegroupChannelGrantUpdate {
                supergroup_a,
                supergroup_b,
                ..
            } => (vec![*supergroup_a, *supergroup_b], true),
            _ => return,
        };
        for talkgroup in talkgroups {
            self.grant_talkgroups.insert(talkgroup.value());
            if supergroup {
                self.supergroup_grants.insert(talkgroup.value());
            }
        }
    }

    /// Calls whose start named a non-zero source unit.
    fn sourced_calls(&self) -> usize {
        let sourced = |call: &&CallRecord| call.source.is_some_and(|source| source != 0);
        self.calls.values().filter(sourced).count()
    }

    /// Whether a call on `talkgroup` started and a Motorola grant named it.
    fn has_supergroup_call(&self, talkgroup: u16) -> bool {
        self.supergroup_grants.contains(&talkgroup)
            && self.calls.values().any(|call| call.talkgroup == talkgroup)
    }

    fn attributed_audio_frames(&self) -> usize {
        self.calls.values().map(|c| c.audio_sequences.len()).sum()
    }
}

impl EventSink for CollectingSink {
    fn handle(&mut self, event: DecoderEvent) -> bool {
        match event {
            DecoderEvent::Call(call_event) => self.record_call_event(call_event),
            DecoderEvent::Tsbk(tsbk) => self.record_grant_talkgroups(&tsbk.payload),
            DecoderEvent::AudioFrame { .. } => self.decoded_audio_frames += 1,
            DecoderEvent::Heartbeat { .. } => self.heartbeats += 1,
            _ => {}
        }
        self.heartbeats < HEARTBEATS_TO_RUN
    }
}

fn decoder_config() -> TrunkedDecoderConfig {
    TrunkedDecoderConfig {
        sample_rate: SAMPLE_RATE,
        center_frequency: CENTER_FREQUENCY_HZ,
        cc_offset_hz: 0.0,
        modulation: Modulation::Cqpsk,
        nid_integrity: NidIntegrityPolicy::Strict,
        call_timeout: 3.0,
        decode_audio: true,
        output_dir: None,
        audio_format: AudioFormat::Wav,
        max_voices: None,
        json_output: false,
        heartbeat_seconds: HEARTBEAT_SECONDS,
        control_channels: Vec::new(),
        realtime: false,
        front_end: FrontEnd::default(),
    }
}

/// Collect every contract violation found in the finished run.
fn contract_violations(sink: &CollectingSink) -> Vec<String> {
    let mut violations = sink.violations.clone();
    for id in &sink.start_order {
        let call = &sink.calls[id];
        let count = call.audio_sequences.len() as u32;
        if !call.ended {
            violations.push(format!("call {id} never ended"));
        }
        if !call.audio_sequences.iter().copied().eq(0..count) {
            violations.push(format!("call {id} audio sequences not 0..{count}"));
        }
        if call.frame_count.is_some_and(|frames| frames < count.max(1)) {
            violations.push(format!("call {id} frame_count below audio count {count}"));
        }
        if !sink.grant_talkgroups.contains(&call.talkgroup) {
            violations.push(format!(
                "call {id} talkgroup {} never granted",
                call.talkgroup
            ));
        }
    }
    violations
}

#[test]
#[ignore = "needs the 4.5 GB wideband capture in samples/iq/"]
fn wideband_call_events_hold_contract() {
    let Some(path) = require_sample(&WIDEBAND) else {
        return;
    };
    let reader = Cf32Reader::open(&path, SAMPLE_RATE).expect("open wideband capture");
    let mut source = SampleSource::Cf32(reader);
    let running = Arc::new(AtomicBool::new(true));
    let mut sink = CollectingSink::default();

    trunked::decode_trunked(&mut source, &decoder_config(), &running, Some(&mut sink))
        .expect("decode_trunked should finish cleanly");

    let violations = contract_violations(&sink);
    eprintln!(
        "calls={} sourced_calls={} attributed_audio={} decoded_audio={} \
         granted_talkgroups={} supergroups={:?}",
        sink.start_order.len(),
        sink.sourced_calls(),
        sink.attributed_audio_frames(),
        sink.decoded_audio_frames,
        sink.grant_talkgroups.len(),
        sink.supergroup_grants,
    );
    assert!(
        violations.is_empty(),
        "call contract violations: {violations:#?}"
    );
    assert_eq!(
        sink.heartbeats, HEARTBEATS_TO_RUN,
        "run was not bounded by heartbeats"
    );
    assert!(
        sink.start_order.len() >= MIN_CALLS,
        "only {} calls announced in {} s, expected at least {MIN_CALLS}",
        sink.start_order.len(),
        u64::from(HEARTBEATS_TO_RUN) * HEARTBEAT_SECONDS
    );
    let attributed = sink.attributed_audio_frames();
    let fraction = attributed as f64 / sink.decoded_audio_frames.max(1) as f64;
    assert!(
        fraction >= MIN_ATTRIBUTED_FRACTION,
        "only {attributed} of {} decoded audio frames reached a call ({:.1}%)",
        sink.decoded_audio_frames,
        fraction * 100.0
    );
    assert!(
        sink.has_supergroup_call(SRRCS_SUPERGROUP),
        "no call on supergroup {SRRCS_SUPERGROUP} granted by a Motorola grant"
    );
    let sourced = sink.sourced_calls() as f64 / sink.start_order.len().max(1) as f64;
    assert!(
        sourced >= MIN_SOURCED_FRACTION,
        "only {} of {} calls started with a source unit",
        sink.sourced_calls(),
        sink.start_order.len()
    );
}
