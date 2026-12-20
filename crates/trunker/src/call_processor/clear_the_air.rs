//! Recognise a talkgroup's "clear the air" alert from its audio (#176).
//!
//! While a dispatcher holds a talkgroup clear for priority traffic, the
//! console sends a short alert tone on it. What follows was measured on
//! SRRCS (one investigation of a sheriff dispatch talkgroup):
//!
//! - each beep is a group call of its own (3 LDUs, 27 voice frames,
//!   about 0.54 s), granted like any other, with no emergency flag and
//!   the usual priority: nothing in the protocol marks it;
//! - its audio is one steady tone of [`TONE_HZ`] for about 470 ms, the
//!   same IMBE codewords every time;
//! - the console sends one every [`BEEP_INTERVAL`] while the talkgroup is
//!   idle, skips beeps while it is busy and resumes on the same grid;
//! - speech never held that tone: voice gave no tonal run of 200 ms.
//!
//! So a call is a beep when its audio is short, almost all tone at
//! [`TONE_HZ`], and long enough to rule out a chance match
//! ([`is_beep`](CallTally::is_beep)). The first beep on a talkgroup starts
//! an alert ([`ClearTheAirEvent::Started`]); it ends
//! ([`ClearTheAirEvent::Ended`]) once the talkgroup has gone
//! [`END_QUIET`] with no beep and no call in progress, or when the decode
//! stops.
//!
//! The detector only labels: beep calls stay ordinary calls, their audio
//! and events untouched. One profile serves every talkgroup; the
//! signature is strict enough that no per-talkgroup setting is needed.

use std::collections::BTreeMap;
use std::f32::consts::PI;
use std::time::Duration;

use crate::call_stream::CallEvent;
use crate::call_tracker::CallId;
use crate::decode::study::STUDY_TARGET;
use crate::p25::types::TalkgroupId;
use crate::vocoder::SAMPLES_PER_FRAME;

use super::{CallProcessor, ProcessorEvent};

/// Sample rate of call audio in hertz (the IMBE vocoder's output).
const AUDIO_RATE_HZ: f32 = 8_000.0;

/// The alert tone's pitch in hertz: the peak of the decoded SRRCS beep
/// fixture's spectrum, 688.17 Hz, its harmonics over 60 dB down (#176).
pub const TONE_HZ: f32 = 688.2;

/// How far a beep's tone may sit from [`TONE_HZ`], in hertz.
///
/// The SRRCS beep is bit-identical every time, so its pitch does not
/// drift at all; 20 Hz (3%) allows for a console that rounds its pitch a
/// little differently, while a tone a semitone away (41 Hz) is refused.
const TONE_TOLERANCE_HZ: f32 = 20.0;

/// Half the band counted as the tone, in hertz: a block's tone energy is
/// the energy within this of the tone's peak. The 20 ms Hann window's main
/// lobe is ±100 Hz wide, so a pure tone puts about 82% of its energy
/// within ±40 Hz, as the measured beep does (#176).
const TONE_HALF_WIDTH_HZ: f32 = 40.0;

/// Spacing of the frequencies the spectrum is measured at, in hertz. A
/// fifth of the Hann lobe's half width, so the sum over them follows the
/// lobe's shape closely.
const GRID_STEP_HZ: f32 = 10.0;

/// The least share of a block's energy that must be tone for the block to
/// count as tone. A pure tone measures 0.825, as do the beep's steady
/// blocks; its first block, which holds the onset, 0.63, and its last,
/// which holds the decay, 0.79. A second tone of equal level, or noise of
/// a third the tone's power, brings a block under it.
const MIN_TONALITY: f32 = 0.6;

/// The least RMS level, in raw vocoder units, of a block that counts as
/// sound rather than silence. The beep's blocks measure about 780 and the
/// vocoder's silence under 2; 50 is 24 dB below the beep.
const MIN_BLOCK_RMS: f32 = 50.0;

/// The fewest tone blocks a beep has: 18 blocks, 360 ms. The measured beep
/// has 25 (470 ms); speech gave no tonal run of even 200 ms.
const MIN_TONE_BLOCKS: u32 = 18;

/// The most audio blocks a beep call has: 60 blocks, 1.2 s. The measured
/// beep call has 27 (0.54 s); a longer call is someone talking.
const MAX_BEEP_BLOCKS: u32 = 60;

/// The least share of a beep call's non-silent blocks that are tone, in
/// percent. The measured beep's are all tone.
const MIN_TONE_SHARE_PERCENT: u32 = 80;

/// Seconds between beeps while a talkgroup is held clear (#176).
const BEEP_INTERVAL_SECONDS: u64 = 10;

/// The console's beep interval (#176).
pub const BEEP_INTERVAL: Duration = Duration::from_secs(BEEP_INTERVAL_SECONDS);

/// How long a talkgroup must go with no beep and no call in progress for
/// its alert to end: one and a half beep intervals, so one beep lost to a
/// fade does not end the alert, but a stopped alert ends within 15 s.
/// Time in a call does not count, since the console skips beeps then.
pub const END_QUIET: Duration = Duration::from_secs(BEEP_INTERVAL_SECONDS * 3 / 2);

/// A change to a talkgroup's clear-the-air alert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClearTheAirEvent {
    /// The first beep of an alert ended.
    Started(ClearTheAirChange),
    /// The talkgroup went [`END_QUIET`] without a beep or a call, or the
    /// decoder stopped. Carries the alert's beep count.
    Ended(ClearTheAirChange),
}

impl ClearTheAirEvent {
    /// The change the event carries.
    pub fn change(&self) -> &ClearTheAirChange {
        match self {
            Self::Started(change) | Self::Ended(change) => change,
        }
    }

    /// The event's name in JSON lines and wire events:
    /// `clear_the_air_started` or `clear_the_air_ended`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Started(_) => "clear_the_air_started",
            Self::Ended(_) => "clear_the_air_ended",
        }
    }
}

/// An alert as one [`ClearTheAirEvent`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearTheAirChange {
    /// The talkgroup held clear.
    pub talkgroup: TalkgroupId,
    /// Beeps heard in the alert so far.
    pub beeps: u32,
    /// When the change was seen: time since the decode began, on the
    /// stream's sample clock.
    pub stream_time: Duration,
}

/// Recognises clear-the-air beeps and tracks each talkgroup's alert.
#[derive(Debug)]
pub struct ClearTheAirDetector {
    meter: ToneMeter,
    /// Every open call's tally, by call.
    calls: BTreeMap<CallId, CallTally>,
    /// Each talkgroup with an alert in progress.
    alerts: BTreeMap<TalkgroupId, Alert>,
}

/// One talkgroup's alert in progress.
#[derive(Debug)]
struct Alert {
    beeps: u32,
    /// When the talkgroup last went quiet: its last beep or call ended.
    quiet_since: Duration,
}

impl Default for ClearTheAirDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl ClearTheAirDetector {
    /// A detector with no calls and no alerts.
    pub fn new() -> Self {
        Self {
            meter: ToneMeter::new(),
            calls: BTreeMap::new(),
            alerts: BTreeMap::new(),
        }
    }

    /// A call ended at `now`: a beep starts or renews its talkgroup's
    /// alert; any other call on an alerted talkgroup restarts its quiet.
    fn call_ended(&mut self, id: CallId, now: Duration, out: &mut Vec<ProcessorEvent>) {
        let Some(tally) = self.calls.remove(&id) else {
            return;
        };
        let talkgroup = tally.talkgroup;
        if !tally.is_beep() {
            if let Some(alert) = self.alerts.get_mut(&talkgroup) {
                alert.quiet_since = now;
            }
            return;
        }
        let alert = self.alerts.entry(talkgroup).or_insert(Alert {
            beeps: 0,
            quiet_since: now,
        });
        alert.beeps += 1;
        alert.quiet_since = now;
        if alert.beeps == 1 {
            let change = ClearTheAirChange {
                talkgroup,
                beeps: 1,
                stream_time: now,
            };
            push(ClearTheAirEvent::Started(change), out);
        }
    }

    /// Whether a call is in progress on `talkgroup`.
    fn is_busy(calls: &BTreeMap<CallId, CallTally>, talkgroup: TalkgroupId) -> bool {
        calls.values().any(|call| call.talkgroup == talkgroup)
    }
}

impl CallProcessor for ClearTheAirDetector {
    fn on_call_event(&mut self, event: &CallEvent, now: Duration, out: &mut Vec<ProcessorEvent>) {
        match event {
            CallEvent::Started(start) => {
                self.calls.insert(start.id, CallTally::new(start.talkgroup));
            }
            CallEvent::Audio(audio) => {
                if let Some(tally) = self.calls.get_mut(&audio.id) {
                    tally.add_block(&self.meter, &audio.samples);
                }
            }
            CallEvent::Updated(_) => {}
            CallEvent::Ended(end) => self.call_ended(end.id, now, out),
        }
    }

    fn tick(&mut self, now: Duration, out: &mut Vec<ProcessorEvent>) {
        if self.alerts.is_empty() {
            return;
        }
        let calls = &self.calls;
        self.alerts.retain(|&talkgroup, alert| {
            let quiet = now.saturating_sub(alert.quiet_since);
            if quiet < END_QUIET || Self::is_busy(calls, talkgroup) {
                return true;
            }
            push(ended(talkgroup, alert, now), out);
            false
        });
    }

    fn finish(&mut self, now: Duration, out: &mut Vec<ProcessorEvent>) {
        for (talkgroup, alert) in std::mem::take(&mut self.alerts) {
            push(ended(talkgroup, &alert, now), out);
        }
        self.calls.clear();
    }
}

/// The end of `talkgroup`'s alert, at `now`.
fn ended(talkgroup: TalkgroupId, alert: &Alert, now: Duration) -> ClearTheAirEvent {
    ClearTheAirEvent::Ended(ClearTheAirChange {
        talkgroup,
        beeps: alert.beeps,
        stream_time: now,
    })
}

/// Log an alert change for the study (#176) and report it.
fn push(event: ClearTheAirEvent, out: &mut Vec<ProcessorEvent>) {
    let change = event.change();
    tracing::info!(
        target: STUDY_TARGET,
        talkgroup = %change.talkgroup,
        beeps = change.beeps,
        stream_seconds = change.stream_time.as_secs_f64(),
        "{}",
        event.name()
    );
    out.push(ProcessorEvent::ClearTheAir(event));
}

/// What one call's audio has held so far.
#[derive(Debug)]
struct CallTally {
    talkgroup: TalkgroupId,
    /// Audio blocks received.
    blocks: u32,
    /// Blocks louder than [`MIN_BLOCK_RMS`].
    loud_blocks: u32,
    /// Loud blocks that are tone at [`TONE_HZ`].
    tone_blocks: u32,
}

impl CallTally {
    fn new(talkgroup: TalkgroupId) -> Self {
        Self {
            talkgroup,
            blocks: 0,
            loud_blocks: 0,
            tone_blocks: 0,
        }
    }

    /// Count one 20 ms block. Once the call is too long to be a beep its
    /// audio is no longer measured.
    fn add_block(&mut self, meter: &ToneMeter, samples: &[f32]) {
        self.blocks = self.blocks.saturating_add(1);
        if self.blocks > MAX_BEEP_BLOCKS {
            return;
        }
        match meter.measure(samples) {
            Block::Silent => {}
            Block::Sound => self.loud_blocks += 1,
            Block::Tone => {
                self.loud_blocks += 1;
                self.tone_blocks += 1;
            }
        }
    }

    /// Whether the call was a beep: short, with enough tone, and tone
    /// nearly all through.
    fn is_beep(&self) -> bool {
        self.blocks <= MAX_BEEP_BLOCKS
            && self.tone_blocks >= MIN_TONE_BLOCKS
            && self.tone_blocks * 100 >= self.loud_blocks * MIN_TONE_SHARE_PERCENT
    }
}

/// What one 20 ms block of audio holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    /// Quieter than [`MIN_BLOCK_RMS`].
    Silent,
    /// Sound that is not the tone.
    Sound,
    /// At least [`MIN_TONALITY`] of the block's energy is within
    /// [`TONE_HALF_WIDTH_HZ`] of a peak within [`TONE_TOLERANCE_HZ`] of
    /// [`TONE_HZ`].
    Tone,
}

/// Measures how much of a block's energy is the alert tone.
///
/// The block is Hann-windowed and its spectrum sampled every
/// [`GRID_STEP_HZ`] around the tone with the Goertzel recurrence. The
/// spectrum's peak must lie within [`TONE_TOLERANCE_HZ`] of [`TONE_HZ`];
/// the tone's energy is then the spectrum summed over
/// ±[`TONE_HALF_WIDTH_HZ`] of the peak (Parseval), and the block's
/// tonality that energy's share of the windowed block's whole energy.
#[derive(Debug)]
struct ToneMeter {
    /// Hann window of one block.
    window: [f32; SAMPLES_PER_FRAME],
    /// The Goertzel coefficient 2·cos(ω) of each grid frequency,
    /// ascending.
    coefficients: Vec<f32>,
}

impl ToneMeter {
    fn new() -> Self {
        let mut window = [0.0; SAMPLES_PER_FRAME];
        let length = SAMPLES_PER_FRAME as f32;
        for (n, weight) in window.iter_mut().enumerate() {
            *weight = 0.5 - 0.5 * (2.0 * PI * n as f32 / length).cos();
        }
        let lowest = TONE_HZ - TONE_TOLERANCE_HZ - TONE_HALF_WIDTH_HZ;
        let count = grid_steps(2.0 * (TONE_TOLERANCE_HZ + TONE_HALF_WIDTH_HZ)) + 1;
        let coefficients = (0..count)
            .map(|step| {
                let hz = lowest + step as f32 * GRID_STEP_HZ;
                2.0 * (2.0 * PI * hz / AUDIO_RATE_HZ).cos()
            })
            .collect();
        Self {
            window,
            coefficients,
        }
    }

    /// Classify one block of 8 kHz audio.
    fn measure(&self, samples: &[f32]) -> Block {
        if samples.is_empty() {
            return Block::Silent;
        }
        let power = samples.iter().map(|x| x * x).sum::<f32>() / samples.len() as f32;
        if power < MIN_BLOCK_RMS * MIN_BLOCK_RMS {
            return Block::Silent;
        }
        if self.tonality(samples) >= MIN_TONALITY {
            Block::Tone
        } else {
            Block::Sound
        }
    }

    /// The share of the windowed block's energy within
    /// ±[`TONE_HALF_WIDTH_HZ`] of the spectrum's peak, or 0 when the peak
    /// is not within ±[`TONE_TOLERANCE_HZ`] of [`TONE_HZ`].
    fn tonality(&self, samples: &[f32]) -> f32 {
        let windowed: Vec<f32> = samples
            .iter()
            .zip(self.window.iter().cycle())
            .map(|(x, w)| x * w)
            .collect();
        let total: f32 = windowed.iter().map(|x| x * x).sum();
        if total <= 0.0 {
            return 0.0;
        }
        let spectrum: Vec<f32> = self
            .coefficients
            .iter()
            .map(|&coefficient| goertzel_power(&windowed, coefficient))
            .collect();
        // The grid's first and last half widths are only there to measure
        // the band around a peak near the tolerance's edges.
        let half_width = grid_steps(TONE_HALF_WIDTH_HZ);
        let allowed = half_width..=half_width + grid_steps(2.0 * TONE_TOLERANCE_HZ);
        let Some(peak) = peak_index(&spectrum).filter(|peak| allowed.contains(peak)) else {
            return 0.0;
        };
        let band = &spectrum[peak - half_width..=peak + half_width];
        // Trapezoid rule: the band's edges count half.
        let edges = band.first().unwrap_or(&0.0) + band.last().unwrap_or(&0.0);
        let integral = band.iter().sum::<f32>() - 0.5 * edges;
        // Energy in a band of a real signal, from its DTFT: 2·Δf/fs·∫|X|².
        let scale = 2.0 * GRID_STEP_HZ / AUDIO_RATE_HZ;
        integral * scale / total
    }
}

/// The index of the largest value; the first on a tie.
fn peak_index(values: &[f32]) -> Option<usize> {
    values
        .iter()
        .enumerate()
        .fold(
            None,
            |best: Option<(usize, f32)>, (index, &value)| match best {
                Some((_, top)) if top >= value => best,
                _ => Some((index, value)),
            },
        )
        .map(|(index, _)| index)
}

/// Whole grid steps in `hz`.
fn grid_steps(hz: f32) -> usize {
    (hz / GRID_STEP_HZ).round() as usize
}

/// |X(ω)|² of `samples` by the Goertzel recurrence, given 2·cos(ω).
fn goertzel_power(samples: &[f32], coefficient: f32) -> f32 {
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for &x in samples {
        let s0 = x + coefficient * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    s1 * s1 + s2 * s2 - coefficient * s1 * s2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_stream::{CallAudio, CallEnd, CallStart, CallUpdate};
    use crate::call_tracker::EndReason;
    use crate::output::playback;
    use crate::p25::types::Frequency;
    use crate::p25::voice::frame::VoiceFrame;
    use crate::vocoder::{AudioBuffer, ImbeDecoder};
    use std::time::SystemTime;

    /// The SRRCS clear-the-air beep's 27 IMBE codewords (#176), as
    /// `frames.jsonl` writes them: one onset frame, 23 tone frames, then
    /// the transmitter's fill. The beep is bit-identical every time.
    const BEEP_IMBE: [&str; 27] = [
        "065C30C0C261F84121D897",
        "055C3080E270FC41384096",
        "055C3080B250F811384097",
        "055C3080B250F41138409E",
        "055C3080B250F41138409F",
        "055C3080B250F41138409E",
        "055C3080B250F411384097",
        "055C3080B250F411384096",
        "055C3080B250F411384097",
        "055C3080B250F411384096",
        "055C3080B250F411384097",
        "055C3080B250F411384096",
        "055C3080B250F411384097",
        "055C3080B250F411384096",
        "055C3080B250F411384097",
        "055C3080B250F411384096",
        "055C3080B250F411384097",
        "055C3080B250F411384096",
        "055C3080B250F411384097",
        "055C3080B250F411384096",
        "055C3080B250F411384097",
        "055C3080B250F411384096",
        "055C3080B250F411384097",
        "055C3080B250F411384096",
        "FC00000000000000000000",
        "FC00000000000000000000",
        "FC00000000000000000000",
    ];

    /// Synthetic talkgroup and unit (tests never use real unit IDs).
    const TALKGROUP: u16 = 4101;
    const OTHER_TALKGROUP: u16 = 5201;

    /// An IMBE codeword in `frames.jsonl` hex as chunks u_0..u_7 (12, 12,
    /// 12, 12, 11, 11, 11 and 7 bits).
    fn chunks(hex: &str) -> [u32; 8] {
        let bits = u128::from_str_radix(hex, 16).unwrap();
        let widths = [12, 12, 12, 12, 11, 11, 11, 7];
        let mut shift: u32 = 88;
        widths.map(|width| {
            shift -= width;
            ((bits >> shift) & ((1 << width) - 1)) as u32
        })
    }

    /// The beep's audio through the real vocoder, one block per frame.
    fn beep_audio() -> Vec<Vec<f32>> {
        let mut decoder = ImbeDecoder::new();
        BEEP_IMBE
            .iter()
            .map(|hex| {
                let frame = VoiceFrame {
                    chunks: chunks(hex),
                    errors: [0; 7],
                };
                let mut buffer: AudioBuffer = [0.0; SAMPLES_PER_FRAME];
                playback::play(&mut decoder, &frame, &mut buffer);
                buffer.to_vec()
            })
            .collect()
    }

    /// `seconds` of a sum of tones, (hertz, amplitude), in 20 ms blocks.
    fn tones(parts: &[(f32, f32)], seconds: f32) -> Vec<Vec<f32>> {
        let samples = (seconds * AUDIO_RATE_HZ) as usize;
        let signal: Vec<f32> = (0..samples)
            .map(|n| {
                let t = n as f32 / AUDIO_RATE_HZ;
                parts
                    .iter()
                    .map(|&(hz, amplitude)| amplitude * (2.0 * PI * hz * t).sin())
                    .sum()
            })
            .collect();
        signal
            .chunks(SAMPLES_PER_FRAME)
            .map(<[f32]>::to_vec)
            .collect()
    }

    /// Deterministic white-ish noise of RMS about `level`, in blocks.
    fn noise(level: f32, seconds: f32) -> Vec<Vec<f32>> {
        let mut state: u32 = 0x1234_5678;
        let samples = (seconds * AUDIO_RATE_HZ) as usize;
        let signal: Vec<f32> = (0..samples)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                // Uniform in [-1, 1) has RMS 1/√3.
                let uniform = (state >> 8) as f32 / (1 << 23) as f32 - 1.0;
                uniform * level * 3.0f32.sqrt()
            })
            .collect();
        signal
            .chunks(SAMPLES_PER_FRAME)
            .map(<[f32]>::to_vec)
            .collect()
    }

    fn start(id: u64, talkgroup: u16) -> CallEvent {
        CallEvent::Started(CallStart {
            id: CallId::new(id),
            talkgroup: TalkgroupId::new(talkgroup),
            source: None,
            frequency: Frequency::from_hz(851_062_500),
            timestamp: SystemTime::UNIX_EPOCH,
            encrypted: false,
            emergency: false,
            priority: Some(4),
            patched_talkgroups: Vec::new(),
        })
    }

    fn end(id: u64, frames: usize) -> CallEvent {
        CallEvent::Ended(CallEnd {
            id: CallId::new(id),
            reason: EndReason::LcTerminator,
            frame_count: frames as u32,
            timestamp: SystemTime::UNIX_EPOCH,
            encrypted: false,
        })
    }

    /// Feed one whole call of `audio` on `talkgroup`, starting at
    /// `seconds`, its blocks 20 ms apart. Returns what the detector
    /// reported.
    fn call(
        detector: &mut ClearTheAirDetector,
        id: u64,
        talkgroup: u16,
        seconds: f32,
        audio: &[Vec<f32>],
    ) -> Vec<ProcessorEvent> {
        let mut out = Vec::new();
        let at = |block: usize| Duration::from_secs_f32(seconds + 0.02 * block as f32);
        detector.on_call_event(&start(id, talkgroup), at(0), &mut out);
        for (sequence, samples) in audio.iter().enumerate() {
            let event = CallEvent::Audio(CallAudio {
                id: CallId::new(id),
                sequence: sequence as u32,
                samples: samples.clone(),
            });
            detector.on_call_event(&event, at(sequence), &mut out);
        }
        detector.on_call_event(&end(id, audio.len()), at(audio.len()), &mut out);
        out
    }

    /// Whether one call of `audio` is taken for a beep.
    fn is_beep(audio: &[Vec<f32>]) -> bool {
        let mut detector = ClearTheAirDetector::new();
        !call(&mut detector, 1, TALKGROUP, 0.0, audio).is_empty()
    }

    fn names(events: &[ProcessorEvent]) -> Vec<(&'static str, u16, u32)> {
        events
            .iter()
            .map(|ProcessorEvent::ClearTheAir(event)| {
                let change = event.change();
                (event.name(), change.talkgroup.value(), change.beeps)
            })
            .collect()
    }

    fn tick(detector: &mut ClearTheAirDetector, seconds: f32) -> Vec<ProcessorEvent> {
        let mut out = Vec::new();
        detector.tick(Duration::from_secs_f32(seconds), &mut out);
        out
    }

    #[test]
    fn the_fixture_decodes_to_the_measured_tone() {
        let meter = ToneMeter::new();
        let blocks: Vec<Block> = beep_audio().iter().map(|b| meter.measure(b)).collect();
        // The onset block measures 0.63, close to the threshold either way.
        assert!(
            blocks[1..25].iter().all(|&b| b == Block::Tone),
            "{blocks:?}"
        );
        assert_eq!(blocks[25..], [Block::Silent, Block::Silent], "the fill");
    }

    #[test]
    fn the_real_beep_is_a_beep() {
        let mut detector = ClearTheAirDetector::new();
        let events = call(&mut detector, 1, TALKGROUP, 3.0, &beep_audio());
        assert_eq!(names(&events), [("clear_the_air_started", TALKGROUP, 1)]);
        let ProcessorEvent::ClearTheAir(started) = &events[0];
        let at = Duration::from_secs_f32(3.0 + 0.02 * 27.0);
        assert_eq!(started.change().stream_time, at, "seen at the beep's end");
    }

    #[test]
    fn beeps_ten_seconds_apart_make_one_alert_that_ends_after_15_quiet_seconds() {
        let mut detector = ClearTheAirDetector::new();
        let beep = beep_audio();
        let mut events = call(&mut detector, 1, TALKGROUP, 0.0, &beep);
        events.extend(tick(&mut detector, 10.0));
        events.extend(call(&mut detector, 2, TALKGROUP, 10.0, &beep));
        events.extend(call(&mut detector, 3, TALKGROUP, 20.0, &beep));
        assert_eq!(names(&events), [("clear_the_air_started", TALKGROUP, 1)]);
        // The last beep ends at 20.54 s.
        assert!(tick(&mut detector, 35.5).is_empty(), "under 15 s quiet");
        let ended = tick(&mut detector, 35.6);
        assert_eq!(names(&ended), [("clear_the_air_ended", TALKGROUP, 3)]);
        let ProcessorEvent::ClearTheAir(event) = &ended[0];
        assert_eq!(event.change().stream_time, Duration::from_secs_f32(35.6));
        assert!(tick(&mut detector, 60.0).is_empty(), "ended once");
    }

    #[test]
    fn a_call_on_the_talkgroup_holds_the_alert_open() {
        let mut detector = ClearTheAirDetector::new();
        let mut out = Vec::new();
        call(&mut detector, 1, TALKGROUP, 0.0, &beep_audio());
        // A dispatcher talks from 5 s to 30 s: the console skips beeps.
        detector.on_call_event(&start(2, TALKGROUP), Duration::from_secs(5), &mut out);
        assert!(tick(&mut detector, 29.0).is_empty(), "busy, not quiet");
        detector.on_call_event(&end(2, 1250), Duration::from_secs(30), &mut out);
        assert!(out.is_empty());
        assert!(tick(&mut detector, 44.0).is_empty(), "quiet since 30 s");
        let ended = tick(&mut detector, 45.0);
        assert_eq!(names(&ended), [("clear_the_air_ended", TALKGROUP, 1)]);
    }

    #[test]
    fn a_voice_call_between_beeps_does_not_end_the_alert() {
        let mut detector = ClearTheAirDetector::new();
        let beep = beep_audio();
        let mut events = call(&mut detector, 1, TALKGROUP, 0.0, &beep);
        events.extend(call(&mut detector, 2, TALKGROUP, 3.0, &noise(800.0, 2.0)));
        events.extend(tick(&mut detector, 9.0));
        events.extend(call(&mut detector, 3, TALKGROUP, 10.0, &beep));
        assert_eq!(names(&events), [("clear_the_air_started", TALKGROUP, 1)]);
        // Quiet since the second beep ended, at 10.54 s.
        assert!(tick(&mut detector, 25.5).is_empty());
        let ended = tick(&mut detector, 25.6);
        assert_eq!(names(&ended), [("clear_the_air_ended", TALKGROUP, 2)]);
    }

    #[test]
    fn a_call_on_another_talkgroup_does_not_hold_it_open() {
        let mut detector = ClearTheAirDetector::new();
        let mut out = Vec::new();
        call(&mut detector, 1, TALKGROUP, 0.0, &beep_audio());
        detector.on_call_event(&start(2, OTHER_TALKGROUP), Duration::from_secs(5), &mut out);
        let ended = tick(&mut detector, 16.0);
        assert_eq!(names(&ended), [("clear_the_air_ended", TALKGROUP, 1)]);
    }

    #[test]
    fn finish_ends_every_alert() {
        let mut detector = ClearTheAirDetector::new();
        let beep = beep_audio();
        call(&mut detector, 1, TALKGROUP, 0.0, &beep);
        call(&mut detector, 2, OTHER_TALKGROUP, 1.0, &beep);
        let mut out = Vec::new();
        detector.finish(Duration::from_secs(4), &mut out);
        assert_eq!(
            names(&out),
            [
                ("clear_the_air_ended", TALKGROUP, 1),
                ("clear_the_air_ended", OTHER_TALKGROUP, 1)
            ]
        );
        assert!(tick(&mut detector, 100.0).is_empty());
    }

    #[test]
    fn updates_and_unknown_calls_are_ignored() {
        let mut detector = ClearTheAirDetector::new();
        let mut out = Vec::new();
        let update = CallEvent::Updated(CallUpdate::new(CallId::new(9)));
        detector.on_call_event(&update, Duration::ZERO, &mut out);
        detector.on_call_event(&end(9, 27), Duration::ZERO, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn a_pure_tone_at_the_pitch_is_a_beep() {
        assert!(is_beep(&tones(&[(TONE_HZ, 1000.0)], 0.5)));
    }

    #[test]
    fn a_long_tone_is_not_a_beep() {
        assert!(!is_beep(&tones(&[(TONE_HZ, 1000.0)], 3.0)));
    }

    #[test]
    fn a_short_tone_is_not_a_beep() {
        assert!(!is_beep(&tones(&[(TONE_HZ, 1000.0)], 0.2)));
        assert!(is_beep(&tones(&[(TONE_HZ, 1000.0)], 0.36)), "18 blocks");
    }

    #[test]
    fn another_pitch_is_not_a_beep() {
        assert!(!is_beep(&tones(&[(1000.0, 1000.0)], 0.5)));
        assert!(
            !is_beep(&tones(&[(TONE_HZ + 41.0, 1000.0)], 0.5)),
            "a semitone up"
        );
        assert!(
            !is_beep(&tones(&[(TONE_HZ - 41.0, 1000.0)], 0.5)),
            "a semitone down"
        );
    }

    #[test]
    fn the_tolerance_admits_a_slightly_different_pitch() {
        assert!(is_beep(&tones(
            &[(TONE_HZ + TONE_TOLERANCE_HZ, 1000.0)],
            0.5
        )));
        assert!(is_beep(&tones(
            &[(TONE_HZ - TONE_TOLERANCE_HZ, 1000.0)],
            0.5
        )));
    }

    #[test]
    fn a_two_tone_signal_is_not_a_beep() {
        let mixed = tones(&[(TONE_HZ, 1000.0), (1200.0, 1000.0)], 0.5);
        assert!(!is_beep(&mixed));
    }

    #[test]
    fn noise_silence_and_speech_like_sound_are_not_beeps() {
        assert!(!is_beep(&noise(800.0, 0.5)), "noise");
        assert!(!is_beep(&vec![vec![0.0; SAMPLES_PER_FRAME]; 27]), "silence");
        assert!(!is_beep(&tones(&[(TONE_HZ, 10.0)], 0.5)), "too quiet");
        // A voiced sound: harmonics of a 115 Hz fundamental, 688 Hz among
        // them at no more than its share.
        let harmonics: Vec<(f32, f32)> = (1..=25).map(|h| (115.0 * h as f32, 400.0)).collect();
        assert!(!is_beep(&tones(&harmonics, 0.5)), "voiced");
    }

    #[test]
    fn a_tone_in_noise_is_a_beep_only_while_the_tone_dominates() {
        let add = |a: Vec<Vec<f32>>, b: Vec<Vec<f32>>| -> Vec<Vec<f32>> {
            a.into_iter()
                .zip(b)
                .map(|(x, y)| x.iter().zip(&y).map(|(p, q)| p + q).collect())
                .collect()
        };
        let tone = || tones(&[(TONE_HZ, 1000.0)], 0.5);
        // Tone power 500 000; noise power 10 000 (17 dB down) and 250 000.
        assert!(is_beep(&add(tone(), noise(100.0, 0.5))));
        assert!(!is_beep(&add(tone(), noise(500.0, 0.5))));
    }

    #[test]
    fn a_beep_inside_speech_is_not_a_beep() {
        let mut audio = noise(800.0, 0.3);
        audio.extend(tones(&[(TONE_HZ, 1000.0)], 0.4));
        audio.extend(noise(800.0, 0.3));
        assert!(!is_beep(&audio), "tone is not the large majority");
    }

    #[test]
    fn decisions_depend_on_stream_time_only() {
        // The same inputs give the same events, run after run.
        let run = || {
            let mut detector = ClearTheAirDetector::new();
            let beep = beep_audio();
            let mut events = call(&mut detector, 1, TALKGROUP, 1.0, &beep);
            events.extend(call(&mut detector, 2, TALKGROUP, 11.0, &beep));
            events.extend(tick(&mut detector, 40.0));
            events
        };
        let first = run();
        assert_eq!(names(&first).len(), 2);
        assert_eq!(first, run());
    }
}
