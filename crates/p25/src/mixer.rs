//! Per-call jitter buffers and a stereo mixer for `p25 listen`.
//!
//! Pure logic: no I/O and no clocks. The caller pushes encoded packets as
//! they arrive and pulls one 20 ms stereo frame per output tick. Decoding
//! happens at playout time, in sequence order, through a [`FrameDecoder`],
//! so packet loss concealment slots in naturally where a packet is missing.
//!
//! Buffer sizes follow the RF review of live SDR timing: a 55 ms SDR burst,
//! the 27 ms gap at each LDU boundary, and some network jitter.
//!
//! Headroom: the server already levels each call so its peaks stay at or
//! below [`LIMIT_PEAK`](trunker::output::level::LIMIT_PEAK). Overlapping
//! calls can sum past full scale, so each mixed frame goes through a
//! per-frame limiter: if the frame's peak would exceed that limit, the
//! whole frame (both channels) is scaled down so the peak lands there.
//! A single call plays unchanged, overlaps that would not clip are
//! untouched, and the stereo balance of a limited frame is kept. Unlike
//! the server's per-call [`Leveler`](trunker::output::level::Leveler),
//! this gain can step at a frame edge; it engages only when overlapping
//! calls on the same side are loud enough to clip, and smoothing it would
//! need a frame of look-ahead in the playout path.

use std::collections::{BTreeMap, HashMap};
use std::f32::consts::FRAC_PI_4;
use std::str::FromStr;

use trunker::output::level::{limited_gain, to_i16};
use trunker_wire::{AUDIO_FRAME_SAMPLES, CallId};

/// Output channels: left and right.
const STEREO_CHANNELS: usize = 2;

/// Interleaved samples in one stereo output frame.
pub const STEREO_SAMPLES_PER_FRAME: usize = AUDIO_FRAME_SAMPLES * STEREO_CHANNELS;

/// Bytes in one stereo output frame of s16le samples.
pub const STEREO_FRAME_BYTES: usize = STEREO_SAMPLES_PER_FRAME * size_of::<i16>();

/// Frames (120 ms) to queue before a call starts playing on live SDR input.
pub const DEFAULT_PREFILL_FRAMES: usize = 6;

/// Most frames (300 ms) a call may queue; beyond this the oldest are
/// dropped until only the prefill depth remains.
pub const MAX_QUEUE_FRAMES: usize = 15;

/// Consecutive concealed frames before an underrun falls back to silence.
pub const MAX_CONCEALED_FRAMES: usize = 3;

/// One 20 ms mono frame of 8 kHz audio.
pub type MonoFrame = [i16; AUDIO_FRAME_SAMPLES];

/// One 20 ms stereo frame, interleaved left then right.
pub type StereoFrame = [i16; STEREO_SAMPLES_PER_FRAME];

/// Why a pan position could not be parsed.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PanError {
    /// The text was neither a known name nor a number.
    #[error("invalid pan {0:?}: use L, C, R, or a number from -1 (left) to 1 (right)")]
    Invalid(String),

    /// The number was outside the allowed range.
    #[error("pan {0} is out of range: use a number from -1 (left) to 1 (right)")]
    OutOfRange(f32),
}

/// Stereo position of a call: -1 is hard left, 0 centre, 1 hard right.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pan(f32);

impl Pan {
    /// Hard left.
    pub const LEFT: Self = Self(-1.0);
    /// Centre.
    pub const CENTER: Self = Self(0.0);
    /// Hard right.
    pub const RIGHT: Self = Self(1.0);

    /// Create a pan position, rejecting values outside [-1, 1] and NaN.
    pub fn new(position: f32) -> Result<Self, PanError> {
        if (-1.0..=1.0).contains(&position) {
            Ok(Self(position))
        } else {
            Err(PanError::OutOfRange(position))
        }
    }

    /// Equal-power (left, right) gains: `cos(theta)`, `sin(theta)` with
    /// `theta = (pan + 1) * pi / 4`, so left² + right² = 1 everywhere.
    pub fn gains(self) -> (f32, f32) {
        let theta = (self.0 + 1.0) * FRAC_PI_4;
        (theta.cos(), theta.sin())
    }
}

impl FromStr for Pan {
    type Err = PanError;

    /// Parse `L`, `C`, `R` (any case) or a number in [-1, 1].
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_uppercase().as_str() {
            "L" => Ok(Self::LEFT),
            "C" => Ok(Self::CENTER),
            "R" => Ok(Self::RIGHT),
            other => {
                let position = other
                    .parse::<f32>()
                    .map_err(|_| PanError::Invalid(text.to_string()))?;
                Self::new(position)
            }
        }
    }
}

/// Turns encoded packets into PCM, in playout order.
pub trait FrameDecoder {
    /// Decode one packet into a 20 ms frame; failures yield silence.
    fn decode(&mut self, packet: &[u8]) -> MonoFrame;

    /// Synthesize a 20 ms frame in place of a missing packet.
    fn conceal(&mut self) -> MonoFrame;
}

/// What a jitter buffer hands out for one output tick.
#[derive(Debug, PartialEq)]
enum Playout {
    /// Decode and play this packet.
    Packet(Vec<u8>),
    /// A packet is missing or late: play loss concealment.
    Conceal,
    /// Nothing to play.
    Silence,
}

/// Sequence-ordered packet queue for one call.
#[derive(Debug)]
struct JitterBuffer {
    /// Queued packets keyed by sequence number.
    packets: BTreeMap<u32, Vec<u8>>,
    /// Frames to queue before (re)starting playback.
    prefill: usize,
    /// Sequence expected next; `None` until playback first starts.
    next_sequence: Option<u32>,
    /// Whether playback is running (prefill reached and no stall).
    playing: bool,
    /// Whether the call has ended; queued frames play out without prefill.
    ended: bool,
    /// Consecutive frames concealed so far.
    concealed_run: usize,
}

impl JitterBuffer {
    /// Create an empty buffer. `prefill` is clamped to
    /// 1..=[`MAX_QUEUE_FRAMES`] so the queue stays bounded.
    fn new(prefill: usize) -> Self {
        Self {
            packets: BTreeMap::new(),
            prefill: prefill.clamp(1, MAX_QUEUE_FRAMES),
            next_sequence: None,
            playing: false,
            ended: false,
            concealed_run: 0,
        }
    }

    /// Queue a packet. Late packets and duplicates are dropped; an
    /// over-full queue drops its oldest packets down to the prefill depth.
    fn push(&mut self, sequence: u32, packet: Vec<u8>) {
        if self.next_sequence.is_some_and(|next| sequence < next) {
            return;
        }
        self.packets.entry(sequence).or_insert(packet);
        if self.packets.len() > MAX_QUEUE_FRAMES {
            while self.packets.len() > self.prefill {
                self.packets.pop_first();
            }
            if self.next_sequence.is_some() {
                self.next_sequence = self.packets.keys().next().copied();
            }
        }
    }

    /// Whether enough is queued to start playing.
    fn ready(&self) -> bool {
        self.packets.len() >= self.prefill || (self.ended && !self.packets.is_empty())
    }

    /// Whether the call has ended and everything queued has played.
    fn finished(&self) -> bool {
        self.ended && self.packets.is_empty()
    }

    /// Decide what to play for the next 20 ms.
    fn next_playout(&mut self) -> Playout {
        if !self.playing {
            if !self.ready() {
                return Playout::Silence;
            }
            self.playing = true;
        }
        let Some(&first) = self.packets.keys().next() else {
            return self.underrun();
        };
        let expected = self.next_sequence.unwrap_or(first);
        if first > expected && self.concealed_run < MAX_CONCEALED_FRAMES {
            // A gap with later packets already queued: the packet is lost.
            self.concealed_run += 1;
            self.next_sequence = Some(expected.saturating_add(1));
            return Playout::Conceal;
        }
        self.concealed_run = 0;
        self.next_sequence = Some(first.saturating_add(1));
        self.packets
            .pop_first()
            .map_or(Playout::Silence, |(_, packet)| Playout::Packet(packet))
    }

    /// The queue ran dry mid-call: conceal briefly, then go silent and
    /// wait for the prefill depth again.
    fn underrun(&mut self) -> Playout {
        if self.ended {
            return Playout::Silence;
        }
        if self.concealed_run < MAX_CONCEALED_FRAMES {
            self.concealed_run += 1;
            return Playout::Conceal;
        }
        self.playing = false;
        Playout::Silence
    }
}

/// One call being played: its pan, queue, and decoder state.
struct Voice<D> {
    /// (left, right) gains from the call's pan.
    gains: (f32, f32),
    /// Packets waiting to play.
    buffer: JitterBuffer,
    /// Per-call decoder (codec state must not be shared between calls).
    decoder: D,
}

impl<D: FrameDecoder> Voice<D> {
    /// PCM for the next tick, or `None` when the call is silent.
    fn next_samples(&mut self) -> Option<MonoFrame> {
        match self.buffer.next_playout() {
            Playout::Packet(packet) => Some(self.decoder.decode(&packet)),
            Playout::Conceal => Some(self.decoder.conceal()),
            Playout::Silence => None,
        }
    }
}

/// Mixes every active call into one stereo stream.
pub struct Mixer<D> {
    /// Calls currently registered, keyed by engine call id.
    voices: HashMap<CallId, Voice<D>>,
    /// Frames each call queues before playing.
    prefill: usize,
}

impl<D: FrameDecoder> Mixer<D> {
    /// Create an empty mixer whose calls prefill `prefill` frames
    /// (clamped to 1..=[`MAX_QUEUE_FRAMES`]).
    pub fn new(prefill: usize) -> Self {
        Self {
            voices: HashMap::new(),
            prefill,
        }
    }

    /// Register a call to be played at `pan`. A repeated start is ignored.
    pub fn start_call(&mut self, call_id: CallId, pan: Pan, decoder: D) {
        self.voices.entry(call_id).or_insert_with(|| Voice {
            gains: pan.gains(),
            buffer: JitterBuffer::new(self.prefill),
            decoder,
        });
    }

    /// Queue an audio packet. Returns `false` (and drops the packet) when
    /// the call is not registered.
    pub fn push_audio(&mut self, call_id: CallId, sequence: u32, packet: Vec<u8>) -> bool {
        match self.voices.get_mut(&call_id) {
            Some(voice) => {
                voice.buffer.push(sequence, packet);
                true
            }
            None => false,
        }
    }

    /// Mark a call ended: its queue plays out, then it is removed.
    pub fn end_call(&mut self, call_id: CallId) {
        if let Some(voice) = self.voices.get_mut(&call_id) {
            voice.buffer.ended = true;
        }
    }

    /// Mark every call ended, for example when the server goes away.
    pub fn end_all(&mut self) {
        for voice in self.voices.values_mut() {
            voice.buffer.ended = true;
        }
    }

    /// Number of calls registered (playing, buffering, or draining).
    pub fn call_count(&self) -> usize {
        self.voices.len()
    }

    /// Produce the next 20 ms of stereo output. Always returns a full
    /// frame; silence when nothing is playing. A frame whose mixed peak
    /// would exceed [`trunker::output::level::LIMIT_PEAK`] is scaled down
    /// as a whole, so overlapping calls never clip.
    pub fn next_frame(&mut self) -> StereoFrame {
        let mut mix = [0.0f32; STEREO_SAMPLES_PER_FRAME];
        for voice in self.voices.values_mut() {
            let Some(samples) = voice.next_samples() else {
                continue;
            };
            let (left_gain, right_gain) = voice.gains;
            for (pair, &sample) in mix.chunks_exact_mut(STEREO_CHANNELS).zip(&samples) {
                pair[0] += f32::from(sample) * left_gain;
                pair[1] += f32::from(sample) * right_gain;
            }
        }
        self.voices.retain(|_, voice| !voice.buffer.finished());
        // Unity gain, lowered only when the mix would clip.
        let gain = limited_gain(&mix, 1.0);
        mix.map(|sample| to_i16(sample * gain))
    }
}

/// Serialize a stereo frame as interleaved signed 16-bit little-endian.
pub fn frame_to_s16le(frame: &StereoFrame) -> [u8; STEREO_FRAME_BYTES] {
    let mut bytes = [0u8; STEREO_FRAME_BYTES];
    for (chunk, sample) in bytes.chunks_exact_mut(size_of::<i16>()).zip(frame) {
        chunk.copy_from_slice(&sample.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use trunker::output::level::LIMIT_PEAK;

    /// Decoder whose output encodes the packet's first byte, so tests can
    /// see which packet played. Concealment plays a fixed marker value.
    struct MarkerDecoder;

    const CONCEAL_MARKER: i16 = -7;

    impl FrameDecoder for MarkerDecoder {
        fn decode(&mut self, packet: &[u8]) -> MonoFrame {
            [i16::from(packet.first().copied().unwrap_or(0)); AUDIO_FRAME_SAMPLES]
        }

        fn conceal(&mut self) -> MonoFrame {
            [CONCEAL_MARKER; AUDIO_FRAME_SAMPLES]
        }
    }

    /// Decoder that plays a constant amplitude for any packet.
    struct ConstantDecoder(i16);

    impl FrameDecoder for ConstantDecoder {
        fn decode(&mut self, _packet: &[u8]) -> MonoFrame {
            [self.0; AUDIO_FRAME_SAMPLES]
        }

        fn conceal(&mut self) -> MonoFrame {
            [0; AUDIO_FRAME_SAMPLES]
        }
    }

    const CALL: CallId = CallId(1);

    /// Mixer with one hard-left marker call (left channel = decoded value).
    fn marker_mixer(prefill: usize) -> Mixer<MarkerDecoder> {
        let mut mixer = Mixer::new(prefill);
        mixer.start_call(CALL, Pan::LEFT, MarkerDecoder);
        mixer
    }

    /// Left-channel value of the first sample in the next frame.
    fn next_left(mixer: &mut Mixer<MarkerDecoder>) -> i16 {
        mixer.next_frame()[0]
    }

    fn push(mixer: &mut Mixer<MarkerDecoder>, sequence: u32) {
        // Marker byte = sequence + 10 so packet 0 is distinguishable from silence.
        let marker = u8::try_from(sequence + 10).unwrap();
        assert!(mixer.push_audio(CALL, sequence, vec![marker]));
    }

    // -- Pan --

    #[test]
    fn pan_parses_names_case_insensitively() {
        assert_eq!("L".parse::<Pan>().unwrap(), Pan::LEFT);
        assert_eq!("c".parse::<Pan>().unwrap(), Pan::CENTER);
        assert_eq!("r".parse::<Pan>().unwrap(), Pan::RIGHT);
    }

    #[test]
    fn pan_parses_numbers_in_range() {
        assert_eq!("-1".parse::<Pan>().unwrap(), Pan::LEFT);
        assert_eq!("1".parse::<Pan>().unwrap(), Pan::RIGHT);
        assert_eq!("0.25".parse::<Pan>().unwrap(), Pan(0.25));
    }

    #[test]
    fn pan_rejects_out_of_range_and_nan() {
        assert_eq!("1.5".parse::<Pan>(), Err(PanError::OutOfRange(1.5)));
        assert_eq!("-1.01".parse::<Pan>(), Err(PanError::OutOfRange(-1.01)));
        assert!(matches!("NaN".parse::<Pan>(), Err(PanError::OutOfRange(_))));
    }

    #[test]
    fn pan_rejects_garbage_with_actionable_message() {
        let error = "x".parse::<Pan>().unwrap_err();
        assert_eq!(error, PanError::Invalid("x".into()));
        assert!(error.to_string().contains("L, C, R"));
    }

    #[test]
    fn equal_power_pan_endpoints() {
        let (left, right) = Pan::LEFT.gains();
        assert!((left - 1.0).abs() < 1e-6 && right.abs() < 1e-6);
        let (left, right) = Pan::RIGHT.gains();
        assert!(left.abs() < 1e-6 && (right - 1.0).abs() < 1e-6);
        let (left, right) = Pan::CENTER.gains();
        assert!((left - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
        assert!((right - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
    }

    #[test]
    fn equal_power_pan_preserves_power_everywhere() {
        for step in -10..=10 {
            let (left, right) = Pan::new(step as f32 / 10.0).unwrap().gains();
            assert!((left * left + right * right - 1.0).abs() < 1e-6);
        }
    }

    // -- Mixer output --

    #[test]
    fn tick_emits_exactly_160_stereo_frames() {
        let mut mixer: Mixer<MarkerDecoder> = Mixer::new(DEFAULT_PREFILL_FRAMES);
        let frame = mixer.next_frame();
        assert_eq!(frame.len(), 320);
        assert_eq!(frame_to_s16le(&frame).len(), 640);
        assert_eq!(STEREO_FRAME_BYTES, 640);
    }

    #[test]
    fn s16le_serialization_is_little_endian_interleaved() {
        let mut frame = [0i16; STEREO_SAMPLES_PER_FRAME];
        frame[0] = 0x0102;
        frame[1] = -2;
        let bytes = frame_to_s16le(&frame);
        assert_eq!(&bytes[..4], &[0x02, 0x01, 0xFE, 0xFF]);
    }

    #[test]
    fn silence_when_no_calls() {
        let mut mixer: Mixer<MarkerDecoder> = Mixer::new(DEFAULT_PREFILL_FRAMES);
        for _ in 0..5 {
            assert!(mixer.next_frame().iter().all(|&sample| sample == 0));
        }
    }

    /// A full-level call, as leveled by the server.
    const FULL_LEVEL: i16 = LIMIT_PEAK as i16;

    /// Mix one frame of `levels.len()` overlapping calls, each at `pan`.
    fn overlap(levels: &[i16], pan: Pan) -> StereoFrame {
        let mut mixer = Mixer::new(1);
        for (id, &level) in (0..).zip(levels) {
            mixer.start_call(CallId(id), pan, ConstantDecoder(level));
            mixer.push_audio(CallId(id), 0, vec![0]);
        }
        mixer.next_frame()
    }

    #[test]
    fn one_full_level_call_plays_unchanged() {
        let frame = overlap(&[FULL_LEVEL], Pan::LEFT);
        assert!(frame.chunks_exact(2).all(|pair| pair == [FULL_LEVEL, 0]));

        let (centre_gain, _) = Pan::CENTER.gains();
        let centred = (f32::from(FULL_LEVEL) * centre_gain).round() as i16;
        let frame = overlap(&[FULL_LEVEL], Pan::CENTER);
        assert!(frame.iter().all(|&sample| sample == centred));
    }

    #[test]
    fn overlapping_full_level_calls_are_limited_not_clipped() {
        for calls in [2, 4] {
            for level in [FULL_LEVEL, i16::MAX, -FULL_LEVEL, i16::MIN] {
                let frame = overlap(&vec![level; calls], Pan::CENTER);
                let expected = FULL_LEVEL * level.signum();
                assert!(
                    frame.iter().all(|&sample| sample == expected),
                    "{calls} calls at {level}: {:?}",
                    &frame[..2]
                );
            }
        }
    }

    #[test]
    fn overlap_below_the_limit_is_untouched() {
        let frame = overlap(&[10_000, 10_000], Pan::LEFT);
        assert!(frame.chunks_exact(2).all(|pair| pair == [20_000, 0]));
    }

    #[test]
    fn limiting_scales_both_channels_and_keeps_the_balance() {
        let mut mixer = Mixer::new(1);
        for (id, pan, level) in [
            (1, Pan::LEFT, FULL_LEVEL),
            (2, Pan::LEFT, FULL_LEVEL),
            (3, Pan::RIGHT, 10_000),
        ] {
            mixer.start_call(CallId(id), pan, ConstantDecoder(level));
            mixer.push_audio(CallId(id), 0, vec![0]);
        }
        // The left sum is twice the limit, so the frame is halved.
        let frame = mixer.next_frame();
        assert!(
            frame
                .chunks_exact(2)
                .all(|pair| pair == [FULL_LEVEL, 5_000])
        );
    }

    #[test]
    fn pan_routes_call_to_channels() {
        let mut mixer = Mixer::new(1);
        mixer.start_call(CALL, Pan::RIGHT, ConstantDecoder(1000));
        mixer.push_audio(CALL, 0, vec![0]);
        let frame = mixer.next_frame();
        assert!(frame.chunks_exact(2).all(|pair| pair == [0, 1000]));
    }

    #[test]
    fn hard_panned_calls_stay_on_their_own_channel() {
        let mut mixer = Mixer::new(1);
        mixer.start_call(CallId(1), Pan::LEFT, ConstantDecoder(1000));
        mixer.start_call(CallId(2), Pan::RIGHT, ConstantDecoder(-2000));
        mixer.push_audio(CallId(1), 0, vec![0]);
        mixer.push_audio(CallId(2), 0, vec![0]);
        let frame = mixer.next_frame();
        // cos(pi/2) leaves a ~-4e-8 residual that must round to exactly 0.
        assert!(frame.chunks_exact(2).all(|pair| pair == [1000, -2000]));
    }

    #[test]
    fn unknown_call_audio_ignored() {
        let mut mixer = marker_mixer(1);
        assert!(!mixer.push_audio(CallId(99), 0, vec![50]));
        assert_eq!(mixer.call_count(), 1);
        assert_eq!(
            next_left(&mut mixer),
            0,
            "nothing queued for the known call"
        );
    }

    #[test]
    fn repeated_start_keeps_existing_queue() {
        let mut mixer = marker_mixer(1);
        push(&mut mixer, 0);
        mixer.start_call(CALL, Pan::RIGHT, MarkerDecoder);
        assert_eq!(next_left(&mut mixer), 10, "still hard left, packet kept");
    }

    // -- Jitter buffer --

    #[test]
    fn jitter_prefill_holds_until_n_packets() {
        let mut mixer = marker_mixer(DEFAULT_PREFILL_FRAMES);
        for sequence in 0..5 {
            push(&mut mixer, sequence);
            assert_eq!(next_left(&mut mixer), 0, "silent before prefill");
        }
        push(&mut mixer, 5);
        assert_eq!(next_left(&mut mixer), 10, "first packet plays at prefill");
        assert_eq!(next_left(&mut mixer), 11);
    }

    #[test]
    fn jitter_reorders_by_sequence() {
        let mut mixer = marker_mixer(3);
        for sequence in [2, 0, 1] {
            push(&mut mixer, sequence);
        }
        let played: Vec<i16> = (0..3).map(|_| next_left(&mut mixer)).collect();
        assert_eq!(played, [10, 11, 12]);
    }

    #[test]
    fn jitter_missing_packet_conceals_or_silence() {
        let mut mixer = marker_mixer(2);
        push(&mut mixer, 0);
        push(&mut mixer, 2);
        assert_eq!(next_left(&mut mixer), 10);
        let frame = mixer.next_frame();
        assert_eq!(frame.len(), STEREO_SAMPLES_PER_FRAME, "full frame on a gap");
        assert_eq!(frame[0], CONCEAL_MARKER, "gap is concealed");
        assert_eq!(next_left(&mut mixer), 12, "playback resumes after the gap");
    }

    #[test]
    fn jitter_long_gap_skips_ahead_after_max_concealment() {
        let mut mixer = marker_mixer(2);
        push(&mut mixer, 0);
        push(&mut mixer, 9);
        assert_eq!(next_left(&mut mixer), 10);
        for _ in 0..MAX_CONCEALED_FRAMES {
            assert_eq!(next_left(&mut mixer), CONCEAL_MARKER);
        }
        assert_eq!(next_left(&mut mixer), 19, "jumps to the next queued packet");
    }

    #[test]
    fn jitter_underrun_conceals_then_rebuffers() {
        let mut mixer = marker_mixer(2);
        push(&mut mixer, 0);
        push(&mut mixer, 1);
        assert_eq!(next_left(&mut mixer), 10);
        assert_eq!(next_left(&mut mixer), 11);
        for _ in 0..MAX_CONCEALED_FRAMES {
            assert_eq!(next_left(&mut mixer), CONCEAL_MARKER, "late, not lost");
        }
        assert_eq!(next_left(&mut mixer), 0, "silence after concealment");
        push(&mut mixer, 2);
        assert_eq!(next_left(&mut mixer), 0, "re-prefilling");
        push(&mut mixer, 3);
        assert_eq!(
            next_left(&mut mixer),
            12,
            "late packet still plays in order"
        );
    }

    #[test]
    fn jitter_drops_late_duplicate() {
        let mut mixer = marker_mixer(1);
        push(&mut mixer, 0);
        assert_eq!(next_left(&mut mixer), 10);
        push(&mut mixer, 0);
        push(&mut mixer, 1);
        assert!(
            mixer.push_audio(CALL, 1, vec![99]),
            "duplicate is accepted silently"
        );
        assert_eq!(
            next_left(&mut mixer),
            11,
            "first copy wins, late copy dropped"
        );
        assert_eq!(next_left(&mut mixer), CONCEAL_MARKER, "nothing else queued");
    }

    #[test]
    fn jitter_overflow_drops_oldest_to_prefill_depth() {
        let mut mixer = marker_mixer(DEFAULT_PREFILL_FRAMES);
        let count = u32::try_from(MAX_QUEUE_FRAMES).unwrap() + 1;
        for sequence in 0..count {
            push(&mut mixer, sequence);
        }
        let first_kept = count - u32::try_from(DEFAULT_PREFILL_FRAMES).unwrap();
        let first_kept = i16::try_from(first_kept + 10).unwrap();
        assert_eq!(next_left(&mut mixer), first_kept);
    }

    #[test]
    fn jitter_overflow_during_playback_resumes_at_oldest_kept_packet() {
        let mut mixer = marker_mixer(2);
        push(&mut mixer, 0);
        push(&mut mixer, 1);
        assert_eq!(next_left(&mut mixer), 10);
        // Packets 1..=16 queued: one past the maximum, so only the newest
        // two (15 and 16) are kept.
        let last = u32::try_from(MAX_QUEUE_FRAMES).unwrap() + 1;
        for sequence in 2..=last {
            push(&mut mixer, sequence);
        }
        assert_eq!(next_left(&mut mixer), 25, "no concealment for the trim");
        assert_eq!(next_left(&mut mixer), 26);
    }

    #[test]
    fn jitter_prefill_is_clamped_to_queue_bounds() {
        assert_eq!(JitterBuffer::new(0).prefill, 1);
        assert_eq!(
            JitterBuffer::new(MAX_QUEUE_FRAMES).prefill,
            MAX_QUEUE_FRAMES
        );
        assert_eq!(
            JitterBuffer::new(MAX_QUEUE_FRAMES + 5).prefill,
            MAX_QUEUE_FRAMES
        );
    }

    #[test]
    fn jitter_queue_never_exceeds_max_with_largest_prefill() {
        for prefill in [MAX_QUEUE_FRAMES, MAX_QUEUE_FRAMES + 5] {
            let mut buffer = JitterBuffer::new(prefill);
            for sequence in 0..100 {
                buffer.push(sequence, vec![0]);
                assert!(
                    buffer.packets.len() <= MAX_QUEUE_FRAMES,
                    "prefill {prefill}"
                );
            }
        }
    }

    #[test]
    fn jitter_overflow_keeps_newest_packet_with_zero_prefill() {
        let mut buffer = JitterBuffer::new(0);
        let last = u32::try_from(MAX_QUEUE_FRAMES).unwrap();
        for sequence in 0..=last {
            buffer.push(sequence, vec![0]);
        }
        assert_eq!(buffer.packets.keys().copied().collect::<Vec<_>>(), [last]);
    }

    #[test]
    fn jitter_flushes_on_call_end() {
        let mut mixer = marker_mixer(DEFAULT_PREFILL_FRAMES);
        push(&mut mixer, 0);
        push(&mut mixer, 1);
        assert_eq!(next_left(&mut mixer), 0, "below prefill");
        mixer.end_call(CALL);
        assert_eq!(
            next_left(&mut mixer),
            10,
            "ended call plays without prefill"
        );
        assert_eq!(next_left(&mut mixer), 11);
        assert_eq!(mixer.call_count(), 0, "drained call is removed");
        assert_eq!(next_left(&mut mixer), 0);
    }

    #[test]
    fn ended_call_with_empty_queue_is_removed_without_concealment() {
        let mut mixer = marker_mixer(1);
        push(&mut mixer, 0);
        assert_eq!(next_left(&mut mixer), 10);
        mixer.end_call(CALL);
        assert_eq!(next_left(&mut mixer), 0);
        assert_eq!(mixer.call_count(), 0);
    }

    #[test]
    fn end_all_drains_every_call() {
        let mut mixer = Mixer::new(DEFAULT_PREFILL_FRAMES);
        for id in [CallId(1), CallId(2)] {
            mixer.start_call(id, Pan::CENTER, ConstantDecoder(100));
            mixer.push_audio(id, 0, vec![0]);
        }
        mixer.end_all();
        assert!(mixer.next_frame()[0] > 0);
        assert_eq!(mixer.call_count(), 0);
    }

    #[test]
    fn end_of_unknown_call_is_ignored() {
        let mut mixer = marker_mixer(1);
        mixer.end_call(CallId(42));
        assert_eq!(mixer.call_count(), 1);
    }
}
