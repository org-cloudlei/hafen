//! Control protocol between `hafend` (host) and `hafen-init` (PID 1 in the guest VM).
//!
//! `proto/hafen/guest/v1/control.proto` is the source of truth for the messages. This crate adds
//! the framing both sides share: every message is a 4-byte big-endian length followed by that
//! many bytes of Protobuf.
//!
//! It is deliberately plain framed Protobuf over vsock instead of gRPC: PID 1 stays small,
//! synchronous and free of an async runtime. The crate compiles for the host and for the guest
//! (`aarch64-unknown-linux-musl`).
//!
//! Rules for `hafen.guest.v1`: additive changes only, never reuse field numbers, breaking changes
//! only in a new package (`hafen.guest.v2`) together with a new [`PROTOCOL_VERSION`].
//!
//! The host-side client (connect with retry, `Hello` check, typed requests) lives in [`client`]
//! behind the `client` feature, so the guest does not link it.

use prost::Message;

pub mod archive;
#[cfg(all(feature = "client", unix))]
pub mod client;
pub mod stdio;

/// Package `hafen.guest.v1`.
#[allow(
    missing_debug_implementations,
    unreachable_pub,
    clippy::pedantic,
    reason = "generated code"
)]
pub mod v1 {
    include!(concat!(env!("OUT_DIR"), "/hafen.guest.v1.rs"));
}

/// Protocol version the guest announces in `Hello`.
pub const PROTOCOL_VERSION: u32 = 1;

/// vsock port on which `hafen-init` accepts control connections from the host.
pub const CONTROL_PORT: u32 = 1024;

/// vsock port on which `hafen-init` forwards every connection, byte for byte, to containerd's
/// gRPC socket (`/run/containerd/containerd.sock`). The host speaks containerd's own API over it
/// (`hafen-containerd`); the control protocol of this crate is not involved.
pub const CONTAINERD_PORT: u32 = 1025;

/// vsock port on which `hafen-init` connects the standard streams of container processes: every
/// connection creates FIFOs for one process and relays them ([`stdio`], `StdioOpen` in
/// `control.proto`).
pub const STDIO_PORT: u32 = 1026;

/// hafend keeps one connection ready on this guest port. On receiving [`DOCKER_CONNECTED`]
/// it serves the Docker API on that stream (raw bytes, including upgrades) and opens another.
pub const DOCKER_PORT: u32 = 1027;
/// One byte sent by PID 1 when a client connects to [`DOCKER_SOCKET`].
pub const DOCKER_CONNECTED: u8 = 1;
/// Bind source inside the guest, on the writable /run tmpfs.
pub const DOCKER_SOCKET: &str = "/run/docker.sock";

/// vsock port on which `hafen-init` connects the host to a container registry: every connection
/// (from the host only) is one TCP (or TLS) connection from the guest, opened as `RegistryDial`
/// in `control.proto` asks, whose plaintext it relays. The host speaks HTTP over it for registry
/// calls containerd has no API for (listing tags).
pub const REGISTRY_PORT: u32 = 1028;

/// vsock port on which `hafen-init` streams a container's root file system as a tar archive
/// (`docker export`): the host sends `ExportOpen` on a new connection, the guest answers
/// `ExportReady` and sends the archive in `ExportChunk` frames (`control.proto`). Port 1031 is
/// kept free for `docker cp`'s archives.
pub const EXPORT_PORT: u32 = 1032;

/// Largest `ExportChunk.data`: small enough that a frame stays far below [`MAX_FRAME_LEN`], large
/// enough for few frames per megabyte.
pub const EXPORT_CHUNK_LEN: usize = 64 << 10;

/// vsock port on which `hafen-init` serves container file system archives (`docker cp`): one
/// operation per connection, `ArchiveRequest` first (see `archive.proto` and [`archive`]).
pub const ARCHIVE_PORT: u32 = 1031;

/// vsock port on which `hafen-init` forwards every connection from the host, byte for byte, to
/// `buildkitd`'s gRPC socket (`/run/buildkit/buildkitd.sock`), starting `buildkitd` on the first
/// one. The host speaks `BuildKit`'s own API over it (`hafen-buildkit`).
pub const BUILDKIT_PORT: u32 = 1029;

/// vsock port of the experimental file server transport (RFC 0001, `SHARE_TRANSPORT_HAFEN_FUSE`
/// in `control.proto`): the host opens one connection per FUSE share after `MountShares`, sends
/// the share's tag and a newline, and from then on serves FUSE requests that `hafen-init` relays
/// from the share's `/dev/fuse`. Unused unless `hafend --experimental-fuse-shares` is given.
pub const FUSE_PORT: u32 = 1033;

/// Directory in the guest where `hafen-init` bind-mounts the network namespace of every sandbox
/// (`ConfigureSandbox`) as `<dir>/<container id>`; containers join it by this path.
pub const NETNS_DIR: &str = "/run/hafen/netns";

/// Directory in the guest that holds a directory per sandbox with the container's `hostname`,
/// `hosts` and `resolv.conf` (`<dir>/<container id>/hosts`), bind-mounted into the container.
pub const CONTAINER_FILES_DIR: &str = "/run/hafen/containers";

/// The container-side address of the embedded DNS server (`Sandbox.embedded_dns`), as Docker's.
pub const EMBEDDED_DNS_ADDRESS: &str = "127.0.0.11";

/// The network namespace path of sandbox `id`.
#[must_use]
pub fn netns_path(id: &str) -> String {
    format!("{NETNS_DIR}/{id}")
}

/// The path of the container file `name` (`hostname`, `hosts`, `resolv.conf`) of sandbox `id`.
#[must_use]
pub fn container_file_path(id: &str, name: &str) -> String {
    format!("{CONTAINER_FILES_DIR}/{id}/{name}")
}

/// Guest directory with the mount points of volume subpaths (`MountSubpathsRequest`), one
/// directory per container.
pub const SUBPATH_MOUNT_DIR: &str = "/run/hafen-subpaths";

/// Most entries one `MountSubpathsRequest` may name; indexes stay below it, too.
pub const MAX_SUBPATH_MOUNTS: u32 = 1024;

/// Where `MountSubpathsRequest` mounts entry `index` of container `id`: the source of that
/// volume mount in the container's OCI spec.
#[must_use]
pub fn subpath_mount_point(id: &str, index: u32) -> String {
    format!("{SUBPATH_MOUNT_DIR}/{id}/{index}")
}

/// Size of the length prefix in front of every frame.
pub const HEADER_LEN: usize = 4;

/// Largest accepted payload. Control messages are tiny; the limit protects PID 1 from a
/// misbehaving peer that would make it buffer unbounded amounts of memory.
pub const MAX_FRAME_LEN: usize = 1 << 20;

/// Most paths one `ReadRootfsFiles` request may name.
pub const MAX_ROOTFS_FILES: usize = 8;

/// Largest file `ReadRootfsFiles` returns; together with [`MAX_ROOTFS_FILES`] the response stays
/// below [`MAX_FRAME_LEN`].
pub const MAX_ROOTFS_FILE_LEN: usize = 96 << 10;

/// Most PIDs one `ListProcesses` request may name. With [`MAX_PROCESS_ARGS_LEN`] the response
/// stays below [`MAX_FRAME_LEN`], even for processes with thousands of one-byte arguments.
pub const MAX_LIST_PROCESSES: usize = 64;

/// Most bytes of a process's command line (`/proc/<pid>/cmdline`, the NUL separators included)
/// that `ListProcesses` returns.
pub const MAX_PROCESS_ARGS_LEN: usize = 4096;

/// Errors while encoding or decoding frames.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// The length prefix (or the message to encode) exceeds [`MAX_FRAME_LEN`].
    #[error("frame of {len} bytes exceeds the limit of {MAX_FRAME_LEN} bytes")]
    TooLarge {
        /// Announced or actual payload length.
        len: usize,
    },
    /// The payload is not a valid message of the expected type.
    #[error("invalid Protobuf payload: {0}")]
    Decode(#[from] prost::DecodeError),
}

/// Encodes `message` as one frame (length prefix plus payload).
pub fn encode_frame<M: Message>(message: &M) -> Result<Vec<u8>, FrameError> {
    let len = message.encoded_len();
    let prefix = u32::try_from(len)
        .ok()
        .filter(|_| len <= MAX_FRAME_LEN)
        .ok_or(FrameError::TooLarge { len })?;
    let mut frame = Vec::with_capacity(HEADER_LEN + len);
    frame.extend_from_slice(&prefix.to_be_bytes());
    message
        .encode(&mut frame)
        .expect("a Vec grows on demand, so encoding cannot run out of space");
    Ok(frame)
}

/// Incremental decoder for a byte stream of frames.
///
/// Feed it whatever a read returned with [`push`](Self::push), then take complete messages with
/// [`next_frame`](Self::next_frame) until it returns `Ok(None)`. After an error the stream is out
/// of sync and the connection must be closed.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    /// Creates an empty decoder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends bytes read from the stream.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Number of buffered bytes that do not form a complete frame yet.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Returns the next complete message, or `None` if more bytes are needed.
    pub fn next_frame<M: Message + Default>(&mut self) -> Result<Option<M>, FrameError> {
        let Some(header) = self.buf.first_chunk::<HEADER_LEN>() else {
            return Ok(None);
        };
        let len = usize::try_from(u32::from_be_bytes(*header)).unwrap_or(usize::MAX);
        if len > MAX_FRAME_LEN {
            return Err(FrameError::TooLarge { len });
        }
        let end = HEADER_LEN + len;
        if self.buf.len() < end {
            return Ok(None);
        }
        let message = M::decode(&self.buf[HEADER_LEN..end]);
        self.buf.drain(..end);
        Ok(Some(message?))
    }
}

#[cfg(test)]
mod tests {
    use super::v1::{
        GuestMessage, Hello, HostMessage, PingRequest, Request, guest_message, host_message,
        request,
    };
    use super::*;

    fn ping(id: u64) -> HostMessage {
        HostMessage {
            message: Some(host_message::Message::Request(Request {
                id,
                kind: Some(request::Kind::Ping(PingRequest {})),
            })),
        }
    }

    #[test]
    fn round_trip_single_frame() {
        let frame = encode_frame(&ping(7)).expect("encode");
        let mut decoder = FrameDecoder::new();
        decoder.push(&frame);
        assert_eq!(
            decoder.next_frame::<HostMessage>().expect("decode"),
            Some(ping(7))
        );
        assert_eq!(decoder.next_frame::<HostMessage>().expect("decode"), None);
        assert_eq!(decoder.buffered(), 0);
    }

    #[test]
    fn frame_has_big_endian_length_prefix() {
        let message = ping(1);
        let frame = encode_frame(&message).expect("encode");
        let len = u32::try_from(message.encoded_len()).expect("small message");
        assert_eq!(frame[..HEADER_LEN], len.to_be_bytes());
        assert_eq!(frame.len(), HEADER_LEN + message.encoded_len());
    }

    #[test]
    fn decodes_byte_by_byte() {
        let mut stream = encode_frame(&ping(1)).expect("encode");
        stream.extend(encode_frame(&ping(2)).expect("encode"));
        let mut decoder = FrameDecoder::new();
        let mut messages = Vec::new();
        for byte in stream {
            decoder.push(&[byte]);
            while let Some(message) = decoder.next_frame::<HostMessage>().expect("decode") {
                messages.push(message);
            }
        }
        assert_eq!(messages, vec![ping(1), ping(2)]);
    }

    #[test]
    fn empty_message_is_a_valid_frame() {
        let frame = encode_frame(&HostMessage::default()).expect("encode");
        assert_eq!(frame, [0, 0, 0, 0]);
        let mut decoder = FrameDecoder::new();
        decoder.push(&frame);
        assert_eq!(
            decoder.next_frame::<HostMessage>().expect("decode"),
            Some(HostMessage::default())
        );
    }

    #[test]
    fn largest_process_list_fits_in_a_frame() {
        use super::v1::{GuestProcess, ListProcessesResponse, Response, response};
        // The worst case: every command line made of one-byte arguments (each with its NUL),
        // all numbers at their widest.
        let process = GuestProcess {
            pid: u32::MAX,
            ppid: u32::MAX,
            pgid: u32::MAX,
            sid: u32::MAX,
            tty: u32::MAX,
            tpgid: i32::MIN,
            state: "R".to_owned(),
            flags: u32::MAX,
            user_time_ms: u64::MAX,
            system_time_ms: u64::MAX,
            start_time_ms: u64::MAX,
            priority: i32::MIN,
            nice: i32::MIN,
            threads: u32::MAX,
            virtual_bytes: u64::MAX,
            resident_bytes: u64::MAX,
            processor: i32::MIN,
            uid: u32::MAX,
            euid: u32::MAX,
            gid: u32::MAX,
            egid: u32::MAX,
            comm: "\u{fffd}".repeat(15),
            args: vec!["\u{fffd}".to_owned(); MAX_PROCESS_ARGS_LEN / 2],
            args_truncated: true,
        };
        let message = GuestMessage {
            message: Some(guest_message::Message::Response(Response {
                id: u64::MAX,
                kind: Some(response::Kind::ListProcesses(ListProcessesResponse {
                    processes: vec![process; MAX_LIST_PROCESSES],
                    uptime_ms: u64::MAX,
                    memory_total_bytes: u64::MAX,
                })),
            })),
        };
        assert!(encode_frame(&message).is_ok(), "{}", message.encoded_len());
    }

    #[test]
    fn rejects_oversized_length_prefix_before_buffering_the_payload() {
        let mut decoder = FrameDecoder::new();
        let len = u32::try_from(MAX_FRAME_LEN + 1).expect("fits in u32");
        decoder.push(&len.to_be_bytes());
        assert!(matches!(
            decoder.next_frame::<HostMessage>(),
            Err(FrameError::TooLarge { len }) if len == MAX_FRAME_LEN + 1
        ));
    }

    #[test]
    fn rejects_oversized_message_on_encode() {
        let message = GuestMessage {
            message: Some(guest_message::Message::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                init_version: "x".repeat(MAX_FRAME_LEN),
            })),
        };
        assert!(matches!(
            encode_frame(&message),
            Err(FrameError::TooLarge { .. })
        ));
    }

    #[test]
    fn invalid_payload_is_a_decode_error_and_consumes_the_frame() {
        let mut decoder = FrameDecoder::new();
        // Field 1, wire type 2 (length-delimited) with a length running past the end.
        decoder.push(&[0, 0, 0, 2, 0x0a, 0x05]);
        assert!(matches!(
            decoder.next_frame::<HostMessage>(),
            Err(FrameError::Decode(_))
        ));
        assert_eq!(decoder.buffered(), 0);
    }

    #[test]
    fn unknown_fields_are_ignored() {
        // A newer host may add fields; field 99 (varint) must not break an older guest.
        let mut payload = encode_frame(&ping(3)).expect("encode")[HEADER_LEN..].to_vec();
        payload.extend_from_slice(&[0x98, 0x06, 0x01]);
        let mut frame = u32::try_from(payload.len())
            .expect("small")
            .to_be_bytes()
            .to_vec();
        frame.extend(payload);
        let mut decoder = FrameDecoder::new();
        decoder.push(&frame);
        assert_eq!(
            decoder.next_frame::<HostMessage>().expect("decode"),
            Some(ping(3))
        );
    }
}
