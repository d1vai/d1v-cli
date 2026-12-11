//! Chrome native-messaging framing: a 4-byte length in native byte order, then that
//! many bytes of UTF-8 JSON.
//!
//! Chrome refuses a host → Chrome message larger than 1 MiB and caps the other
//! direction at 64 MiB. A message that does not fit is split into `chunk` messages
//! that the other side reassembles; both sides speak the same chunk format, so the
//! extension may also chunk a very large reply.

use std::{collections::HashMap, io};

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest single frame Chrome accepts from the host.
pub const MAX_TO_CHROME: usize = 1024 * 1024;
/// Largest single frame (and largest reassembled message) accepted from Chrome.
pub const MAX_FROM_CHROME: usize = 64 * 1024 * 1024;
/// Bytes of serialized JSON carried by one chunk. JSON-escaping the piece at most
/// doubles it (only `"` and `\` are escaped again), so a chunk frame stays well under
/// [`MAX_TO_CHROME`].
pub const CHUNK_PIECE: usize = 256 * 1024;
/// Partially received chunked messages kept at once; older ones are dropped.
const MAX_PARTIAL: usize = 8;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Reads one raw frame. `Ok(None)` is a clean end of stream before a new frame.
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    let mut filled = 0;
    while filled < header.len() {
        let n = reader.read(&mut header[filled..]).await?;
        if n == 0 {
            if filled == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "stream ended inside a frame header",
            ));
        }
        filled += n;
    }
    let len = u32::from_ne_bytes(header) as usize;
    if len > max {
        return Err(invalid(format!(
            "frame of {len} bytes exceeds the {max}-byte limit"
        )));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    Ok(Some(body))
}

/// Writes one raw frame and flushes it.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    body: &[u8],
    max: usize,
) -> io::Result<()> {
    if body.len() > max {
        return Err(invalid(format!(
            "frame of {} bytes exceeds the {max}-byte limit",
            body.len()
        )));
    }
    writer.write_all(&(body.len() as u32).to_ne_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
}

/// Turns one message into the frames that carry it: the message itself when it fits
/// under `max`, otherwise `chunk` messages of at most `piece` bytes of its JSON text.
pub fn encode(message: &Value, chunk_id: u64, max: usize, piece: usize) -> Vec<Vec<u8>> {
    let text = message.to_string();
    if text.len() <= max {
        return vec![text.into_bytes()];
    }
    let mut pieces = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + piece).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        pieces.push(&text[start..end]);
        start = end;
    }
    let count = pieces.len();
    pieces
        .into_iter()
        .enumerate()
        .map(|(index, data)| {
            json!({"type": "chunk", "chunk_id": chunk_id, "index": index,
                   "count": count, "data": data})
            .to_string()
            .into_bytes()
        })
        .collect()
}

/// Collects `chunk` messages back into whole messages.
#[derive(Default)]
pub struct Reassembler {
    partial: HashMap<u64, Partial>,
    order: Vec<u64>,
}

struct Partial {
    pieces: Vec<Option<String>>,
    received: usize,
    bytes: usize,
}

impl Reassembler {
    /// Feeds one decoded frame. Returns the whole message once it is complete; a
    /// message that is not a chunk is returned as is.
    pub fn push(&mut self, message: Value, max: usize) -> io::Result<Option<Value>> {
        if message.get("type").and_then(Value::as_str) != Some("chunk") {
            return Ok(Some(message));
        }
        let field = |name: &str| message.get(name).and_then(Value::as_u64);
        let (Some(id), Some(index), Some(count)) =
            (field("chunk_id"), field("index"), field("count"))
        else {
            return Err(invalid("chunk without chunk_id, index or count"));
        };
        let Some(data) = message.get("data").and_then(Value::as_str) else {
            return Err(invalid("chunk without data"));
        };
        let (index, count) = (index as usize, count as usize);
        if count == 0 || index >= count || count > max / 1024 + 1 {
            return Err(invalid(format!("chunk {index} of {count} is out of range")));
        }
        if !self.partial.contains_key(&id) {
            if self.order.len() >= MAX_PARTIAL {
                let oldest = self.order.remove(0);
                self.partial.remove(&oldest);
            }
            self.order.push(id);
            self.partial.insert(
                id,
                Partial {
                    pieces: vec![None; count],
                    received: 0,
                    bytes: 0,
                },
            );
        }
        let entry = self.partial.get_mut(&id).expect("inserted above");
        if entry.pieces.len() != count {
            return Err(invalid("chunk count changed within one message"));
        }
        if entry.pieces[index].is_none() {
            entry.bytes += data.len();
            if entry.bytes > max {
                self.forget(id);
                return Err(invalid(format!(
                    "chunked message exceeds the {max}-byte limit"
                )));
            }
            entry.pieces[index] = Some(data.to_string());
            entry.received += 1;
        }
        if entry.received < count {
            return Ok(None);
        }
        let entry = self.forget(id).expect("present");
        let text: String = entry.pieces.into_iter().flatten().collect();
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| invalid(format!("reassembled message is not JSON: {error}")))
    }

    fn forget(&mut self, id: u64) -> Option<Partial> {
        self.order.retain(|other| *other != id);
        self.partial.remove(&id)
    }
}

/// Reads whole JSON messages from Chrome, reassembling chunks.
pub struct MessageReader<R> {
    reader: R,
    max: usize,
    chunks: Reassembler,
}

impl<R: AsyncRead + Unpin> MessageReader<R> {
    pub fn new(reader: R, max: usize) -> Self {
        Self {
            reader,
            max,
            chunks: Reassembler::default(),
        }
    }

    /// The next whole message, or `None` at a clean end of stream.
    pub async fn next(&mut self) -> io::Result<Option<Value>> {
        loop {
            let Some(frame) = read_frame(&mut self.reader, self.max).await? else {
                return Ok(None);
            };
            let message: Value = serde_json::from_slice(&frame)
                .map_err(|error| invalid(format!("frame is not JSON: {error}")))?;
            if let Some(message) = self.chunks.push(message, self.max)? {
                return Ok(Some(message));
            }
        }
    }
}

/// Writes JSON messages to Chrome, chunking the ones above the frame limit.
pub struct MessageWriter<W> {
    writer: W,
    max: usize,
    next_chunk: u64,
}

impl<W: AsyncWrite + Unpin> MessageWriter<W> {
    pub fn new(writer: W, max: usize) -> Self {
        Self {
            writer,
            max,
            next_chunk: 1,
        }
    }

    pub async fn send(&mut self, message: &Value) -> io::Result<()> {
        let id = self.next_chunk;
        self.next_chunk += 1;
        let piece = CHUNK_PIECE.min(self.max / 4);
        for frame in encode(message, id, self.max, piece) {
            write_frame(&mut self.writer, &frame, self.max).await?;
        }
        Ok(())
    }

    pub async fn shutdown(&mut self) -> io::Result<()> {
        self.writer.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };

    use tokio::io::ReadBuf;

    use super::*;

    /// Hands out at most one byte per read, like a pipe under pressure.
    struct Trickle {
        data: Vec<u8>,
        at: usize,
    }

    impl AsyncRead for Trickle {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.at < self.data.len() && buf.remaining() > 0 {
                let byte = self.data[self.at];
                buf.put_slice(&[byte]);
                self.at += 1;
            }
            Poll::Ready(Ok(()))
        }
    }

    fn framed(body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_ne_bytes().to_vec();
        out.extend_from_slice(body);
        out
    }

    #[tokio::test]
    async fn frames_survive_one_byte_reads() {
        let mut data = framed(br#"{"type":"hello"}"#);
        data.extend(framed(br#"{"type":"ping","n":2}"#));
        let mut reader = MessageReader::new(Trickle { data, at: 0 }, MAX_FROM_CHROME);
        assert_eq!(reader.next().await.unwrap().unwrap()["type"], "hello");
        assert_eq!(reader.next().await.unwrap().unwrap()["n"], 2);
        assert!(reader.next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_truncated_frame_is_an_error() {
        let mut data = framed(br#"{"type":"hello"}"#);
        data.truncate(data.len() - 3);
        let mut reader = MessageReader::new(Trickle { data, at: 0 }, MAX_FROM_CHROME);
        assert!(reader.next().await.is_err());

        let mut reader = MessageReader::new(
            Trickle {
                data: vec![1, 0],
                at: 0,
            },
            MAX_FROM_CHROME,
        );
        assert_eq!(
            reader.next().await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn oversized_frames_are_refused_both_ways() {
        let header = ((MAX_FROM_CHROME + 1) as u32).to_ne_bytes().to_vec();
        let mut reader = MessageReader::new(
            Trickle {
                data: header,
                at: 0,
            },
            MAX_FROM_CHROME,
        );
        let error = reader.next().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        let mut sink = Vec::new();
        let body = vec![b'x'; MAX_TO_CHROME + 1];
        assert!(write_frame(&mut sink, &body, MAX_TO_CHROME).await.is_err());
        assert!(sink.is_empty(), "nothing is written for a refused frame");
    }

    #[tokio::test]
    async fn large_messages_are_chunked_under_the_limit_and_reassembled() {
        // Quotes and backslashes double when escaped; multibyte text must not split.
        let payload: String = "a\"b\\c€🙂".repeat(300_000);
        let message = json!({"type": "call", "id": 7, "arguments": {"text": payload}});
        let mut out = Vec::new();
        let mut writer = MessageWriter::new(&mut out, MAX_TO_CHROME);
        writer.send(&message).await.unwrap();
        writer.send(&json!({"type": "small"})).await.unwrap();

        // Every frame on the wire respects Chrome's 1 MiB limit.
        let mut at = 0;
        let mut frames = 0;
        while at < out.len() {
            let len = u32::from_ne_bytes(out[at..at + 4].try_into().unwrap()) as usize;
            assert!(len <= MAX_TO_CHROME, "frame of {len} bytes");
            at += 4 + len;
            frames += 1;
        }
        assert!(frames > 3, "the big message was split ({frames} frames)");

        let mut reader = MessageReader::new(Trickle { data: out, at: 0 }, MAX_FROM_CHROME);
        assert_eq!(reader.next().await.unwrap().unwrap(), message);
        assert_eq!(reader.next().await.unwrap().unwrap()["type"], "small");
    }

    #[test]
    fn interleaved_and_duplicate_chunks_reassemble() {
        let a = json!({"id": "a", "data": "x".repeat(100)});
        let b = json!({"id": "b", "data": "y".repeat(100)});
        let frames_a = encode(&a, 1, 50, 30);
        let frames_b = encode(&b, 2, 50, 30);
        let mut chunks = Reassembler::default();
        let mut done = Vec::new();
        for (fa, fb) in frames_a.iter().zip(frames_b.iter()) {
            for frame in [fa, fa, fb] {
                let value: Value = serde_json::from_slice(frame).unwrap();
                if let Some(message) = chunks.push(value, 1 << 20).unwrap() {
                    done.push(message);
                }
            }
        }
        for frame in frames_b.iter().skip(frames_a.len()) {
            let value: Value = serde_json::from_slice(frame).unwrap();
            if let Some(message) = chunks.push(value, 1 << 20).unwrap() {
                done.push(message);
            }
        }
        assert_eq!(done, vec![a, b]);
    }

    #[test]
    fn a_chunked_message_over_the_limit_is_refused() {
        let big = json!({"data": "z".repeat(5000)});
        let mut chunks = Reassembler::default();
        let mut failed = false;
        for frame in encode(&big, 9, 100, 1000) {
            let value: Value = serde_json::from_slice(&frame).unwrap();
            if chunks.push(value, 3000).is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed);
    }
}
