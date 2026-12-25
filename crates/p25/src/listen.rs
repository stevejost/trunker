//! `p25 listen`: play live calls from a `p25 trunk --serve` server.
//!
//! Connects over TCP, subscribes to talkgroups, mixes every call locally
//! with its own stereo pan, and writes 8 kHz stereo s16le PCM to stdout:
//!
//! ```text
//! p25 listen 127.0.0.1:7355 --talkgroup 1234:L --talkgroup 5678:R \
//!     | aplay -f S16_LE -r 8000 -c 2
//! ```
//!
//! Every server event is also written to stderr as one JSON line, so the
//! client doubles as a machine-readable activity log.
//!
//! Two threads: the calling thread reads frames from the server and feeds
//! the mixer; a player thread pulls one 20 ms frame from the mixer on a
//! fixed schedule and writes it out.

use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use trunker_wire::{
    AUDIO_CHANNELS, AUDIO_CODEC, AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE_HZ,
    AudioFormat, AudioPacket, CallId, Command, Event, Frame, FrameKind, Hello, PROTOCOL_NAME,
    PROTOCOL_VERSION, Target, WireError, read_frame, write_frame,
};

use crate::lock;
use crate::mixer::{
    FrameDecoder, MAX_QUEUE_FRAMES, Mixer, MonoFrame, Pan, PanError, frame_to_s16le,
};

/// Longest wait for the server to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest wait for the server's Hello after connecting.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Duration of one output tick: one audio packet.
const FRAME_INTERVAL: Duration = Duration::from_millis(AUDIO_FRAME_MS as u64);

/// Longest wait for queued audio to play out after the server goes away:
/// a full queue plus one frame.
const DRAIN_TIMEOUT: Duration =
    Duration::from_millis(AUDIO_FRAME_MS as u64 * (MAX_QUEUE_FRAMES as u64 + 1));

/// Mixer type used with real Opus decoding.
type CallMixer = Mixer<OpusFrameDecoder>;

/// Why a `--talkgroup` value could not be parsed.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum TalkgroupPanError {
    /// The talkgroup part was not a number.
    #[error(
        "invalid talkgroup {0:?}: expected a number such as 1234, optionally followed by \
         :PAN where PAN is L, C, R, or -1 (left) to 1 (right)"
    )]
    InvalidTalkgroup(String),

    /// The pan part was invalid.
    #[error(transparent)]
    Pan(#[from] PanError),
}

/// A talkgroup to play and where to place it: `TG` or `TG:PAN`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TalkgroupPan {
    /// Talkgroup number.
    pub talkgroup: u32,
    /// Stereo position; centre when not given.
    pub pan: Pan,
}

impl FromStr for TalkgroupPan {
    type Err = TalkgroupPanError;

    /// Parse `1234`, `1234:L`, or `1234:-0.5`.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (talkgroup_text, pan_text) = match text.split_once(':') {
            Some((talkgroup, pan)) => (talkgroup, Some(pan)),
            None => (text, None),
        };
        let talkgroup = talkgroup_text
            .trim()
            .parse()
            .map_err(|_| TalkgroupPanError::InvalidTalkgroup(talkgroup_text.to_string()))?;
        let pan = pan_text.map_or(Ok(Pan::CENTER), str::parse)?;
        Ok(Self { talkgroup, pan })
    }
}

/// Errors that end a `p25 listen` session.
#[derive(Debug, thiserror::Error)]
pub enum ListenError {
    /// The TCP connection could not be opened.
    #[error("cannot connect to {address}: {reason}; is `p25 trunk --serve` listening there?")]
    Connect {
        /// Address given on the command line.
        address: String,
        /// Underlying socket error.
        reason: io::Error,
    },

    /// The server's first frame was not a valid Hello.
    #[error("handshake with {address} failed: {reason}; is it a `p25 trunk --serve` server?")]
    Handshake {
        /// Address given on the command line.
        address: String,
        /// What was wrong with the first frame.
        reason: WireError,
    },

    /// The server speaks a different protocol or version.
    #[error(
        "server speaks protocol {protocol:?} version {version}, but this client needs \
         {PROTOCOL_NAME:?} version {PROTOCOL_VERSION}; upgrade the older side"
    )]
    ProtocolMismatch {
        /// Protocol name the server sent.
        protocol: String,
        /// Protocol version the server sent.
        version: u32,
    },

    /// The server's audio format cannot be mixed by this client.
    #[error(
        "server audio is {} at {} Hz, {} channel(s), {} ms frames; this client needs \
         {AUDIO_CODEC} at {AUDIO_SAMPLE_RATE_HZ} Hz, {AUDIO_CHANNELS} channel, \
         {AUDIO_FRAME_MS} ms frames",
        .0.codec, .0.sample_rate, .0.channels, .0.frame_ms
    )]
    UnsupportedAudio(AudioFormat),

    /// The server closed the connection.
    #[error("server closed the connection")]
    ServerClosed,

    /// Reading from or writing to the server failed.
    #[error("connection to server failed: {0}")]
    Wire(WireError),

    /// A socket or thread could not be set up.
    #[error("cannot set up listener: {0}")]
    Setup(io::Error),

    /// Audio could not be written to stdout.
    #[error("cannot write audio output: {0}")]
    AudioOutput(io::Error),

    /// Events could not be written to stderr.
    #[error("cannot write event output: {0}")]
    EventOutput(io::Error),

    /// The player thread panicked.
    #[error("audio player thread panicked")]
    PlayerPanicked,
}

/// Settings for one `p25 listen` session.
#[derive(Debug, Clone)]
pub struct ListenConfig {
    /// Server address, such as `127.0.0.1:7355`.
    pub address: String,
    /// Talkgroups to play; empty plays every call, centred.
    pub targets: Vec<TalkgroupPan>,
    /// System name the talkgroups belong to.
    pub system: String,
    /// Frames each call buffers before it starts playing.
    pub prefill_frames: usize,
}

/// Run a session, writing audio to stdout and events to stderr.
///
/// Returns `Ok` only when stdout is closed (for example, the audio player
/// exits); losing the server is an error.
pub fn run(config: &ListenConfig) -> Result<(), ListenError> {
    run_with(config, io::stdout(), io::stderr())
}

/// Run a session with explicit audio and event writers.
pub fn run_with<W: Write + Send + 'static>(
    config: &ListenConfig,
    audio_output: W,
    mut events: impl Write,
) -> Result<(), ListenError> {
    let stream = connect(&config.address)?;
    let mut reader = BufReader::new(stream.try_clone().map_err(ListenError::Setup)?);
    // Bound the handshake so a silent peer cannot hang the client; the
    // option is per socket, so it covers the cloned reader too.
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(ListenError::Setup)?;
    read_hello(&mut reader, &config.address)?;
    stream.set_read_timeout(None).map_err(ListenError::Setup)?;
    let command = subscription(config);
    let payload = serde_json::to_vec(&command).map_err(|error| ListenError::Wire(error.into()))?;
    write_frame(&mut &stream, FrameKind::Command, &payload).map_err(closed_or)?;

    let mixer = Arc::new(Mutex::new(CallMixer::new(config.prefill_frames)));
    let running = Arc::new(AtomicBool::new(true));
    let player = spawn_player(
        Arc::clone(&mixer),
        audio_output,
        Arc::clone(&running),
        stream,
    )?;

    let received = receive(&mut reader, &mixer, config, &mut events);
    drain(&mixer, &player);
    running.store(false, Ordering::Relaxed);
    match player.join() {
        Err(_) => Err(ListenError::PlayerPanicked),
        Ok(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Ok(Err(error)) => Err(ListenError::AudioOutput(error)),
        Ok(Ok(())) => Err(received),
    }
}

/// Open a TCP connection, trying each resolved address with a timeout so
/// an unreachable host fails promptly instead of after minutes.
fn connect(address: &str) -> Result<TcpStream, ListenError> {
    let connect_error = |reason| ListenError::Connect {
        address: address.to_string(),
        reason,
    };
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "address resolved to nothing");
    for socket_address in address.to_socket_addrs().map_err(connect_error)? {
        match TcpStream::connect_timeout(&socket_address, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = error,
        }
    }
    Err(connect_error(last_error))
}

/// Read and validate the server's Hello.
fn read_hello(reader: &mut impl Read, address: &str) -> Result<Hello, ListenError> {
    let handshake_error = |reason| ListenError::Handshake {
        address: address.to_string(),
        reason,
    };
    let frame = read_frame(reader).map_err(|error| match closed_or(error) {
        ListenError::Wire(source) => handshake_error(source),
        other => other,
    })?;
    let hello: Hello = frame.json(FrameKind::Hello).map_err(handshake_error)?;
    if hello.protocol != PROTOCOL_NAME || hello.version != PROTOCOL_VERSION {
        return Err(ListenError::ProtocolMismatch {
            protocol: hello.protocol,
            version: hello.version,
        });
    }
    if hello.audio != AudioFormat::v1() {
        return Err(ListenError::UnsupportedAudio(hello.audio));
    }
    Ok(hello)
}

/// Map a read error to [`ListenError::ServerClosed`] when the connection
/// ended, otherwise keep it as a wire error.
fn closed_or(error: WireError) -> ListenError {
    match &error {
        WireError::Io(io_error)
            if matches!(
                io_error.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            ) =>
        {
            ListenError::ServerClosed
        }
        _ => ListenError::Wire(error),
    }
}

/// The subscription to send: every call, or the chosen talkgroups.
fn subscription(config: &ListenConfig) -> Command {
    if config.targets.is_empty() {
        return Command::SubscribeAll;
    }
    let targets = config
        .targets
        .iter()
        .map(|target| Target {
            system: config.system.clone(),
            talkgroup: target.talkgroup,
        })
        .collect();
    Command::Subscribe { targets }
}

/// Where to play a call on `talkgroup`, or `None` if it was not asked
/// for.
///
/// A call on a patched supergroup (#174) is asked for when its talkgroup
/// or any of its patch's members, `patched_talkgroups`, is. It plays where
/// its own talkgroup is placed, else where the first `--talkgroup` that
/// names a member is.
fn pan_for(
    config: &ListenConfig,
    system: &str,
    talkgroup: u32,
    patched_talkgroups: &[u32],
) -> Option<Pan> {
    if config.targets.is_empty() {
        return Some(Pan::CENTER);
    }
    if system != config.system {
        return None;
    }
    let targets = &config.targets;
    let own = targets.iter().find(|target| target.talkgroup == talkgroup);
    let member = || {
        targets
            .iter()
            .find(|target| patched_talkgroups.contains(&target.talkgroup))
    };
    own.or_else(member).map(|target| target.pan)
}

/// Read frames until the connection fails; returns why it stopped.
fn receive(
    reader: &mut impl Read,
    mixer: &Mutex<CallMixer>,
    config: &ListenConfig,
    events: &mut impl Write,
) -> ListenError {
    loop {
        let frame = match read_frame(reader) {
            Ok(frame) => frame,
            Err(error) => return closed_or(error),
        };
        if let Err(error) = handle_frame(frame, mixer, config, events) {
            return error;
        }
    }
}

/// Route one frame from the server.
fn handle_frame(
    frame: Frame,
    mixer: &Mutex<CallMixer>,
    config: &ListenConfig,
    events: &mut impl Write,
) -> Result<(), ListenError> {
    match frame.kind {
        FrameKind::Event => handle_event(&frame.payload, mixer, config, events),
        FrameKind::Audio => {
            match AudioPacket::from_payload(&frame.payload) {
                Ok(packet) => {
                    // Audio for calls we did not register is dropped here.
                    lock(mixer).push_audio(packet.call_id, packet.sequence, packet.data);
                }
                Err(error) => tracing::warn!(%error, "ignoring malformed audio frame"),
            }
            Ok(())
        }
        FrameKind::Hello | FrameKind::Command => {
            tracing::warn!(kind = ?frame.kind, "ignoring unexpected frame from server");
            Ok(())
        }
        // Only there to keep an idle connection checked.
        FrameKind::Heartbeat => Ok(()),
        // The signal debugger's frames; this client never subscribes.
        FrameKind::SignalEvent | FrameKind::SignalData => Ok(()),
        FrameKind::Unknown(byte) => {
            tracing::debug!(
                kind = byte,
                "skipping frame of a kind this client does not know"
            );
            Ok(())
        }
    }
}

/// Log an event as a JSON line and apply it to the mixer.
///
/// The line is the server's JSON as sent, so fields and event types this
/// client does not know are logged too; such events are then ignored.
fn handle_event(
    payload: &[u8],
    mixer: &Mutex<CallMixer>,
    config: &ListenConfig,
    events: &mut impl Write,
) -> Result<(), ListenError> {
    let value: serde_json::Value = match serde_json::from_slice(payload) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, "ignoring event with invalid JSON");
            return Ok(());
        }
    };
    // Display of a JSON value is compact: always exactly one line.
    writeln!(events, "{value}")
        .and_then(|()| events.flush())
        .map_err(ListenError::EventOutput)?;
    match serde_json::from_value::<Event>(value) {
        Ok(Event::CallStart {
            call_id,
            talkgroup,
            encrypted: true,
            ..
        }) => {
            tracing::info!(?call_id, talkgroup, "encrypted call: no audio");
        }
        Ok(Event::CallStart {
            call_id,
            system,
            talkgroup,
            patched_talkgroups,
            ..
        }) => start_call(
            mixer,
            config,
            call_id,
            &system,
            talkgroup,
            &patched_talkgroups,
        ),
        // Every end reason, known or not, ends the call.
        Ok(Event::CallEnd { call_id, .. }) => lock(mixer).end_call(call_id),
        // The server sends no more audio for a call once it is encrypted.
        // The label is sticky here: a later `encrypted: false` does not
        // bring the call back (an update carries no talkgroup to pan it
        // by), so `listen` stays silent where the page may resume.
        Ok(Event::CallUpdate {
            call_id,
            encrypted: Some(true),
            ..
        }) => {
            tracing::info!(?call_id, "call became encrypted: no more audio");
            lock(mixer).end_call(call_id);
        }
        // Logged above; the mixer does not need the talker, labels,
        // patches (a call carries its patch in its `call_start`),
        // clear-the-air alerts (the beeps are ordinary calls), talkgroup
        // names, or replies to commands it never sends.
        Ok(
            Event::CallUpdate { .. }
            | Event::PatchStarted(_)
            | Event::PatchUpdated(_)
            | Event::PatchEnded(_)
            | Event::ClearTheAirStarted(_)
            | Event::ClearTheAirEnded(_)
            | Event::Talkgroups(_)
            | Event::InvestigateReply(_)
            | Event::Unsupported { .. }
            | Event::SignedIn { .. }
            | Event::AuthFailed { .. }
            | Event::AuthExpired
            | Event::Profile(_)
            | Event::ProfileSaved { .. }
            | Event::ProfileFailed { .. }
            | Event::Users { .. }
            | Event::GatewayStatus(_)
            | Event::GatewayHistory(_)
            | Event::UserProfile { .. }
            | Event::UserProfileSaved { .. }
            | Event::UserFailed { .. }
            | Event::Unknown,
        ) => {}
        Err(error) => tracing::warn!(%error, "ignoring malformed event"),
    }
    Ok(())
}

/// Register a call with the mixer if it was asked for: by its talkgroup,
/// or by a member of its patch, `patched_talkgroups`.
fn start_call(
    mixer: &Mutex<CallMixer>,
    config: &ListenConfig,
    call_id: CallId,
    system: &str,
    talkgroup: u32,
    patched_talkgroups: &[u32],
) {
    let Some(pan) = pan_for(config, system, talkgroup, patched_talkgroups) else {
        return;
    };
    match OpusFrameDecoder::new() {
        Ok(decoder) => lock(mixer).start_call(call_id, pan, decoder),
        Err(error) => tracing::warn!(%error, ?call_id, "cannot create Opus decoder; call muted"),
    }
}

/// After the server goes away, let queued audio finish playing (bounded).
fn drain(mixer: &Mutex<CallMixer>, player: &JoinHandle<io::Result<()>>) {
    lock(mixer).end_all();
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    while lock(mixer).call_count() > 0 && !player.is_finished() && Instant::now() < deadline {
        thread::sleep(FRAME_INTERVAL);
    }
}

/// Start the thread that writes one mixed frame per tick.
///
/// When it stops it shuts down `connection`, so a network read blocked
/// on the other thread returns at once.
fn spawn_player<W: Write + Send + 'static>(
    mixer: Arc<Mutex<CallMixer>>,
    output: W,
    running: Arc<AtomicBool>,
    connection: TcpStream,
) -> Result<JoinHandle<io::Result<()>>, ListenError> {
    thread::Builder::new()
        .name("listen-player".into())
        .spawn(move || {
            let result = play(&mixer, output, &running);
            // Already closed is fine: the network side may have ended first.
            let _ = connection.shutdown(Shutdown::Both);
            result
        })
        .map_err(ListenError::Setup)
}

/// Write one mixed frame every [`FRAME_INTERVAL`] until `running` clears.
///
/// Deadlines are computed from the start time, so sleep overshoot does
/// not accumulate into drift.
fn play(mixer: &Mutex<CallMixer>, mut output: impl Write, running: &AtomicBool) -> io::Result<()> {
    let start = Instant::now();
    let mut frames_written: u32 = 0;
    while running.load(Ordering::Relaxed) {
        let frame = lock(mixer).next_frame();
        output.write_all(&frame_to_s16le(&frame))?;
        output.flush()?;
        frames_written = frames_written.saturating_add(1);
        let deadline = start + FRAME_INTERVAL * frames_written;
        if let Some(wait) = deadline.checked_duration_since(Instant::now()) {
            thread::sleep(wait);
        }
    }
    Ok(())
}

/// Opus decoder for one call's mono 8 kHz stream.
struct OpusFrameDecoder(opus::Decoder);

impl OpusFrameDecoder {
    fn new() -> Result<Self, opus::Error> {
        opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Mono).map(Self)
    }

    /// Decode `packet` (empty means "conceal") into one frame.
    fn decode_into_frame(&mut self, packet: &[u8]) -> MonoFrame {
        let mut frame = [0; AUDIO_FRAME_SAMPLES];
        if let Err(error) = self.0.decode(packet, &mut frame, false) {
            tracing::warn!(%error, "Opus decode failed; playing silence");
            frame = [0; AUDIO_FRAME_SAMPLES];
        }
        frame
    }
}

impl FrameDecoder for OpusFrameDecoder {
    fn decode(&mut self, packet: &[u8]) -> MonoFrame {
        // An empty packet would be taken as a concealment request.
        if packet.is_empty() {
            return [0; AUDIO_FRAME_SAMPLES];
        }
        self.decode_into_frame(packet)
    }

    fn conceal(&mut self) -> MonoFrame {
        self.decode_into_frame(&[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mixer::STEREO_FRAME_BYTES;
    use std::net::TcpListener;
    use trunker_wire::CallEndReason;

    // -- Argument parsing --

    #[test]
    fn parse_talkgroup_pan_accepts_bare_and_panned() {
        let parsed: TalkgroupPan = "1234".parse().unwrap();
        assert_eq!(parsed.talkgroup, 1234);
        assert_eq!(parsed.pan, Pan::CENTER);
        assert_eq!("1234:-1".parse::<TalkgroupPan>().unwrap().pan, Pan::LEFT);
        assert_eq!("1234:1".parse::<TalkgroupPan>().unwrap().pan, Pan::RIGHT);
        assert_eq!("1234:L".parse::<TalkgroupPan>().unwrap().pan, Pan::LEFT);
    }

    #[test]
    fn parse_talkgroup_pan_rejects_out_of_range_pan() {
        let error = "1234:1.5".parse::<TalkgroupPan>().unwrap_err();
        assert_eq!(error, TalkgroupPanError::Pan(PanError::OutOfRange(1.5)));
        assert!(error.to_string().contains("-1 (left) to 1 (right)"));
    }

    #[test]
    fn parse_talkgroup_pan_rejects_bad_pan() {
        let error = "1234:x".parse::<TalkgroupPan>().unwrap_err();
        assert_eq!(error, TalkgroupPanError::Pan(PanError::Invalid("x".into())));
        assert!(error.to_string().contains("L, C, R"));
    }

    #[test]
    fn parse_talkgroup_pan_rejects_empty_and_non_numeric() {
        for text in ["", ":L", "abc", "-5"] {
            let error = text.parse::<TalkgroupPan>().unwrap_err();
            assert!(
                matches!(error, TalkgroupPanError::InvalidTalkgroup(_)),
                "{text:?} gave {error:?}"
            );
            assert!(error.to_string().contains("expected a number"));
        }
    }

    // -- Subscription and selection --

    fn config(targets: &[&str]) -> ListenConfig {
        ListenConfig {
            address: String::new(),
            targets: targets.iter().map(|text| text.parse().unwrap()).collect(),
            system: "srrcs".into(),
            prefill_frames: 2,
        }
    }

    #[test]
    fn no_talkgroups_subscribes_all_centred() {
        let config = config(&[]);
        assert_eq!(subscription(&config), Command::SubscribeAll);
        assert_eq!(pan_for(&config, "anything", 7, &[]), Some(Pan::CENTER));
    }

    #[test]
    fn talkgroups_subscribe_on_configured_system() {
        let config = config(&["1:L", "2:R"]);
        let Command::Subscribe { targets } = subscription(&config) else {
            panic!("expected Subscribe");
        };
        let talkgroups: Vec<u32> = targets.iter().map(|target| target.talkgroup).collect();
        assert_eq!(talkgroups, [1, 2]);
        assert!(targets.iter().all(|target| target.system == "srrcs"));
    }

    #[test]
    fn pan_for_matches_talkgroup_and_system() {
        let config = config(&["1:L", "2:R"]);
        assert_eq!(pan_for(&config, "srrcs", 2, &[]), Some(Pan::RIGHT));
        assert_eq!(pan_for(&config, "srrcs", 3, &[]), None, "not subscribed");
        assert_eq!(pan_for(&config, "other", 1, &[]), None, "wrong system");
    }

    #[test]
    fn pan_for_a_supergroup_call_matches_a_member() {
        let members_only = config(&["3565:L", "3329:R"]);
        // Supergroup 3571 patched with 3565: played where 3565 is.
        let pan = |system, members: &[u32]| pan_for(&members_only, system, 3571, members);
        assert_eq!(pan("srrcs", &[3565, 3571]), Some(Pan::LEFT));
        assert_eq!(pan("srrcs", &[3571]), None, "no member asked for");
        assert_eq!(pan("other", &[3565]), None, "wrong system");
        // The call's own talkgroup wins over a member.
        let own_first = config(&["3565:L", "3571:R"]);
        assert_eq!(
            pan_for(&own_first, "srrcs", 3571, &[3565, 3571]),
            Some(Pan::RIGHT)
        );
    }

    #[test]
    fn member_keyed_listener_plays_supergroup_calls() {
        let config = config(&["3565:L"]);
        let mixer = Mutex::new(CallMixer::new(2));
        let mut events = Vec::new();
        let mut patched = call_start(5, 3571);
        if let Event::CallStart {
            patched_talkgroups, ..
        } = &mut patched
        {
            *patched_talkgroups = vec![3565, 3571];
        }
        let patch = Event::PatchStarted(trunker_wire::Patch {
            system: "srrcs".into(),
            supergroup: 3571,
            members: vec![3565, 3571],
            timestamp_ms: 0,
        });
        for event in [patch, call_start(6, 3571), patched] {
            let payload = serde_json::to_vec(&event).unwrap();
            handle_event(&payload, &mixer, &config, &mut events).unwrap();
        }
        let text = String::from_utf8(events).unwrap();
        assert_eq!(text.lines().count(), 3, "every event logged: {text}");
        assert!(text.lines().next().unwrap().contains("\"patch_started\""));
        // Call 6 is on 3571 without a patch: not asked for.
        assert_eq!(lock(&mixer).call_count(), 1, "only the patched call plays");
    }

    // -- Event handling --

    #[test]
    fn events_written_as_json_lines_to_stderr() {
        let config = config(&[]);
        let mixer = Mutex::new(CallMixer::new(2));
        let mut events = Vec::new();
        let start = serde_json::to_vec(&call_start(5, 1)).unwrap();
        let pretty = b"{\n  \"type\": \"future_event\",\n  \"x\": 1\n}";
        handle_event(&start, &mixer, &config, &mut events).unwrap();
        handle_event(pretty, &mixer, &config, &mut events).unwrap();

        let text = String::from_utf8(events).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "one line per event: {text}");
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["type"], "call_start");
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(
            second["type"], "future_event",
            "unknown events still logged"
        );
        assert_eq!(lock(&mixer).call_count(), 1);
    }

    #[test]
    fn encrypted_call_is_logged_as_encrypted_and_never_played() {
        let config = config(&[]);
        let mixer = Mutex::new(CallMixer::new(2));
        let mut events = Vec::new();
        let mut start = call_start(5, 1);
        if let Event::CallStart { encrypted, .. } = &mut start {
            *encrypted = true;
        }
        let payload = serde_json::to_vec(&start).unwrap();
        handle_event(&payload, &mixer, &config, &mut events).unwrap();

        let logged: serde_json::Value = serde_json::from_slice(&events).unwrap();
        assert_eq!(logged["encrypted"], true);
        assert_eq!(lock(&mixer).call_count(), 0, "not registered for audio");
    }

    #[test]
    fn call_that_becomes_encrypted_is_logged_and_handled() {
        let config = config(&[]);
        let mixer = Mutex::new(CallMixer::new(2));
        let mut events = Vec::new();
        let update = Event::CallUpdate {
            call_id: CallId(5),
            source: None,
            emergency: None,
            encrypted: Some(true),
        };
        for event in [call_start(5, 1), update] {
            let payload = serde_json::to_vec(&event).unwrap();
            handle_event(&payload, &mixer, &config, &mut events).unwrap();
        }
        let text = String::from_utf8(events).unwrap();
        assert!(text.lines().nth(1).unwrap().contains("\"encrypted\":true"));
        // An ended call with nothing queued is removed on the next tick.
        lock(&mixer).next_frame();
        assert_eq!(lock(&mixer).call_count(), 0, "the mixer ended the call");
    }

    #[test]
    fn call_update_is_logged_and_keeps_call() {
        let config = config(&[]);
        let mixer = Mutex::new(CallMixer::new(2));
        let mut events = Vec::new();
        let update = Event::CallUpdate {
            call_id: CallId(5),
            source: Some(42),
            emergency: None,
            encrypted: None,
        };
        for event in [call_start(5, 1), update] {
            let payload = serde_json::to_vec(&event).unwrap();
            handle_event(&payload, &mixer, &config, &mut events).unwrap();
        }

        let text = String::from_utf8(events).unwrap();
        let logged: serde_json::Value = serde_json::from_str(text.lines().nth(1).unwrap()).unwrap();
        assert_eq!(logged["type"], "call_update");
        assert_eq!(logged["source"], 42);
        assert_eq!(lock(&mixer).call_count(), 1, "update does not end the call");
    }

    #[test]
    fn unknown_frame_kind_is_skipped_without_disconnecting() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, FrameKind::Unknown(9), b"from the future").unwrap();
        let start = serde_json::to_vec(&call_start(5, 1)).unwrap();
        write_frame(&mut bytes, FrameKind::Event, &start).unwrap();
        let mixer = Mutex::new(CallMixer::new(2));
        let mut events = Vec::new();

        let stopped = receive(&mut bytes.as_slice(), &mixer, &config(&[]), &mut events);
        assert!(
            matches!(stopped, ListenError::ServerClosed),
            "read on to the end of the stream: {stopped:?}"
        );
        assert_eq!(lock(&mixer).call_count(), 1, "event after it was applied");
        assert_eq!(String::from_utf8(events).unwrap().lines().count(), 1);
    }

    #[test]
    fn heartbeat_is_skipped_silently() {
        let mixer = Mutex::new(CallMixer::new(2));
        let mut events = Vec::new();
        let heartbeat = Frame {
            kind: FrameKind::Heartbeat,
            payload: Vec::new(),
        };
        handle_frame(heartbeat, &mixer, &config(&[]), &mut events).unwrap();
        assert!(events.is_empty(), "not an event");
        assert_eq!(lock(&mixer).call_count(), 0);
    }

    #[test]
    fn unknown_end_reason_ends_the_call() {
        let config = config(&[]);
        let mixer = Mutex::new(CallMixer::new(2));
        let mut events = Vec::new();
        let start = serde_json::to_vec(&call_start(5, 1)).unwrap();
        let end = br#"{"type":"call_end","call_id":5,"reason":"preempted",
                      "frame_count":0,"timestamp_ms":0}"#;
        handle_event(&start, &mixer, &config, &mut events).unwrap();
        handle_event(end, &mixer, &config, &mut events).unwrap();

        // An ended call with nothing queued is removed on the next tick.
        lock(&mixer).next_frame();
        assert_eq!(lock(&mixer).call_count(), 0, "call ended");
        let logged = String::from_utf8(events).unwrap();
        assert!(logged.contains("preempted"), "logged as sent: {logged}");
    }

    #[test]
    fn unknown_event_type_is_logged_and_ignored() {
        let config = config(&[]);
        let mixer = Mutex::new(CallMixer::new(2));
        let mut events = Vec::new();
        let start = serde_json::to_vec(&call_start(5, 1)).unwrap();
        handle_event(&start, &mixer, &config, &mut events).unwrap();
        handle_event(
            br#"{"type":"call_hold","call_id":5}"#,
            &mixer,
            &config,
            &mut events,
        )
        .unwrap();

        lock(&mixer).next_frame();
        assert_eq!(lock(&mixer).call_count(), 1, "call untouched");
        let logged = String::from_utf8(events).unwrap();
        assert!(logged.lines().nth(1).unwrap().contains("call_hold"));
    }

    #[test]
    fn unsubscribed_call_start_is_not_registered() {
        let config = config(&["1"]);
        let mixer = Mutex::new(CallMixer::new(2));
        let start = serde_json::to_vec(&call_start(5, 999)).unwrap();
        handle_event(&start, &mixer, &config, &mut Vec::new()).unwrap();
        assert_eq!(lock(&mixer).call_count(), 0);
    }

    #[test]
    fn invalid_event_json_is_skipped() {
        let mixer = Mutex::new(CallMixer::new(2));
        let mut events = Vec::new();
        handle_event(b"not json", &mixer, &config(&[]), &mut events).unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn hello_validation_rejects_wrong_protocol_and_format() {
        let mut wrong_protocol = hello();
        wrong_protocol.version = PROTOCOL_VERSION + 1;
        let result = read_hello(&mut frame_bytes(&wrong_protocol).as_slice(), "x");
        assert!(matches!(result, Err(ListenError::ProtocolMismatch { .. })));

        let mut wrong_rate = hello();
        wrong_rate.audio.sample_rate = 48_000;
        let result = read_hello(&mut frame_bytes(&wrong_rate).as_slice(), "x");
        let error = result.unwrap_err();
        assert!(matches!(error, ListenError::UnsupportedAudio(_)));
        assert!(error.to_string().contains("48000 Hz"));
    }

    #[test]
    fn hello_validation_requires_every_v1_audio_field() {
        let mutations: [fn(&mut AudioFormat); 3] = [
            |audio| audio.codec = "pcm".into(),
            |audio| audio.channels = 2,
            |audio| audio.frame_ms = 40,
        ];
        for mutate in mutations {
            let mut hello = hello();
            mutate(&mut hello.audio);
            let result = read_hello(&mut frame_bytes(&hello).as_slice(), "x");
            assert!(
                matches!(result, Err(ListenError::UnsupportedAudio(_))),
                "{:?}",
                hello.audio
            );
        }
        assert!(read_hello(&mut frame_bytes(&hello()).as_slice(), "x").is_ok());
    }

    #[test]
    fn hello_validation_rejects_non_hello_first_frame() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, FrameKind::Event, b"{}").unwrap();
        let error = read_hello(&mut bytes.as_slice(), "host:1").unwrap_err();
        assert!(matches!(error, ListenError::Handshake { .. }));
        assert!(error.to_string().contains("host:1"));
    }

    #[test]
    fn hello_on_empty_stream_is_server_closed() {
        let error = read_hello(&mut [].as_slice(), "x").unwrap_err();
        assert!(matches!(error, ListenError::ServerClosed));
    }

    // -- Opus decoder --

    #[test]
    fn opus_decoder_decodes_and_conceals_full_frames() {
        let mut encoder = test_encoder();
        let packet = encoder.encode_vec(&tone(0), 4000).unwrap();
        let mut decoder = OpusFrameDecoder::new().unwrap();
        let decoded = decoder.decode(&packet);
        assert_eq!(decoded.len(), AUDIO_FRAME_SAMPLES);
        assert_eq!(decoder.conceal().len(), AUDIO_FRAME_SAMPLES);
        assert_eq!(decoder.decode(&[]), [0; AUDIO_FRAME_SAMPLES]);
        assert_eq!(decoder.decode(&[0xFF; 3]).len(), AUDIO_FRAME_SAMPLES);
    }

    // -- Integration with a scripted fake server --

    const TONE_AMPLITUDE: f32 = 8_000.0;
    const TONE_HZ: f32 = 400.0;
    const PACKET_COUNT: u32 = 50;

    fn hello() -> Hello {
        Hello {
            protocol: PROTOCOL_NAME.into(),
            version: PROTOCOL_VERSION,
            audio: AudioFormat::v1(),
            systems: Vec::new(),
        }
    }

    fn frame_bytes(hello: &Hello) -> Vec<u8> {
        let mut bytes = Vec::new();
        let payload = serde_json::to_vec(hello).unwrap();
        write_frame(&mut bytes, FrameKind::Hello, &payload).unwrap();
        bytes
    }

    fn call_start(call_id: u64, talkgroup: u32) -> Event {
        Event::CallStart {
            call_id: CallId(call_id),
            system: "srrcs".into(),
            talkgroup,
            source: None,
            frequency_hz: 851_000_000,
            slot: None,
            timestamp_ms: 0,
            encrypted: false,
            emergency: false,
            priority: None,
            patched_talkgroups: Vec::new(),
        }
    }

    fn call_end(call_id: u64) -> Event {
        Event::CallEnd {
            call_id: CallId(call_id),
            reason: CallEndReason::Terminator,
            frame_count: PACKET_COUNT,
            timestamp_ms: 0,
        }
    }

    fn test_encoder() -> opus::Encoder {
        opus::Encoder::new(
            AUDIO_SAMPLE_RATE_HZ,
            opus::Channels::Mono,
            opus::Application::Voip,
        )
        .unwrap()
    }

    /// One 20 ms frame of a continuous sine tone.
    fn tone(frame_index: u32) -> Vec<i16> {
        let first = frame_index as usize * AUDIO_FRAME_SAMPLES;
        (first..first + AUDIO_FRAME_SAMPLES)
            .map(|n| {
                let phase =
                    std::f32::consts::TAU * TONE_HZ * n as f32 / AUDIO_SAMPLE_RATE_HZ as f32;
                (TONE_AMPLITUDE * phase.sin()) as i16
            })
            .collect()
    }

    fn send_event(stream: &mut TcpStream, event: &Event) {
        let payload = serde_json::to_vec(event).unwrap();
        write_frame(stream, FrameKind::Event, &payload).unwrap();
    }

    /// Serve one client: Hello, then a subscribed call and an unsubscribed
    /// one, paced at real time, then close. Returns the client's command.
    fn serve_script(listener: TcpListener) -> Command {
        let (mut stream, _) = listener.accept().unwrap();
        stream.write_all(&frame_bytes(&hello())).unwrap();
        let command: Command = read_frame(&mut stream)
            .unwrap()
            .json(FrameKind::Command)
            .unwrap();

        send_event(&mut stream, &call_start(1, 1234));
        send_event(&mut stream, &call_start(2, 999));
        let mut wanted = test_encoder();
        let mut unwanted = test_encoder();
        for sequence in 0..PACKET_COUNT {
            for (call_id, encoder) in [(1, &mut wanted), (2, &mut unwanted)] {
                let data = encoder.encode_vec(&tone(sequence), 4000).unwrap();
                let packet = AudioPacket {
                    call_id: CallId(call_id),
                    sequence,
                    data,
                };
                write_frame(&mut stream, FrameKind::Audio, &packet.to_payload()).unwrap();
            }
            thread::sleep(FRAME_INTERVAL);
        }
        send_event(&mut stream, &call_end(1));
        send_event(&mut stream, &call_end(2));
        command
    }

    /// Shared byte sink standing in for stdout.
    #[derive(Clone, Default)]
    struct SharedOutput(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn channel_energy(frames: &[i16]) -> (f64, f64) {
        frames
            .chunks_exact(2)
            .fold((0.0, 0.0), |(left, right), pair| {
                let (l, r) = (f64::from(pair[0]), f64::from(pair[1]));
                (left + l * l, right + r * r)
            })
    }

    #[test]
    fn plays_subscribed_call_with_pan_then_reports_server_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || serve_script(listener));

        let config = ListenConfig {
            address,
            targets: vec!["1234:0.5".parse().unwrap()],
            system: "srrcs".into(),
            prefill_frames: 4,
        };
        let output = SharedOutput::default();
        let mut events = Vec::new();
        let result = run_with(&config, output.clone(), &mut events);
        let command = server.join().unwrap();

        assert!(
            matches!(result, Err(ListenError::ServerClosed)),
            "{result:?}"
        );
        assert!(matches!(command, Command::Subscribe { ref targets } if targets.len() == 1));

        let bytes = output.0.lock().unwrap().clone();
        assert!(!bytes.is_empty());
        assert_eq!(bytes.len() % STEREO_FRAME_BYTES, 0, "whole frames only");
        let samples: Vec<i16> = bytes
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let (left, right) = channel_energy(&samples);
        let (left_gain, right_gain) = Pan::new(0.5).unwrap().gains();
        let expected_ratio = f64::from((right_gain / left_gain).powi(2));
        let ratio = right / left;
        assert!(
            (ratio / expected_ratio - 1.0).abs() < 0.02,
            "right/left energy {ratio}, expected {expected_ratio}; \
             unsubscribed call 999 must not be mixed in"
        );
        // A 400 Hz tone at amplitude 8000 has mean power 3.2e7 per sample;
        // nearly every packet must have played on the louder channel.
        let mono_energy = right / f64::from(right_gain * right_gain);
        let played_frames = mono_energy / (3.2e7 * AUDIO_FRAME_SAMPLES as f64);
        assert!(
            played_frames > f64::from(PACKET_COUNT) * 0.8,
            "{played_frames}"
        );

        let text = String::from_utf8(events).unwrap();
        let types: Vec<String> = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .map(|value| value["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(types, ["call_start", "call_start", "call_end", "call_end"]);
    }

    #[test]
    fn server_close_after_hello_exits_with_error_without_hanging() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(&frame_bytes(&hello())).unwrap();
        });
        let config = ListenConfig {
            address,
            ..config(&[])
        };
        let started = Instant::now();
        let error = run_with(&config, SharedOutput::default(), Vec::new()).unwrap_err();
        server.join().unwrap();
        assert!(matches!(error, ListenError::ServerClosed), "{error:?}");
        assert_eq!(error.to_string(), "server closed the connection");
        assert!(started.elapsed() < Duration::from_secs(2), "must not hang");
    }

    #[test]
    fn connect_failure_is_actionable() {
        // Bind then drop to get a port that is (almost certainly) closed.
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        let config = ListenConfig {
            address: address.clone(),
            ..config(&[])
        };
        let error = run_with(&config, SharedOutput::default(), Vec::new()).unwrap_err();
        assert!(matches!(error, ListenError::Connect { .. }));
        assert!(error.to_string().contains(&address));
        assert!(error.to_string().contains("p25 trunk --serve"));
    }

    #[test]
    fn unresolvable_address_is_actionable() {
        let config = ListenConfig {
            address: "not-an-address".into(),
            ..config(&[])
        };
        let error = run_with(&config, SharedOutput::default(), Vec::new()).unwrap_err();
        assert!(matches!(error, ListenError::Connect { .. }));
        assert!(error.to_string().contains("not-an-address"));
    }

    #[test]
    fn silent_server_fails_handshake_instead_of_hanging() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            thread::sleep(HANDSHAKE_TIMEOUT + Duration::from_millis(500));
            drop(stream);
        });
        let config = ListenConfig {
            address,
            ..config(&[])
        };
        let error = run_with(&config, SharedOutput::default(), Vec::new()).unwrap_err();
        assert!(matches!(error, ListenError::Handshake { .. }), "{error:?}");
        server.join().unwrap();
    }

    /// Output that fails like a closed pipe.
    struct ClosedPipe;

    impl Write for ClosedPipe {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn broken_pipe_on_stdout_exits_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(&frame_bytes(&hello())).unwrap();
            // Keep the connection open until the client hangs up.
            let _ = read_frame(&mut stream);
            let _ = read_frame(&mut stream);
        });
        let config = ListenConfig {
            address,
            ..config(&[])
        };
        let result = run_with(&config, ClosedPipe, Vec::new());
        server.join().unwrap();
        assert!(result.is_ok(), "{result:?}");
    }
}

#[cfg(test)]
mod cli_tests {
    use crate::{Cli, Command};
    use clap::Parser;

    #[test]
    fn cli_listen_parses_talkgroups_and_defaults() {
        let cli = Cli::try_parse_from([
            "p25",
            "listen",
            "127.0.0.1:7355",
            "--talkgroup",
            "1234:L",
            "--talkgroup",
            "5678",
        ])
        .unwrap();
        let Command::Listen {
            address,
            talkgroups,
            system,
            prefill,
        } = cli.command
        else {
            panic!("expected listen");
        };
        assert_eq!(address, "127.0.0.1:7355");
        assert_eq!(talkgroups.len(), 2);
        assert_eq!(system, "p25");
        assert_eq!(prefill, crate::mixer::DEFAULT_PREFILL_FRAMES);
    }

    #[test]
    fn cli_listen_rejects_bad_pan_with_message() {
        let error = Cli::try_parse_from(["p25", "listen", "x:1", "--talkgroup", "1:1.5"])
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("-1 (left) to 1 (right)"), "{error}");
    }

    #[test]
    fn cli_listen_rejects_prefill_0_and_above_max() {
        let too_many = (crate::mixer::MAX_QUEUE_FRAMES + 1).to_string();
        for prefill in ["0", too_many.as_str(), "six"] {
            let error = Cli::try_parse_from(["p25", "listen", "x:1", "--prefill", prefill])
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains("from 1 to 15"), "{prefill}: {error}");
        }
        let max = crate::mixer::MAX_QUEUE_FRAMES.to_string();
        let cli = Cli::try_parse_from(["p25", "listen", "x:1", "--prefill", &max]).unwrap();
        assert!(matches!(cli.command, Command::Listen { prefill: 15, .. }));
    }

    #[test]
    fn cli_listen_requires_address() {
        assert!(Cli::try_parse_from(["p25", "listen"]).is_err());
    }
}
