//! Docker's stream formats for attach, exec and logs (Moby's `pkg/stdcopy`).
//!
//! Without a terminal, stdout and stderr share one connection: every piece of output is a frame
//! of an 8-byte header (the stream: 1 stdout, 2 stderr; three zero bytes; the length as a
//! big-endian `u32`) and the data (`application/vnd.docker.multiplexed-stream`). With a terminal
//! there is only one stream and the bytes go out as they are
//! (`application/vnd.docker.raw-stream`).

use hyper::body::Bytes;

use crate::containers::runtime::OutputStream;

/// Content type of a raw stream (a terminal's output).
pub const RAW_STREAM: &str = "application/vnd.docker.raw-stream";

/// Content type of a multiplexed stream (API 1.42 and later; older clients get [`RAW_STREAM`]
/// as the content type even for multiplexed data, as Moby sends it).
pub const MULTIPLEXED_STREAM: &str = "application/vnd.docker.multiplexed-stream";

/// Size of a frame header.
pub const HEADER_LEN: usize = 8;

/// Largest frame Moby's demultiplexer accepts in one piece; longer output is split.
const MAX_FRAME: usize = 32 << 10;

/// The stream byte of a frame header.
fn stream_byte(stream: OutputStream) -> u8 {
    match stream {
        OutputStream::Stdout => 1,
        OutputStream::Stderr => 2,
    }
}

/// How output goes to one client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Encoder {
    /// Frames with headers (no terminal) or raw bytes (terminal).
    pub multiplexed: bool,
}

impl Encoder {
    #[must_use]
    pub fn new(tty: bool) -> Self {
        Self { multiplexed: !tty }
    }

    /// The content type of the stream.
    #[must_use]
    pub fn content_type(self) -> &'static str {
        if self.multiplexed {
            MULTIPLEXED_STREAM
        } else {
            RAW_STREAM
        }
    }

    /// `data` on `stream` as the client receives it.
    #[must_use]
    pub fn encode(self, stream: OutputStream, data: &[u8]) -> Bytes {
        if !self.multiplexed {
            return Bytes::copy_from_slice(data);
        }
        let mut out = Vec::with_capacity(data.len() + HEADER_LEN);
        for piece in data.chunks(MAX_FRAME) {
            out.extend_from_slice(&header(stream, piece.len()));
            out.extend_from_slice(piece);
        }
        Bytes::from(out)
    }
}

/// The header of a frame of `len` bytes on `stream`.
#[must_use]
pub fn header(stream: OutputStream, len: usize) -> [u8; HEADER_LEN] {
    let len = u32::try_from(len).unwrap_or(u32::MAX);
    let mut header = [0; HEADER_LEN];
    header[0] = stream_byte(stream);
    header[4..].copy_from_slice(&len.to_be_bytes());
    header
}

/// Splits a multiplexed stream into its frames, for tests and clients. Returns the frames and
/// the bytes of an incomplete last frame.
#[must_use]
pub fn demultiplex(mut bytes: &[u8]) -> (Vec<(u8, Vec<u8>)>, Vec<u8>) {
    let mut frames = Vec::new();
    while let Some(header) = bytes.first_chunk::<HEADER_LEN>() {
        let len = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        let Some(data) = bytes.get(HEADER_LEN..HEADER_LEN.saturating_add(len)) else {
            break;
        };
        frames.push((header[0], data.to_vec()));
        bytes = &bytes[HEADER_LEN + len..];
    }
    (frames, bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_have_mobys_header() {
        let encoder = Encoder::new(false);
        assert_eq!(encoder.content_type(), MULTIPLEXED_STREAM);
        assert_eq!(
            encoder.encode(OutputStream::Stdout, b"hi\n").as_ref(),
            b"\x01\x00\x00\x00\x00\x00\x00\x03hi\n"
        );
        assert_eq!(
            encoder.encode(OutputStream::Stderr, b"!").as_ref(),
            b"\x02\x00\x00\x00\x00\x00\x00\x01!"
        );
        // No empty frames: clients would read them as nothing anyway.
        assert!(encoder.encode(OutputStream::Stderr, b"").is_empty());
    }

    #[test]
    fn a_terminal_gets_raw_bytes() {
        let encoder = Encoder::new(true);
        assert_eq!(encoder.content_type(), RAW_STREAM);
        assert_eq!(
            encoder.encode(OutputStream::Stdout, b"\x1b[1mhi").as_ref(),
            b"\x1b[1mhi"
        );
    }

    #[test]
    fn long_output_is_split_into_frames() {
        let data = vec![b'x'; MAX_FRAME * 2 + 5];
        let encoded = Encoder::new(false).encode(OutputStream::Stderr, &data);
        let (frames, rest) = demultiplex(&encoded);
        assert_eq!(rest, b"");
        let lens: Vec<usize> = frames.iter().map(|(_, data)| data.len()).collect();
        assert_eq!(lens, [MAX_FRAME, MAX_FRAME, 5]);
        assert!(frames.iter().all(|(stream, _)| *stream == 2));
    }

    #[test]
    fn demultiplex_keeps_an_incomplete_frame() {
        let mut bytes = Encoder::new(false)
            .encode(OutputStream::Stdout, b"one")
            .to_vec();
        bytes.extend_from_slice(&header(OutputStream::Stderr, 10));
        bytes.extend_from_slice(b"par");
        let (frames, rest) = demultiplex(&bytes);
        assert_eq!(frames, vec![(1, b"one".to_vec())]);
        assert_eq!(rest.len(), HEADER_LEN + 3);
    }
}
