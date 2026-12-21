//! The trunker-wire feed: call events and per-call Opus audio for
//! `p25 trunk --serve`'s TCP clients and `--web`'s `/wire` WebSocket
//! clients.
//!
//! Every call is its own Opus stream; the server never mixes. All clients
//! receive every event, and each client's subscription filters audio only.
//! The decode thread encodes each frame once and hands the bytes to the
//! [`Hub`], which queues them for per-client writer threads without ever
//! blocking. Both transports register in the same hub, so a frame is
//! encoded once and its bytes are identical on TCP and WebSocket. A
//! call's audio is encoded only while some client subscribes to it.
//! Encrypted calls are announced and carry no audio (#161).
//!
//! Audio is leveled one 20 ms block behind (see [`CallBook`]): each block
//! is sent when the call's next one is decoded, and the last just before
//! the `call_end` of a call ended by a terminator. A call that times out
//! or is displaced loses its last block, which would otherwise arrive
//! after a long silence.
//!
//! Every connection starts with the hello, which names the system and
//! offers the investigate buffer when there is one, then the talkgroup
//! table when the server has one (#251). The table is loaded once at
//! startup and never changes while the server runs, so it is sent only
//! then; it comes in parts, each well inside a frame.
//!
//! The leveled audio also goes to the investigate buffer, when there is
//! one, whether or not a client subscribes: it is what listeners heard.

use std::collections::HashMap;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::Serialize;
use trunker::call_processor::ClearTheAirEvent;
use trunker::call_stream::{CallAudio, CallEnd, CallEvent, CallStart, CallUpdate};
use trunker::decode::{DecoderEvent, EventSink};
use trunker::investigate::InvestigateHandle;
use trunker::patch::PatchEvent;
use trunker::signal::{SignalControl, SignalOutput};
use trunker_wire::{
    AUDIO_SAMPLE_RATE_HZ, AudioFormat, AudioPacket, CallId, Event, FrameKind, Hello,
    InvestigateInfo, MAX_FRAME_LENGTH, PROTOCOL_NAME, PROTOCOL_VERSION, SignalEvent, SystemInfo,
    TalkgroupInfo, Talkgroups, write_frame,
};

use crate::feed::{AudioBlock, CallBook};
use crate::hub::{self, Hub, SharedFrame};
use crate::lock;
use crate::talkgroups::TalkgroupTable;

/// Opus bitrate in bits per second; ample for a 4.4 kbps narrowband source.
const OPUS_BITRATE: i32 = 12_000;
/// Opus encoder complexity (0-10); cheap at narrowband and 50 packets/s.
const OPUS_COMPLEXITY: i32 = 10;
/// Largest Opus packet we accept from the encoder, in bytes.
const MAX_PACKET_BYTES: usize = 4000;

/// Most JSON bytes of talkgroups in one `talkgroups` event: half the
/// largest frame, leaving ample room for the event's other fields.
const TALKGROUP_PART_BYTES: usize = MAX_FRAME_LENGTH as usize / 2;

/// What the wire feed serves besides the decoder's events.
#[derive(Default)]
pub struct FeedSettings {
    /// The system's name in the hello, in events and in subscriptions.
    pub system: String,
    /// The signal feed clients may subscribe to (`--signal-debug`).
    pub signal: Option<Arc<SignalControl>>,
    /// The investigate buffer clients may save from, offered in the hello.
    pub investigate: Option<InvestigateHandle>,
    /// Talkgroup names (`--talkgroups`), sent after the hello.
    pub talkgroups: TalkgroupTable,
}

impl FeedSettings {
    /// A feed for `system` with no signal feed, investigate buffer or
    /// talkgroup names.
    #[cfg(test)]
    pub fn named(system: &str) -> Self {
        Self {
            system: system.into(),
            ..Self::default()
        }
    }
}

/// Start the wire server on `address` and return the sink that feeds it.
///
/// The listener is bound before returning so a bad address fails before
/// decoding starts. `settings` say what clients get besides the decoder's
/// events, from the first connection on.
pub fn start(address: &str, settings: FeedSettings) -> Result<WireSink> {
    let listener = TcpListener::bind(address).with_context(|| {
        format!("cannot listen on {address} for --serve; use HOST:PORT such as 127.0.0.1:7355")
    })?;
    serve(listener, settings)
}

/// Serve TCP clients from an already-bound listener.
fn serve(listener: TcpListener, settings: FeedSettings) -> Result<WireSink> {
    let local_addr = listener.local_addr()?;
    let system = settings.system.clone();
    let mut sink = feed(settings)?;
    let accept_listener = listener
        .try_clone()
        .context("cannot share the wire listener with its accept thread")?;
    let accept_hub = Arc::clone(&sink.hub);
    let greeting = Arc::clone(&sink.greeting);
    let accept = thread::Builder::new()
        .name("wire-accept".into())
        .spawn(move || {
            hub::accept_loop(accept_listener, &accept_hub, |stream| {
                hub::connect_client(stream, &accept_hub, &greeting)
            });
        })
        .context("cannot spawn the wire accept thread")?;

    tracing::info!(%local_addr, %system, "wire server listening");
    sink.tcp = Some(TcpServer { accept, listener });
    Ok(sink)
}

/// The wire feed with no TCP server, for `--web`'s `/wire` clients alone
/// (`--web` without `--serve`), serving what `settings` say.
pub fn feed(settings: FeedSettings) -> Result<WireSink> {
    let FeedSettings {
        system,
        signal,
        investigate,
        talkgroups,
    } = settings;
    let hello =
        hello_frame(&system, investigate.as_ref()).context("cannot encode the wire hello frame")?;
    let mut greeting = vec![hello];
    greeting.extend(talkgroup_frames(&system, &talkgroups));
    let mut hub = Hub::default();
    if let Some(signal) = signal {
        hub.set_signal(signal);
    }
    if let Some(investigate) = &investigate {
        hub.set_investigate(investigate.clone());
    }
    Ok(WireSink {
        book: CallBook::new(system),
        hub: Arc::new(Mutex::new(hub)),
        greeting: greeting.into(),
        tcp: None,
        investigate,
        encoders: HashMap::new(),
        packet: vec![0; MAX_PACKET_BYTES],
    })
}

/// What a wire client joins: the feed's hub, and the frames the
/// connection starts with. Cheap to clone.
#[derive(Clone)]
pub struct WireEndpoint {
    /// The hub every wire client registers in, whatever its transport.
    pub hub: Arc<Mutex<Hub>>,
    /// The frames every connection with events starts with: the hello,
    /// then the talkgroup table's parts. Never empty.
    pub greeting: Arc<[SharedFrame]>,
}

impl WireEndpoint {
    /// The greeting of a connection without events (`/wire/signal`,
    /// #280): the hello alone.
    pub fn hello(&self) -> &[SharedFrame] {
        self.greeting.get(..1).unwrap_or_default()
    }
}

/// `--serve`'s TCP listener and the thread accepting from it.
struct TcpServer {
    /// Thread accepting new clients, stopped on shutdown.
    accept: JoinHandle<()>,
    /// The accept thread's listener, held open until shutdown so the
    /// accept thread can always be woken.
    listener: TcpListener,
}

/// Event sink that publishes call events and audio to wire clients.
pub struct WireSink {
    /// The open calls as wire events.
    book: CallBook,
    hub: Arc<Mutex<Hub>>,
    /// The frames every connection with events starts with.
    greeting: Arc<[SharedFrame]>,
    /// The TCP server, with `--serve`.
    tcp: Option<TcpServer>,
    /// The investigate buffer, which keeps the audio listeners get, if on.
    investigate: Option<InvestigateHandle>,
    /// Each open call's Opus encoder, created on its first audio; `None`
    /// if it could not be created, in which case the call has no audio.
    encoders: HashMap<CallId, Option<opus::Encoder>>,
    /// Reused buffer for one encoded Opus packet.
    packet: Vec<u8>,
}

impl WireSink {
    /// The endpoint WebSocket wire clients join.
    pub fn endpoint(&self) -> WireEndpoint {
        WireEndpoint {
            hub: Arc::clone(&self.hub),
            greeting: Arc::clone(&self.greeting),
        }
    }

    /// The TCP server's address, with `--serve`.
    #[cfg(test)]
    pub fn tcp_address(&self) -> Option<std::net::SocketAddr> {
        self.tcp
            .as_ref()
            .map(|tcp| tcp.listener.local_addr().unwrap())
    }

    /// Stop accepting clients and disconnect every client after flushing
    /// what is already queued.
    ///
    /// Writers flush in parallel and share one deadline,
    /// [`hub::SHUTDOWN_FLUSH_TIMEOUT`]; clients that have not taken their
    /// last frames by then are cut off. Shutdown therefore takes at most
    /// that long however many clients have stalled. WebSocket clients are
    /// closed here too; the web server stops accepting them on its own
    /// shutdown, and refuses them once this hub is closed.
    pub fn shutdown(self) {
        let writers = lock(&self.hub).close();
        if let Some(tcp) = self.tcp {
            hub::stop_accept_loop(tcp.accept, &tcp.listener);
        }
        hub::join_writers(writers, hub::SHUTDOWN_FLUSH_TIMEOUT);
    }

    /// Publish one call event.
    pub fn handle_call(&mut self, event: &CallEvent) {
        match event {
            CallEvent::Started(start) => self.call_started(start),
            CallEvent::Audio(audio) => self.call_audio(audio),
            CallEvent::Updated(update) => self.call_updated(update),
            CallEvent::Ended(end) => self.call_ended(end),
        }
    }

    /// Publish one patch change, and keep the patch for late joiners
    /// while it is active.
    pub fn handle_patch(&mut self, event: &PatchEvent) {
        let (supergroup, event, replay) = self.book.patch(event, SystemTime::now());
        let replay = replay.and_then(|replay| json_frame(FrameKind::Event, &replay));
        if let Some(frame) = json_frame(FrameKind::Event, &event) {
            lock(&self.hub).patch_changed(supergroup, replay, frame);
        }
    }

    /// Send a signal feed output to the clients it is for, encoded once.
    /// Nothing is encoded while no client subscribes.
    pub fn handle_signal(&mut self, output: &SignalOutput) {
        let mut hub = lock(&self.hub);
        if !hub.wants_signal(output) {
            return;
        }
        if let Some(frame) = signal_frame(output) {
            hub.send_signal(output, &frame);
        }
    }

    /// Publish one clear-the-air change, and keep the alert for late
    /// joiners while it is active.
    pub fn handle_clear_the_air(&mut self, event: &ClearTheAirEvent) {
        let (talkgroup, event, replay) = self.book.clear_the_air(event, SystemTime::now());
        let replay = replay.and_then(|replay| json_frame(FrameKind::Event, &replay));
        if let Some(frame) = json_frame(FrameKind::Event, &event) {
            lock(&self.hub).clear_the_air_changed(talkgroup, replay, frame);
        }
    }

    fn call_started(&mut self, start: &CallStart) {
        let (call_id, event) = self.book.start(start);
        if let Some(frame) = json_frame(FrameKind::Event, &event) {
            lock(&self.hub).call_started(call_id, frame);
        }
    }

    fn call_updated(&mut self, update: &CallUpdate) {
        let Some((call_id, start, event)) = self.book.update(update) else {
            return;
        };
        if let (Some(start), Some(frame)) = (
            json_frame(FrameKind::Event, &start),
            json_frame(FrameKind::Event, &event),
        ) {
            lock(&self.hub).call_updated(call_id, start, frame);
        }
    }

    fn call_audio(&mut self, audio: &CallAudio) {
        if let Some(block) = self.book.level_audio(audio) {
            note_heard(self.investigate.as_ref(), &block);
            send_block(&self.hub, &mut self.encoders, &mut self.packet, &block);
        }
    }

    fn call_ended(&mut self, end: &CallEnd) {
        let (call_id, event, last_block) = self.book.end(end);
        if let Some(block) = last_block {
            note_heard(self.investigate.as_ref(), &block);
            send_block(&self.hub, &mut self.encoders, &mut self.packet, &block);
        }
        self.encoders.remove(&call_id);
        if let Some(frame) = json_frame(FrameKind::Event, &event) {
            lock(&self.hub).call_ended(call_id, frame);
        }
    }
}

/// Keep a block listeners get in the investigate buffer, if on.
fn note_heard(investigate: Option<&InvestigateHandle>, block: &AudioBlock) {
    if let Some(investigate) = investigate {
        let call_id = trunker::call_tracker::CallId::new(block.call_id.0);
        investigate.note_heard(call_id, block.pcm);
    }
}

/// Encode one leveled block of a call's audio and send it to every client
/// subscribed to the call. With no such client the block is not encoded:
/// `--web` alone runs the feed for `/wire` clients that may never come.
/// The call's encoder is dropped too, so a client that subscribes later
/// gets a fresh Opus stream, not one whose state predates the gap.
fn send_block(
    hub: &Mutex<Hub>,
    encoders: &mut HashMap<CallId, Option<opus::Encoder>>,
    packet: &mut [u8],
    block: &AudioBlock,
) {
    if !lock(hub).wants_audio(block.system, block.talkgroups) {
        encoders.remove(&block.call_id);
        return;
    }
    if let Some(frame) = audio_frame(encoders, packet, block) {
        lock(hub).send_audio(block.system, block.talkgroups, &frame);
    }
}

/// Encode one leveled block with its call's Opus encoder, created on the
/// call's first block, as a complete audio frame. `None` if the call has
/// no encoder or the block cannot be encoded.
fn audio_frame(
    encoders: &mut HashMap<CallId, Option<opus::Encoder>>,
    packet: &mut [u8],
    block: &AudioBlock,
) -> Option<SharedFrame> {
    let call_id = block.call_id;
    let encoder = encoders.entry(call_id).or_insert_with(|| {
        create_call_encoder()
            .inspect_err(|error| {
                tracing::warn!(?call_id, %error, "cannot create Opus encoder; call has no audio");
            })
            .ok()
    });
    let length = match encoder.as_mut()?.encode(block.pcm, packet) {
        Ok(length) => length,
        Err(error) => {
            tracing::warn!(?call_id, sequence = block.sequence, %error, "Opus encode failed");
            return None;
        }
    };
    let audio = AudioPacket {
        call_id,
        sequence: block.sequence,
        data: packet[..length].to_vec(),
    };
    raw_frame(FrameKind::Audio, &audio.to_payload())
}

impl EventSink for WireSink {
    fn handle(&mut self, event: DecoderEvent) -> bool {
        match &event {
            DecoderEvent::Call(call) => self.handle_call(call),
            DecoderEvent::Patch(patch) => self.handle_patch(patch),
            DecoderEvent::ClearTheAir(alert) => self.handle_clear_the_air(alert),
            DecoderEvent::Signal(output) => self.handle_signal(output),
            _ => {}
        }
        true
    }
}

/// A signal feed output as the frame its subscribers get: a spectrum row
/// as binary signal data, everything else as a signal event.
fn signal_frame(output: &SignalOutput) -> Option<SharedFrame> {
    let event = match output {
        SignalOutput::Spectrum(row) => return raw_frame(FrameKind::SignalData, &row.to_payload()),
        SignalOutput::Table(table) => SignalEvent::Table(table.clone()),
        SignalOutput::Inspect { inspect, .. } => SignalEvent::Inspect(inspect.as_ref().clone()),
        SignalOutput::Log(entries) => SignalEvent::Log {
            entries: entries.clone(),
        },
    };
    hub::signal_event_frame(&event)
}

/// Create an Opus encoder for one call: 8 kHz mono narrowband voice.
///
/// No FEC or DTX: the transport never loses packets, and clients need a
/// steady 20 ms cadence for their jitter buffers.
fn create_call_encoder() -> Result<opus::Encoder, opus::Error> {
    let mut encoder = opus::Encoder::new(
        AUDIO_SAMPLE_RATE_HZ,
        opus::Channels::Mono,
        opus::Application::Voip,
    )?;
    encoder.set_signal(opus::Signal::Voice)?;
    encoder.set_bandwidth(opus::Bandwidth::Narrowband)?;
    encoder.set_bitrate(opus::Bitrate::Bits(OPUS_BITRATE))?;
    encoder.set_complexity(OPUS_COMPLEXITY)?;
    encoder.set_inband_fec(false)?;
    encoder.set_packet_loss_perc(0)?;
    encoder.set_dtx(false)?;
    Ok(encoder)
}

/// The hello frame every connection starts with: it names `system`, and
/// offers `investigate`'s window when the server has the buffer.
fn hello_frame(system: &str, investigate: Option<&InvestigateHandle>) -> Option<SharedFrame> {
    let hello = Hello {
        protocol: PROTOCOL_NAME.into(),
        version: PROTOCOL_VERSION,
        audio: AudioFormat::v1(),
        systems: vec![SystemInfo {
            name: system.into(),
            investigate: investigate.map(|investigate| InvestigateInfo {
                window_s: investigate.window_seconds(),
            }),
        }],
    };
    json_frame(FrameKind::Hello, &hello)
}

/// `table` as `talkgroups` event frames for `system`: none for an empty
/// table, else as many parts as keep each within
/// [`TALKGROUP_PART_BYTES`]. A talkgroup too long for a part of its own
/// is left out, with a warning.
fn talkgroup_frames(system: &str, table: &TalkgroupTable) -> Vec<SharedFrame> {
    let parts = talkgroup_parts(table);
    let count = u32::try_from(parts.len()).unwrap_or(u32::MAX);
    (0..count)
        .zip(parts)
        .filter_map(|(part, talkgroups)| {
            let event = Event::Talkgroups(Talkgroups {
                system: system.into(),
                part,
                parts: count,
                talkgroups,
            });
            json_frame(FrameKind::Event, &event)
        })
        .collect()
}

/// `table`'s talkgroups split in order into parts of at most
/// [`TALKGROUP_PART_BYTES`] of JSON each.
fn talkgroup_parts(table: &TalkgroupTable) -> Vec<Vec<TalkgroupInfo>> {
    let mut parts: Vec<Vec<TalkgroupInfo>> = Vec::new();
    let mut part_bytes = 0;
    for talkgroup in table.talkgroups() {
        let info = talkgroup.to_wire();
        let bytes = serde_json::to_vec(&info).map_or(usize::MAX, |json| json.len());
        if bytes > TALKGROUP_PART_BYTES {
            tracing::warn!(
                talkgroup = info.talkgroup,
                bytes,
                "talkgroup entry too long to send; left out"
            );
            continue;
        }
        match parts.last_mut() {
            Some(part) if part_bytes + bytes <= TALKGROUP_PART_BYTES => {
                part_bytes += bytes;
                part.push(info);
            }
            _ => {
                part_bytes = bytes;
                parts.push(vec![info]);
            }
        }
    }
    parts
}

/// Serialize a message as a complete JSON frame, logging on failure.
fn json_frame(kind: FrameKind, message: &impl Serialize) -> Option<SharedFrame> {
    match serde_json::to_vec(message) {
        Ok(payload) => raw_frame(kind, &payload),
        Err(error) => {
            tracing::warn!(?kind, %error, "cannot serialize wire message");
            None
        }
    }
}

/// Encode a payload as a complete frame, logging on failure.
fn raw_frame(kind: FrameKind, payload: &[u8]) -> Option<SharedFrame> {
    let mut bytes = Vec::new();
    match write_frame(&mut bytes, kind, payload) {
        Ok(()) => Some(Arc::from(bytes)),
        Err(error) => {
            tracing::warn!(?kind, %error, "cannot encode wire frame");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{ErrorKind, Write as _};
    use std::net::{SocketAddr, TcpStream};
    use std::time::{Duration, Instant, SystemTime};
    use trunker::call_processor::ClearTheAirChange;
    use trunker::call_tracker::{CallId as EngineCallId, EndReason};
    use trunker::p25::types::{Frequency, SourceId, TalkgroupId};
    use trunker::patch::PatchChange;
    use trunker_wire::{AUDIO_FRAME_SAMPLES, CallEndReason, Command, Event, Target, read_frame};

    const SYSTEM: &str = "srrcs";
    const FREQUENCY_HZ: u64 = 851_062_500;
    const STARTED_MS: u64 = 1_700_000_000_000;
    const READ_TIMEOUT: Duration = Duration::from_secs(5);

    fn start_server() -> (WireSink, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        (
            serve(listener, FeedSettings::named(SYSTEM)).unwrap(),
            address,
        )
    }

    /// Connect and consume the hello, after which the client is registered.
    fn connect(address: SocketAddr) -> TcpStream {
        let mut stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
        let hello: Hello = read_frame(&mut stream)
            .unwrap()
            .json(FrameKind::Hello)
            .unwrap();
        assert_eq!(hello.protocol, PROTOCOL_NAME);
        stream
    }

    fn read_event(stream: &mut TcpStream) -> Event {
        read_frame(stream).unwrap().json(FrameKind::Event).unwrap()
    }

    fn read_audio(stream: &mut TcpStream) -> AudioPacket {
        let frame = read_frame(stream).unwrap();
        assert_eq!(frame.kind, FrameKind::Audio);
        AudioPacket::from_payload(&frame.payload).unwrap()
    }

    fn send_command(stream: &mut TcpStream, command: &Command) {
        let payload = serde_json::to_vec(command).unwrap();
        write_frame(stream, FrameKind::Command, &payload).unwrap();
    }

    /// Wait until the hub shows `expected` among its client filters.
    fn wait_for_filter(sink: &WireSink, expected: &hub::AudioFilter) {
        let deadline = Instant::now() + READ_TIMEOUT;
        while !lock(&sink.hub).filters().contains(expected) {
            assert!(
                Instant::now() < deadline,
                "filter never applied: {expected:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn started(id: u64, talkgroup: u16, source: Option<u32>) -> DecoderEvent {
        DecoderEvent::Call(CallEvent::Started(CallStart {
            id: EngineCallId::new(id),
            talkgroup: TalkgroupId::new(talkgroup),
            source: source.map(SourceId::new),
            frequency: Frequency::from_hz(FREQUENCY_HZ),
            timestamp: SystemTime::UNIX_EPOCH + Duration::from_millis(STARTED_MS),
            encrypted: false,
            emergency: false,
            priority: Some(4),
            patched_talkgroups: Vec::new(),
        }))
    }

    fn started_encrypted(id: u64, talkgroup: u16) -> DecoderEvent {
        let DecoderEvent::Call(CallEvent::Started(start)) = started(id, talkgroup, None) else {
            unreachable!("started makes a start");
        };
        DecoderEvent::Call(CallEvent::Started(CallStart {
            encrypted: true,
            ..start
        }))
    }

    fn audio(id: u64, sequence: u32) -> DecoderEvent {
        let samples = (0..AUDIO_FRAME_SAMPLES)
            .map(|i| (i as f32 * 0.25).sin() * 1000.0)
            .collect();
        DecoderEvent::Call(CallEvent::Audio(CallAudio {
            id: EngineCallId::new(id),
            sequence,
            samples,
        }))
    }

    fn updated(id: u64, source: u32) -> DecoderEvent {
        DecoderEvent::Call(CallEvent::Updated(CallUpdate {
            source: Some(SourceId::new(source)),
            ..CallUpdate::new(EngineCallId::new(id))
        }))
    }

    fn ended(id: u64, reason: EndReason) -> DecoderEvent {
        DecoderEvent::Call(CallEvent::Ended(CallEnd {
            id: EngineCallId::new(id),
            reason,
            frame_count: 2,
            timestamp: SystemTime::now(),
            encrypted: false,
        }))
    }

    fn expect_start(stream: &mut TcpStream, id: u64) -> Event {
        let event = read_event(stream);
        assert!(
            matches!(event, Event::CallStart { call_id: CallId(actual), .. } if actual == id),
            "expected call_start {id}, got {event:?}"
        );
        event
    }

    fn expect_end(stream: &mut TcpStream, id: u64, reason: CallEndReason) {
        let event = read_event(stream);
        assert!(
            matches!(event, Event::CallEnd { call_id: CallId(actual), reason: r, .. }
                if actual == id && r == reason),
            "expected call_end {id} {reason:?}, got {event:?}"
        );
    }

    #[test]
    fn hello_frame_announces_opus_format() {
        let frame = hello_frame(SYSTEM, None).unwrap();
        let parsed = read_frame(&mut &frame[..]).unwrap();
        let hello: Hello = parsed.json(FrameKind::Hello).unwrap();
        assert_eq!(hello.version, PROTOCOL_VERSION);
        assert_eq!(hello.audio.codec, "opus");
        assert_eq!(hello.audio.sample_rate, 8000);
        assert_eq!(hello.audio.channels, 1);
        assert_eq!(hello.audio.frame_ms, 20);
        assert_eq!(hello.audio, AudioFormat::v1());
        assert_eq!(
            hello.systems,
            [SystemInfo {
                name: SYSTEM.into(),
                investigate: None
            }],
            "names the system; no investigate buffer offered"
        );
    }

    /// A synthetic talkgroup table of `count` talkgroups from 1, each
    /// with a description `description_bytes` long.
    fn table(count: u16, description_bytes: usize) -> TalkgroupTable {
        let mut csv = String::from("Decimal,Alpha Tag,Description,Category\n");
        for talkgroup in 1..=count {
            let description = "d".repeat(description_bytes);
            csv.push_str(&format!(
                "{talkgroup},TG {talkgroup},{description},Synthetic\n"
            ));
        }
        TalkgroupTable::parse(&csv, std::path::Path::new("test.csv")).unwrap()
    }

    /// The `talkgroups` events in `frames`, decoded.
    fn talkgroup_events(frames: &[SharedFrame]) -> Vec<Talkgroups> {
        frames
            .iter()
            .map(
                |frame| match read_frame(&mut &frame[..]).unwrap().json(FrameKind::Event) {
                    Ok(Event::Talkgroups(part)) => part,
                    other => panic!("not a talkgroups event: {other:?}"),
                },
            )
            .collect()
    }

    #[test]
    fn no_table_sends_no_talkgroups() {
        assert!(talkgroup_frames(SYSTEM, &TalkgroupTable::default()).is_empty());
    }

    #[test]
    fn a_small_table_is_one_part() {
        let parts = talkgroup_events(&talkgroup_frames(SYSTEM, &table(3, 10)));
        let [part] = &parts[..] else {
            panic!("{parts:?}");
        };
        assert_eq!(
            (part.system.as_str(), part.part, part.parts),
            (SYSTEM, 0, 1)
        );
        let numbers: Vec<u32> = part.talkgroups.iter().map(|tg| tg.talkgroup).collect();
        assert_eq!(numbers, [1, 2, 3]);
        assert_eq!(part.talkgroups[0].alpha_tag, "TG 1");
        assert_eq!(part.talkgroups[0].category, "Synthetic");
    }

    #[test]
    fn a_large_table_comes_in_parts_that_each_fit_a_frame() {
        // About 1.3 MB of descriptions: dozens of parts.
        let frames = talkgroup_frames(SYSTEM, &table(2_000, 600));
        for frame in &frames {
            assert!(frame.len() <= MAX_FRAME_LENGTH as usize, "{}", frame.len());
        }
        let parts = talkgroup_events(&frames);
        assert!(parts.len() > 20, "{} parts", parts.len());
        let count = parts.len() as u32;
        let mut numbers = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            assert_eq!((part.part, part.parts), (index as u32, count));
            numbers.extend(part.talkgroups.iter().map(|tg| tg.talkgroup));
        }
        assert_eq!(numbers, (1..=2_000).collect::<Vec<u32>>(), "all, in order");
    }

    #[test]
    fn a_talkgroup_too_long_for_a_frame_is_left_out() {
        let mut csv = String::from("Decimal,Alpha Tag,Description\n1,One,short\n");
        csv.push_str(&format!(
            "2,Two,{}\n3,Three,short\n",
            "d".repeat(TALKGROUP_PART_BYTES)
        ));
        let table = TalkgroupTable::parse(&csv, std::path::Path::new("test.csv")).unwrap();
        let parts = talkgroup_events(&talkgroup_frames(SYSTEM, &table));
        let numbers: Vec<u32> = parts
            .iter()
            .flat_map(|part| part.talkgroups.iter().map(|tg| tg.talkgroup))
            .collect();
        assert_eq!(numbers, [1, 3]);
    }

    /// A TCP client gets the hello, then the talkgroup table, then the
    /// open calls; its `investigate` with no buffer is refused to it.
    #[test]
    fn a_tcp_client_gets_the_table_and_its_investigate_answered() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let settings = FeedSettings {
            talkgroups: table(2, 10),
            ..FeedSettings::named(SYSTEM)
        };
        let mut sink = serve(listener, settings).unwrap();
        sink.handle(started(1, 200, None));
        let mut stream = connect(address);
        let Event::Talkgroups(part) = read_event(&mut stream) else {
            panic!("expected the talkgroup table");
        };
        assert_eq!(part.talkgroups.len(), 2);
        expect_start(&mut stream, 1);

        send_command(&mut stream, &Command::Investigate { call_id: CallId(1) });
        let Event::InvestigateReply(reply) = read_event(&mut stream) else {
            panic!("expected an investigate reply");
        };
        assert_eq!(reply.call_id, CallId(1));
        assert!(!reply.accepted);
        assert_eq!(
            reply.reason.as_deref(),
            Some("the investigate buffer is off")
        );
        sink.shutdown();
    }

    #[test]
    fn opus_packets_are_silk_narrowband_20_ms_like_the_client_fixture() {
        // RFC 6716 §3.1, configuration 1, mono, one frame: the TOC byte of
        // the audio frame in clients/packages/protocol/fixtures.
        const SILK_NARROWBAND_20_MS_TOC: u8 = 0x08;
        let mut encoder = create_call_encoder().unwrap();
        let tone: Vec<i16> = (0..AUDIO_FRAME_SAMPLES)
            .map(|i| ((i as f32 * 0.314).sin() * 8000.0) as i16)
            .collect();
        let mut packet = [0; MAX_PACKET_BYTES];
        for _ in 0..3 {
            let length = encoder.encode(&tone, &mut packet).unwrap();
            assert!(length > 1);
            assert_eq!(packet[0], SILK_NARROWBAND_20_MS_TOC);
        }
    }

    #[test]
    fn the_client_audio_fixture_decodes_to_20_ms_of_tone() {
        // The golden audio frame the TypeScript client tests use
        // (crates/wire/tests/fixtures.rs): length, kind, call id and
        // sequence, then one Opus packet of a 400 Hz tone at 8000.
        const FIXTURE: &[u8] =
            include_bytes!("../../../clients/packages/protocol/fixtures/audio.bin");
        let frame = read_frame(&mut &FIXTURE[..]).unwrap();
        assert_eq!(frame.kind, FrameKind::Audio);
        let packet = AudioPacket::from_payload(&frame.payload).unwrap();
        let mut decoder = opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Mono).unwrap();
        let mut pcm = [0_i16; AUDIO_FRAME_SAMPLES];
        let samples = decoder.decode(&packet.data, &mut pcm, false).unwrap();
        assert_eq!(samples, AUDIO_FRAME_SAMPLES);
        let peak = pcm
            .iter()
            .map(|sample| sample.unsigned_abs())
            .max()
            .unwrap();
        // A fresh decoder ramps up over the first packet.
        assert!(peak > 1_000, "decoded peak {peak}");
    }

    #[test]
    fn one_vocoder_block_is_one_wire_packet() {
        assert_eq!(AUDIO_FRAME_SAMPLES, trunker::vocoder::SAMPLES_PER_FRAME);
    }

    #[test]
    fn opus_encoder_per_call() {
        let (mut sink, address) = start_server();
        let mut client = connect(address);

        sink.handle(started(1, 100, None));
        sink.handle(started(2, 200, None));
        assert!(sink.encoders.is_empty(), "created on first audio");
        for sequence in 0..3 {
            sink.handle(audio(1, sequence));
            sink.handle(audio(2, sequence));
        }
        assert_eq!(sink.encoders.len(), 2, "one encoder per call");
        sink.handle(ended(1, EndReason::SimpleTerminator));
        assert_eq!(sink.encoders.len(), 1, "encoder dropped on call end");

        expect_start(&mut client, 1);
        expect_start(&mut client, 2);
        let mut decoders =
            [1, 2].map(|_| opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Mono).unwrap());
        let mut decode = |packet: AudioPacket, call: u64, sequence: u32| {
            assert_eq!((packet.call_id, packet.sequence), (CallId(call), sequence));
            let mut pcm = [0_i16; AUDIO_FRAME_SAMPLES];
            let decoder = &mut decoders[usize::try_from(call - 1).unwrap()];
            let decoded = decoder.decode(&packet.data, &mut pcm, false).unwrap();
            assert_eq!(decoded, AUDIO_FRAME_SAMPLES, "one packet per 20 ms input");
        };
        // Leveled one block behind: each block is sent when the next
        // arrives, and call 1's last on its end.
        for sequence in 0..2 {
            for call in [1, 2] {
                decode(read_audio(&mut client), call, sequence);
            }
        }
        decode(read_audio(&mut client), 1, 2);
        expect_end(&mut client, 1, CallEndReason::Terminator);
        sink.shutdown();
    }

    #[test]
    fn audio_nobody_subscribes_to_is_not_encoded() {
        // --web alone: the feed runs for /wire clients that never come.
        let mut sink = feed(FeedSettings::named(SYSTEM)).unwrap();
        sink.handle(started(1, 100, None));
        for sequence in 0..3 {
            sink.handle(audio(1, sequence));
        }
        assert!(sink.encoders.is_empty(), "no client, no encoder");

        let (mut sink, address) = start_server();
        let mut client = connect(address);
        send_command(
            &mut client,
            &Command::Subscribe {
                targets: vec![Target {
                    system: SYSTEM.into(),
                    talkgroup: 200,
                }],
            },
        );
        wait_for_filter(
            &sink,
            &hub::AudioFilter::Targets(vec![Target {
                system: SYSTEM.into(),
                talkgroup: 200,
            }]),
        );
        sink.handle(started(1, 100, None));
        sink.handle(started(2, 200, None));
        for sequence in 0..3 {
            sink.handle(audio(1, sequence));
            sink.handle(audio(2, sequence));
        }
        assert_eq!(
            sink.encoders.keys().collect::<Vec<_>>(),
            [&CallId(2)],
            "only the subscribed call"
        );
        sink.shutdown();
    }

    #[test]
    fn a_subscriber_after_a_gap_gets_a_fresh_opus_stream() {
        let (mut sink, address) = start_server();
        let mut client = connect(address);
        let target = |talkgroup| Target {
            system: SYSTEM.into(),
            talkgroup,
        };
        let only = |talkgroup| Command::Subscribe {
            targets: vec![target(talkgroup)],
        };
        sink.handle(started(1, 200, None));
        for sequence in 0..3 {
            sink.handle(audio(1, sequence));
        }
        assert_eq!(sink.encoders.len(), 1, "encoding while subscribed");

        send_command(&mut client, &only(300));
        wait_for_filter(&sink, &hub::AudioFilter::Targets(vec![target(300)]));
        for sequence in 3..6 {
            sink.handle(audio(1, sequence));
        }
        assert!(sink.encoders.is_empty(), "nobody listens: encoder dropped");

        send_command(&mut client, &only(200));
        wait_for_filter(&sink, &hub::AudioFilter::Targets(vec![target(200)]));
        for sequence in 6..9 {
            sink.handle(audio(1, sequence));
        }
        assert_eq!(sink.encoders.len(), 1, "a fresh encoder");

        expect_start(&mut client, 1);
        // Leveled one block behind: blocks 0 and 1 before the gap, 2 to 4
        // skipped, then 5 to 7 from the fresh encoder, which a fresh
        // decoder takes from the start.
        let mut decoder = opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Mono).unwrap();
        let mut pcm = [0_i16; AUDIO_FRAME_SAMPLES];
        let mut sequences = Vec::new();
        for _ in 0..5 {
            let packet = read_audio(&mut client);
            sequences.push(packet.sequence);
            if packet.sequence >= 5 {
                let decoded = decoder.decode(&packet.data, &mut pcm, false).unwrap();
                assert_eq!(decoded, AUDIO_FRAME_SAMPLES);
            }
        }
        assert_eq!(sequences, [0, 1, 5, 6, 7]);
        sink.shutdown();
    }

    #[test]
    fn unusable_audio_is_dropped_and_sink_stays_open() {
        let (mut sink, address) = start_server();
        let mut client = connect(address);
        let short_block = DecoderEvent::Call(CallEvent::Audio(CallAudio {
            id: EngineCallId::new(1),
            sequence: 0,
            samples: vec![0.0; AUDIO_FRAME_SAMPLES / 2],
        }));

        assert!(sink.handle(started(1, 100, None)));
        assert!(sink.handle(short_block), "wrong-size block is skipped");
        assert!(
            sink.handle(audio(99, 0)),
            "audio for an unknown call is dropped"
        );
        assert!(sink.handle(ended(1, EndReason::Timeout)));

        // Start then end, with no audio frame in between.
        expect_start(&mut client, 1);
        expect_end(&mut client, 1, CallEndReason::Timeout);
        sink.shutdown();
    }

    #[test]
    fn hello_is_first_frame() {
        let (sink, address) = start_server();
        let mut stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
        let frame = read_frame(&mut stream).unwrap();
        assert_eq!(frame.kind, FrameKind::Hello);
        let hello: Hello = frame.json(FrameKind::Hello).unwrap();
        assert_eq!(hello.protocol, PROTOCOL_NAME);
        assert_eq!(hello.version, PROTOCOL_VERSION);
        sink.shutdown();
    }

    #[test]
    fn loopback_events_to_all_audio_by_subscription() {
        let (mut sink, address) = start_server();
        let mut everything = connect(address);
        let mut other_talkgroup = connect(address);
        send_command(
            &mut other_talkgroup,
            &Command::Subscribe {
                targets: vec![Target {
                    system: SYSTEM.into(),
                    talkgroup: 200,
                }],
            },
        );
        wait_for_filter(
            &sink,
            &hub::AudioFilter::Targets(vec![Target {
                system: SYSTEM.into(),
                talkgroup: 200,
            }]),
        );

        sink.handle(started(1, 100, None));
        sink.handle(audio(1, 0));
        sink.handle(audio(1, 1));
        sink.handle(ended(1, EndReason::LcTerminator));

        let start = expect_start(&mut everything, 1);
        let Event::CallStart {
            system,
            talkgroup,
            source,
            frequency_hz,
            timestamp_ms,
            ..
        } = start
        else {
            unreachable!("checked by expect_start");
        };
        assert_eq!((system.as_str(), talkgroup), (SYSTEM, 100));
        assert_eq!(source, None, "unknown source is absent");
        assert_eq!((frequency_hz, timestamp_ms), (FREQUENCY_HZ, STARTED_MS));
        assert_eq!(read_audio(&mut everything).sequence, 0);
        assert_eq!(read_audio(&mut everything).sequence, 1);
        expect_end(&mut everything, 1, CallEndReason::Terminator);

        // Subscribed elsewhere: both events, no audio in between.
        expect_start(&mut other_talkgroup, 1);
        expect_end(&mut other_talkgroup, 1, CallEndReason::Terminator);
        sink.shutdown();
    }

    fn patch_event(started: bool, members: &[u16]) -> DecoderEvent {
        let change = PatchChange {
            supergroup: TalkgroupId::new(3571),
            members: members.iter().copied().map(TalkgroupId::new).collect(),
            stream_time: Duration::ZERO,
        };
        DecoderEvent::Patch(if started {
            PatchEvent::Started(change)
        } else {
            PatchEvent::Ended(change)
        })
    }

    #[test]
    fn member_subscriber_hears_supergroup_calls_and_late_joiners_get_patches() {
        let (mut sink, address) = start_server();
        let mut member = connect(address);
        let targets = vec![Target {
            system: SYSTEM.into(),
            talkgroup: 3565,
        }];
        let subscribe = Command::Subscribe {
            targets: targets.clone(),
        };
        send_command(&mut member, &subscribe);
        wait_for_filter(&sink, &hub::AudioFilter::Targets(targets));

        sink.handle(patch_event(true, &[3565, 3571]));
        let DecoderEvent::Call(CallEvent::Started(start)) = started(1, 3571, None) else {
            unreachable!("started makes a start");
        };
        sink.handle(DecoderEvent::Call(CallEvent::Started(CallStart {
            patched_talkgroups: vec![TalkgroupId::new(3565), TalkgroupId::new(3571)],
            ..start
        })));
        sink.handle(audio(1, 0));
        sink.handle(audio(1, 1));

        let Event::PatchStarted(patch) = read_event(&mut member) else {
            panic!("expected patch_started");
        };
        assert_eq!((patch.supergroup, patch.members), (3571, vec![3565, 3571]));
        let Event::CallStart {
            patched_talkgroups, ..
        } = expect_start(&mut member, 1)
        else {
            unreachable!("checked by expect_start");
        };
        assert_eq!(patched_talkgroups, [3565, 3571]);
        assert_eq!(read_audio(&mut member).sequence, 0, "member hears the call");

        // A late joiner gets the patch, then the call.
        let mut late = connect(address);
        assert!(matches!(read_event(&mut late), Event::PatchStarted(_)));
        expect_start(&mut late, 1);

        sink.handle(ended(1, EndReason::LcTerminator));
        sink.handle(patch_event(false, &[3565, 3571]));
        assert_eq!(read_audio(&mut member).sequence, 1);
        expect_end(&mut member, 1, CallEndReason::Terminator);
        assert!(matches!(read_event(&mut member), Event::PatchEnded(_)));
        sink.shutdown();
    }

    fn clear_the_air_event(started: bool, beeps: u32) -> DecoderEvent {
        let change = ClearTheAirChange {
            talkgroup: TalkgroupId::new(4101),
            beeps,
            stream_time: Duration::ZERO,
        };
        DecoderEvent::ClearTheAir(if started {
            ClearTheAirEvent::Started(change)
        } else {
            ClearTheAirEvent::Ended(change)
        })
    }

    #[test]
    fn clear_the_air_goes_live_and_is_replayed_to_late_joiners() {
        let (mut sink, address) = start_server();
        let mut live = connect(address);
        wait_for_filter(&sink, &hub::AudioFilter::All);

        sink.handle(clear_the_air_event(true, 1));
        let Event::ClearTheAirStarted(alert) = read_event(&mut live) else {
            panic!("expected clear_the_air_started");
        };
        assert_eq!((alert.system.as_str(), alert.talkgroup), (SYSTEM, 4101));
        assert_eq!(alert.beeps, 1);

        let mut late = connect(address);
        assert!(matches!(
            read_event(&mut late),
            Event::ClearTheAirStarted(_)
        ));

        sink.handle(clear_the_air_event(false, 3));
        let Event::ClearTheAirEnded(alert) = read_event(&mut live) else {
            panic!("expected clear_the_air_ended");
        };
        assert_eq!(alert.beeps, 3);
        assert!(matches!(read_event(&mut late), Event::ClearTheAirEnded(_)));

        // Once ended, a new client is not told of it: its first event is
        // the next call.
        let mut after = connect(address);
        sink.handle(started(1, 100, None));
        expect_start(&mut after, 1);
        sink.shutdown();
    }

    #[test]
    fn late_joiner_gets_replayed_start_then_live_audio() {
        let (mut sink, address) = start_server();
        sink.handle(started(1, 100, None));
        sink.handle(started(2, 200, Some(5_001_234)));
        sink.handle(audio(2, 0));
        sink.handle(ended(1, EndReason::Timeout));

        let mut late = connect(address);
        let replayed = expect_start(&mut late, 2);
        assert!(matches!(
            replayed,
            Event::CallStart {
                talkgroup: 200,
                source: Some(5_001_234),
                timestamp_ms: STARTED_MS,
                ..
            }
        ));
        sink.handle(audio(2, 1));
        sink.handle(ended(2, EndReason::Displaced));
        // Block 0 was held for leveling until block 1 arrived. Block 1,
        // still held when the call was displaced, is stale and dropped.
        assert_eq!(read_audio(&mut late).sequence, 0);
        expect_end(&mut late, 2, CallEndReason::Displaced);
        sink.shutdown();
    }

    #[test]
    fn timed_out_call_drops_its_held_last_block() {
        let (mut sink, address) = start_server();
        let mut client = connect(address);
        sink.handle(started(1, 100, None));
        sink.handle(audio(1, 0));
        sink.handle(audio(1, 1));
        sink.handle(ended(1, EndReason::Timeout));

        expect_start(&mut client, 1);
        // Block 1 would arrive seconds after block 0, once clients have
        // run dry, so it is not sent at all.
        assert_eq!(read_audio(&mut client).sequence, 0);
        expect_end(&mut client, 1, CallEndReason::Timeout);
        sink.shutdown();
    }

    #[test]
    fn call_update_reaches_clients_and_late_joiners() {
        let (mut sink, address) = start_server();
        let mut early = connect(address);
        sink.handle(started(1, 100, None));
        sink.handle(audio(1, 0));
        assert!(sink.handle(updated(1, 5_001_234)));
        assert!(
            sink.handle(updated(99, 7)),
            "update for unknown call is dropped"
        );

        expect_start(&mut early, 1);
        assert_eq!(
            read_event(&mut early),
            Event::CallUpdate {
                call_id: CallId(1),
                source: Some(5_001_234),
                emergency: None,
                encrypted: None,
            }
        );

        let mut late = connect(address);
        let replayed = expect_start(&mut late, 1);
        assert!(
            matches!(
                replayed,
                Event::CallStart {
                    source: Some(5_001_234),
                    ..
                }
            ),
            "late joiner's start carries the latest source: {replayed:?}"
        );
        sink.handle(ended(1, EndReason::SimpleTerminator));
        // The one block, held for leveling, is sent just before the end.
        assert_eq!(read_audio(&mut early).sequence, 0);
        expect_end(&mut early, 1, CallEndReason::Terminator);
        assert_eq!(read_audio(&mut late).sequence, 0);
        expect_end(&mut late, 1, CallEndReason::Terminator);
        assert_eq!(sink.book.len(), 0, "start forgotten when the call ends");
        sink.shutdown();
    }

    #[test]
    fn encrypted_call_is_announced_without_audio() {
        let (mut sink, address) = start_server();
        let mut client = connect(address);
        sink.handle(started_encrypted(1, 100));
        sink.handle(audio(1, 0));
        sink.handle(started(2, 200, None));
        sink.handle(audio(2, 0));
        sink.handle(audio(2, 1));
        sink.handle(DecoderEvent::Call(CallEvent::Updated(CallUpdate {
            encrypted: Some(true),
            ..CallUpdate::new(EngineCallId::new(2))
        })));
        sink.handle(audio(2, 2));
        sink.handle(ended(1, EndReason::LcTerminator));
        sink.handle(ended(2, EndReason::LcTerminator));

        let start = expect_start(&mut client, 1);
        assert!(matches!(
            start,
            Event::CallStart {
                encrypted: true,
                ..
            }
        ));
        expect_start(&mut client, 2);
        let packet = read_audio(&mut client);
        assert_eq!((packet.call_id, packet.sequence), (CallId(2), 0));
        assert!(matches!(
            read_event(&mut client),
            Event::CallUpdate {
                encrypted: Some(true),
                ..
            }
        ));
        // No audio for call 1, nor for call 2 once encrypted: block 1,
        // held for leveling when the label came, is dropped.
        expect_end(&mut client, 1, CallEndReason::Terminator);
        expect_end(&mut client, 2, CallEndReason::Terminator);
        sink.shutdown();
    }

    #[test]
    fn bad_client_input_disconnects_only_that_client() {
        let (mut sink, address) = start_server();
        let mut good = connect(address);
        // An audio frame from a client, and an oversized length prefix.
        let garbage: [&[u8]; 2] = [&[0, 0, 0, 1, 3], &[0xFF, 0xFF, 0xFF, 0xFF]];
        for bytes in garbage {
            let mut bad = connect(address);
            bad.write_all(bytes).unwrap();
            assert_closed(&mut bad);
        }

        sink.handle(started(1, 100, None));
        expect_start(&mut good, 1);
        sink.shutdown();
    }

    #[test]
    fn client_frame_of_unknown_kind_is_skipped() {
        let (sink, address) = start_server();
        let mut client = connect(address);
        write_frame(&mut client, FrameKind::Unknown(0x7F), b"future").unwrap();
        let only_200 = vec![Target {
            system: SYSTEM.into(),
            talkgroup: 200,
        }];
        send_command(
            &mut client,
            &Command::Subscribe {
                targets: only_200.clone(),
            },
        );
        // Still connected: the command after the unknown frame applies.
        wait_for_filter(&sink, &hub::AudioFilter::Targets(only_200));
        sink.shutdown();
    }

    /// Wait until the hub has `expected` clients registered.
    fn wait_for_client_count(sink: &WireSink, expected: usize) {
        let deadline = Instant::now() + READ_TIMEOUT;
        while lock(&sink.hub).client_count() != expected {
            assert!(
                Instant::now() < deadline,
                "client count stuck at {}, expected {expected}",
                lock(&sink.hub).client_count()
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn hundreds_of_closed_connections_are_reaped_without_traffic() {
        // Far more than MAX_CLIENTS: every slot must be freed again.
        const CONNECTIONS: usize = 300;
        let (mut sink, address) = start_server();
        for _ in 0..CONNECTIONS {
            let client = connect(address);
            wait_for_client_count(&sink, 1);
            drop(client);
            wait_for_client_count(&sink, 0);
        }

        // The server still works for a new client.
        let mut client = connect(address);
        sink.handle(started(1, 100, None));
        expect_start(&mut client, 1);
        sink.shutdown();
    }

    #[test]
    fn client_disconnect_mid_call_keeps_server_running() {
        let (mut sink, address) = start_server();
        let leaver = connect(address);
        let mut stayer = connect(address);
        sink.handle(started(1, 100, None));
        drop(leaver);
        for sequence in 0..50 {
            sink.handle(audio(1, sequence));
        }
        sink.handle(ended(1, EndReason::SimpleTerminator));

        expect_start(&mut stayer, 1);
        for sequence in 0..50 {
            assert_eq!(read_audio(&mut stayer).sequence, sequence, "gapless");
        }
        expect_end(&mut stayer, 1, CallEndReason::Terminator);
        sink.shutdown();
    }

    #[test]
    fn shutdown_flushes_queued_frames_then_closes() {
        let (mut sink, address) = start_server();
        let mut client = connect(address);
        sink.handle(started(1, 100, None));
        sink.handle(ended(1, EndReason::Timeout));
        sink.shutdown();

        expect_start(&mut client, 1);
        expect_end(&mut client, 1, CallEndReason::Timeout);
        assert_closed(&mut client);
    }

    #[test]
    fn shutdown_stops_accepting_clients() {
        let (sink, address) = start_server();
        sink.shutdown();
        // The listener is gone: refused, or at worst closed without a hello.
        if let Ok(mut late) = TcpStream::connect(address) {
            late.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
            assert_closed(&mut late);
        }
    }

    #[test]
    fn served_audio_uses_the_shared_vocoder_level() {
        const FRAMES: u32 = 10;
        let (mut sink, address) = start_server();
        let mut client = connect(address);
        sink.handle(started(1, 100, None));
        for sequence in 0..FRAMES {
            sink.handle(audio(1, sequence));
        }
        // The last block, held for leveling, is sent on the terminator.
        sink.handle(ended(1, EndReason::SimpleTerminator));

        expect_start(&mut client, 1);
        let mut decoder = opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Mono).unwrap();
        let mut peak = 0;
        for _ in 0..FRAMES {
            let packet = read_audio(&mut client);
            let mut pcm = [0_i16; AUDIO_FRAME_SAMPLES];
            decoder.decode(&packet.data, &mut pcm, false).unwrap();
            peak = pcm.iter().map(|s| s.unsigned_abs()).fold(peak, u16::max);
        }
        // Raw peak 1000; the fixed +18 dB gain puts it near 8000 (the
        // codec overshoots a little at this test tone's frame-edge jumps).
        assert!(peak > 5_000, "decoded peak {peak}, raw level is ~1000");
        sink.shutdown();
    }

    #[test]
    fn bind_failure_is_actionable() {
        let error = start("not-an-address", FeedSettings::named(SYSTEM))
            .err()
            .unwrap();
        assert!(format!("{error}").contains("HOST:PORT"), "{error}");
    }

    /// Assert the server closed the connection (EOF or reset, not timeout).
    fn assert_closed(stream: &mut TcpStream) {
        match read_frame(stream) {
            Err(trunker_wire::WireError::Io(error)) => assert_ne!(
                error.kind(),
                ErrorKind::WouldBlock,
                "server should close, not stall"
            ),
            other => panic!("expected closed connection, got {other:?}"),
        }
    }

    fn read_signal_event(stream: &mut TcpStream) -> SignalEvent {
        read_frame(stream)
            .unwrap()
            .json(FrameKind::SignalEvent)
            .unwrap()
    }

    fn signal_subscribe() -> Command {
        Command::SignalSubscribe {
            window: trunker_wire::SignalWindow::ThirtySeconds,
            inspect_hz: None,
        }
    }

    #[test]
    fn without_the_flag_a_signal_subscribe_is_refused() {
        let (sink, address) = start_server();
        let mut client = connect(address);
        send_command(&mut client, &signal_subscribe());
        assert_eq!(
            read_signal_event(&mut client),
            SignalEvent::Refused {
                reason: trunker_wire::SignalRefusal::NotEnabled
            }
        );
        sink.shutdown();
    }

    #[test]
    fn a_signal_subscriber_gets_info_then_the_feed_over_tcp() {
        use trunker::p25::types::Frequency;
        use trunker::sdr::passband::Passband;
        use trunker::signal::SignalSetup;
        use trunker_wire::{SignalData, SpectrumRow};

        let feed = SignalControl::new(SignalSetup {
            system: "srrcs".into(),
            device: "file".into(),
            sample_rate: 96_000,
            center: Frequency::from_hz(851_000_000),
            passband: Passband::Flat,
            modulation: trunker::pipeline::Modulation::Cqpsk,
        })
        .unwrap();
        let feed = Arc::new(feed);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let settings = FeedSettings {
            signal: Some(Arc::clone(&feed)),
            ..FeedSettings::named(SYSTEM)
        };
        let mut sink = serve(listener, settings).unwrap();
        let mut subscriber = connect(address);
        let mut bystander = connect(address);
        send_command(&mut subscriber, &signal_subscribe());
        assert!(matches!(
            read_signal_event(&mut subscriber),
            SignalEvent::Info(_)
        ));
        assert!(matches!(
            read_signal_event(&mut subscriber),
            SignalEvent::Log { .. }
        ));
        assert_eq!(feed.subscriber_count(), 1);

        let row = SpectrumRow {
            stream_ms: 1_200,
            levels: vec![7, 8, 9],
        };
        sink.handle(DecoderEvent::Signal(Box::new(SignalOutput::Spectrum(
            row.clone(),
        ))));
        sink.handle(started(1, 200, None));
        let frame = read_frame(&mut subscriber).unwrap();
        assert_eq!(frame.kind, FrameKind::SignalData);
        assert_eq!(
            SignalData::from_payload(&frame.payload).unwrap(),
            SignalData::Spectrum(row)
        );
        expect_start(&mut subscriber, 1);
        expect_start(&mut bystander, 1);

        drop(subscriber);
        let deadline = Instant::now() + READ_TIMEOUT;
        while feed.subscriber_count() > 0 {
            assert!(
                Instant::now() < deadline,
                "the subscription outlived its connection"
            );
            thread::sleep(Duration::from_millis(5));
        }
        sink.shutdown();
    }
}
