//! Minimal Docker Engine API client: HTTP/1.1 over a Unix socket, built on hyper.
//!
//! It covers exactly the calls the benchmark needs. The connection is kept alive between
//! requests, like the Docker CLI and the SDKs do, so per-request connection setup is not part of
//! the measurement. Paths are unversioned: every engine then serves its own current API version.

use std::fmt::Write as _;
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

/// Label set on every container and volume the harness creates, so leftovers are easy to find:
/// `docker ps -a --filter label=dev.hafen.bench`.
pub(crate) const LABEL: &str = "dev.hafen.bench";
/// Label naming the run that created a container or volume (`<UTC stamp>-<pid>`). Cleanup
/// removes only what carries the current run's value.
pub(crate) const RUN_LABEL: &str = "dev.hafen.bench.run";
/// Label naming the scenario of a container the Docker CLI created (`run-cli`), so a container
/// left behind despite `--rm` is attributed to it.
pub(crate) const SCENARIO_LABEL: &str = "dev.hafen.bench.scenario";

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
    /// Storage driver from `/info` (`overlay2`, `overlayfs`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) storage_driver: Option<String>,
    /// Engine name from `/info`, e.g. the VM's host name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
}

/// What `GET /images/{name}/json` says about an image: enough to prove that two engines run the
/// same bytes (the uncompressed layer digests, `RootFS.Layers`), not just the same tag.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ImageInfo {
    pub(crate) id: String,
    pub(crate) os: Option<String>,
    pub(crate) architecture: Option<String>,
    pub(crate) variant: Option<String>,
    /// `RootFS.Layers`: the diff IDs, bottom layer first.
    pub(crate) layers: Vec<String>,
}

/// Output of a finished container.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Logs {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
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
            storage_driver: text(&info, "Driver"),
            name: text(&info, "Name"),
        })
    }

    /// Layers, platform and ID of `image` if it is present locally.
    pub(crate) async fn image_info(&mut self, image: &str) -> anyhow::Result<Option<ImageInfo>> {
        let r = self
            .request(Method::GET, &format!("/images/{image}/json"), None)
            .await?;
        if r.status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let v: Value = r.ok("image inspect")?.json()?;
        Ok(Some(parse_image_info(&v)))
    }

    /// Pulls `image` for `platform` (e.g. `linux/arm64`). A reference by digest
    /// (`name@sha256:…`) creates no tag, so no tag on the engine is moved.
    pub(crate) async fn pull_platform(
        &mut self,
        image: &str,
        platform: Option<&str>,
    ) -> anyhow::Result<()> {
        let (name, tag) = split_image(image);
        let mut path = format!("/images/create?fromImage={}", encode(name));
        if !tag.is_empty() {
            let _ = write!(path, "&tag={}", encode(tag));
        }
        if let Some(p) = platform {
            let _ = write!(path, "&platform={}", encode(p));
        }
        let r = self.request(Method::POST, &path, None).await?.ok("pull")?;
        pull_error(&r.body, image)
    }

    /// `POST /containers/create` with a full body; returns the container ID.
    pub(crate) async fn create_with(&mut self, body: &Value) -> anyhow::Result<String> {
        let v: Value = self
            .request(Method::POST, "/containers/create", Some(body))
            .await?
            .ok("container create")?
            .json()?;
        v.get("Id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .context("container create returned no Id")
    }

    /// `GET /containers/{id}/json`.
    pub(crate) async fn inspect(&mut self, id: &str) -> anyhow::Result<Value> {
        self.request(Method::GET, &format!("/containers/{id}/json"), None)
            .await?
            .ok("container inspect")?
            .json()
    }

    /// Standard output and error of a container (without a TTY: the multiplexed stream).
    pub(crate) async fn logs(&mut self, id: &str) -> anyhow::Result<Logs> {
        let r = self
            .request(
                Method::GET,
                &format!("/containers/{id}/logs?stdout=1&stderr=1"),
                None,
            )
            .await?
            .ok("container logs")?;
        Ok(demux(&r.body))
    }

    /// ID and labels of the containers this run owns, including stopped containers.
    pub(crate) async fn containers_for_run(
        &mut self,
        run: &str,
    ) -> anyhow::Result<Vec<(String, Value)>> {
        let filters = json!({ "label": [format!("{RUN_LABEL}={run}")] }).to_string();
        let v: Value = self
            .request(
                Method::GET,
                &format!("/containers/json?all=1&filters={}", encode(&filters)),
                None,
            )
            .await?
            .ok("container list")?
            .json()?;
        // A Docker-compatible engine can ignore filters. Never treat its entire list as ours.
        Ok(v.as_array()
            .context("expected a container list")?
            .iter()
            .filter(|c| owned_by_run(c, run))
            .filter_map(|c| {
                let id = c.get("Id")?.as_str()?.to_owned();
                Some((id, c["Labels"].clone()))
            })
            .collect())
    }

    /// The volume currently using this name, if any.
    pub(crate) async fn volume(&mut self, name: &str) -> anyhow::Result<Option<Value>> {
        let r = self
            .request(Method::GET, &format!("/volumes/{}", encode(name)), None)
            .await?;
        if r.status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        r.ok("volume inspect")?.json().map(Some)
    }

    /// Docker may return an existing volume if another client claimed the name first.
    pub(crate) async fn create_volume(&mut self, name: &str, run: &str) -> anyhow::Result<()> {
        let body = json!({ "Name": name, "Driver": "local", "Labels": labels(run) });
        let volume: Value = self
            .request(Method::POST, "/volumes/create", Some(&body))
            .await?
            .ok("volume create")?
            .json()?;
        check_volume(&volume, name, run)
    }

    /// A volume name can be reused after setup, so verify ownership again at cleanup.
    pub(crate) async fn remove_volume(&mut self, name: &str, run: &str) -> anyhow::Result<()> {
        let Some(volume) = self.volume(name).await? else {
            return Ok(());
        };
        check_volume(&volume, name, run)?;
        let r = self
            .request(Method::DELETE, &format!("/volumes/{}", encode(name)), None)
            .await?;
        if r.status == StatusCode::NOT_FOUND {
            return Ok(());
        }
        r.ok("volume remove").map(drop)
    }

    /// `POST /containers/create` of `image` running `cmd`, labeled for run `run`; returns the
    /// container ID.
    pub(crate) async fn create(
        &mut self,
        image: &str,
        cmd: &[&str],
        run: &str,
    ) -> anyhow::Result<String> {
        let body = json!({
            "Image": image,
            "Cmd": cmd,
            "Labels": labels(run),
            "AttachStdout": false,
            "AttachStderr": false,
        });
        self.create_with(&body).await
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

/// The labels of everything run `run` creates.
pub(crate) fn labels(run: &str) -> Value {
    json!({ LABEL: "1", RUN_LABEL: run })
}

fn owned_by_run(resource: &Value, run: &str) -> bool {
    let labels = &resource["Labels"];
    labels[LABEL] == "1" && labels[RUN_LABEL] == run
}

fn check_volume(volume: &Value, name: &str, run: &str) -> anyhow::Result<()> {
    if volume["Name"] != name || !owned_by_run(volume, run) {
        bail!("volume {name} does not belong to this benchmark run, leaving it untouched");
    }
    Ok(())
}

/// Fails with the first in-band error of a pull's JSON progress stream.
fn pull_error(body: &[u8], image: &str) -> anyhow::Result<()> {
    for line in body.split(|&b| b == b'\n') {
        if let Ok(v) = serde_json::from_slice::<Value>(line)
            && let Some(e) = v.get("error").and_then(Value::as_str)
        {
            bail!("pulling {image} failed: {e}");
        }
    }
    Ok(())
}

/// Reads the fields of an image inspect document the comparison needs.
pub(crate) fn parse_image_info(v: &Value) -> ImageInfo {
    let text = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
    ImageInfo {
        id: text("Id").unwrap_or_default(),
        os: text("Os"),
        architecture: text("Architecture"),
        variant: text("Variant").filter(|s| !s.is_empty()),
        layers: v
            .get("RootFS")
            .and_then(|r| r.get("Layers"))
            .and_then(Value::as_array)
            .map_or_default(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            }),
    }
}

/// Splits Docker's multiplexed log stream (8-byte frame headers: stream, 3 zero bytes, u32 BE
/// length) into stdout and stderr. A body that is not framed (a TTY, or an engine that sends raw
/// output) is returned as stdout.
pub(crate) fn demux(body: &[u8]) -> Logs {
    let mut logs = Logs::default();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let framed = rest.len() >= 8 && matches!(rest[0], 0..=2) && rest[1..4] == [0, 0, 0];
        let len = if framed {
            u32::from_be_bytes([rest[4], rest[5], rest[6], rest[7]]) as usize
        } else {
            usize::MAX
        };
        if !framed || rest.len() - 8 < len {
            logs.stdout = String::from_utf8_lossy(body).into_owned();
            return logs;
        }
        let payload = &rest[8..8 + len];
        if rest[0] == 2 {
            err.extend_from_slice(payload);
        } else {
            out.extend_from_slice(payload);
        }
        rest = &rest[8 + len..];
    }
    logs.stdout = String::from_utf8_lossy(&out).into_owned();
    logs.stderr = String::from_utf8_lossy(&err).into_owned();
    logs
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
    fn a_volume_name_alone_does_not_prove_ownership() {
        let volume = json!({"Name": "cache", "Labels": labels("this-run")});
        assert!(check_volume(&volume, "cache", "this-run").is_ok());
        assert!(check_volume(&volume, "cache", "other-run").is_err());
        assert!(check_volume(&volume, "other", "this-run").is_err());
        let missing = json!({"Name": "cache"});
        assert!(check_volume(&missing, "cache", "this-run").is_err());
    }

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
    fn demultiplexes_log_streams() {
        let mut body = vec![1, 0, 0, 0, 0, 0, 0, 3];
        body.extend_from_slice(b"out");
        body.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 4]);
        body.extend_from_slice(b"err\n");
        body.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 2]);
        body.extend_from_slice(b"!\n");
        let logs = demux(&body);
        assert_eq!(logs.stdout, "out!\n");
        assert_eq!(logs.stderr, "err\n");
        // Raw output (no frame headers) is taken as stdout.
        let raw = demux(b"{\"ns\": 1}\n");
        assert_eq!(raw.stdout, "{\"ns\": 1}\n");
        assert_eq!(raw.stderr, "");
        // A truncated frame is not silently dropped.
        assert_eq!(demux(&[1, 0, 0, 0, 0, 0, 0, 9, b'x']).stdout.len(), 9);
        assert_eq!(demux(b""), Logs::default());
    }

    #[test]
    fn reads_image_layers() {
        let v = serde_json::json!({
            "Id": "sha256:cfg", "Os": "linux", "Architecture": "arm64", "Variant": "v8",
            "RootFS": { "Type": "layers", "Layers": ["sha256:a", "sha256:b"] }
        });
        let info = parse_image_info(&v);
        assert_eq!(info.id, "sha256:cfg");
        assert_eq!(info.architecture.as_deref(), Some("arm64"));
        assert_eq!(info.variant.as_deref(), Some("v8"));
        assert_eq!(info.layers, ["sha256:a", "sha256:b"]);
        let bare = parse_image_info(&serde_json::json!({ "Id": "x", "Variant": "" }));
        assert_eq!((bare.variant, bare.layers.len()), (None, 0));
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
