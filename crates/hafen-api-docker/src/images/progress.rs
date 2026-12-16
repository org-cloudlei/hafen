//! Pull progress: containerd's transfer events → Docker's JSON progress messages.
//!
//! `POST /images/create` answers with a stream of JSON objects, one per line, that the `docker`
//! CLI renders as the familiar per-layer progress:
//!
//! ```text
//! latest: Pulling from library/alpine
//! 6e771e15690e: Downloading [=====>    ]  1.2MB/3.6MB
//! 6e771e15690e: Pull complete
//! Digest: sha256:…
//! Status: Downloaded newer image for alpine:latest
//! ```
//!
//! containerd's transfer service reports progress per descriptor (`waiting`, `downloading`,
//! `complete`, `already exists`, `extracting`, `extracted`, then `saved` for the image).
//! [`PullProgress`] turns those into Docker's messages; only layers are shown, by the first 12
//! hex digits of their digest, as Docker does.

use std::collections::BTreeMap;

use serde::Serialize;

use super::reference::Reference;

/// One message of the stream (`jsonmessage.JSONMessage`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct JsonMessage {
    /// Plain output (`Loaded image: alpine:latest\n`), printed as is.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stream: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(rename = "progressDetail", skip_serializing_if = "Option::is_none")]
    pub progress_detail: Option<ProgressDetail>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(rename = "errorDetail", skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<ErrorDetail>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// The image ID (target digest) a `Loaded image` message is about, for its `load` event;
    /// never sent.
    #[serde(skip)]
    pub image_id: String,
}

/// Bytes done of a layer; empty (`{}`) for steps without a size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ProgressDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorDetail {
    pub message: String,
}

impl JsonMessage {
    /// A plain status line.
    #[must_use]
    pub fn status(status: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            ..Self::default()
        }
    }

    /// Plain output; a newline is added.
    #[must_use]
    pub fn stream(text: impl Into<String>) -> Self {
        let mut stream = text.into();
        stream.push('\n');
        Self {
            stream,
            ..Self::default()
        }
    }

    /// A status line of one layer (or tag), with an empty progress detail.
    fn layer(id: &str, status: &str, detail: ProgressDetail) -> Self {
        Self {
            status: status.to_owned(),
            progress_detail: Some(detail),
            id: id.to_owned(),
            ..Self::default()
        }
    }

    /// The error that ends a stream.
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            error_detail: Some(ErrorDetail {
                message: message.clone(),
            }),
            error: message,
            ..Self::default()
        }
    }

    /// The message as one line of the stream (JSON plus `\r\n`, as Moby writes it).
    #[must_use]
    pub fn to_line(&self) -> Vec<u8> {
        let mut line = serde_json::to_vec(self).unwrap_or_else(|_| b"{}".to_vec());
        line.extend_from_slice(b"\r\n");
        line
    }
}

/// One progress event of containerd's transfer service (`containerd.types.transfer.Progress`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransferEvent {
    pub event: String,
    /// Media type and digest of the descriptor it is about, if any.
    pub media_type: String,
    pub digest: String,
    pub progress: i64,
    pub total: i64,
}

/// Where a layer is, so every Docker status is sent once and in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    Seen,
    Downloading,
    Downloaded,
    Extracting,
    Done,
}

/// Turns the events of one pull into Docker's messages.
#[derive(Debug)]
pub struct PullProgress {
    reference: Reference,
    layers: BTreeMap<String, Layer>,
    digest: Option<String>,
}

/// Is `media_type` an image layer (OCI or Docker, any compression)?
fn is_layer(media_type: &str) -> bool {
    media_type.starts_with("application/vnd.oci.image.layer.")
        || media_type.starts_with("application/vnd.docker.image.rootfs.")
}

/// Docker's short layer id: the first 12 hex digits.
fn short_id(digest: &str) -> String {
    let hex = digest.split_once(':').map_or(digest, |(_, hex)| hex);
    hex.chars().take(12).collect()
}

impl PullProgress {
    /// Progress of pulling `reference` (normalized, with tag or digest).
    #[must_use]
    pub fn new(reference: Reference) -> Self {
        Self {
            reference,
            layers: BTreeMap::new(),
            digest: None,
        }
    }

    /// The first message: `latest: Pulling from library/alpine`.
    #[must_use]
    pub fn start(&self) -> JsonMessage {
        let id = self
            .reference
            .tag()
            .or(self.reference.digest())
            .unwrap_or_default();
        JsonMessage {
            status: format!("Pulling from {}", self.reference.path()),
            id: id.to_owned(),
            ..JsonMessage::default()
        }
    }

    /// Messages for one event (often none).
    pub fn event(&mut self, event: &TransferEvent) -> Vec<JsonMessage> {
        if event.event == "saved" {
            if !event.digest.is_empty() {
                self.digest = Some(event.digest.clone());
            }
            return Vec::new();
        }
        if !is_layer(&event.media_type) || event.digest.is_empty() {
            return Vec::new();
        }
        let id = short_id(&event.digest);
        let mut out = Vec::new();
        let state = self.layers.get(&event.digest).copied();
        if state.is_none() && event.event != "already exists" {
            out.push(JsonMessage::layer(
                &id,
                "Pulling fs layer",
                ProgressDetail::default(),
            ));
        }
        let bytes = ProgressDetail {
            current: Some(event.progress),
            total: Some(event.total),
        };
        let (next, message) = match event.event.as_str() {
            "waiting" => (Layer::Seen, Some(("Waiting", ProgressDetail::default()))),
            "downloading" => (Layer::Downloading, Some(("Downloading", bytes))),
            "complete" => (
                Layer::Downloaded,
                Some(("Download complete", ProgressDetail::default())),
            ),
            "already exists" => (
                Layer::Done,
                Some(("Already exists", ProgressDetail::default())),
            ),
            "extracting" => (Layer::Extracting, Some(("Extracting", bytes))),
            "extracted" => (
                Layer::Done,
                Some(("Pull complete", ProgressDetail::default())),
            ),
            _ => return out,
        };
        let state = state.unwrap_or(Layer::Seen);
        // Progress only moves forward; repeated byte counts are fine, repeated steps are not.
        let repeated_step =
            next == state && !matches!(next, Layer::Downloading | Layer::Extracting);
        if next < state || (repeated_step && self.layers.contains_key(&event.digest)) {
            return out;
        }
        self.layers.insert(event.digest.clone(), next);
        // containerd unpacks while it streams a layer and may skip `complete`; Docker always
        // reports the download as complete before extracting.
        if state < Layer::Downloaded && next >= Layer::Extracting && event.event != "already exists"
        {
            out.push(JsonMessage::layer(
                &id,
                "Download complete",
                ProgressDetail::default(),
            ));
        }
        if let Some((status, detail)) = message {
            out.push(JsonMessage::layer(&id, status, detail));
        }
        out
    }

    /// The closing messages once the transfer succeeded: `Pull complete` for layers whose
    /// extraction was not reported, the digest, and whether anything new was downloaded.
    #[must_use]
    pub fn finish(&mut self, up_to_date: bool) -> Vec<JsonMessage> {
        let mut out = Vec::new();
        for (digest, state) in &mut self.layers {
            if *state < Layer::Downloaded {
                out.push(JsonMessage::layer(
                    &short_id(digest),
                    "Download complete",
                    ProgressDetail::default(),
                ));
            }
            if *state != Layer::Done {
                out.push(JsonMessage::layer(
                    &short_id(digest),
                    "Pull complete",
                    ProgressDetail::default(),
                ));
                *state = Layer::Done;
            }
        }
        if let Some(digest) = &self.digest {
            out.push(JsonMessage::status(format!("Digest: {digest}")));
        }
        let familiar = self.reference.familiar();
        out.push(JsonMessage::status(if up_to_date {
            format!("Status: Image is up to date for {familiar}")
        } else {
            format!("Status: Downloaded newer image for {familiar}")
        }));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
    const L1: &str = "sha256:6e771e15690e2fabf2332d3a3b744495411d6e0b00b2aea64419b58b0066cf81";
    const L2: &str = "sha256:aaaabbbbccccddddeeeeffff0000111122223333444455556666777788889999";
    const INDEX: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

    fn event(
        event: &str,
        media_type: &str,
        digest: &str,
        progress: i64,
        total: i64,
    ) -> TransferEvent {
        TransferEvent {
            event: event.into(),
            media_type: media_type.into(),
            digest: digest.into(),
            progress,
            total,
        }
    }

    fn lines(messages: &[JsonMessage]) -> Vec<String> {
        messages
            .iter()
            .map(|m| String::from_utf8(m.to_line()).expect("utf-8"))
            .collect()
    }

    #[test]
    fn maps_a_pull_like_docker() {
        let mut progress = PullProgress::new(
            Reference::parse("alpine")
                .expect("valid")
                .with_default_tag(),
        );
        assert_eq!(
            lines(&[progress.start()]),
            ["{\"status\":\"Pulling from library/alpine\",\"id\":\"latest\"}\r\n"]
        );
        let mut all = Vec::new();
        for e in [
            event(
                "fetching image content",
                "application/vnd.oci.image.index.v1+json",
                INDEX,
                0,
                0,
            ),
            event(
                "waiting",
                "application/vnd.oci.image.manifest.v1+json",
                "sha256:m",
                0,
                500,
            ),
            event("waiting", LAYER, L1, 0, 100),
            event("already exists", LAYER, L2, 50, 50),
            event("downloading", LAYER, L1, 40, 100),
            event("downloading", LAYER, L1, 100, 100),
            event("complete", LAYER, L1, 100, 100),
            event("complete", LAYER, L1, 100, 100),
            event("extracting", LAYER, L1, 30, 100),
            event("extracted", LAYER, L1, 100, 100),
            event(
                "saved",
                "application/vnd.oci.image.index.v1+json",
                INDEX,
                0,
                0,
            ),
        ] {
            all.extend(progress.event(&e));
        }
        all.extend(progress.finish(false));
        let statuses: Vec<(String, String)> = all
            .iter()
            .map(|m| (m.id.clone(), m.status.clone()))
            .collect();
        let s = |id: &str, status: &str| (id.to_owned(), status.to_owned());
        assert_eq!(
            statuses,
            [
                s("6e771e15690e", "Pulling fs layer"),
                s("6e771e15690e", "Waiting"),
                s("aaaabbbbcccc", "Already exists"),
                s("6e771e15690e", "Downloading"),
                s("6e771e15690e", "Downloading"),
                s("6e771e15690e", "Download complete"),
                s("6e771e15690e", "Extracting"),
                s("6e771e15690e", "Pull complete"),
                s("", &format!("Digest: {INDEX}")),
                s("", "Status: Downloaded newer image for alpine:latest"),
            ]
        );
        assert_eq!(
            lines(&all[3..4]),
            [
                "{\"status\":\"Downloading\",\"progressDetail\":{\"current\":40,\"total\":100},\"id\":\"6e771e15690e\"}\r\n"
            ]
        );
        assert_eq!(
            lines(&all[1..2]),
            ["{\"status\":\"Waiting\",\"progressDetail\":{},\"id\":\"6e771e15690e\"}\r\n"]
        );
    }

    #[test]
    fn finishes_layers_without_extraction_events() {
        let mut progress = PullProgress::new(Reference::parse("ghcr.io/o/a:v1").expect("valid"));
        progress.event(&event("complete", LAYER, L1, 9, 9));
        let done = progress.finish(true);
        assert_eq!(done[0].status, "Pull complete");
        assert_eq!(
            done[1].status,
            "Status: Image is up to date for ghcr.io/o/a:v1"
        );
        assert!(
            progress.finish(true)[0].status.starts_with("Status:"),
            "only once"
        );
    }

    #[test]
    fn a_download_completes_before_extraction() {
        let mut progress = PullProgress::new(Reference::parse("a:1").expect("valid"));
        let mut all = progress.event(&event("waiting", LAYER, L1, 0, 9));
        all.extend(progress.event(&event("extracting", LAYER, L1, 3, 9)));
        all.extend(progress.event(&event("extracted", LAYER, L1, 9, 9)));
        let statuses: Vec<&str> = all.iter().map(|m| m.status.as_str()).collect();
        assert_eq!(
            statuses,
            [
                "Pulling fs layer",
                "Waiting",
                "Download complete",
                "Extracting",
                "Pull complete"
            ]
        );
        let mut progress = PullProgress::new(Reference::parse("a:1").expect("valid"));
        progress.event(&event("downloading", LAYER, L1, 3, 9));
        let done = progress.finish(false);
        assert_eq!(done[0].status, "Download complete");
        assert_eq!(done[1].status, "Pull complete");
    }

    #[test]
    fn errors_end_the_stream_in_dockers_shape() {
        assert_eq!(
            lines(&[JsonMessage::error("pull access denied")]),
            [
                "{\"errorDetail\":{\"message\":\"pull access denied\"},\"error\":\"pull access denied\"}\r\n"
            ]
        );
    }
}
