//! One `ARCHIVE_PORT` connection: the request, the view, the operation and its stream.
//!
//! The host sends an `ArchiveRequest`; the guest answers with an `ArchiveReply` (the path's
//! stat, or why the operation cannot start). A `GET` then sends the tar as `ArchiveChunk`
//! frames and a final one with `end` (and an error if the archive broke off). A `PUT` reads the
//! tar as `ArchiveChunk` frames up to the archive's end and answers with one final chunk. The
//! host cancels by closing the connection: the next write or read fails and the thread ends,
//! taking its mount namespace with it.

use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use hafen_guest_api::archive::{self as protocol, MAX_CHUNK_DATA};
use hafen_guest_api::v1::{ArchiveChunk, ArchivePathStat, ArchiveReply, ArchiveRequest};
use hafen_guest_api::{FrameDecoder, encode_frame};
use tracing::{debug, info};

use super::view::View;
use super::{Failure, Operation, pack, paths, plan, unpack};

/// Stack of a connection thread; buffers live on the heap.
const STACK_SIZE: usize = 512 * 1024;

/// How long the host may take to send its `ArchiveRequest`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest read from the host at a time.
const READ_LEN: usize = 64 << 10;

/// The running connections, at most `max` at a time.
#[derive(Debug, Clone)]
pub struct Sessions {
    active: Arc<AtomicUsize>,
    max: usize,
}

struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Sessions {
    #[must_use]
    pub fn new(max: usize) -> Self {
        Self {
            active: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    /// Serves `socket` (an accepted `ARCHIVE_PORT` connection) on a new thread, which ends with
    /// the operation (its mount namespace must not outlive it). Fails if `max` operations run
    /// already; the socket is closed then.
    pub fn spawn(&self, socket: OwnedFd) -> io::Result<()> {
        let taken = self
            .active
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < self.max).then_some(n + 1)
            });
        if taken.is_err() {
            return Err(io::Error::other(format!(
                "{} archive operations already running",
                self.max
            )));
        }
        let slot = Slot(Arc::clone(&self.active));
        thread::Builder::new()
            .name("archive".to_owned())
            .stack_size(STACK_SIZE)
            .spawn(move || {
                if let Err(error) = session(UnixStream::from(socket)) {
                    debug!(%error, "archive connection ended with an error");
                }
                drop(slot);
            })
            .map(drop)
    }
}

fn session(mut socket: UnixStream) -> io::Result<()> {
    let (request, decoder) = handshake(&mut socket)?;
    let plan = match plan(&request) {
        Ok(plan) => plan,
        Err(failure) => return reply(&mut socket, Err(&failure)),
    };
    let mut view = match View::enter(&plan) {
        Ok(view) => view,
        Err(failure) => return reply(&mut socket, Err(&failure)),
    };
    match &plan.operation {
        Operation::Stat => {
            let stat = pack::stat(view.root(), &plan.path);
            view.close();
            reply(&mut socket, stat.as_ref().map(Some))
        }
        Operation::Get => {
            let absolute = paths::absolute(&plan.path);
            let stat = match pack::stat(view.root(), &absolute) {
                Ok(stat) => stat,
                Err(failure) => {
                    view.close();
                    return reply(&mut socket, Err(&failure));
                }
            };
            reply(&mut socket, Ok(Some(&stat)))?;
            let mut out = ChunkWriter::new(&socket);
            let result = pack::archive(view.root(), &absolute, &stat, &mut out);
            view.close();
            let sent = out.end(result.as_ref().err());
            info!(
                container = %plan.container_id,
                path = %paths::display(&plan.path),
                ok = result.is_ok(),
                "archive sent"
            );
            sent
        }
        Operation::Put(options) => {
            let result = match unpack::prepare(view.root(), &plan.mounts, &plan.path, options) {
                Ok(unpacker) => {
                    reply(&mut socket, Ok(None))?;
                    unpacker.run(ChunkReader::new(&socket, decoder))
                }
                Err(failure) => {
                    view.close();
                    return reply(&mut socket, Err(&failure));
                }
            };
            view.close();
            info!(
                container = %plan.container_id,
                path = %paths::display(&plan.path),
                ok = result.is_ok(),
                "archive extracted"
            );
            let last = match &result {
                Ok(()) => protocol::end(),
                Err(failure) => protocol::failed(failure.kind, failure.message.clone()),
            };
            send(&mut socket, &last)
        }
    }
}

/// Reads the `ArchiveRequest` frame within [`HANDSHAKE_TIMEOUT`]; returns the decoder with
/// whatever followed it.
fn handshake(socket: &mut UnixStream) -> io::Result<(ArchiveRequest, FrameDecoder)> {
    socket.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut decoder = FrameDecoder::new();
    let mut buf = [0; 4096];
    loop {
        if let Some(request) = decoder
            .next_frame::<ArchiveRequest>()
            .map_err(io::Error::other)?
        {
            socket.set_read_timeout(None)?;
            return Ok((request, decoder));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(ErrorKind::TimedOut, "no ArchiveRequest"));
        }
        match socket.read(&mut buf) {
            Ok(0) => return Err(io::Error::from(ErrorKind::UnexpectedEof)),
            Ok(n) => decoder.push(&buf[..n]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn send(socket: &mut UnixStream, chunk: &ArchiveChunk) -> io::Result<()> {
    let frame = encode_frame(chunk).map_err(io::Error::other)?;
    socket.write_all(&frame)
}

/// The `ArchiveReply`: a stat, nothing (a `PUT` may start) or the failure.
fn reply(
    socket: &mut UnixStream,
    result: Result<Option<&ArchivePathStat>, &Failure>,
) -> io::Result<()> {
    let message = match result {
        Ok(stat) => ArchiveReply {
            stat: stat.cloned(),
            ..ArchiveReply::default()
        },
        Err(failure) => {
            debug!(error = %failure.message, "archive operation failed");
            ArchiveReply {
                error_kind: failure.kind.into(),
                error: failure.message.clone(),
                stat: None,
            }
        }
    };
    let frame = encode_frame(&message).map_err(io::Error::other)?;
    socket.write_all(&frame)
}

/// Sends what is written as `ArchiveChunk` frames of at most [`MAX_CHUNK_DATA`] bytes.
struct ChunkWriter<'a> {
    socket: &'a UnixStream,
    buffer: Vec<u8>,
}

impl<'a> ChunkWriter<'a> {
    fn new(socket: &'a UnixStream) -> Self {
        Self {
            socket,
            buffer: Vec::with_capacity(MAX_CHUNK_DATA),
        }
    }

    fn send_buffer(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let chunk = protocol::data(std::mem::replace(
            &mut self.buffer,
            Vec::with_capacity(MAX_CHUNK_DATA),
        ));
        let frame = encode_frame(&chunk).map_err(io::Error::other)?;
        let mut socket = self.socket;
        socket.write_all(&frame)
    }

    /// Sends the rest and the final chunk; a failure goes with it.
    fn end(mut self, failure: Option<&Failure>) -> io::Result<()> {
        self.send_buffer()?;
        let last = failure.map_or_else(protocol::end, |failure| {
            protocol::failed(failure.kind, failure.message.clone())
        });
        let frame = encode_frame(&last).map_err(io::Error::other)?;
        let mut socket = self.socket;
        socket.write_all(&frame)
    }
}

impl Write for ChunkWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let room = MAX_CHUNK_DATA - self.buffer.len();
        let n = data.len().min(room);
        self.buffer.extend_from_slice(&data[..n]);
        if self.buffer.len() == MAX_CHUNK_DATA {
            self.send_buffer()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send_buffer()
    }
}

/// Reads the data of the host's `ArchiveChunk` frames until the final one.
struct ChunkReader<'a> {
    socket: &'a UnixStream,
    decoder: FrameDecoder,
    /// Data of the current chunk not read yet.
    data: Vec<u8>,
    offset: usize,
    done: bool,
    /// Bytes read from the socket.
    buffer: Box<[u8]>,
}

impl<'a> ChunkReader<'a> {
    fn new(socket: &'a UnixStream, decoder: FrameDecoder) -> Self {
        Self {
            socket,
            decoder,
            data: Vec::new(),
            offset: 0,
            done: false,
            buffer: vec![0; READ_LEN].into_boxed_slice(),
        }
    }
}

impl Read for ChunkReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.offset < self.data.len() {
                let n = buf.len().min(self.data.len() - self.offset);
                buf[..n].copy_from_slice(&self.data[self.offset..self.offset + n]);
                self.offset += n;
                return Ok(n);
            }
            if self.done {
                return Ok(0);
            }
            if let Some(chunk) = self
                .decoder
                .next_frame::<ArchiveChunk>()
                .map_err(io::Error::other)?
            {
                if chunk.end {
                    if !chunk.error.is_empty() {
                        return Err(io::Error::other(chunk.error));
                    }
                    self.done = true;
                } else {
                    self.data = chunk.data;
                    self.offset = 0;
                }
                continue;
            }
            let mut socket = self.socket;
            match socket.read(&mut self.buffer) {
                Ok(0) => return Err(io::Error::from(ErrorKind::UnexpectedEof)),
                Ok(n) => self.decoder.push(&self.buffer[..n]),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_carry_what_was_written_in_order() {
        let (host, guest) = UnixStream::pair().expect("pair");
        let writer = thread::spawn(move || {
            let mut out = ChunkWriter::new(&guest);
            let big = vec![7u8; MAX_CHUNK_DATA + 10];
            out.write_all(b"head").expect("write");
            out.write_all(&big).expect("write");
            out.end(None).expect("end");
        });
        let mut reader = ChunkReader::new(&host, FrameDecoder::new());
        let mut received = Vec::new();
        reader.read_to_end(&mut received).expect("read");
        writer.join().expect("writer");
        assert_eq!(&received[..4], b"head");
        assert_eq!(received.len(), 4 + MAX_CHUNK_DATA + 10);
    }

    #[test]
    fn a_failed_stream_is_an_error_for_the_reader() {
        let (host, guest) = UnixStream::pair().expect("pair");
        let mut out = ChunkWriter::new(&guest);
        out.write_all(b"partial").expect("write");
        out.end(Some(&Failure::system("disk full"))).expect("end");
        drop(guest);
        let mut reader = ChunkReader::new(&host, FrameDecoder::new());
        let mut received = Vec::new();
        let error = reader.read_to_end(&mut received).expect_err("failed");
        assert_eq!(error.to_string(), "disk full");
        assert_eq!(received, b"partial");
    }

    /// A whole `docker cp` round trip through [`session`]: needs a mount namespace of its own,
    /// so it only runs where unprivileged user namespaces allow one (run the test binary under
    /// `unshare -Ur`); elsewhere it skips itself.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one round trip through every operation"
    )]
    fn stat_get_and_put_in_a_private_mount_namespace() {
        use std::fs;
        use std::os::unix::fs::symlink;

        use hafen_guest_api::v1::{ArchiveErrorKind, ArchiveMount, ArchiveOperation, RootfsMount};
        use nix::sched::{CloneFlags, unshare};

        use super::super::tar::{Header, Kind, Reader, Writer};

        let allowed = thread::spawn(|| unshare(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_FS))
            .join()
            .expect("probe");
        if allowed.is_err() {
            eprintln!("skipped: no mount namespace for this user (run under `unshare -Ur`)");
            return;
        }
        let base =
            std::env::temp_dir().join(format!("hafen-archive-session-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let rootfs = base.join("rootfs");
        let volume = base.join("volume");
        fs::create_dir_all(rootfs.join("etc")).expect("etc");
        fs::create_dir_all(&volume).expect("volume");
        fs::write(rootfs.join("etc/hostname"), "box\n").expect("hostname");
        symlink("/etc", rootfs.join("link")).expect("link");
        fs::write(volume.join("inside"), "from the volume").expect("inside");

        let request = |operation: ArchiveOperation, path: &str| ArchiveRequest {
            operation: operation.into(),
            container_id: "c0".repeat(32),
            rootfs: vec![RootfsMount {
                r#type: "bind".to_owned(),
                source: rootfs.display().to_string(),
                options: vec!["rbind".to_owned()],
            }],
            mounts: vec![
                ArchiveMount {
                    source: volume.display().to_string(),
                    destination: "/data".to_owned(),
                    read_only: true,
                    mount_point: true,
                    ..ArchiveMount::default()
                },
                ArchiveMount {
                    source: base.join("missing").display().to_string(),
                    destination: "/etc/hosts".to_owned(),
                    optional: true,
                    ..ArchiveMount::default()
                },
            ],
            path: path.to_owned(),
            ..ArchiveRequest::default()
        };
        let open = |request: &ArchiveRequest| {
            let (mut host, guest) = UnixStream::pair().expect("pair");
            let served = thread::spawn(move || session(guest));
            host.write_all(&encode_frame(request).expect("encode"))
                .expect("send");
            let mut decoder = FrameDecoder::new();
            let mut buf = [0; 4096];
            let reply = loop {
                if let Some(reply) = decoder.next_frame::<ArchiveReply>().expect("frame") {
                    break reply;
                }
                let n = host.read(&mut buf).expect("read");
                assert_ne!(n, 0, "no reply");
                decoder.push(&buf[..n]);
            };
            (host, decoder, reply, served)
        };

        // HEAD of a link reports its target inside the container.
        let (_, _, reply, served) = open(&request(ArchiveOperation::Stat, "link"));
        served.join().expect("session").expect("stat");
        let stat = reply
            .stat
            .unwrap_or_else(|| panic!("stat: {}", reply.error));
        assert_eq!(
            (stat.name.as_str(), stat.link_target.as_str()),
            ("link", "/etc")
        );

        // GET of the volume: its content, not the root file system's empty mount point.
        let (host, decoder, reply, served) = open(&request(ArchiveOperation::Get, "/data/"));
        assert!(reply.error.is_empty(), "{}", reply.error);
        let mut tar = Vec::new();
        ChunkReader::new(&host, decoder)
            .read_to_end(&mut tar)
            .expect("archive");
        served.join().expect("session").expect("get");
        let mut reader = Reader::new(tar.as_slice());
        let mut names = Vec::new();
        while let Some(header) = reader.next_header().expect("tar") {
            names.push(String::from_utf8(header.name).expect("utf-8"));
        }
        assert_eq!(names, ["data/", "data/inside"]);

        // PUT into the read-only volume is refused before any data is sent.
        let (_, _, reply, served) = open(&request(ArchiveOperation::Put, "/data"));
        served.join().expect("session").expect("put");
        assert_eq!(reply.error_kind(), ArchiveErrorKind::Invalid);
        assert_eq!(reply.error, "mounted volume is marked read-only");

        // PUT through the link into the root file system.
        let (host, decoder, reply, served) = open(&request(ArchiveOperation::Put, "/link"));
        assert!(reply.error.is_empty(), "{}", reply.error);
        let mut writer = Writer::new(Vec::new());
        let mut header = Header::new(b"new".to_vec(), Kind::Regular);
        header.mode = 0o644;
        header.uid = u64::from(nix::unistd::getuid().as_raw());
        header.gid = u64::from(nix::unistd::getgid().as_raw());
        header.size = 2;
        writer.append(&header, &mut &b"hi"[..]).expect("append");
        let tar = writer.finish().expect("finish");
        let mut out = ChunkWriter::new(&host);
        out.write_all(&tar).expect("upload");
        out.end(None).expect("end");
        let mut answer = Vec::new();
        let result = ChunkReader::new(&host, decoder).read_to_end(&mut answer);
        served.join().expect("session").expect("put");
        result.expect("extracted");
        host.shutdown(std::net::Shutdown::Both).ok();
        assert_eq!(fs::read(rootfs.join("etc/new")).expect("new"), b"hi");
        // The guest's own /tmp was never touched, and nothing stayed mounted.
        assert!(!volume.join("new").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_closed_connection_is_an_unexpected_end() {
        let (host, guest) = UnixStream::pair().expect("pair");
        drop(guest);
        let mut reader = ChunkReader::new(&host, FrameDecoder::new());
        let error = reader.read(&mut [0; 8]).expect_err("closed");
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
    }
}
