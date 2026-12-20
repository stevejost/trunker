//! Errors produced while reading or decoding wire frames.

/// An error reading, writing, or decoding a wire frame.
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    /// The underlying stream failed.
    #[error("wire I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// A frame declared a length larger than the protocol allows.
    #[error("frame length {length} exceeds maximum {maximum} bytes")]
    FrameTooLong {
        /// Declared length in bytes.
        length: usize,
        /// Maximum allowed length in bytes.
        maximum: u32,
    },

    /// A frame declared a length too short to hold its kind byte.
    #[error("frame length {0} is too short to contain a kind byte")]
    FrameTooShort(u32),

    /// A message meant to hold exactly one frame, such as a WebSocket
    /// binary message, continues past the frame's end.
    #[error("{0} bytes after the end of the frame; a message holds exactly one frame")]
    TrailingBytes(usize),

    /// A frame of one kind was received where another was expected.
    #[error("expected {expected:?} frame, got {actual:?}")]
    UnexpectedKind {
        /// The kind the caller asked for.
        expected: crate::FrameKind,
        /// The kind that arrived.
        actual: crate::FrameKind,
    },

    /// A JSON payload did not match the expected message schema.
    #[error("invalid JSON payload: {0}")]
    Json(#[from] serde_json::Error),

    /// An audio payload was shorter than its fixed header.
    #[error("audio payload is {length} bytes, need at least {minimum}")]
    AudioTooShort {
        /// Actual payload length in bytes.
        length: usize,
        /// Minimum payload length in bytes.
        minimum: usize,
    },

    /// A signal data payload was shorter than its fixed header.
    #[error("signal data payload is {length} bytes, need at least {minimum}")]
    SignalDataTooShort {
        /// Actual payload length in bytes.
        length: usize,
        /// Minimum payload length in bytes.
        minimum: usize,
    },
}
