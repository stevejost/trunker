//! Length-prefixed frame encoding.

use std::io::{Read, Write};

use crate::WireError;

/// Largest accepted frame (kind byte + payload) in bytes.
///
/// Opus voice packets are well under 1 KiB and JSON events are small, so
/// anything larger indicates a corrupt or hostile stream.
pub const MAX_FRAME_LENGTH: u32 = 64 * 1024;

/// Size of the big-endian length prefix in bytes.
const LENGTH_PREFIX_BYTES: usize = 4;

/// Size of the kind byte that follows the length prefix.
const KIND_BYTES: usize = 1;

/// What a frame's payload contains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// Server greeting with protocol version and audio format (JSON).
    Hello,
    /// Call or system event (JSON).
    Event,
    /// One encoded audio packet (binary).
    Audio,
    /// Client request such as a subscription change (JSON).
    Command,
    /// Server keep-alive with an empty payload, sent when a connection has
    /// been idle so that a client which vanished without closing is
    /// noticed. Clients ignore it.
    Heartbeat,
    /// Signal debugger event for a `signal_subscribe`d client (JSON,
    /// [`SignalEvent`](crate::SignalEvent)).
    SignalEvent,
    /// Signal debugger binary data for a `signal_subscribe`d client
    /// ([`SignalData`](crate::SignalData)).
    SignalData,
    /// A kind added by a later revision of the protocol, carrying its raw
    /// byte. Receivers skip these frames: the length prefix keeps the
    /// stream in sync.
    Unknown(u8),
}

impl FrameKind {
    /// The kind byte written on the wire.
    pub fn to_byte(self) -> u8 {
        match self {
            Self::Hello => 1,
            Self::Event => 2,
            Self::Audio => 3,
            Self::Command => 4,
            Self::Heartbeat => 5,
            Self::SignalEvent => 6,
            Self::SignalData => 7,
            Self::Unknown(byte) => byte,
        }
    }

    /// Parse a kind byte read from the wire. Never fails: bytes this
    /// version does not know become [`FrameKind::Unknown`].
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            1 => Self::Hello,
            2 => Self::Event,
            3 => Self::Audio,
            4 => Self::Command,
            5 => Self::Heartbeat,
            6 => Self::SignalEvent,
            7 => Self::SignalData,
            other => Self::Unknown(other),
        }
    }
}

/// One decoded frame: its kind and raw payload bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// What the payload contains.
    pub kind: FrameKind,
    /// Payload bytes, excluding the length prefix and kind byte.
    pub payload: Vec<u8>,
}

/// Write one frame to `writer`.
///
/// Returns [`WireError::FrameTooLong`] if the payload would exceed
/// [`MAX_FRAME_LENGTH`]; nothing is written in that case.
pub fn write_frame(
    writer: &mut impl Write,
    kind: FrameKind,
    payload: &[u8],
) -> Result<(), WireError> {
    let length = payload.len() + 1;
    if length > MAX_FRAME_LENGTH as usize {
        return Err(WireError::FrameTooLong {
            length,
            maximum: MAX_FRAME_LENGTH,
        });
    }

    let mut buffer = Vec::with_capacity(LENGTH_PREFIX_BYTES + length);
    // Cannot truncate: length <= MAX_FRAME_LENGTH, checked above.
    buffer.extend_from_slice(&(length as u32).to_be_bytes());
    buffer.push(kind.to_byte());
    buffer.extend_from_slice(payload);
    writer.write_all(&buffer)?;
    Ok(())
}

/// Read one frame from `reader`, blocking until it is complete.
///
/// A clean end of stream before the length prefix surfaces as an
/// [`std::io::ErrorKind::UnexpectedEof`] I/O error. A frame of a kind this
/// version does not know is returned as [`FrameKind::Unknown`] for the
/// caller to skip.
pub fn read_frame(reader: &mut impl Read) -> Result<Frame, WireError> {
    let mut prefix = [0u8; LENGTH_PREFIX_BYTES];
    reader.read_exact(&mut prefix)?;
    let length = u32::from_be_bytes(prefix);
    if length == 0 {
        return Err(WireError::FrameTooShort(length));
    }
    if length > MAX_FRAME_LENGTH {
        return Err(WireError::FrameTooLong {
            length: length as usize,
            maximum: MAX_FRAME_LENGTH,
        });
    }

    let mut kind = [0u8; KIND_BYTES];
    reader.read_exact(&mut kind)?;
    let mut payload = vec![0u8; length as usize - KIND_BYTES];
    reader.read_exact(&mut payload)?;
    Ok(Frame {
        kind: FrameKind::from_byte(kind[0]),
        payload,
    })
}

impl Frame {
    /// Decode a frame that fills a whole message, such as one WebSocket
    /// binary message: the same bytes [`write_frame`] writes, length
    /// prefix and kind byte included.
    ///
    /// A message that ends inside the frame is an I/O error
    /// ([`std::io::ErrorKind::UnexpectedEof`]); bytes after the frame's end
    /// are [`WireError::TrailingBytes`].
    pub fn from_message(mut message: &[u8]) -> Result<Self, WireError> {
        let frame = read_frame(&mut message)?;
        if !message.is_empty() {
            return Err(WireError::TrailingBytes(message.len()));
        }
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frame_round_trips() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, FrameKind::Event, b"{\"a\":1}").unwrap();

        let frame = read_frame(&mut Cursor::new(buffer)).unwrap();
        assert_eq!(frame.kind, FrameKind::Event);
        assert_eq!(frame.payload, b"{\"a\":1}");
    }

    #[test]
    fn length_prefix_counts_kind_and_payload() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, FrameKind::Audio, &[0xAA, 0xBB]).unwrap();
        assert_eq!(buffer, [0, 0, 0, 3, 3, 0xAA, 0xBB]);
    }

    #[test]
    fn consecutive_frames_read_in_order() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, FrameKind::Hello, b"1").unwrap();
        write_frame(&mut buffer, FrameKind::Command, b"22").unwrap();

        let mut cursor = Cursor::new(buffer);
        assert_eq!(read_frame(&mut cursor).unwrap().payload, b"1");
        let second = read_frame(&mut cursor).unwrap();
        assert_eq!(second.kind, FrameKind::Command);
        assert_eq!(second.payload, b"22");
    }

    #[test]
    fn empty_payload_is_allowed() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, FrameKind::Event, &[]).unwrap();
        let frame = read_frame(&mut Cursor::new(buffer)).unwrap();
        assert!(frame.payload.is_empty());
    }

    #[test]
    fn oversized_payload_is_rejected_on_write() {
        let payload = vec![0u8; MAX_FRAME_LENGTH as usize];
        let mut buffer = Vec::new();
        let result = write_frame(&mut buffer, FrameKind::Audio, &payload);
        assert!(matches!(result, Err(WireError::FrameTooLong { .. })));
        assert!(buffer.is_empty(), "nothing written on error");
    }

    #[test]
    fn oversized_length_is_rejected_on_read() {
        let bytes = (MAX_FRAME_LENGTH + 1).to_be_bytes();
        let result = read_frame(&mut Cursor::new(bytes.to_vec()));
        assert!(matches!(result, Err(WireError::FrameTooLong { .. })));
    }

    #[test]
    fn zero_length_is_rejected() {
        let result = read_frame(&mut Cursor::new(vec![0, 0, 0, 0]));
        assert!(matches!(result, Err(WireError::FrameTooShort(0))));
    }

    #[test]
    fn unknown_kind_is_returned_and_stream_stays_in_sync() {
        let mut bytes = vec![0, 0, 0, 1, 9];
        write_frame(&mut bytes, FrameKind::Event, b"{}").unwrap();
        let mut cursor = Cursor::new(bytes);

        let unknown = read_frame(&mut cursor).unwrap();
        assert_eq!(unknown.kind, FrameKind::Unknown(9));
        assert!(unknown.payload.is_empty());
        let next = read_frame(&mut cursor).unwrap();
        assert_eq!(next.kind, FrameKind::Event);
        assert_eq!(next.payload, b"{}");
    }

    #[test]
    fn unknown_kind_with_payload_round_trips() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, FrameKind::Unknown(0x7F), &[1, 2]).unwrap();
        assert_eq!(buffer, [0, 0, 0, 3, 0x7F, 1, 2]);
        let frame = read_frame(&mut Cursor::new(buffer)).unwrap();
        assert_eq!(frame.kind, FrameKind::Unknown(0x7F));
        assert_eq!(frame.payload, [1, 2]);
    }

    #[test]
    fn truncated_kind_byte_is_an_io_error() {
        let result = read_frame(&mut Cursor::new(vec![0, 0, 0, 1]));
        assert!(matches!(result, Err(WireError::Io(_))));
    }

    #[test]
    fn truncated_frame_is_an_io_error() {
        let result = read_frame(&mut Cursor::new(vec![0, 0, 0, 5, 2, 1]));
        assert!(matches!(result, Err(WireError::Io(_))));
    }

    #[test]
    fn kind_bytes_round_trip() {
        for kind in [
            FrameKind::Hello,
            FrameKind::Event,
            FrameKind::Audio,
            FrameKind::Command,
            FrameKind::Heartbeat,
            FrameKind::SignalEvent,
            FrameKind::SignalData,
            FrameKind::Unknown(0),
            FrameKind::Unknown(0xFF),
        ] {
            assert_eq!(FrameKind::from_byte(kind.to_byte()), kind);
        }
    }

    #[test]
    fn a_message_holding_one_frame_decodes() {
        let mut message = Vec::new();
        write_frame(&mut message, FrameKind::Command, b"{}").unwrap();
        let frame = Frame::from_message(&message).unwrap();
        assert_eq!(frame.kind, FrameKind::Command);
        assert_eq!(frame.payload, b"{}");
    }

    #[test]
    fn a_message_must_hold_exactly_one_frame() {
        let mut two = Vec::new();
        write_frame(&mut two, FrameKind::Command, b"{}").unwrap();
        write_frame(&mut two, FrameKind::Heartbeat, &[]).unwrap();
        assert!(matches!(
            Frame::from_message(&two),
            Err(WireError::TrailingBytes(5))
        ));
        let cut = &two[..4];
        assert!(matches!(Frame::from_message(cut), Err(WireError::Io(_))));
        assert!(matches!(Frame::from_message(&[]), Err(WireError::Io(_))));
    }
}
