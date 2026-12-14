//! Minimal Docker Engine API client: HTTP/1.1 over a Unix socket, built on hyper.
//!
//! It covers exactly the calls the benchmark needs. The connection is kept alive between
//! requests, like the Docker CLI and the SDKs do, so per-request connection setup is not part of
//! the measurement. Paths are unversioned: every engine then serves its own current API version.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1::{self, SendRequest};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::UnixStream;

/// Label set on every container the harness creates, so leftovers are easy to find:
/// `docker ps -a --filter label=dev.hafen.bench`.
pub(crate) const LABEL: &str = "dev.hafen.bench";

/// A response with its body fully read.
#[derive(Debug)]
pub(crate) struct Response {
    pub(crate) status: StatusCode,
    pub(crate) body: Bytes,
}

impl Response {
    fn json<T: for<'de> Deserialize<'de>>(&self) -> anyhow::Result<T> {
        serde_json::from_slice(&self.body).context("invalid JSON from the Docker API")
    }

    /// Fails with the engine's error message unless the status is 2xx.
    fn ok(self, what: &str) -> anyhow::Result<Self> {
        if self.status.is_success() {
            return Ok(self);
        }
        let message = serde_json::from_slice::<Value>(&self.body)
            .ok()
            .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| String::from_utf8_lossy(&self.body).trim().to_owned());
        bail!("{what} failed ({}): {message}", self.status)
    }
}

/// Engine version details recorded with every result (from `GET /version` and `GET /info`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EngineVersion {
    pub(crate) version: Option<String>,
    pub(crate) api_version: Option<String>,
    pub(crate) os: Option<String>,
    pub(crate) arch: Option<String>,
    pub(crate) kernel_version: Option<String>,
    /// Engine-reported OS of the VM, e.g. `OrbStack` or `Docker Desktop`.
    pub(crate) operating_system: Option<String>,
    /// CPUs and memory available to the engine's VM.
    pub(crate) cpus: Option<u64>,
    pub(crate) memory_bytes: Option<u64>,
}

/// Connection to one engine's Docker API socket.
#[derive(Debug)]
pub(crate) struct DockerApi {
    socket: PathBuf,
    sender: Option<SendRequest<Full<Bytes>>>,
}

impl DockerApi {
    pub(crate) fn new(socket: &Path) -> Self {
        Self {
            socket: socket.to_owned(),
            sender: None,
        }
    }

    /// Drops the connection; the next request opens a new one. Used after a failed or
    /// timed-out request, whose connection may be left mid-response.
    pub(crate) fn reset(&mut self) {
        self.sender = None;
    }

    async fn connect(&self) -> anyhow::Result<SendRequest<Full<Bytes>>> {
        let stream = UnixStream::connect(&self.socket)
            .await
            .with_context(|| format!("could not connect to {}", self.socket.display()))?;
        let (sender, connection) = http1::handshake(TokioIo::new(stream))
            .await
            .context("HTTP handshake with the Docker API failed")?;
        // Drives the connection; it ends when the sender is dropped or the engine hangs up.
        tokio::spawn(connection);
        Ok(sender)
    }

    /// Sends one request and reads the whole response body.
    pub(crate) async fn request(
        &mut self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> anyhow::Result<Response> {
        let reusable = match self.sender.as_mut() {
            Some(s) => s.ready().await.is_ok(),
            None => false,
        };
        if !reusable {
            self.sender = Some(self.connect().await?);
        }
        let sender = self.sender.as_mut().context("no Docker API connection")?;
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(hyper::header::HOST, "docker")
            .header(
                hyper::header::USER_AGENT,
                concat!("hafen-bench/", env!("CARGO_PKG_VERSION")),
            );
        let payload = match body {
            Some(v) => {
                builder = builder.header(hyper::header::CONTENT_TYPE, "application/json");
                Bytes::from(serde_json::to_vec(v)?)
            }
            None => Bytes::new(),
        };
        let request = builder.body(Full::new(payload))?;
        let response = sender
            .send_request(request)
            .await
            .with_context(|| format!("request to {path} failed"))?;
        let status = response.status();
        let body = response.into_body().collect().await?.to_bytes();
        Ok(Response { status, body })
    }

    /// `GET /_ping`.
    pub(crate) async fn ping(&mut self) -> anyhow::Result<()> {
        self.request(Method::GET, "/_ping", None)
            .await?
            .ok("ping")
            .map(drop)
    }

    /// Engine version, API version, VM resources.
    pub(crate) async fn version(&mut self) -> anyhow::Result<EngineVersion> {
        let v: Value = self
            .request(Method::GET, "/version", None)
            .await?
            .ok("GET /version")?
            .json()?;
        // `/info` is optional detail: an engine that fails it still gets benchmarked.
        let info: Value = match self.request(Method::GET, "/info", None).await {
            Ok(r) if r.status.is_success() => r.json().unwrap_or_default(),
            _ => Value::Null,
        };
        let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
        Ok(EngineVersion {
            version: text(&v, "Version"),
            api_version: text(&v, "ApiVersion"),
            os: text(&v, "Os"),
            arch: text(&v, "Arch"),
            kernel_version: text(&v, "KernelVersion"),
            operating_system: text(&info, "OperatingSystem"),
            cpus: info.get("NCPU").and_then(Value::as_u64),
            memory_bytes: info.get("MemTotal").and_then(Value::as_u64),
        })
    }

    /// Image ID if `image` is present locally.
    pub(crate) async fn image_id(&mut self, image: &str) -> anyhow::Result<Option<String>> {
        let r = self
            .request(Method::GET, &format!("/images/{image}/json"), None)
            .await?;
        if r.status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let v: Value = r.ok("image inspect")?.json()?;
        Ok(v.get("Id").and_then(Value::as_str).map(str::to_owned))
    }

    /// Pulls `image`. Progress is streamed as JSON lines; errors arrive in-band.
    pub(crate) async fn pull(&mut self, image: &str) -> anyhow::Result<()> {
        let (name, tag) = split_image(image);
        let path = format!(
            "/images/create?fromImage={}&tag={}",
            encode(name),
            encode(tag)
        );
        let r = self.request(Method::POST, &path, None).await?.ok("pull")?;
        for line in r.body.split(|&b| b == b'\n') {
            if let Ok(v) = serde_json::from_slice::<Value>(line)
                && let Some(e) = v.get("error").and_then(Value::as_str)
            {
                bail!("pulling {image} failed: {e}");
            }
        }
        Ok(())
    }

    /// `POST /containers/create`; returns the container ID.
    pub(crate) async fn create(&mut self, image: &str, cmd: &[&str]) -> anyhow::Result<String> {
        let body = json!({
            "Image": image,
            "Cmd": cmd,
            "Labels": { LABEL: "1" },
            "AttachStdout": false,
            "AttachStderr": false,
        });
        let v: Value = self
            .request(Method::POST, "/containers/create", Some(&body))
            .await?
            .ok("container create")?
            .json()?;
        v.get("Id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .context("container create returned no Id")
    }

    /// `POST /containers/{id}/start`.
    pub(crate) async fn start(&mut self, id: &str) -> anyhow::Result<()> {
        self.request(Method::POST, &format!("/containers/{id}/start"), None)
            .await?
            .ok("container start")
            .map(drop)
    }

    /// Waits until the container has stopped; returns its exit code.
    pub(crate) async fn wait(&mut self, id: &str) -> anyhow::Result<i64> {
        let v: Value = self
            .request(
                Method::POST,
                &format!("/containers/{id}/wait?condition=not-running"),
                None,
            )
            .await?
            .ok("container wait")?
            .json()?;
        if let Some(e) = v
            .get("Error")
            .and_then(|e| e.get("Message"))
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
        {
            bail!("container wait failed: {e}");
        }
        v.get("StatusCode")
            .and_then(Value::as_i64)
            .context("container wait returned no StatusCode")
    }

    /// Force-removes a container and its anonymous volumes.
    pub(crate) async fn remove(&mut self, id: &str) -> anyhow::Result<()> {
        self.request(
            Method::DELETE,
            &format!("/containers/{id}?force=true&v=true"),
            None,
        )
        .await?
        .ok("container remove")
        .map(drop)
    }
}

/// Splits `name[:tag]` into name and tag (default `latest`). A `:` before the last `/` belongs
/// to a registry port, not to the tag. Digests (`@sha256:…`) are passed through as the name.
pub(crate) fn split_image(image: &str) -> (&str, &str) {
    if image.contains('@') {
        return (image, "");
    }
    let slash = image.rfind('/').map_or(0, |i| i + 1);
    match image[slash..].rfind(':') {
        Some(i) => (&image[..slash + i], &image[slash + i + 1..]),
        None => (image, "latest"),
    }
}

/// Percent-encodes a query value (RFC 3986 unreserved characters stay as they are).
fn encode(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_image_references() {
        assert_eq!(split_image("alpine"), ("alpine", "latest"));
        assert_eq!(split_image("alpine:3.21"), ("alpine", "3.21"));
        assert_eq!(
            split_image("registry:5000/team/app"),
            ("registry:5000/team/app", "latest")
        );
        assert_eq!(
            split_image("registry:5000/team/app:v1"),
            ("registry:5000/team/app", "v1")
        );
        assert_eq!(split_image("alpine@sha256:abc"), ("alpine@sha256:abc", ""));
    }

    #[test]
    fn encodes_query_values() {
        assert_eq!(encode("alpine"), "alpine");
        assert_eq!(encode("registry:5000/a b"), "registry%3A5000%2Fa%20b");
    }

    #[test]
    fn error_responses_carry_the_engine_message() {
        let r = Response {
            status: StatusCode::NOT_FOUND,
            body: Bytes::from_static(br#"{"message":"No such image: alpine:latest"}"#),
        };
        let e = r.ok("container create").unwrap_err().to_string();
        assert_eq!(
            e,
            "container create failed (404 Not Found): No such image: alpine:latest"
        );
    }
}
