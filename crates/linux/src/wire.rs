//! Frames on an async stream, on top of the synchronous codec of `passerelle-proto`.

use passerelle_proto::{Error, Message, parse_header};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const HEADER_LEN: usize = 4;
const READ_CHUNK: usize = 64 * 1024;

/// Reads frames from a stream.
///
/// [`FrameReader::read`] is cancel safe: bytes already read stay in the buffer, so it can
/// sit in a `select!` next to timers without losing part of a frame.
pub struct FrameReader<R> {
    inner: R,
    buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        FrameReader {
            inner,
            buf: Vec::new(),
        }
    }

    /// Reads and decodes the next message.
    ///
    /// Returns [`Error::Closed`] when the stream ends cleanly between two frames.
    pub async fn read(&mut self) -> Result<Message, Error> {
        loop {
            if let Some(message) = self.take_message()? {
                return Ok(message);
            }
            if self.buf.capacity() == self.buf.len() {
                self.buf.reserve(READ_CHUNK);
            }
            if self.inner.read_buf(&mut self.buf).await? == 0 {
                return Err(if self.buf.is_empty() {
                    Error::Closed
                } else {
                    Error::Truncated
                });
            }
        }
    }

    fn take_message(&mut self) -> Result<Option<Message>, Error> {
        let Some(header) = self.buf.first_chunk::<HEADER_LEN>() else {
            return Ok(None);
        };
        let len = parse_header(*header)?;
        let frame_len = HEADER_LEN + len;
        if self.buf.len() < frame_len {
            self.buf.reserve(frame_len - self.buf.len());
            return Ok(None);
        }
        let message = Message::decode(self.buf[HEADER_LEN], &self.buf[HEADER_LEN + 1..frame_len]);
        self.buf.drain(..frame_len);
        message.map(Some)
    }
}

/// Encodes a message and writes it as one frame.
pub async fn write_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &Message,
) -> Result<(), Error> {
    let frame = message.encode()?;
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use passerelle_proto::ClipboardContent;

    #[tokio::test]
    async fn frames_split_across_reads() {
        let (mut tx, rx) = tokio::io::duplex(8);
        let mut reader = FrameReader::new(rx);
        let sent = vec![
            Message::Ping,
            Message::ClipboardData(ClipboardContent::Text("a".repeat(100))),
            Message::ClipboardUnchanged,
        ];
        let writer = {
            let sent = sent.clone();
            tokio::spawn(async move {
                for message in &sent {
                    write_message(&mut tx, message).await.unwrap();
                }
            })
        };
        for expected in &sent {
            assert_eq!(&reader.read().await.unwrap(), expected);
        }
        writer.await.unwrap();
        assert!(matches!(reader.read().await, Err(Error::Closed)));
    }

    #[tokio::test]
    async fn stream_cut_inside_a_frame() {
        let (mut tx, rx) = tokio::io::duplex(64);
        let frame = Message::Ping.encode().unwrap();
        tx.write_all(&frame[..3]).await.unwrap();
        drop(tx);
        let mut reader = FrameReader::new(rx);
        assert!(matches!(reader.read().await, Err(Error::Truncated)));
    }

    #[tokio::test]
    async fn oversized_frame_is_refused_before_reading_it() {
        let (mut tx, rx) = tokio::io::duplex(64);
        tx.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
        let mut reader = FrameReader::new(rx);
        assert!(matches!(reader.read().await, Err(Error::FrameTooLong(_))));
    }
}
