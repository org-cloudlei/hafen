//! The layer of an imported tarball, as Moby's containerd image store stores it: gzip and zstd
//! input is kept as it is; plain, xz and bzip2 input is (decompressed and) compressed with gzip.
//!
//! Only what the guest cannot do runs on the host: containerd's differ applies gzip, zstd and
//! plain tar layers and computes the digests ([`super`]), but knows neither xz nor bzip2.
//! Everything streams: the transcoding runs on a blocking thread between two bounded channels,
//! so memory stays at a few chunks plus the decoder's window, whatever the tarball's size.

use std::io::{self, Read, Write};

use hyper::body::Bytes;
use tokio::sync::mpsc;

use crate::images::{Archive, ImageError};

/// Media types of the stored layer.
pub const GZIP_LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
pub const ZSTD_LAYER: &str = "application/vnd.oci.image.layer.v1.tar+zstd";

/// Size of the chunks the transcoder hands on (and the content upload sends).
const CHUNK: usize = 256 << 10;

/// Chunks buffered between the stages.
const BUFFERED_CHUNKS: usize = 4;

/// Bytes read before the compression is decided (the longest magic is xz's six bytes).
const MAGIC_LEN: usize = 6;

/// Most memory an xz stream may need (its dictionary): `xz -9` needs 65 MiB, so this admits
/// every preset but refuses a stream whose header asks for more.
const XZ_MEMORY_LIMIT_KIB: u32 = 128 << 10;

/// gzip level: Moby compresses with Go's default (6).
const GZIP_LEVEL: u32 = 6;

/// The compression of a tarball, from its first bytes (Moby's `compression.Detect`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Zstd,
    Xz,
    Bzip2,
}

impl Compression {
    /// Decides from the first bytes; anything unknown is taken as a plain tar.
    #[must_use]
    pub fn detect(head: &[u8]) -> Self {
        if head.starts_with(&[0x1f, 0x8b, 0x08]) {
            Self::Gzip
        } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) || is_zstd_skippable(head) {
            Self::Zstd
        } else if head.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0x00]) {
            Self::Xz
        } else if head.starts_with(b"BZh") {
            Self::Bzip2
        } else {
            Self::None
        }
    }
}

/// A zstd skippable frame (magic `0x184D2A50`–`0x184D2A5F`, little-endian).
fn is_zstd_skippable(head: &[u8]) -> bool {
    head.len() >= 4 && head[0] & 0xf0 == 0x50 && head[1..4] == [0x2a, 0x4d, 0x18]
}

/// The layer of `archive` and its media type. Fails before the first byte is stored if the
/// archive is empty or its upload broke off at once.
pub async fn layer(mut archive: Archive) -> Result<(&'static str, Archive), ImageError> {
    let mut head = Vec::new();
    while head.len() < MAGIC_LEN {
        match archive.recv().await {
            Some(Ok(chunk)) => head.extend_from_slice(&chunk),
            Some(Err(error)) => return Err(ImageError::InvalidArgument(error)),
            None => break,
        }
    }
    if head.is_empty() {
        return Err(ImageError::InvalidArgument(
            "the archive to import is empty".into(),
        ));
    }
    let compression = Compression::detect(&head);
    tracing::debug!(?compression, "importing a root file system tarball");
    let (sender, receiver) = mpsc::channel(BUFFERED_CHUNKS);
    let media_type = match compression {
        Compression::Gzip | Compression::Zstd => {
            tokio::spawn(rechunk(Bytes::from(head), archive, sender));
            if compression == Compression::Gzip {
                GZIP_LAYER
            } else {
                ZSTD_LAYER
            }
        }
        Compression::None | Compression::Xz | Compression::Bzip2 => {
            tokio::task::spawn_blocking(move || {
                let input = ChannelReader {
                    current: Bytes::from(head),
                    chunks: archive,
                };
                let mut output = ChannelWriter {
                    buffer: Vec::with_capacity(CHUNK),
                    chunks: sender.clone(),
                };
                if let Err(error) = transcode(compression, input, &mut output) {
                    // The consumer is gone if this fails too; nothing else to tell.
                    let _ = sender.blocking_send(Err(error.to_string()));
                }
            });
            GZIP_LAYER
        }
    };
    Ok((media_type, receiver))
}

/// `archive` decompressed, as Moby's `compression.DecompressStream` reads a tar for
/// `archive.Untar` (`docker cp` into a container): plain input as it is, gzip, bzip2 and xz
/// decoded on a blocking thread. zstd, which Moby also reads, is refused: no decoder here.
/// An empty archive stays empty.
pub async fn decompressed(mut archive: Archive) -> Result<Archive, String> {
    let mut head = Vec::new();
    while head.len() < MAGIC_LEN {
        match archive.recv().await {
            Some(Ok(chunk)) => head.extend_from_slice(&chunk),
            Some(Err(error)) => return Err(error),
            None => break,
        }
    }
    let compression = Compression::detect(&head);
    let (sender, receiver) = mpsc::channel(BUFFERED_CHUNKS);
    match compression {
        Compression::None => {
            tokio::spawn(rechunk(Bytes::from(head), archive, sender));
        }
        Compression::Zstd => {
            return Err(
                "zstd-compressed archives are not supported; send a plain, gzip, bzip2 \
                        or xz tar"
                    .to_owned(),
            );
        }
        Compression::Gzip | Compression::Xz | Compression::Bzip2 => {
            tracing::debug!(?compression, "decompressing an uploaded archive");
            tokio::task::spawn_blocking(move || {
                let input = ChannelReader {
                    current: Bytes::from(head),
                    chunks: archive,
                };
                let mut output = ChannelWriter {
                    buffer: Vec::with_capacity(CHUNK),
                    chunks: sender.clone(),
                };
                let result =
                    decompress(compression, input, &mut output).and_then(|()| output.flush());
                if let Err(error) = result {
                    // The consumer is gone if this fails too; nothing else to tell.
                    let _ = sender.blocking_send(Err(error.to_string()));
                }
            });
        }
    }
    Ok(receiver)
}

/// Decodes `input` (gzip, xz or bzip2) into `output`.
fn decompress(
    compression: Compression,
    input: impl Read,
    mut output: impl Write,
) -> io::Result<()> {
    match compression {
        Compression::Gzip => {
            let mut decoder = flate2::read::MultiGzDecoder::new(input);
            io::copy(&mut decoder, &mut output)
                .map_err(|error| io::Error::other(format!("invalid gzip data: {error}")))?;
        }
        Compression::Xz => {
            let mut decoder = lzma_rust2::XzReader::new_mem_limit(input, true, XZ_MEMORY_LIMIT_KIB);
            io::copy(&mut decoder, &mut output)
                .map_err(|error| io::Error::other(format!("invalid xz data: {error}")))?;
        }
        Compression::Bzip2 => {
            let mut decoder = bzip2_rs::DecoderReader::new(input);
            io::copy(&mut decoder, &mut output)
                .map_err(|error| io::Error::other(format!("invalid bzip2 data: {error}")))?;
        }
        Compression::None | Compression::Zstd => {
            let mut input = input;
            io::copy(&mut input, &mut output)?;
        }
    }
    Ok(())
}

/// Forwards `head` and `archive` in chunks of at least [`CHUNK`] bytes (fewer, larger messages
/// to containerd than the request body's frames).
async fn rechunk(head: Bytes, mut archive: Archive, sender: mpsc::Sender<Result<Bytes, String>>) {
    let mut buffer = head.to_vec();
    loop {
        match archive.recv().await {
            Some(Ok(chunk)) => {
                buffer.extend_from_slice(&chunk);
                if buffer.len() < CHUNK {
                    continue;
                }
                let full = std::mem::replace(&mut buffer, Vec::with_capacity(CHUNK));
                if sender.send(Ok(Bytes::from(full))).await.is_err() {
                    return;
                }
            }
            Some(Err(error)) => {
                let _ = sender.send(Err(error)).await;
                return;
            }
            None => break,
        }
    }
    if !buffer.is_empty() {
        let _ = sender.send(Ok(Bytes::from(buffer))).await;
    }
}

/// Decompresses `input` (xz, bzip2 or plain) and writes it gzip-compressed to `output`.
fn transcode(compression: Compression, input: impl Read, output: impl Write) -> io::Result<()> {
    let mut encoder = flate2::write::GzEncoder::new(output, flate2::Compression::new(GZIP_LEVEL));
    match compression {
        Compression::Xz => {
            let mut decoder = lzma_rust2::XzReader::new_mem_limit(input, true, XZ_MEMORY_LIMIT_KIB);
            io::copy(&mut decoder, &mut encoder)
                .map_err(|error| io::Error::other(format!("invalid xz data: {error}")))?;
        }
        Compression::Bzip2 => {
            let mut decoder = bzip2_rs::DecoderReader::new(input);
            io::copy(&mut decoder, &mut encoder)
                .map_err(|error| io::Error::other(format!("invalid bzip2 data: {error}")))?;
        }
        Compression::None | Compression::Gzip | Compression::Zstd => {
            let mut input = input;
            io::copy(&mut input, &mut encoder)?;
        }
    }
    encoder.finish()?.flush()
}

/// Reads the chunks of an [`Archive`] on a blocking thread.
struct ChannelReader {
    current: Bytes,
    chunks: Archive,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.current.is_empty() {
            match self.chunks.blocking_recv() {
                Some(Ok(chunk)) => self.current = chunk,
                Some(Err(error)) => return Err(io::Error::other(error)),
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.current.len());
        buf[..n].copy_from_slice(&self.current.split_to(n));
        Ok(n)
    }
}

/// Writes [`CHUNK`]-sized chunks into a channel from a blocking thread.
struct ChannelWriter {
    buffer: Vec<u8>,
    chunks: mpsc::Sender<Result<Bytes, String>>,
}

impl ChannelWriter {
    fn send(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buffer, Vec::with_capacity(CHUNK));
        self.chunks
            .blocking_send(Ok(Bytes::from(chunk)))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the import stopped"))
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(CHUNK - self.buffer.len());
        self.buffer.extend_from_slice(&buf[..n]);
        if self.buffer.len() == CHUNK {
            self.send()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `hafen import\n` compressed with xz (CRC64 check) and bzip2 (Python's `lzma`, `bz2`).
    const XZ: &[u8] = &[
        0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x04, 0xe6, 0xd6, 0xb4, 0x46, 0x02, 0x00, 0x21,
        0x01, 0x16, 0x00, 0x00, 0x00, 0x74, 0x2f, 0xe5, 0xa3, 0x01, 0x00, 0x0c, 0x68, 0x61, 0x66,
        0x65, 0x6e, 0x20, 0x69, 0x6d, 0x70, 0x6f, 0x72, 0x74, 0x0a, 0x00, 0x00, 0x00, 0x00, 0x86,
        0x53, 0x2b, 0xd2, 0x50, 0xef, 0xc2, 0x08, 0x00, 0x01, 0x25, 0x0d, 0x71, 0x19, 0xc4, 0xb6,
        0x1f, 0xb6, 0xf3, 0x7d, 0x01, 0x00, 0x00, 0x00, 0x00, 0x04, 0x59, 0x5a,
    ];
    const BZIP2: &[u8] = &[
        0x42, 0x5a, 0x68, 0x39, 0x31, 0x41, 0x59, 0x26, 0x53, 0x59, 0xd5, 0xdb, 0x66, 0x93, 0x00,
        0x00, 0x02, 0xd1, 0x80, 0x00, 0x10, 0x40, 0x00, 0x23, 0x63, 0xd4, 0x00, 0x20, 0x00, 0x22,
        0x00, 0x34, 0x02, 0x01, 0xa0, 0x0e, 0xba, 0xa9, 0x89, 0x03, 0x73, 0x7b, 0xc5, 0xdc, 0x91,
        0x4e, 0x14, 0x24, 0x35, 0x76, 0xd9, 0xa4, 0xc0,
    ];
    const TEXT: &[u8] = b"hafen import\n";

    #[test]
    fn detects_moby_s_compressions() {
        assert_eq!(
            Compression::detect(&[0x1f, 0x8b, 0x08, 0]),
            Compression::Gzip
        );
        assert_eq!(
            Compression::detect(&[0x28, 0xb5, 0x2f, 0xfd]),
            Compression::Zstd
        );
        assert_eq!(
            Compression::detect(&[0x5e, 0x2a, 0x4d, 0x18]),
            Compression::Zstd
        );
        assert_eq!(Compression::detect(XZ), Compression::Xz);
        assert_eq!(Compression::detect(BZIP2), Compression::Bzip2);
        assert_eq!(Compression::detect(b"etc/\0\0"), Compression::None);
        assert_eq!(Compression::detect(&[0x1f]), Compression::None);
    }

    fn archive(chunks: Vec<Result<&'static [u8], &'static str>>) -> Archive {
        let (sender, receiver) = mpsc::channel(chunks.len().max(1));
        for chunk in chunks {
            sender
                .try_send(
                    chunk
                        .map(Bytes::from_static)
                        .map_err(std::borrow::ToOwned::to_owned),
                )
                .expect("room");
        }
        receiver
    }

    async fn collect(mut layer: Archive) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        while let Some(chunk) = layer.recv().await {
            bytes.extend_from_slice(&chunk?);
        }
        Ok(bytes)
    }

    fn gunzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Read as _;
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(bytes)
            .read_to_end(&mut out)
            .expect("valid gzip");
        out
    }

    #[tokio::test]
    async fn uploads_are_decompressed() {
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(TEXT).expect("gzip");
        let gzip = gzip.finish().expect("gzip");
        let leaked: &'static [u8] = Box::leak(gzip.into_boxed_slice());
        for input in [TEXT, XZ, BZIP2, leaked] {
            let output = decompressed(archive(vec![Ok(&input[..3]), Ok(&input[3..])]))
                .await
                .expect("decompress");
            assert_eq!(collect(output).await.expect("data"), TEXT);
        }
        let empty = decompressed(archive(vec![])).await.expect("empty");
        assert_eq!(collect(empty).await.expect("data"), b"");
        let zstd = decompressed(archive(vec![Ok(&[0x28, 0xb5, 0x2f, 0xfd, 0, 0])])).await;
        assert!(zstd.is_err_and(|error| error.starts_with("zstd")));
        let broken = decompressed(archive(vec![Ok(&[0x1f, 0x8b, 0x08, 0, 1, 2, 3])]))
            .await
            .expect("started");
        assert!(collect(broken).await.is_err());
    }

    #[tokio::test]
    async fn plain_xz_and_bzip2_become_gzip() {
        for input in [TEXT, XZ, BZIP2] {
            // Split in the middle of the magic, as a request body may be.
            let (a, b) = input.split_at(2);
            let (media_type, stored) = layer(archive(vec![Ok(a), Ok(b)])).await.expect("starts");
            assert_eq!(media_type, GZIP_LAYER);
            let stored = collect(stored).await.expect("transcoded");
            assert_eq!(gunzip(&stored), TEXT);
        }
    }

    #[tokio::test]
    async fn gzip_and_zstd_are_kept() {
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(TEXT).expect("compress");
        let gzip: &'static [u8] = Vec::leak(gzip.finish().expect("compress"));
        let (media_type, stored) = layer(archive(vec![Ok(&gzip[..1]), Ok(&gzip[1..])]))
            .await
            .expect("starts");
        assert_eq!(media_type, GZIP_LAYER);
        assert_eq!(collect(stored).await.expect("kept"), gzip);

        let zstd: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x01, 0x02];
        let (media_type, stored) = layer(archive(vec![Ok(zstd)])).await.expect("starts");
        assert_eq!(media_type, ZSTD_LAYER);
        assert_eq!(collect(stored).await.expect("kept"), zstd);
    }

    #[tokio::test]
    async fn broken_input_fails() {
        assert!(matches!(
            layer(archive(Vec::new())).await,
            Err(ImageError::InvalidArgument(m)) if m.contains("empty")
        ));
        assert!(matches!(
            layer(archive(vec![Err("connection reset")])).await,
            Err(ImageError::InvalidArgument(m)) if m == "connection reset"
        ));
        let (_, stream) = layer(archive(vec![Ok(&XZ[..20])])).await.expect("starts");
        let error = collect(stream).await.expect_err("truncated xz");
        assert!(error.contains("xz"), "{error}");
        let (_, stream) = layer(archive(vec![Ok(TEXT), Err("upload broke off")]))
            .await
            .expect("starts");
        let error = collect(stream).await.expect_err("broken upload");
        assert!(error.contains("upload broke off"), "{error}");
    }

    #[tokio::test]
    async fn large_input_streams_in_chunks() {
        let big: &'static [u8] = Vec::leak(vec![b'x'; 3 * CHUNK + 17]);
        let (_, mut stream) = layer(archive(vec![Ok(big)])).await.expect("starts");
        let mut stored = Vec::new();
        while let Some(chunk) = stream.recv().await {
            let chunk = chunk.expect("chunk");
            assert!(chunk.len() <= CHUNK);
            stored.extend_from_slice(&chunk);
        }
        assert_eq!(gunzip(&stored), big);
    }
}
