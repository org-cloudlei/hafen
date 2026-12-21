//! `docker cp` on containerd: the container's snapshot mounts (`snapshots.Mounts`) go with the
//! request to `hafen-init`'s archive port ([`Guest::connect_archive`]), which builds the
//! container's view and does the work. One connection per operation; the flow is described in
//! `hafen_guest_api`'s `archive.proto`.
//!
//! Archives stream in both directions in chunks of at most
//! [`MAX_CHUNK_DATA`](hafen_guest_api::archive::MAX_CHUNK_DATA) bytes; nothing holds more than
//! a few. Closing the connection cancels the operation in the guest.

use std::io;
use std::time::Duration;

use hafen_guest_api::archive::{self as protocol, MAX_CHUNK_DATA};
use hafen_guest_api::v1::{
    ArchiveChunk, ArchiveErrorKind, ArchiveMount, ArchiveOperation, ArchivePathStat, ArchiveReply,
    ArchiveRequest, RootfsMount,
};
use hafen_guest_api::{FrameDecoder, encode_frame};
use hyper::body::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;

use super::{ContainerdRuntime, Guest};
use crate::archive::{CopyError, Mount, PathStat, PutOptions, Target};
use crate::containers::runtime::RuntimeError;
use crate::images::Archive;

/// How long the guest may take to build the view and answer.
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);

/// Chunks buffered between the guest and the client.
const BUFFERED_CHUNKS: usize = 4;

/// Largest read from the guest at a time.
const READ_LEN: usize = 64 << 10;

impl<G: Guest> ContainerdRuntime<G> {
    pub(super) async fn archive_stat(&self, target: Target) -> Result<PathStat, CopyError> {
        let request = self
            .archive_request(ArchiveOperation::Stat, target, None)
            .await?;
        let stream = self
            .guest
            .connect_archive()
            .await
            .map_err(CopyError::Failed)?;
        let (_, reply) = start(stream, &request).await?;
        reply
            .stat
            .map(path_stat)
            .ok_or_else(|| CopyError::Failed("the guest sent no stat".to_owned()))
    }

    pub(super) async fn archive_get(
        &self,
        target: Target,
    ) -> Result<(PathStat, Archive), CopyError> {
        let request = self
            .archive_request(ArchiveOperation::Get, target, None)
            .await?;
        let stream = self
            .guest
            .connect_archive()
            .await
            .map_err(CopyError::Failed)?;
        let (connection, reply) = start(stream, &request).await?;
        let stat = reply
            .stat
            .map(path_stat)
            .ok_or_else(|| CopyError::Failed("the guest sent no stat".to_owned()))?;
        Ok((stat, receive(connection)))
    }

    pub(super) async fn archive_put(
        &self,
        target: Target,
        options: PutOptions,
        archive: Archive,
    ) -> Result<(), CopyError> {
        let request = self
            .archive_request(ArchiveOperation::Put, target, Some(options))
            .await?;
        let stream = self
            .guest
            .connect_archive()
            .await
            .map_err(CopyError::Failed)?;
        let (connection, _) = start(stream, &request).await?;
        send(connection, archive).await
    }

    async fn archive_request(
        &self,
        operation: ArchiveOperation,
        target: Target,
        options: Option<PutOptions>,
    ) -> Result<ArchiveRequest, CopyError> {
        let rootfs = self.mounts(&target.id).await.map_err(|error| match error {
            RuntimeError::NotFound(message) => CopyError::Failed(format!(
                "the container's root file system is missing in the guest: {message}"
            )),
            RuntimeError::Failed(message) => CopyError::Failed(message),
        })?;
        require_subpaths(&self.guest, &target.mounts).await?;
        let options = options.unwrap_or_default();
        Ok(ArchiveRequest {
            operation: operation.into(),
            container_id: target.id,
            rootfs: rootfs
                .into_iter()
                .map(|mount| RootfsMount {
                    r#type: mount.r#type,
                    source: mount.source,
                    options: mount.options,
                })
                .collect(),
            mounts: target
                .mounts
                .into_iter()
                .map(|mount| ArchiveMount {
                    source: mount.source,
                    destination: mount.destination,
                    read_only: mount.read_only,
                    non_recursive: !mount.recursive,
                    mount_point: mount.mount_point,
                    optional: mount.optional,
                    subpath: mount.subpath,
                })
                .collect(),
            path: target.path,
            readonly_rootfs: target.readonly_rootfs,
            no_overwrite_dir_non_dir: options.no_overwrite_dir_non_dir,
            copy_uid_gid: options.user.is_some(),
            user: options.user.unwrap_or_default(),
        })
    }
}

/// A connection to the guest's archive port after its reply.
pub(crate) struct Connection<S> {
    stream: S,
    decoder: FrameDecoder,
    buffer: Box<[u8]>,
}

impl<S: AsyncRead + Unpin> Connection<S> {
    /// The next `ArchiveChunk`; `None` if the guest closed the connection.
    async fn next_chunk(&mut self) -> io::Result<Option<ArchiveChunk>> {
        loop {
            if let Some(chunk) = self
                .decoder
                .next_frame::<ArchiveChunk>()
                .map_err(io::Error::other)?
            {
                return Ok(Some(chunk));
            }
            let n = self.stream.read(&mut self.buffer).await?;
            if n == 0 {
                return Ok(None);
            }
            self.decoder.push(&self.buffer[..n]);
        }
    }
}

/// Sends `request` on a new connection and reads the guest's `ArchiveReply`.
pub(crate) async fn start<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    request: &ArchiveRequest,
) -> Result<(Connection<S>, ArchiveReply), CopyError> {
    let frame = encode_frame(request).map_err(|error| CopyError::Failed(error.to_string()))?;
    let mut connection = Connection {
        stream: {
            stream
                .write_all(&frame)
                .await
                .map_err(|error| failed("cannot send the archive request", &error))?;
            stream
        },
        decoder: FrameDecoder::new(),
        buffer: vec![0; READ_LEN].into_boxed_slice(),
    };
    let reply = tokio::time::timeout(REPLY_TIMEOUT, async {
        loop {
            if let Some(reply) = connection
                .decoder
                .next_frame::<ArchiveReply>()
                .map_err(io::Error::other)?
            {
                return Ok(reply);
            }
            let n = connection.stream.read(&mut connection.buffer).await?;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }
            connection.decoder.push(&connection.buffer[..n]);
        }
    })
    .await
    .map_err(|_| CopyError::Failed("the guest did not answer the archive request in time".into()))?
    .map_err(|error: io::Error| failed("no answer to the archive request", &error))?;
    if !reply.error.is_empty() {
        return Err(copy_error(reply.error_kind(), reply.error));
    }
    Ok((connection, reply))
}

/// The archive the guest sends, chunk by chunk, on a task of its own: it ends when the guest's
/// last chunk arrives, carries the guest's error, and stops (closing the connection, which
/// cancels the guest's walk) when the receiver is dropped.
pub(crate) fn receive<S: AsyncRead + Unpin + Send + 'static>(
    mut connection: Connection<S>,
) -> Archive {
    let (sender, receiver) = mpsc::channel(BUFFERED_CHUNKS);
    tokio::spawn(async move {
        loop {
            let chunk = match connection.next_chunk().await {
                Ok(Some(chunk)) if !chunk.end => Ok(Bytes::from(chunk.data)),
                Ok(Some(chunk)) => {
                    if !chunk.error.is_empty() {
                        let _ = sender.send(Err(chunk.error)).await;
                    }
                    return;
                }
                Ok(None) => Err("the guest closed the archive before its end".to_owned()),
                Err(error) => Err(format!("cannot read the archive from the guest: {error}")),
            };
            let failed = chunk.is_err();
            if sender.send(chunk).await.is_err() || failed {
                return;
            }
        }
    });
    receiver
}

/// Sends `archive` to the guest and waits for its last chunk, the extraction's outcome. The
/// guest answers once it has read the end of the tar, maybe before the upload ends; the rest is
/// not sent then.
pub(crate) async fn send<S>(
    connection: Connection<S>,
    mut archive: Archive,
) -> Result<(), CopyError>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let Connection {
        stream,
        decoder,
        buffer,
    } = connection;
    let (read, mut write) = tokio::io::split(stream);
    let upload = tokio::spawn(async move {
        loop {
            let frame = match archive.recv().await {
                Some(Ok(data)) => {
                    for piece in data.chunks(MAX_CHUNK_DATA) {
                        let frame = encode_frame(&protocol::data(piece.to_vec()))
                            .map_err(io::Error::other)?;
                        write.write_all(&frame).await?;
                    }
                    continue;
                }
                Some(Err(error)) => protocol::failed(ArchiveErrorKind::System, error),
                None => protocol::end(),
            };
            let frame = encode_frame(&frame).map_err(io::Error::other)?;
            write.write_all(&frame).await?;
            return io::Result::Ok(());
        }
    });
    let mut reading = Connection {
        stream: read,
        decoder,
        buffer,
    };
    let outcome = loop {
        match reading.next_chunk().await {
            Ok(Some(chunk)) if chunk.end => break Ok(chunk),
            Ok(Some(_)) => {}
            Ok(None) => {
                break Err(CopyError::Failed(
                    "the guest closed the connection before the archive was extracted".to_owned(),
                ));
            }
            Err(error) => break Err(failed("cannot read the extraction's outcome", &error)),
        }
    };
    upload.abort();
    let chunk = outcome?;
    if chunk.error.is_empty() {
        Ok(())
    } else {
        Err(copy_error(chunk.error_kind(), chunk.error))
    }
}

fn failed(what: &str, error: &io::Error) -> CopyError {
    CopyError::Failed(format!("{what}: {error}"))
}

/// The guest's error as Docker reports it.
fn copy_error(kind: ArchiveErrorKind, message: String) -> CopyError {
    match kind {
        ArchiveErrorKind::NotFound => CopyError::NotFound(message),
        ArchiveErrorKind::Invalid => CopyError::InvalidParameter(message),
        ArchiveErrorKind::System | ArchiveErrorKind::Unspecified => CopyError::Failed(message),
    }
}

fn path_stat(stat: ArchivePathStat) -> PathStat {
    PathStat {
        name: stat.name,
        size: stat.size,
        mode: stat.mode,
        mtime: PathStat::time(stat.mtime_seconds, stat.mtime_nanos),
        link_target: stat.link_target,
    }
}

/// A guest older than volume subpaths ignores `ArchiveMount.subpath` and would show (and
/// write to) the whole volume: with a subpath among `mounts`, the guest must confirm it resolves
/// them, or the copy is refused.
async fn require_subpaths(guest: &impl Guest, mounts: &[Mount]) -> Result<(), CopyError> {
    if mounts.iter().any(|mount| !mount.subpath.is_empty()) {
        guest.check_subpaths().await.map_err(CopyError::Failed)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::io::{DuplexStream, duplex};

    use super::*;

    /// A guest that answers only the subpath capability check.
    struct Subpaths(Result<(), String>);

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the fake guest answers at once"
    )]
    impl Guest for Subpaths {
        async fn read_rootfs_files(
            &self,
            _: Vec<hafen_containerd::types::Mount>,
            _: Vec<String>,
        ) -> Result<Vec<Option<Vec<u8>>>, String> {
            unreachable!("not read")
        }

        async fn connect_stdio(&self) -> Result<tokio::net::UnixStream, String> {
            unreachable!("not connected")
        }

        async fn copy_up(
            &self,
            _: Vec<hafen_containerd::types::Mount>,
            _: String,
            _: String,
        ) -> Result<bool, String> {
            unreachable!("not copied")
        }

        async fn make_workdir(
            &self,
            _: Vec<hafen_containerd::types::Mount>,
            _: String,
        ) -> Result<super::super::Workdir, String> {
            unreachable!("not made")
        }

        async fn check_subpaths(&self) -> Result<(), String> {
            self.0.clone()
        }
    }

    /// `docker cp` with a volume subpath never falls back to the whole volume: a guest that
    /// cannot confirm it resolves subpaths gets no request, for reading and writing alike.
    #[tokio::test]
    async fn subpaths_need_a_guest_that_resolves_them() {
        let mount = |subpath: &str| Mount {
            source: "/var/lib/v/1/fs".to_owned(),
            destination: "/data".to_owned(),
            read_only: false,
            recursive: true,
            mount_point: true,
            optional: false,
            subpath: subpath.to_owned(),
        };
        let old = Subpaths(Err("the guest is older than volume subpaths".to_owned()));
        assert_eq!(require_subpaths(&old, &[mount("")]).await, Ok(()));
        assert_eq!(
            require_subpaths(&old, &[mount(""), mount("conf")]).await,
            Err(CopyError::Failed(
                "the guest is older than volume subpaths".to_owned()
            ))
        );
        let current = Subpaths(Ok(()));
        assert_eq!(require_subpaths(&current, &[mount("conf")]).await, Ok(()));
    }

    /// The guest side of a connection: reads frames of `M` from `stream`.
    async fn read_frame<M: prost::Message + Default>(
        stream: &mut DuplexStream,
        decoder: &mut FrameDecoder,
    ) -> Option<M> {
        let mut buf = [0; 4096];
        loop {
            if let Some(message) = decoder.next_frame::<M>().expect("frame") {
                return Some(message);
            }
            let n = stream.read(&mut buf).await.expect("read");
            if n == 0 {
                return None;
            }
            decoder.push(&buf[..n]);
        }
    }

    async fn write_frame(stream: &mut DuplexStream, message: &impl prost::Message) {
        stream
            .write_all(&encode_frame(message).expect("encode"))
            .await
            .expect("write");
    }

    fn request(operation: ArchiveOperation) -> ArchiveRequest {
        ArchiveRequest {
            operation: operation.into(),
            container_id: "ab".repeat(32),
            path: "/etc".to_owned(),
            ..ArchiveRequest::default()
        }
    }

    #[tokio::test]
    async fn guest_errors_keep_their_kind() {
        let (host, mut guest) = duplex(1 << 20);
        let guest_side = tokio::spawn(async move {
            let mut decoder = FrameDecoder::new();
            let request: ArchiveRequest = read_frame(&mut guest, &mut decoder).await.expect("req");
            assert_eq!(request.path, "/etc");
            write_frame(
                &mut guest,
                &ArchiveReply {
                    error_kind: ArchiveErrorKind::NotFound.into(),
                    error: "lstat /etc: no such file or directory".to_owned(),
                    stat: None,
                },
            )
            .await;
        });
        let error = start(host, &request(ArchiveOperation::Stat))
            .await
            .err()
            .expect("an error");
        assert_eq!(
            error,
            CopyError::NotFound("lstat /etc: no such file or directory".to_owned())
        );
        guest_side.await.expect("guest");
    }

    #[tokio::test]
    async fn archives_stream_from_the_guest_and_carry_its_error() {
        let (host, mut guest) = duplex(1 << 20);
        tokio::spawn(async move {
            let mut decoder = FrameDecoder::new();
            let _: ArchiveRequest = read_frame(&mut guest, &mut decoder).await.expect("req");
            write_frame(
                &mut guest,
                &ArchiveReply {
                    stat: Some(ArchivePathStat {
                        name: "etc".to_owned(),
                        mode: 0o040_755,
                        ..ArchivePathStat::default()
                    }),
                    ..ArchiveReply::default()
                },
            )
            .await;
            write_frame(&mut guest, &protocol::data(b"tar ".to_vec())).await;
            write_frame(&mut guest, &protocol::data(b"bytes".to_vec())).await;
            write_frame(
                &mut guest,
                &protocol::failed(ArchiveErrorKind::System, "disk gone".to_owned()),
            )
            .await;
        });
        let (connection, reply) = start(host, &request(ArchiveOperation::Get))
            .await
            .expect("ok");
        assert_eq!(path_stat(reply.stat.expect("stat")).mode, 0o040_755);
        let mut archive = receive(connection);
        assert_eq!(archive.recv().await, Some(Ok(Bytes::from_static(b"tar "))));
        assert_eq!(archive.recv().await, Some(Ok(Bytes::from_static(b"bytes"))));
        assert_eq!(archive.recv().await, Some(Err("disk gone".to_owned())));
        assert_eq!(archive.recv().await, None);
    }

    #[tokio::test]
    async fn uploads_stream_to_the_guest_until_its_answer() {
        let (host, mut guest) = duplex(1 << 20);
        let guest_side = tokio::spawn(async move {
            let mut decoder = FrameDecoder::new();
            let _: ArchiveRequest = read_frame(&mut guest, &mut decoder).await.expect("req");
            write_frame(&mut guest, &ArchiveReply::default()).await;
            let mut received = Vec::new();
            loop {
                let chunk: ArchiveChunk =
                    read_frame(&mut guest, &mut decoder).await.expect("chunk");
                assert!(chunk.data.len() <= MAX_CHUNK_DATA);
                if chunk.end {
                    break;
                }
                received.extend_from_slice(&chunk.data);
            }
            write_frame(
                &mut guest,
                &protocol::failed(
                    ArchiveErrorKind::Invalid,
                    "extraction point is not a directory".to_owned(),
                ),
            )
            .await;
            received
        });
        let (connection, _) = start(host, &request(ArchiveOperation::Put))
            .await
            .expect("ok");
        let (sender, archive) = mpsc::channel(4);
        let big = Bytes::from(vec![7u8; MAX_CHUNK_DATA + 1]);
        let feeder = tokio::spawn({
            let big = big.clone();
            async move {
                sender
                    .send(Ok(Bytes::from_static(b"head")))
                    .await
                    .expect("send");
                sender.send(Ok(big)).await.expect("send");
            }
        });
        let outcome = send(connection, archive).await;
        assert_eq!(
            outcome,
            Err(CopyError::InvalidParameter(
                "extraction point is not a directory".to_owned()
            ))
        );
        feeder.await.expect("feeder");
        let received = guest_side.await.expect("guest");
        assert_eq!(received.len(), 4 + big.len());
    }
}
