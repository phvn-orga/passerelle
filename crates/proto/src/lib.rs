//! The passerelle protocol, as specified in `docs/protocole.md`.
//!
//! One TCP stream carries length-prefixed frames:
//! `length: u32 BE | type: u8 | payload (length - 1 bytes)`.
//!
//! The codec is synchronous on [`std::io::Read`] and [`std::io::Write`]
//! ([`read_message`], [`write_message`]). An agent built on an async runtime
//! reads the 4-byte header itself, checks it with [`parse_header`], reads the
//! rest of the frame and hands it to [`Message::decode`]; it sends
//! [`Message::encode`].

mod clipboard;
mod message;

pub use clipboard::{ClipboardContent, Fingerprint, normalize_text, to_crlf};
pub use message::{Hello, HelloError, Message, MicDemand, Role, message_type};

use std::io::{self, Read, Write};

/// Protocol version carried by `Hello`. Peers with a different version refuse the connection.
pub const PROTOCOL_VERSION: u32 = 1;

/// Default TCP port of the Windows agent.
pub const DEFAULT_PORT: u16 = 47210;

/// Largest clipboard content allowed in either direction: 20 MiB.
pub const MAX_CONTENT_LEN: usize = 20 * 1024 * 1024;

/// Largest value of the frame length field: 21 MiB (content plus header margin).
pub const MAX_FRAME_LEN: usize = 21 * 1024 * 1024;

/// Microphone format: PCM s16le, 48 kHz, mono.
pub const MIC_SAMPLE_RATE: u32 = 48_000;

/// One `MicAudio` frame: 20 ms of audio, 960 samples, 1920 bytes.
pub const MIC_FRAME_BYTES: usize = 1920;

/// Why a frame could not be read, decoded or written. Any of them closes the connection.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The peer closed the stream cleanly, between two frames.
    #[error("connection closed by peer")]
    Closed,
    /// The stream ended in the middle of a frame.
    #[error("connection cut in the middle of a frame")]
    Truncated,
    #[error("frame length {0} exceeds the maximum of {MAX_FRAME_LEN} bytes")]
    FrameTooLong(usize),
    #[error("empty frame: the length must count at least the type byte")]
    EmptyFrame,
    #[error("unknown message type 0x{0:02x}")]
    UnknownType(u8),
    #[error("unreadable {message} payload: {reason}")]
    InvalidPayload {
        message: &'static str,
        reason: String,
    },
    #[error(transparent)]
    Io(io::Error),
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            Error::Truncated
        } else {
            Error::Io(err)
        }
    }
}

/// Checks a frame header and returns the number of bytes that follow it (type and payload).
pub fn parse_header(header: [u8; 4]) -> Result<usize, Error> {
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 {
        return Err(Error::EmptyFrame);
    }
    if len > MAX_FRAME_LEN {
        return Err(Error::FrameTooLong(len));
    }
    Ok(len)
}

/// Reads one frame and decodes it.
///
/// Returns [`Error::Closed`] when the stream ends cleanly before a new frame, and
/// [`Error::Truncated`] when it ends inside one.
pub fn read_message<R: Read>(reader: &mut R) -> Result<Message, Error> {
    let mut header = [0u8; 4];
    let first = loop {
        match reader.read(&mut header) {
            Ok(n) => break n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    };
    if first == 0 {
        return Err(Error::Closed);
    }
    reader.read_exact(&mut header[first..])?;
    let len = parse_header(header)?;

    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Message::decode(body[0], &body[1..])
}

/// Encodes one message and writes it as a single frame, then flushes.
pub fn write_message<W: Write>(writer: &mut W, message: &Message) -> Result<(), Error> {
    let frame = message.encode()?;
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}
