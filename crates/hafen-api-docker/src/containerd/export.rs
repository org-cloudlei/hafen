//! `docker export` on the guest: the container's snapshot mounts go to `hafen-init`'s
//! `EXPORT_PORT` (`ExportOpen`), which mounts them read-only and streams the tar archive back in
//! `ExportChunk` frames (`control.proto`).
//!
//! The archive flows through a bounded channel ([`EXPORT_BUFFER`] chunks of at most
//! [`EXPORT_CHUNK_LEN`] bytes): the relay reads the next frame only once the receiver took the
//! previous chunk, so a slow client slows the guest's walk down instead of filling memory. When
//! the receiver is dropped (the client went away), the relay drops the connection; the guest's
//! next write fails, it stops and unmounts the root file system.

use std::time::Duration;

use hafen_containerd::types::Mount;
use hafen_guest_api::v1::{ExportChunk, ExportOpen, ExportReady, RootfsMount, export_chunk};
use hafen_guest_api::{EXPORT_CHUNK_LEN, FrameDecoder, HEADER_LEN, MAX_FRAME_LEN, encode_frame};
use hyper::body::Bytes;
use prost::Message as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;

use crate::containers::runtime::{Export, RuntimeError};

/// Chunks between the guest connection and the client: at most this many times
/// [`EXPORT_CHUNK_LEN`] bytes wait in memory.
pub const EXPORT_BUFFER: usize = 4;

/// How long the guest may take to mount the root file system and answer `ExportOpen`.
const READY_TIMEOUT: Duration = Duration::from_secs(60);

fn guest_failed(error: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::Failed(format!("the guest's export failed: {error}"))
}

/// The control protocol's form of containerd's mounts.
#[must_use]
pub fn rootfs_mounts(mounts: Vec<Mount>) -> Vec<RootfsMount> {
    mounts
        .into_iter()
        .map(|mount| RootfsMount {
            r#type: mount.r#type,
            source: mount.source,
            options: mount.options,
        })
        .collect()
}

/// Asks the guest on `stream` (a new `EXPORT_PORT` connection) to export the root file system
/// that `mounts` make up. Returns once the guest has mounted it; the archive then arrives on
/// the returned channel.
pub async fn open<S>(mut stream: S, mounts: Vec<RootfsMount>) -> Result<Export, RuntimeError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let frame = encode_frame(&ExportOpen { mounts }).map_err(guest_failed)?;
    stream.write_all(&frame).await.map_err(guest_failed)?;
    let ready = tokio::time::timeout(READY_TIMEOUT, read_ready(&mut stream))
        .await
        .map_err(|_| guest_failed("no answer"))??;
    if !ready.error.is_empty() {
        return Err(RuntimeError::Failed(ready.error));
    }
    let (sender, receiver) = mpsc::channel(EXPORT_BUFFER);
    tokio::spawn(relay(stream, sender));
    Ok(receiver)
}

/// Reads exactly the `ExportReady` frame: the chunks behind it are left to [`relay`].
async fn read_ready<S: AsyncRead + Unpin>(stream: &mut S) -> Result<ExportReady, RuntimeError> {
    let mut header = [0; HEADER_LEN];
    stream.read_exact(&mut header).await.map_err(guest_failed)?;
    let len = usize::try_from(u32::from_be_bytes(header)).unwrap_or(usize::MAX);
    if len > MAX_FRAME_LEN {
        return Err(guest_failed(format!("a {len}-byte frame")));
    }
    let mut payload = vec![0; len];
    stream
        .read_exact(&mut payload)
        .await
        .map_err(guest_failed)?;
    ExportReady::decode(payload.as_slice()).map_err(guest_failed)
}

/// Passes the archive's chunks from the guest to `sender` until the guest's end frame, an error,
/// or the receiver's end.
async fn relay<S: AsyncRead + Unpin>(
    mut stream: S,
    sender: mpsc::Sender<Result<Bytes, RuntimeError>>,
) {
    let mut decoder = FrameDecoder::new();
    let mut buf = vec![0; EXPORT_CHUNK_LEN];
    loop {
        loop {
            let chunk = match decoder.next_frame::<ExportChunk>() {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(error) => {
                    let _ = sender.send(Err(guest_failed(error))).await;
                    return;
                }
            };
            match chunk.kind {
                Some(export_chunk::Kind::Data(data)) => {
                    if sender.send(Ok(Bytes::from(data))).await.is_err() {
                        tracing::debug!("export receiver gone; closing the guest connection");
                        return;
                    }
                }
                Some(export_chunk::Kind::End(end)) => {
                    if !end.error.is_empty() {
                        let _ = sender.send(Err(guest_failed(end.error))).await;
                    }
                    return;
                }
                None => {}
            }
        }
        let read = tokio::select! {
            read = stream.read(&mut buf) => read,
            () = sender.closed() => return,
        };
        match read {
            Ok(0) => {
                let _ = sender
                    .send(Err(guest_failed("the archive ended early")))
                    .await;
                return;
            }
            Ok(n) => decoder.push(&buf[..n]),
            Err(error) => {
                let _ = sender.send(Err(guest_failed(error))).await;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use hafen_guest_api::v1::ExportEnd;
    use tokio::io::{DuplexStream, duplex};

    use super::*;

    fn frame<M: prost::Message>(message: &M) -> Vec<u8> {
        encode_frame(message).expect("frame")
    }

    fn data(bytes: &[u8]) -> Vec<u8> {
        frame(&ExportChunk {
            kind: Some(export_chunk::Kind::Data(bytes.to_vec())),
        })
    }

    fn end(error: &str) -> Vec<u8> {
        frame(&ExportChunk {
            kind: Some(export_chunk::Kind::End(ExportEnd {
                error: error.to_owned(),
            })),
        })
    }

    fn mounts() -> Vec<RootfsMount> {
        vec![RootfsMount {
            r#type: "overlay".to_owned(),
            source: "overlay".to_owned(),
            options: vec!["lowerdir=/a:/b".to_owned()],
        }]
    }

    /// Reads the `ExportOpen` the host sent.
    async fn opened(guest: &mut DuplexStream) -> ExportOpen {
        let mut header = [0; HEADER_LEN];
        guest.read_exact(&mut header).await.expect("header");
        let mut payload = vec![0; u32::from_be_bytes(header) as usize];
        guest.read_exact(&mut payload).await.expect("payload");
        ExportOpen::decode(payload.as_slice()).expect("ExportOpen")
    }

    async fn collect(mut export: Export) -> (Vec<u8>, Option<RuntimeError>) {
        let mut bytes = Vec::new();
        while let Some(chunk) = export.recv().await {
            match chunk {
                Ok(chunk) => bytes.extend_from_slice(&chunk),
                Err(error) => return (bytes, Some(error)),
            }
        }
        (bytes, None)
    }

    #[tokio::test]
    async fn streams_the_chunks_in_order_until_the_end_frame() {
        let (host, mut guest) = duplex(1 << 16);
        let guest = tokio::spawn(async move {
            assert_eq!(opened(&mut guest).await.mounts, mounts());
            let mut out = frame(&ExportReady::default());
            out.extend(data(b"abc"));
            out.extend(data(b"def"));
            out.extend(end(""));
            // Anything after the end frame is ignored.
            out.extend(data(b"zzz"));
            guest.write_all(&out).await.expect("write");
            guest
        });
        let export = open(host, mounts()).await.expect("ready");
        assert_eq!(collect(export).await, (b"abcdef".to_vec(), None));
        drop(guest.await.expect("guest"));
    }

    #[tokio::test]
    async fn a_refusal_fails_the_open() {
        let (host, mut guest) = duplex(1 << 16);
        tokio::spawn(async move {
            opened(&mut guest).await;
            let ready = ExportReady {
                error: "cannot mount the root file system".to_owned(),
            };
            guest.write_all(&frame(&ready)).await.expect("write");
        });
        let error = open(host, mounts()).await.expect_err("refused");
        assert_eq!(
            error,
            RuntimeError::Failed("cannot mount the root file system".to_owned())
        );
    }

    #[tokio::test]
    async fn a_broken_archive_ends_with_an_error() {
        for (tail, expected) in [
            (end("cannot read /usr"), "cannot read /usr"),
            (Vec::new(), "ended early"),
            (vec![0xff; 4], "exceeds the limit"),
        ] {
            let (host, mut guest) = duplex(1 << 16);
            tokio::spawn(async move {
                opened(&mut guest).await;
                let mut out = frame(&ExportReady::default());
                out.extend(data(b"partial"));
                out.extend(tail);
                guest.write_all(&out).await.expect("write");
            });
            let export = open(host, mounts()).await.expect("ready");
            let (bytes, error) = collect(export).await;
            assert_eq!(bytes, b"partial");
            let error = error.expect("an error chunk").to_string();
            assert!(error.contains(expected), "{error} (expected {expected})");
        }
    }

    #[tokio::test]
    async fn dropping_the_receiver_closes_the_guest_connection() {
        let (host, mut guest) = duplex(1 << 10);
        let guest = tokio::spawn(async move {
            opened(&mut guest).await;
            guest
                .write_all(&frame(&ExportReady::default()))
                .await
                .expect("ready");
            // Writes until the host side is gone; the relay must not keep reading forever.
            let chunk = data(&[7; 4096]);
            let mut sent = 0usize;
            while guest.write_all(&chunk).await.is_ok() {
                sent += 1;
                assert!(
                    sent < 10_000,
                    "the host keeps reading after the receiver is gone"
                );
            }
            sent
        });
        let mut export = open(host, mounts()).await.expect("ready");
        let first = export.recv().await.expect("a chunk").expect("data");
        assert_eq!(first.len(), 4096);
        drop(export);
        let sent = tokio::time::timeout(Duration::from_secs(10), guest)
            .await
            .expect("the guest's writes fail once the host lets go")
            .expect("guest");
        // Bounded: what the channel and the pipe hold, not the whole archive.
        assert!(sent < EXPORT_BUFFER + 16, "{sent} chunks written");
    }

    #[tokio::test]
    async fn a_slow_receiver_holds_the_guest_back() {
        let (host, mut guest) = duplex(1 << 10);
        let (written, mut progress) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            opened(&mut guest).await;
            guest
                .write_all(&frame(&ExportReady::default()))
                .await
                .expect("ready");
            let chunk = data(&[1; 4096]);
            for i in 0..100 {
                if guest.write_all(&chunk).await.is_err() {
                    return;
                }
                let _ = written.send(i);
            }
            let _ = guest.write_all(&end("")).await;
        });
        let mut export = open(host, mounts()).await.expect("ready");
        // Nobody reads: the guest gets only as far as the buffers allow.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut before = 0;
        while progress.try_recv().is_ok() {
            before += 1;
        }
        assert!(before < 20, "{before} chunks written without a reader");
        let mut total = 0;
        while let Some(chunk) = export.recv().await {
            total += chunk.expect("data").len();
        }
        assert_eq!(total, 100 * 4096);
    }
}
