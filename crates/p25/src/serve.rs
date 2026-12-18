//! `p25 trunk --serve`: stream call events and per-call audio to TCP clients.
//!
//! Every call is its own Opus stream; the server never mixes. All clients
//! receive every event, and each client's subscription filters audio only.
//! The decode thread encodes each frame once and hands the bytes to the
//! [`hub::Hub`], which queues them for per-client writer threads without
//! ever blocking.

mod hub;

use std::collections::HashMap;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::Serialize;
use trunker::call_stream::{CallAudio, CallEnd, CallEvent, CallStart, CallUpdate};
use trunker::call_tracker::{CallId as EngineCallId, EndReason};
use trunker::decode::{DecoderEvent, EventSink};
use trunker::output::level::level_vocoder_block;
use trunker_wire::{
    AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE_HZ, AudioFormat, AudioPacket, CallEndReason, CallId,
    Event, FrameKind, Hello, PROTOCOL_NAME, PROTOCOL_VERSION, write_frame,
};

use crate::lock;
use hub::{Hub, SharedFrame};

/// Opus bitrate in bits per second; ample for a 4.4 kbps narrowband source.
const OPUS_BITRATE: i32 = 12_000;
/// Opus encoder complexity (0-10); cheap at narrowband and 50 packets/s.
const OPUS_COMPLEXITY: i32 = 10;
/// Largest Opus packet we accept from the encoder, in bytes.
const MAX_PACKET_BYTES: usize = 4000;

/// Start the wire server on `address` and return the sink that feeds it.
///
/// The listener is bound before returning so a bad address fails before
/// decoding starts. `system` names this system in events and subscriptions.
pub fn start(address: &str, system: String) -> Result<WireSink> {
    let listener = TcpListener::bind(address).with_context(|| {
        format!("cannot listen on {address} for --serve; use HOST:PORT such as 127.0.0.1:7355")
    })?;
    serve(listener, system)
}

/// Serve clients from an already-bound listener.
fn serve(listener: TcpListener, system: String) -> Result<WireSink> {
    let local_addr = listener.local_addr()?;
    let hello = hello_frame().context("cannot encode the wire hello frame")?;
    let hub = Arc::new(Mutex::new(Hub::default()));

    let accept_listener = listener
        .try_clone()
        .context("cannot share the wire listener with its accept thread")?;
    let accept_hub = Arc::clone(&hub);
    let accept = thread::Builder::new()
        .name("wire-accept".into())
        .spawn(move || hub::accept_loop(accept_listener, accept_hub, hello))
        .context("cannot spawn the wire accept thread")?;

    tracing::info!(%local_addr, %system, "wire server listening");
    Ok(WireSink {
        system,
        hub,
        accept,
        listener,
        calls: HashMap::new(),
        pcm: Vec::with_capacity(AUDIO_FRAME_SAMPLES),
        packet: vec![0; MAX_PACKET_BYTES],
    })
}

/// State of one open call.
struct OpenCall {
    /// The call's Opus encoder; `None` if it could not be created, in
    /// which case the call is announced but carries no audio.
    encoder: Option<opus::Encoder>,
    talkgroup: u32,
    /// The call's start event, kept current by call updates so late
    /// joiners are replayed the latest source.
    start: Event,
}

/// Event sink that publishes call events and audio to wire clients.
pub struct WireSink {
    system: String,
    hub: Arc<Mutex<Hub>>,
    /// Thread accepting new clients, stopped on shutdown.
    accept: JoinHandle<()>,
    /// The accept thread's listener, held open until shutdown so the
    /// accept thread can always be woken.
    listener: TcpListener,
    /// Open calls by call id; each has its own encoder.
    calls: HashMap<CallId, OpenCall>,
    /// Reused buffer for leveled i16 samples.
    pcm: Vec<i16>,
    /// Reused buffer for one encoded Opus packet.
    packet: Vec<u8>,
}

impl WireSink {
    /// Stop accepting clients and disconnect every client after flushing
    /// what is already queued.
    ///
    /// Writers flush in parallel and share one deadline,
    /// [`hub::SHUTDOWN_FLUSH_TIMEOUT`]; clients that have not taken their
    /// last frames by then are cut off. Shutdown therefore takes at most
    /// that long however many clients have stalled.
    pub fn shutdown(self) {
        let writers = lock(&self.hub).close();
        hub::stop_accept_loop(self.accept, &self.listener);
        hub::join_writers(writers, hub::SHUTDOWN_FLUSH_TIMEOUT);
    }

    fn call_started(&mut self, start: CallStart) {
        let call_id = wire_call_id(start.id);
        let talkgroup = u32::from(start.talkgroup.value());
        let encoder = create_call_encoder()
            .inspect_err(|error| {
                tracing::warn!(?call_id, %error, "cannot create Opus encoder; call has no audio");
            })
            .ok();
        let event = Event::CallStart {
            call_id,
            system: self.system.clone(),
            talkgroup,
            // The engine reports only assignable units, never 0.
            source: start.source.map(|source| source.value()),
            frequency_hz: start.frequency.hz(),
            slot: None,
            timestamp_ms: unix_millis(start.timestamp),
        };
        if let Some(frame) = json_frame(FrameKind::Event, &event) {
            lock(&self.hub).call_started(call_id, frame);
        }
        let call = OpenCall {
            encoder,
            talkgroup,
            start: event,
        };
        self.calls.insert(call_id, call);
    }

    fn call_updated(&mut self, update: &CallUpdate) {
        let call_id = wire_call_id(update.id);
        let source = update.source.value();
        let Some(call) = self.calls.get_mut(&call_id) else {
            return;
        };
        if let Event::CallStart {
            source: current, ..
        } = &mut call.start
        {
            *current = Some(source);
        }
        let event = Event::CallUpdate { call_id, source };
        if let (Some(start), Some(frame)) = (
            json_frame(FrameKind::Event, &call.start),
            json_frame(FrameKind::Event, &event),
        ) {
            lock(&self.hub).call_updated(call_id, start, frame);
        }
    }

    fn call_audio(&mut self, audio: &CallAudio) {
        let call_id = wire_call_id(audio.id);
        let Some(call) = self.calls.get_mut(&call_id) else {
            return;
        };
        let Some(encoder) = call.encoder.as_mut() else {
            return;
        };
        if audio.samples.len() != AUDIO_FRAME_SAMPLES {
            tracing::warn!(
                ?call_id,
                samples = audio.samples.len(),
                "skipping audio block that is not 20 ms"
            );
            return;
        }
        level_vocoder_block(&audio.samples, &mut self.pcm);
        let length = match encoder.encode(&self.pcm, &mut self.packet) {
            Ok(length) => length,
            Err(error) => {
                tracing::warn!(?call_id, sequence = audio.sequence, %error, "Opus encode failed");
                return;
            }
        };
        let packet = AudioPacket {
            call_id,
            sequence: audio.sequence,
            data: self.packet[..length].to_vec(),
        };
        if let Some(frame) = raw_frame(FrameKind::Audio, &packet.to_payload()) {
            lock(&self.hub).send_audio(&self.system, call.talkgroup, &frame);
        }
    }

    fn call_ended(&mut self, end: &CallEnd) {
        let call_id = wire_call_id(end.id);
        self.calls.remove(&call_id);
        let event = Event::CallEnd {
            call_id,
            reason: end_reason(end.reason),
            frame_count: end.frame_count,
            timestamp_ms: unix_millis(end.timestamp),
        };
        if let Some(frame) = json_frame(FrameKind::Event, &event) {
            lock(&self.hub).call_ended(call_id, frame);
        }
    }
}

impl EventSink for WireSink {
    fn handle(&mut self, event: DecoderEvent) -> bool {
        match event {
            DecoderEvent::Call(CallEvent::Started(start)) => self.call_started(start),
            DecoderEvent::Call(CallEvent::Audio(audio)) => self.call_audio(&audio),
            DecoderEvent::Call(CallEvent::Updated(update)) => self.call_updated(&update),
            DecoderEvent::Call(CallEvent::Ended(end)) => self.call_ended(&end),
            _ => {}
        }
        true
    }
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

/// Map the engine's call id to the wire's.
fn wire_call_id(id: EngineCallId) -> CallId {
    CallId(id.value())
}

/// Map the engine's end reason to the wire's.
fn end_reason(reason: EndReason) -> CallEndReason {
    match reason {
        EndReason::LcTerminator | EndReason::SimpleTerminator => CallEndReason::Terminator,
        EndReason::Timeout => CallEndReason::Timeout,
        EndReason::Displaced => CallEndReason::Displaced,
    }
}

/// Milliseconds since the Unix epoch, or 0 for times before it.
fn unix_millis(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The hello frame every connection starts with.
fn hello_frame() -> Option<SharedFrame> {
    let hello = Hello {
        protocol: PROTOCOL_NAME.into(),
        version: PROTOCOL_VERSION,
        audio: AudioFormat::v1(),
    };
    json_frame(FrameKind::Hello, &hello)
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
    use std::time::{Duration, Instant};
    use trunker::p25::types::{Frequency, SourceId, TalkgroupId};
    use trunker_wire::{Command, Target, read_frame};

    const SYSTEM: &str = "srrcs";
    const FREQUENCY_HZ: u64 = 851_062_500;
    const STARTED_MS: u64 = 1_700_000_000_000;
    const READ_TIMEOUT: Duration = Duration::from_secs(5);

    fn start_server() -> (WireSink, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        (serve(listener, SYSTEM.into()).unwrap(), address)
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
            service_options: None,
            timestamp: SystemTime::UNIX_EPOCH + Duration::from_millis(STARTED_MS),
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
            id: EngineCallId::new(id),
            source: SourceId::new(source),
        }))
    }

    fn ended(id: u64, reason: EndReason) -> DecoderEvent {
        DecoderEvent::Call(CallEvent::Ended(CallEnd {
            id: EngineCallId::new(id),
            reason,
            frame_count: 2,
            timestamp: SystemTime::now(),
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
    fn end_reason_mapping() {
        assert_eq!(
            end_reason(EndReason::LcTerminator),
            CallEndReason::Terminator
        );
        assert_eq!(
            end_reason(EndReason::SimpleTerminator),
            CallEndReason::Terminator
        );
        assert_eq!(end_reason(EndReason::Timeout), CallEndReason::Timeout);
        assert_eq!(end_reason(EndReason::Displaced), CallEndReason::Displaced);
    }

    #[test]
    fn unix_millis_before_epoch_is_zero() {
        let before = SystemTime::UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(unix_millis(before), 0);
        let after = SystemTime::UNIX_EPOCH + Duration::from_millis(1234);
        assert_eq!(unix_millis(after), 1234);
    }

    #[test]
    fn hello_frame_announces_opus_format() {
        let frame = hello_frame().unwrap();
        let parsed = read_frame(&mut &frame[..]).unwrap();
        let hello: Hello = parsed.json(FrameKind::Hello).unwrap();
        assert_eq!(hello.version, PROTOCOL_VERSION);
        assert_eq!(hello.audio.codec, "opus");
        assert_eq!(hello.audio.sample_rate, 8000);
        assert_eq!(hello.audio.channels, 1);
        assert_eq!(hello.audio.frame_ms, 20);
        assert_eq!(hello.audio, AudioFormat::v1());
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
        assert_eq!(sink.calls.len(), 2, "one encoder per call");
        for sequence in 0..3 {
            sink.handle(audio(1, sequence));
            sink.handle(audio(2, sequence));
        }
        sink.handle(ended(1, EndReason::SimpleTerminator));
        assert_eq!(sink.calls.len(), 1, "encoder dropped on call end");

        expect_start(&mut client, 1);
        expect_start(&mut client, 2);
        let mut decoders =
            [1, 2].map(|_| opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Mono).unwrap());
        for sequence in 0..3 {
            for (index, decoder) in decoders.iter_mut().enumerate() {
                let packet = read_audio(&mut client);
                assert_eq!(packet.call_id, CallId(index as u64 + 1));
                assert_eq!(packet.sequence, sequence);
                let mut pcm = [0_i16; AUDIO_FRAME_SAMPLES];
                let decoded = decoder.decode(&packet.data, &mut pcm, false).unwrap();
                assert_eq!(decoded, AUDIO_FRAME_SAMPLES, "one packet per 20 ms input");
            }
        }
        expect_end(&mut client, 1, CallEndReason::Terminator);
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
        assert_eq!(read_audio(&mut late).sequence, 1);
        expect_end(&mut late, 2, CallEndReason::Displaced);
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
        assert_eq!(read_audio(&mut early).sequence, 0);
        assert_eq!(
            read_event(&mut early),
            Event::CallUpdate {
                call_id: CallId(1),
                source: 5_001_234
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
        expect_end(&mut early, 1, CallEndReason::Terminator);
        expect_end(&mut late, 1, CallEndReason::Terminator);
        assert!(sink.calls.is_empty(), "start forgotten when the call ends");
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
        sink.handle(ended(1, EndReason::Timeout));

        expect_start(&mut stayer, 1);
        for sequence in 0..50 {
            assert_eq!(read_audio(&mut stayer).sequence, sequence, "gapless");
        }
        expect_end(&mut stayer, 1, CallEndReason::Timeout);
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

        expect_start(&mut client, 1);
        let mut decoder = opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Mono).unwrap();
        let mut peak = 0;
        for _ in 0..FRAMES {
            let packet = read_audio(&mut client);
            let mut pcm = [0_i16; AUDIO_FRAME_SAMPLES];
            decoder.decode(&packet.data, &mut pcm, false).unwrap();
            peak = pcm.iter().map(|s| s.unsigned_abs()).fold(peak, u16::max);
        }
        // Raw peak 1000; the fixed +24 dB gain puts it near 16000 (the
        // codec overshoots a little at this test tone's frame-edge jumps).
        assert!(peak > 10_000, "decoded peak {peak}, raw level is ~1000");
        sink.shutdown();
    }

    #[test]
    fn bind_failure_is_actionable() {
        let error = start("not-an-address", SYSTEM.into()).err().unwrap();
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
}
