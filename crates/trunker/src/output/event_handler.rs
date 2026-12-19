//! Dispatch decoded P25 protocol events to JSON output and optional audio.
//!
//! Provides [`handle_receiver_event`] which formats each protocol event as
//! a JSON line and writes it to any [`Write`] destination. Voice frames are
//! optionally decoded through an IMBE vocoder and written to a WAV file;
//! encrypted transmissions are never decoded to audio (#161).

use std::io::Write;

use crate::decode::quality::EncryptionVotes;
use crate::output::json;
use crate::output::playback::playback_frame;
use crate::output::wav::WavWriter;
use crate::p25::ident::IdentTable;
use crate::p25::receiver::ReceiverEvent;
use crate::p25::tsbk::TsbkPayload;
use crate::p25::types::Nac;
use crate::p25::voice::frame::VoiceFrame;
use crate::vocoder::{AudioBuffer, ImbeDecoder, SAMPLES_PER_FRAME};

/// The IMBE vocoder of a single-channel decode, gated by the channel's
/// encryption votes (#161).
///
/// A voice frame is decoded only while the current transmission's clear
/// votes (header and ESS algorithm IDs, link control's protected option)
/// strictly outnumber its encrypted ones, the rule the trunked call stream
/// uses. Encrypted, tied and not-yet-voted transmissions give no audio;
/// with no hold buffer here, a clear transmission joined late (no header)
/// is silent until its first link control or ESS.
///
/// The transmitter's fill plays as silence ([`playback_frame`], #221).
#[derive(Default)]
pub struct GatedVocoder {
    decoder: ImbeDecoder,
    votes: EncryptionVotes,
}

impl GatedVocoder {
    /// A vocoder with no votes yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Count an event's encryption vote, if it carries one.
    fn observe(&mut self, event: &ReceiverEvent) {
        self.votes.observe(event);
    }

    /// Decode a voice frame to one audio block, or `None` unless the
    /// transmission is known to be clear.
    fn decode(&mut self, voice_frame: &VoiceFrame) -> Option<AudioBuffer> {
        if self.votes.verdict() != Some(false) {
            return None;
        }
        let mut buffer: AudioBuffer = [0.0; SAMPLES_PER_FRAME];
        self.decoder
            .decode(playback_frame(voice_frame), &mut buffer);
        Some(buffer)
    }
}

/// Dispatch a decoded protocol event to JSON output and optional audio.
///
/// Writes JSON lines to `output` for TSBK, voice, link control, crypto
/// control, voice header, and data fragment events. NID and error events
/// are logged via `tracing` and produce no output.
///
/// * `nac` - Network access code from the current NID.
/// * `ident_table` - Identifier table for resolving channel numbers to frequencies.
/// * `tsbk_count` - Running count of decoded TSBKs (incremented on each TSBK).
/// * `vocoder` - Optional gated IMBE vocoder for decoding clear voice
///   frames to audio.
/// * `wav_writer` - Optional WAV writer for decoded audio output.
/// * `event` - The protocol event to handle.
/// * `output` - Destination for JSON line output.
pub fn handle_receiver_event(
    nac: Nac,
    ident_table: &mut IdentTable,
    tsbk_count: &mut u64,
    vocoder: &mut Option<GatedVocoder>,
    wav_writer: Option<&mut WavWriter>,
    event: ReceiverEvent,
    output: &mut impl Write,
) {
    if let Some(vocoder) = vocoder.as_mut() {
        vocoder.observe(&event);
    }
    match event {
        ReceiverEvent::Nid(nid) => {
            tracing::debug!(
                nac = %nid.access_code,
                duid = ?nid.data_unit,
                integrity_ok = nid.integrity_ok,
                "NID decoded"
            );
        }
        ReceiverEvent::Tsbk(tsbk) => {
            if matches!(tsbk.payload, TsbkPayload::IdentifierUpdate { .. }) {
                ident_table.update(&tsbk);
            }
            let line = json::to_json_line(nac, &tsbk, ident_table);
            let _ = writeln!(output, "{line}");
            *tsbk_count += 1;
        }
        ReceiverEvent::VoiceFrame(vf) => {
            decode_voice_frame(vocoder, wav_writer, &vf);
            let line = json::voice_frame_json_line(nac, &vf);
            let _ = writeln!(output, "{line}");
        }
        ReceiverEvent::LinkControl(lc) => {
            let line = json::link_control_json_line(nac, &lc);
            let _ = writeln!(output, "{line}");
        }
        ReceiverEvent::CryptoControl(cc) => {
            let line = json::crypto_control_json_line(nac, &cc);
            let _ = writeln!(output, "{line}");
        }
        ReceiverEvent::VoiceHeader(hdr) => {
            let line = json::voice_header_json_line(nac, &hdr);
            let _ = writeln!(output, "{line}");
        }
        ReceiverEvent::DataFragment(frag) => {
            let line = json::data_fragment_json_line(nac, frag);
            let _ = writeln!(output, "{line}");
        }
        ReceiverEvent::Error(err) => {
            tracing::debug!(error = %err, "decode error");
        }
    }
}

/// Decode a clear voice frame through the vocoder and write its samples.
fn decode_voice_frame(
    vocoder: &mut Option<GatedVocoder>,
    wav_writer: Option<&mut WavWriter>,
    voice_frame: &VoiceFrame,
) {
    if let Some(buffer) = vocoder.as_mut().and_then(|v| v.decode(voice_frame))
        && let Some(writer) = wav_writer
        && let Err(e) = writer.write_samples(&buffer)
    {
        tracing::warn!(error = %e, "failed to write WAV samples");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::types::Nac;

    #[test]
    fn tsbk_event_writes_json_line() {
        let nac = Nac::new(0x293);
        let mut ident_table = IdentTable::new();
        let mut tsbk_count: u64 = 0;
        let mut decoder = None;

        // Build a TSBK with valid CRC.
        let data: [u8; 10] = [0x80, 0x00, 0x61, 0x23, 0x00, 0x42, 0x01, 0x02, 0x03, 0x00];
        let crc = crate::p25::crc::crc16(&data);
        let mut tsbk_bytes = [0u8; 12];
        tsbk_bytes[..10].copy_from_slice(&data);
        tsbk_bytes[10] = (crc >> 8) as u8;
        tsbk_bytes[11] = crc as u8;
        let tsbk = crate::p25::tsbk::parse(&tsbk_bytes).unwrap();

        let event = ReceiverEvent::Tsbk(tsbk);
        let mut output = Vec::new();

        handle_receiver_event(
            nac,
            &mut ident_table,
            &mut tsbk_count,
            &mut decoder,
            None,
            event,
            &mut output,
        );

        assert_eq!(tsbk_count, 1);
        let line = String::from_utf8(output).unwrap();
        assert!(line.ends_with('\n'), "output should end with newline");
        let trimmed = line.trim();
        let v: serde_json::Value = serde_json::from_str(trimmed).unwrap();
        assert_eq!(v["nac"], "0x293");
        assert_eq!(v["name"], "GRP_V_CH_GRANT");
    }

    #[test]
    fn nid_event_writes_nothing() {
        let nac = Nac::new(0x293);
        let mut ident_table = IdentTable::new();
        let mut tsbk_count: u64 = 0;
        let mut decoder = None;

        let nid = crate::p25::nid::NetworkId {
            access_code: Nac::new(0x293),
            data_unit: crate::p25::nid::DataUnit::TrunkingSignaling,
            integrity_ok: true,
        };
        let event = ReceiverEvent::Nid(nid);
        let mut output = Vec::new();

        handle_receiver_event(
            nac,
            &mut ident_table,
            &mut tsbk_count,
            &mut decoder,
            None,
            event,
            &mut output,
        );

        assert!(output.is_empty(), "NID events should produce no output");
        assert_eq!(tsbk_count, 0);
    }

    #[test]
    fn error_event_writes_nothing() {
        let nac = Nac::new(0x293);
        let mut ident_table = IdentTable::new();
        let mut tsbk_count: u64 = 0;
        let mut decoder = None;

        let event = ReceiverEvent::Error(crate::p25::error::P25Error::NoFrameSync);
        let mut output = Vec::new();

        handle_receiver_event(
            nac,
            &mut ident_table,
            &mut tsbk_count,
            &mut decoder,
            None,
            event,
            &mut output,
        );

        assert!(output.is_empty(), "error events should produce no output");
    }

    #[test]
    fn voice_frame_event_writes_json_line() {
        use crate::p25::voice::frame::VoiceFrame;

        let nac = Nac::new(0x5FC);
        let mut ident_table = IdentTable::new();
        let mut tsbk_count: u64 = 0;
        let mut decoder = None;

        let frame = VoiceFrame {
            chunks: [0x123, 0x456, 0x789, 0xABC, 0x3FF, 0x555, 0x000, 0x7F],
            errors: [0, 1, 0, 0, 0, 2, 0],
        };
        let event = ReceiverEvent::VoiceFrame(frame);
        let mut output = Vec::new();

        handle_receiver_event(
            nac,
            &mut ident_table,
            &mut tsbk_count,
            &mut decoder,
            None,
            event,
            &mut output,
        );

        let line = String::from_utf8(output).unwrap();
        assert!(line.ends_with('\n'));
        let v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(v["type"], "voice_frame");
        assert_eq!(v["nac"], "0x5FC");
        assert_eq!(
            tsbk_count, 0,
            "voice frames should not increment tsbk_count"
        );
    }

    /// Bytes of audio a gated vocoder writes to a WAV file for `events`.
    fn wav_audio_bytes(events: Vec<ReceiverEvent>) -> usize {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audio.wav");
        let mut writer = WavWriter::create(&path).unwrap();
        let mut vocoder = Some(GatedVocoder::new());
        let mut ident_table = IdentTable::new();
        let mut tsbk_count = 0;
        for event in events {
            handle_receiver_event(
                Nac::new(0x5FC),
                &mut ident_table,
                &mut tsbk_count,
                &mut vocoder,
                Some(&mut writer),
                event,
                &mut std::io::sink(),
            );
        }
        writer.finalize().unwrap();
        std::fs::metadata(&path).unwrap().len() as usize - WAV_HEADER_BYTES
    }

    /// Size of the canonical WAV header [`WavWriter`] writes.
    const WAV_HEADER_BYTES: usize = 44;

    /// A voice header (HDU) naming `algorithm` (0x80 clear, 0x84 AES).
    fn header(algorithm: u8) -> ReceiverEvent {
        let mut bytes = [0u8; 15];
        bytes[10] = algorithm;
        ReceiverEvent::VoiceHeader(crate::p25::voice::header::VoiceHeaderFields::new(bytes))
    }

    fn voice_frame() -> ReceiverEvent {
        ReceiverEvent::VoiceFrame(VoiceFrame {
            chunks: [0; 8],
            errors: [0; 7],
        })
    }

    #[test]
    fn encrypted_transmission_writes_no_audio() {
        assert_eq!(wav_audio_bytes(vec![header(0x84), voice_frame()]), 0);
    }

    #[test]
    fn clear_transmission_writes_audio() {
        let bytes = wav_audio_bytes(vec![header(0x80), voice_frame()]);
        assert_eq!(bytes, SAMPLES_PER_FRAME * 2, "one 16-bit block");
    }

    #[test]
    fn voice_before_any_vote_writes_no_audio() {
        assert_eq!(wav_audio_bytes(vec![voice_frame()]), 0);
    }

    #[test]
    fn data_fragment_event_writes_json_line() {
        let nac = Nac::new(0x5FC);
        let mut ident_table = IdentTable::new();
        let mut tsbk_count: u64 = 0;
        let mut decoder = None;

        let event = ReceiverEvent::DataFragment(0xABCD);
        let mut output = Vec::new();

        handle_receiver_event(
            nac,
            &mut ident_table,
            &mut tsbk_count,
            &mut decoder,
            None,
            event,
            &mut output,
        );

        let line = String::from_utf8(output).unwrap();
        let v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(v["type"], "data_fragment");
        assert_eq!(v["data"], 0xABCD);
    }
}
