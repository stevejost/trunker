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
}

impl FrameKind {
    /// The kind byte written on the wire.
    pub fn to_byte(self) -> u8 {
        match self {
            Self::Hello => 1,
            Self::Event => 2,
            Self::Audio => 3,
            Self::Command => 4,
        }
    }

    /// Parse a kind byte read from the wire.
    pub fn from_byte(byte: u8) -> Result<Self, WireError> {
        match byte {
            1 => Ok(Self::Hello),
            2 => Ok(Self::Event),
            3 => Ok(Self::Audio),
            4 => Ok(Self::Command),
            other => Err(WireError::UnknownKind(other)),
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
/// [`std::io::ErrorKind::UnexpectedEof`] I/O error.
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

    let mut body = vec![0u8; length as usize];
    reader.read_exact(&mut body)?;
    let kind = FrameKind::from_byte(body[0])?;
    body.remove(0);
    Ok(Frame {
        kind,
        payload: body,
    })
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
    fn unknown_kind_is_rejected() {
        let result = read_frame(&mut Cursor::new(vec![0, 0, 0, 1, 0x7F]));
        assert!(matches!(result, Err(WireError::UnknownKind(0x7F))));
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
        ] {
            assert_eq!(FrameKind::from_byte(kind.to_byte()).unwrap(), kind);
        }
    }
}
