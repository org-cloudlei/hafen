//! Shared rules of [`ARCHIVE_PORT`](crate::ARCHIVE_PORT) connections (`docker cp`), see
//! `archive.proto` for the flow.

use crate::v1::{ArchiveChunk, ArchiveErrorKind};

/// Largest `data` in one [`ArchiveChunk`]; senders split their stream into chunks of at most
/// this size, well below [`MAX_FRAME_LEN`](crate::MAX_FRAME_LEN).
pub const MAX_CHUNK_DATA: usize = 256 << 10;

/// Most mounts an `ArchiveRequest` may ask for.
pub const MAX_MOUNTS: usize = 256;

/// Longest path accepted (Linux's `PATH_MAX`).
pub const MAX_PATH_LEN: usize = 4096;

/// Is `id` a container ID as Docker makes them (64 lowercase hex digits)?
#[must_use]
pub fn is_container_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A chunk of stream data.
#[must_use]
pub fn data(data: Vec<u8>) -> ArchiveChunk {
    ArchiveChunk {
        data,
        ..ArchiveChunk::default()
    }
}

/// The last chunk of a stream that ended well.
#[must_use]
pub fn end() -> ArchiveChunk {
    ArchiveChunk {
        end: true,
        ..ArchiveChunk::default()
    }
}

/// The last chunk of a stream that failed.
#[must_use]
pub fn failed(kind: ArchiveErrorKind, error: String) -> ArchiveChunk {
    ArchiveChunk {
        end: true,
        error,
        error_kind: kind.into(),
        ..ArchiveChunk::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameDecoder, MAX_FRAME_LEN, encode_frame};

    #[test]
    fn container_ids_are_64_lowercase_hex_digits() {
        assert!(is_container_id(&"0a".repeat(32)));
        assert!(!is_container_id(&"0A".repeat(32)));
        assert!(!is_container_id(&"0a".repeat(31)));
        assert!(!is_container_id("../../etc"));
    }

    #[test]
    fn a_full_chunk_fits_in_a_frame() {
        let frame = encode_frame(&data(vec![0xff; MAX_CHUNK_DATA])).expect("encode");
        assert!(frame.len() < MAX_FRAME_LEN);
        let mut decoder = FrameDecoder::new();
        decoder.push(&frame);
        let chunk: ArchiveChunk = decoder.next_frame().expect("decode").expect("complete");
        assert_eq!(chunk.data.len(), MAX_CHUNK_DATA);
        assert!(!chunk.end);
    }

    #[test]
    fn failures_carry_their_kind() {
        let chunk = failed(ArchiveErrorKind::System, "broke".to_owned());
        assert!(chunk.end);
        assert_eq!(chunk.error_kind(), ArchiveErrorKind::System);
        assert_eq!(end().error_kind(), ArchiveErrorKind::Unspecified);
    }
}
