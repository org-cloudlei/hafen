//! Chunk framing on [`STDIO_PORT`](crate::STDIO_PORT) connections, after the
//! `StdioOpen`/`StdioReady` handshake (see `control.proto`).
//!
//! Every chunk is an 8-byte header followed by its data. The header has the layout of Docker's
//! stdcopy: the stream ([`STDIN`], [`STDOUT`] or [`STDERR`]), three zero bytes and the data length
//! as a big-endian `u32`. An empty [`STDIN`] chunk closes the process's stdin. An empty [`STDOUT`]
//! chunk ends the output, if the host asked for it (`StdioOpen.end_of_output`); the host then
//! closes the connection.

/// Size of a chunk header.
pub const HEADER_LEN: usize = 8;

/// Host → guest: the process's standard input.
pub const STDIN: u8 = 0;

/// Guest → host: the process's standard output (and everything, with a terminal).
pub const STDOUT: u8 = 1;

/// Guest → host: the process's standard error.
pub const STDERR: u8 = 2;

/// Largest chunk either side sends or accepts.
pub const MAX_CHUNK_LEN: usize = 64 << 10;

/// Errors while decoding chunks; the connection is out of sync afterwards.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChunkError {
    #[error("unknown stream {0} in a stdio chunk")]
    UnknownStream(u8),
    #[error("stdio chunk of {0} bytes exceeds the limit of {MAX_CHUNK_LEN} bytes")]
    TooLarge(usize),
}

/// The header of a chunk of `len` bytes on `stream`.
///
/// # Panics
///
/// If `len` exceeds [`MAX_CHUNK_LEN`]: senders split their data.
#[must_use]
pub fn header(stream: u8, len: usize) -> [u8; HEADER_LEN] {
    assert!(
        len <= MAX_CHUNK_LEN,
        "stdio chunk of {len} bytes is too large"
    );
    let len = u32::try_from(len).expect("checked against MAX_CHUNK_LEN");
    let mut header = [0; HEADER_LEN];
    header[0] = stream;
    header[4..].copy_from_slice(&len.to_be_bytes());
    header
}

/// Appends `data` as chunks on `stream` to `out`, split at [`MAX_CHUNK_LEN`].
pub fn encode(stream: u8, data: &[u8], out: &mut Vec<u8>) {
    if data.is_empty() {
        out.extend_from_slice(&header(stream, 0));
        return;
    }
    for piece in data.chunks(MAX_CHUNK_LEN) {
        out.extend_from_slice(&header(stream, piece.len()));
        out.extend_from_slice(piece);
    }
}

/// Incremental decoder for a byte stream of chunks.
#[derive(Debug, Default)]
pub struct ChunkDecoder {
    buf: Vec<u8>,
    start: usize,
}

impl ChunkDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends bytes read from the connection.
    pub fn push(&mut self, bytes: &[u8]) {
        if self.start > 0 && self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// Bytes buffered that do not form a complete chunk yet.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buf.len() - self.start
    }

    /// The next complete chunk (stream and data), or `None` if more bytes are needed.
    pub fn next_chunk(&mut self) -> Result<Option<(u8, Vec<u8>)>, ChunkError> {
        let rest = &self.buf[self.start..];
        let Some(header) = rest.first_chunk::<HEADER_LEN>() else {
            return Ok(None);
        };
        let stream = header[0];
        if stream > STDERR {
            return Err(ChunkError::UnknownStream(stream));
        }
        let len = usize::try_from(u32::from_be_bytes([
            header[4], header[5], header[6], header[7],
        ]))
        .unwrap_or(usize::MAX);
        if len > MAX_CHUNK_LEN {
            return Err(ChunkError::TooLarge(len));
        }
        let Some(data) = rest.get(HEADER_LEN..HEADER_LEN + len) else {
            return Ok(None);
        };
        let data = data.to_vec();
        self.start += HEADER_LEN + len;
        if self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        } else if self.start > MAX_CHUNK_LEN {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        Ok(Some((stream, data)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_has_stdcopys_layout() {
        assert_eq!(header(STDERR, 0x0102), [2, 0, 0, 0, 0, 0, 1, 2]);
    }

    #[test]
    fn round_trips_byte_by_byte() {
        let mut stream = Vec::new();
        encode(STDOUT, b"hello\n", &mut stream);
        encode(STDIN, b"", &mut stream);
        encode(STDERR, b"oops", &mut stream);
        let mut decoder = ChunkDecoder::new();
        let mut chunks = Vec::new();
        for byte in stream {
            decoder.push(&[byte]);
            while let Some(chunk) = decoder.next_chunk().expect("valid") {
                chunks.push(chunk);
            }
        }
        assert_eq!(
            chunks,
            vec![
                (STDOUT, b"hello\n".to_vec()),
                (STDIN, Vec::new()),
                (STDERR, b"oops".to_vec())
            ]
        );
        assert_eq!(decoder.buffered(), 0);
    }

    #[test]
    fn splits_large_data() {
        let data = vec![7; MAX_CHUNK_LEN + 10];
        let mut stream = Vec::new();
        encode(STDOUT, &data, &mut stream);
        let mut decoder = ChunkDecoder::new();
        decoder.push(&stream);
        let first = decoder.next_chunk().expect("valid").expect("chunk");
        let second = decoder.next_chunk().expect("valid").expect("chunk");
        assert_eq!(first.1.len(), MAX_CHUNK_LEN);
        assert_eq!(second.1.len(), 10);
        assert_eq!(decoder.next_chunk(), Ok(None));
    }

    #[test]
    fn rejects_unknown_streams_and_oversized_chunks() {
        let mut decoder = ChunkDecoder::new();
        decoder.push(&[3, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(decoder.next_chunk(), Err(ChunkError::UnknownStream(3)));
        let mut decoder = ChunkDecoder::new();
        decoder.push(&[1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);
        assert!(matches!(decoder.next_chunk(), Err(ChunkError::TooLarge(_))));
    }
}
