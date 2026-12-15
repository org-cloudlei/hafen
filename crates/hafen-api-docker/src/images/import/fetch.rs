//! `docker import <URL>`: downloads the tarball on the host and streams it into the import.
//!
//! `hafend` has no TLS stack (the registry code runs in the guest), so the download runs the
//! system's `curl` (`/usr/bin/curl`, part of every macOS; system trust store, proxies from the
//! environment). It is restricted to HTTP and HTTPS, also across redirects, ignores `~/.curlrc`
//! and globbing, and is killed when the import stops. Its standard output is read in chunks
//! through a bounded channel, so a large tarball never sits in memory.

use std::process::Stdio;

use hyper::body::Bytes;
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::images::progress::ProgressDetail;
use crate::images::{Archive, ImageError, JsonMessage};

/// The downloader.
const CURL: &str = "/usr/bin/curl";

/// Bytes read from `curl` at once.
const READ_SIZE: usize = 64 << 10;

/// Progress is reported after this many bytes (Moby's progress reader: every 512 KiB).
const PROGRESS_EVERY: u64 = 512 << 10;

/// Most stderr kept for an error message.
const MAX_STDERR: usize = 4 << 10;

/// Where an import's messages go: the client's response stream.
pub type Messages = mpsc::Sender<Result<JsonMessage, ImageError>>;

/// `fromSrc` as Moby reads it: a URL without a scheme is an `http://` one; only HTTP(S) is
/// fetched.
pub fn normalize_url(source: &str) -> Result<String, ImageError> {
    let url = if source.contains("://") {
        source.to_owned()
    } else {
        format!("http://{source}")
    };
    let (scheme, rest) = url.split_once("://").unwrap_or_default();
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return Err(ImageError::InvalidArgument(format!(
            "Get {url:?}: unsupported protocol scheme {scheme:?}"
        )));
    }
    if rest.is_empty() || rest.starts_with('/') || url.chars().any(char::is_control) {
        return Err(ImageError::InvalidArgument(format!(
            "invalid URL {source:?}: no host"
        )));
    }
    Ok(url)
}

fn curl(url: &str) -> Command {
    let mut command = Command::new(CURL);
    command
        // `-q` must come first: it skips `~/.curlrc`.
        .args(["-q", "--silent", "--show-error", "--fail", "--location"])
        .args(["--max-redirs", "10", "--globoff"])
        .args(["--proto", "=http,https", "--proto-redir", "=http,https"])
        .arg("--url")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// Starts downloading `url`. Returns once the first bytes arrived, so a URL that cannot be
/// fetched fails before any message (an HTTP error status for the client); then sends
/// `Downloading from <url>` to `messages` and `Importing` progress while the chunks are taken.
pub async fn start(url: &str, messages: Messages) -> Result<Archive, ImageError> {
    let mut child = curl(url).spawn().map_err(|error| {
        ImageError::Internal(format!("cannot run {CURL} to download {url}: {error}"))
    })?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| ImageError::Internal("curl has no output".into()))?;
    let mut first = Vec::with_capacity(READ_SIZE);
    let read = tokio::select! {
        () = messages.closed() => return Err(ImageError::Internal("the client went away".into())),
        read = stdout.read_buf(&mut first) => read,
    };
    if !matches!(read, Ok(n) if n > 0) {
        // Nothing came: either an error or an empty file.
        let error = finish(child, url).await.err();
        return Err(error.unwrap_or_else(|| {
            ImageError::InvalidArgument(format!("{url} returned no data to import"))
        }));
    }
    if messages
        .send(Ok(JsonMessage::status(format!("Downloading from {url}"))))
        .await
        .is_err()
    {
        return Err(ImageError::Internal("the client went away".into()));
    }
    let (sender, receiver) = mpsc::channel(4);
    let url = url.to_owned();
    tokio::spawn(async move {
        let mut done = u64::try_from(first.len()).unwrap_or(u64::MAX);
        let mut reported = 0;
        let mut chunk = Bytes::from(first);
        loop {
            if done - reported >= PROGRESS_EVERY {
                reported = done;
                // Progress is best effort; the client may read slowly.
                let _ = messages.try_send(Ok(importing(done)));
            }
            if sender.send(Ok(chunk)).await.is_err() {
                // The import stopped; dropping the child kills curl.
                return;
            }
            let mut buffer = Vec::with_capacity(READ_SIZE);
            let read = tokio::select! {
                () = sender.closed() => return,
                () = messages.closed() => {
                    // Dropping the sender alone signals EOF. Do not commit partial data.
                    drop(child);
                    let _ = sender.send(Err("the client went away".into())).await;
                    return;
                }
                read = stdout.read_buf(&mut buffer) => read,
            };
            match read {
                Ok(0) => break,
                Ok(n) => {
                    done = done.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
                    chunk = Bytes::from(buffer);
                }
                Err(error) => {
                    let _ = sender
                        .send(Err(format!("cannot read the download of {url}: {error}")))
                        .await;
                    return;
                }
            }
        }
        match finish(child, &url).await {
            Ok(()) => {
                let _ = messages.send(Ok(importing(done))).await;
            }
            Err(error) => {
                let _ = sender.send(Err(error.to_string())).await;
            }
        }
    });
    Ok(receiver)
}

/// Moby's `Importing` progress (no total: the size is not asked for in advance).
fn importing(done: u64) -> JsonMessage {
    JsonMessage {
        status: "Importing".to_owned(),
        progress_detail: Some(ProgressDetail {
            current: Some(i64::try_from(done).unwrap_or(i64::MAX)),
            total: None,
        }),
        ..JsonMessage::default()
    }
}

/// Waits for `curl` and turns a failure into the error Moby reports (`failed to GET …`).
async fn finish(mut child: Child, url: &str) -> Result<(), ImageError> {
    let mut stderr = Vec::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = (&mut pipe)
            .take(u64::try_from(MAX_STDERR).unwrap_or(u64::MAX))
            .read_to_end(&mut stderr)
            .await;
    }
    let status = child
        .wait()
        .await
        .map_err(|error| ImageError::Internal(format!("curl failed: {error}")))?;
    if status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&stderr);
    let reason = text
        .lines()
        .map(|line| line.trim_start_matches("curl: "))
        .find(|line| !line.trim().is_empty())
        .unwrap_or("download failed")
        .trim();
    Err(ImageError::Internal(format!(
        "failed to GET {url}: {reason}"
    )))
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt as _;
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn urls_as_moby_reads_them() {
        assert_eq!(
            normalize_url("example.com/rootfs.tar").expect("valid"),
            "http://example.com/rootfs.tar"
        );
        assert_eq!(
            normalize_url("https://example.com/a.tgz").expect("valid"),
            "https://example.com/a.tgz"
        );
        for invalid in ["file:///etc/passwd", "ftp://x/y", "http://", "http:///x"] {
            assert!(
                matches!(normalize_url(invalid), Err(ImageError::InvalidArgument(_))),
                "{invalid}"
            );
        }
    }

    /// A one-shot HTTP server answering every request with `status` and `body`.
    async fn serve(status: &'static str, body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request).await;
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });
        format!("http://{address}/rootfs.tar")
    }

    async fn collect(mut archive: Archive) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        while let Some(chunk) = archive.recv().await {
            bytes.extend_from_slice(&chunk?);
        }
        Ok(bytes)
    }

    #[tokio::test]
    async fn downloads_with_progress() {
        if !std::path::Path::new(CURL).exists() {
            eprintln!("{CURL} is missing; skipped");
            return;
        }
        let body: Vec<u8> = (0..(1_u32 << 20) + 3).map(|i| (i % 251) as u8).collect();
        let url = serve("200 OK", body.clone()).await;
        let (sender, mut messages) = mpsc::channel(64);
        let archive = start(&url, sender).await.expect("downloads");
        assert_eq!(collect(archive).await.expect("complete"), body);
        let first = messages.recv().await.expect("message").expect("ok");
        assert_eq!(first.status, format!("Downloading from {url}"));
        let mut last = None;
        while let Ok(Some(message)) =
            tokio::time::timeout(std::time::Duration::from_secs(5), messages.recv()).await
        {
            last = Some(message.expect("ok"));
        }
        let last = last.expect("progress");
        assert_eq!(last.status, "Importing");
        assert_eq!(
            last.progress_detail.and_then(|d| d.current),
            Some(i64::try_from(body.len()).expect("small"))
        );
    }

    #[tokio::test]
    async fn disconnect_cancels_stalled_downloads() {
        if !std::path::Path::new(CURL).exists() {
            return;
        }
        for started in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let url = format!(
                "http://{}/rootfs.tar",
                listener.local_addr().expect("address")
            );
            let (sender, mut messages) = mpsc::channel(4);
            let download = tokio::spawn(async move { start(&url, sender).await });
            let limit = std::time::Duration::from_secs(5);
            let (mut client, _) = tokio::time::timeout(limit, listener.accept())
                .await
                .expect("curl connected")
                .expect("accept");
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                assert!(client.read_buf(&mut request).await.expect("request") > 0);
            }
            if started {
                client
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 65536\r\n\r\n")
                    .await
                    .expect("headers");
                client
                    .write_all(&vec![42; 32768])
                    .await
                    .expect("first bytes");
                tokio::time::timeout(limit, messages.recv())
                    .await
                    .expect("progress")
                    .expect("message")
                    .expect("ok");
            }
            drop(messages);
            let result = tokio::time::timeout(limit, download)
                .await
                .expect("download returned")
                .expect("download task");
            if started {
                let archive = result.expect("partial download");
                assert!(
                    tokio::time::timeout(limit, collect(archive))
                        .await
                        .expect("download stopped")
                        .is_err(),
                    "never accept a truncated archive"
                );
            } else {
                assert!(result.is_err());
            }
            assert_eq!(
                tokio::time::timeout(limit, client.read_u8())
                    .await
                    .expect("curl stopped")
                    .expect_err("connection closed")
                    .kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        }
    }

    #[tokio::test]
    async fn http_errors_fail_before_any_message() {
        if !std::path::Path::new(CURL).exists() {
            eprintln!("{CURL} is missing; skipped");
            return;
        }
        let url = serve("404 Not Found", b"nope".to_vec()).await;
        let (sender, mut messages) = mpsc::channel(4);
        let error = start(&url, sender).await.expect_err("404");
        assert!(
            matches!(&error, ImageError::Internal(m) if m.contains("failed to GET") && m.contains("404")),
            "{error:?}"
        );
        assert!(
            messages.recv().await.is_none(),
            "no message before the error"
        );

        let url = serve("200 OK", Vec::new()).await;
        let (sender, _messages) = mpsc::channel(4);
        assert!(matches!(
            start(&url, sender).await,
            Err(ImageError::InvalidArgument(m)) if m.contains("no data")
        ));
    }
}
