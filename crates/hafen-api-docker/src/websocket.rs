//! The WebSocket side of `GET /containers/{id}/attach/ws` (RFC 6455), as much of it as Moby's
//! server (`golang.org/x/net/websocket`) speaks: the opening handshake, unmasked binary frames
//! to the client, and the client's masked frames, whose payload is the container's stdin.
//!
//! Everything here is pure: bytes in, bytes or messages out. [`crate::hijack`] moves them.

use base64::Engine as _;
use hyper::body::Bytes;
use hyper::header::{self, HeaderMap};

/// The GUID every server appends to the client's key (RFC 6455, section 1.3).
const ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// The only protocol version there is (and the one Moby's server accepts).
const VERSION: &str = "13";

/// Largest frame payload accepted from a client. Moby's server reads frames of any length as a
/// stream; this one buffers a frame, so it bounds them. Clients send key strokes and pastes.
const MAX_PAYLOAD: u64 = 16 << 20;

/// Largest payload written in one frame; longer output is split.
const MAX_FRAME: usize = 32 << 10;

const OP_CONTINUATION: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

/// Whether one of the header's comma-separated values is `token` (ASCII case-insensitive).
fn has_token(headers: &HeaderMap, name: header::HeaderName, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim().eq_ignore_ascii_case(token))
}

/// Checks a request's opening handshake and returns the `Sec-WebSocket-Accept` value to answer
/// it with; `Err` says what is missing.
pub fn accept(headers: &HeaderMap) -> Result<String, &'static str> {
    if !has_token(headers, header::UPGRADE, "websocket")
        || !has_token(headers, header::CONNECTION, "upgrade")
    {
        return Err("not a WebSocket handshake");
    }
    let key = headers
        .get(header::SEC_WEBSOCKET_KEY)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .ok_or("missing Sec-WebSocket-Key")?;
    if !has_token(headers, header::SEC_WEBSOCKET_VERSION, VERSION) {
        return Err("unsupported WebSocket version");
    }
    Ok(accept_key(key))
}

/// `base64(SHA-1(key + GUID))`, which proves to the client that the server read its handshake.
#[must_use]
pub fn accept_key(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + ACCEPT_GUID.len());
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(ACCEPT_GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(sha1(&input))
}

/// SHA-1 (FIPS 180-4). The handshake prescribes it; it protects nothing here, so the few lines
/// below save a dependency.
#[expect(
    clippy::many_single_char_names,
    reason = "the working variables are named as in FIPS 180-4"
)]
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut state: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bits = (data.len() as u64).wrapping_mul(8);
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bits.to_be_bytes());

    for block in message.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (word, bytes) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = next;
        }
        for (sum, value) in state.iter_mut().zip([a, b, c, d, e]) {
            *sum = sum.wrapping_add(value);
        }
    }
    let mut digest = [0; 20];
    for (out, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *out = word.to_be_bytes();
    }
    digest
}

/// One unmasked frame with the final bit set, as a server sends it.
fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 10);
    out.push(0x80 | opcode);
    match payload.len() {
        len @ 0..=125 => out.push(u8::try_from(len).unwrap_or(125)),
        len @ 126..=0xFFFF => {
            out.push(126);
            out.extend_from_slice(&u16::try_from(len).unwrap_or(u16::MAX).to_be_bytes());
        }
        len => {
            out.push(127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(payload);
    out
}

/// `data` as binary frames (Moby sends binary since API 1.28).
#[must_use]
pub fn binary(data: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(data.len() + 10);
    for piece in data.chunks(MAX_FRAME) {
        out.extend_from_slice(&frame(OP_BINARY, piece));
    }
    Bytes::from(out)
}

/// The frame that answers a ping.
#[must_use]
pub fn pong(payload: &[u8]) -> Bytes {
    Bytes::from(frame(OP_PONG, payload))
}

/// The closing frame, without a status code (as Moby's server closes).
#[must_use]
pub fn close() -> Bytes {
    Bytes::from(frame(OP_CLOSE, &[]))
}

/// What a client sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// Payload of a text, binary or continuation frame: bytes for the process's stdin. Moby's
    /// server hands payloads on as a byte stream, so fragments need no reassembly.
    Data(Vec<u8>),
    /// A ping to answer with [`pong`].
    Ping(Vec<u8>),
    /// The client closes the connection.
    Close,
}

/// A violation of the protocol that ends the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    #[error("a client frame is not masked")]
    Unmasked,
    #[error("a client frame is larger than {MAX_PAYLOAD} bytes")]
    TooLarge,
    #[error("unknown WebSocket opcode {0:#x}")]
    Opcode(u8),
}

/// Splits a client's bytes into [`Message`]s, whatever the reads' boundaries.
#[derive(Debug, Default)]
pub struct Decoder {
    buffer: Vec<u8>,
}

impl Decoder {
    /// Adds `bytes` and returns the messages that are complete now. After an error or a
    /// [`Message::Close`] the connection is over; what follows is not decoded.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Message>, ProtocolError> {
        self.buffer.extend_from_slice(bytes);
        let mut messages = Vec::new();
        let mut consumed = 0;
        while let Some((message, len)) = parse(&self.buffer[consumed..])? {
            consumed += len;
            let close = message == Message::Close;
            messages.push(message);
            if close {
                break;
            }
        }
        self.buffer.drain(..consumed);
        Ok(messages)
    }
}

/// The first frame of `bytes` with its encoded length; `None` if it is not complete yet.
fn parse(bytes: &[u8]) -> Result<Option<(Message, usize)>, ProtocolError> {
    let [first, second, rest @ ..] = bytes else {
        return Ok(None);
    };
    let opcode = first & 0x0F;
    if second & 0x80 == 0 {
        // RFC 6455, section 5.1: a server closes the connection on an unmasked frame.
        return Err(ProtocolError::Unmasked);
    }
    let (payload_len, rest) = match second & 0x7F {
        126 => {
            let Some((len, rest)) = rest.split_first_chunk::<2>() else {
                return Ok(None);
            };
            (u64::from(u16::from_be_bytes(*len)), rest)
        }
        127 => {
            let Some((len, rest)) = rest.split_first_chunk::<8>() else {
                return Ok(None);
            };
            (u64::from_be_bytes(*len), rest)
        }
        len => (u64::from(len), rest),
    };
    if payload_len > MAX_PAYLOAD {
        return Err(ProtocolError::TooLarge);
    }
    let payload_len = usize::try_from(payload_len).map_err(|_| ProtocolError::TooLarge)?;
    let Some((mask, rest)) = rest.split_first_chunk::<4>() else {
        return Ok(None);
    };
    let Some(masked) = rest.get(..payload_len) else {
        return Ok(None);
    };
    let payload: Vec<u8> = masked
        .iter()
        .zip(mask.iter().cycle())
        .map(|(byte, key)| byte ^ key)
        .collect();
    let header_len = bytes.len() - rest.len();
    let message = match opcode {
        OP_CONTINUATION | OP_TEXT | OP_BINARY => Message::Data(payload),
        OP_PING => Message::Ping(payload),
        // An unsolicited pong needs no answer.
        OP_PONG => Message::Data(Vec::new()),
        OP_CLOSE => Message::Close,
        other => return Err(ProtocolError::Opcode(other)),
    };
    Ok(Some((message, header_len + payload_len)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::header::HeaderValue;

    fn hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        bytes.iter().fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
    }

    /// A client frame: masked, final.
    fn masked(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
        let mut out = frame(opcode, payload);
        out[1] |= 0x80;
        let header_len = out.len() - payload.len();
        let body: Vec<u8> = out.split_off(header_len);
        out.extend_from_slice(&mask);
        out.extend(body.iter().zip(mask.iter().cycle()).map(|(b, k)| b ^ k));
        out
    }

    #[test]
    fn sha1_matches_the_standard_vectors() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(&sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        // Longer than one block, padding in a block of its own.
        assert_eq!(
            hex(&sha1(&[b'a'; 119])),
            "ee971065aaa017e0632a8ca6c77bb3bf8b1dfc56"
        );
    }

    #[test]
    fn the_accept_key_is_the_one_of_the_rfc() {
        // RFC 6455, section 1.3.
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn a_handshake_needs_its_headers() {
        let mut headers = HeaderMap::new();
        assert_eq!(accept(&headers), Err("not a WebSocket handshake"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("WebSocket"));
        headers.insert(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, Upgrade"),
        );
        assert_eq!(accept(&headers), Err("missing Sec-WebSocket-Key"));
        headers.insert(
            header::SEC_WEBSOCKET_KEY,
            HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ=="),
        );
        assert_eq!(accept(&headers), Err("unsupported WebSocket version"));
        headers.insert(
            header::SEC_WEBSOCKET_VERSION,
            HeaderValue::from_static("13"),
        );
        assert_eq!(
            accept(&headers).as_deref(),
            Ok("s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
        );
        // An `Upgrade: tcp` request (attach over a hijacked connection) is no handshake.
        headers.insert(header::UPGRADE, HeaderValue::from_static("tcp"));
        assert_eq!(accept(&headers), Err("not a WebSocket handshake"));
    }

    #[test]
    fn output_goes_out_as_unmasked_binary_frames() {
        assert_eq!(&binary(b"hello")[..], b"\x82\x05hello");
        // 126 and more bytes: a 16-bit length.
        let long = binary(&[b'x'; 300]);
        assert_eq!(&long[..4], [0x82, 126, 0x01, 0x2C]);
        assert_eq!(long.len(), 304);
        // Output longer than a frame is split.
        let split = binary(&vec![b'y'; MAX_FRAME + 1]);
        assert_eq!(&split[..4], [0x82, 126, 0x80, 0x00]);
        assert_eq!(&split[4 + MAX_FRAME..], b"\x82\x01y");
        assert_eq!(&close()[..], [0x88, 0]);
        assert_eq!(&pong(b"p")[..], b"\x8a\x01p");
    }

    #[test]
    fn client_frames_are_unmasked_across_read_boundaries() {
        // RFC 6455, section 5.7: a masked "Hello".
        let hello = [
            0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58,
        ];
        let mut decoder = Decoder::default();
        assert_eq!(
            decoder.feed(&hello),
            Ok(vec![Message::Data(b"Hello".to_vec())])
        );

        // Byte by byte, followed by a second frame in the same read as the first's end.
        let mut bytes = masked(OP_BINARY, b"ab", [1, 2, 3, 4]);
        bytes.extend(masked(OP_TEXT, &[b'z'; 200], [9, 8, 7, 6]));
        let mut decoder = Decoder::default();
        let mut messages = Vec::new();
        for byte in &bytes {
            messages.extend(decoder.feed(&[*byte]).expect("valid frames"));
        }
        assert_eq!(
            messages,
            [
                Message::Data(b"ab".to_vec()),
                Message::Data(vec![b'z'; 200])
            ]
        );
    }

    #[test]
    fn control_frames_and_violations() {
        let mut decoder = Decoder::default();
        let mut bytes = masked(OP_PING, b"are you there", [5, 6, 7, 8]);
        bytes.extend(masked(OP_PONG, b"", [0; 4]));
        bytes.extend(masked(OP_CLOSE, &[0x03, 0xE8], [1, 1, 1, 1]));
        // Nothing after the close is decoded.
        bytes.extend(masked(OP_BINARY, b"late", [2, 2, 2, 2]));
        assert_eq!(
            decoder.feed(&bytes),
            Ok(vec![
                Message::Ping(b"are you there".to_vec()),
                Message::Data(Vec::new()),
                Message::Close,
            ])
        );

        assert_eq!(
            Decoder::default().feed(b"\x82\x02ab"),
            Err(ProtocolError::Unmasked)
        );
        assert_eq!(
            Decoder::default().feed(&masked(0x3, b"", [0; 4])),
            Err(ProtocolError::Opcode(0x3))
        );
        let mut huge = vec![0x82, 0x80 | 127];
        huge.extend_from_slice(&(MAX_PAYLOAD + 1).to_be_bytes());
        assert_eq!(Decoder::default().feed(&huge), Err(ProtocolError::TooLarge));
    }
}
