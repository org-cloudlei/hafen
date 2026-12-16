//! `docker commit` (`POST /commit`): a container's root file system changes become a new
//! image, as Moby v28.5.2 builds it with the containerd image store (`daemon/commit.go`,
//! `daemon/containerd/image_commit.go`).
//!
//! - **Request** ([`CommitOptions`]): `container`, `repo` and `tag` (the new name; none: the
//!   image is dangling), `author`, `comment`, `changes` (Dockerfile instructions, as for
//!   `docker import`), `pause` (default true) and optionally a container config as the body.
//! - **Config** ([`CommitOptions::request`]): the body's config, or the container's, with the
//!   changes applied ([`changes::apply_to`]), then completed from the container's config
//!   ([`merge`], Moby's `merge`).
//! - **Image** ([`CommitRequest`], built by the [`ImageStore`](super::ImageStore)): the parent
//!   image's layers plus one layer with the container's changes (none if it changed nothing),
//!   the parent's history plus one entry (`created_by` the container's command, `author`,
//!   `comment`, `empty_layer`), the parent's platform without its variant, and the new config
//!   ([`CommitRequest::config_document`], [`manifest`]). Mounts (binds, volumes, tmpfs) are not
//!   part of the root file system, so their data is never committed.
//! - **Output:** `201 {"Id": "sha256:…"}`; the events are Moby's: `create` and (with a name)
//!   `tag` for the image, then `commit` for the container ([`events`]).

use std::collections::BTreeMap;

use hafen_core::events::{Event, EventType};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::import::changes::{self, ContainerConfig, Healthcheck};
use super::import::{Descriptor, MANIFEST_MEDIA_TYPE};
use super::{ImageError, Reference};
use crate::containers::config::Config;

/// Image label naming the image a committed image was made from (Moby's
/// `imageLabelClassicBuilderParent`).
pub const PARENT_LABEL: &str = "org.mobyproject.image.parent";

/// Diff ID of a layer without changes: a tar with nothing but its end-of-archive marker (two
/// zero blocks), Moby's `archive.IsEmpty`.
pub const EMPTY_LAYER: &str =
    "sha256:5f70bf18a086007016e948b04aed3b82103a36bea41755b6cddfaf10ace3c6ef";

/// Media type of the committed layer (containerd's differ compresses with gzip).
pub const LAYER_MEDIA_TYPE: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

/// Top-level fields of `container.Config`: a body with one of them carries a config (Go decodes
/// the commit body into `container.CreateRequest`, which embeds the config by pointer).
const CONFIG_FIELDS: [&str; 22] = [
    "Hostname",
    "Domainname",
    "User",
    "AttachStdin",
    "AttachStdout",
    "AttachStderr",
    "ExposedPorts",
    "Tty",
    "OpenStdin",
    "StdinOnce",
    "Env",
    "Cmd",
    "Healthcheck",
    "ArgsEscaped",
    "Image",
    "Volumes",
    "WorkingDir",
    "Entrypoint",
    "NetworkDisabled",
    "OnBuild",
    "Labels",
    "StopSignal",
];

/// A validated `POST /commit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitOptions {
    /// Name, ID or ID prefix of the container.
    pub container: String,
    /// The new image's name, with a tag; `None` for a dangling image.
    pub reference: Option<Reference>,
    pub author: String,
    pub comment: String,
    /// Pause a running container while its changes are read (Moby's default).
    pub pause: bool,
    pub changes: Vec<String>,
    /// The config the request body carries, if any; the container's is used otherwise.
    pub config: Option<ContainerConfig>,
}

impl CommitOptions {
    /// Builds the options from the query, the body's content type and the body, as Moby's
    /// `postCommit` reads them.
    pub fn parse(
        query: &[(String, String)],
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<Self, ImageError> {
        let get = |key: &str| {
            query
                .iter()
                .find(|(k, _)| k == key)
                .map_or("", |(_, v)| v.as_str())
        };
        // `CheckForJSON`: a body must be JSON.
        if !body.is_empty() && !content_type.is_some_and(crate::is_json) {
            return Err(ImageError::InvalidArgument(format!(
                "unsupported Content-Type header ({}): must be 'application/json'",
                content_type.unwrap_or_default()
            )));
        }
        let config = body_config(body)?;
        let reference = match get("repo") {
            "" => None,
            repo => {
                let repo = Reference::parse(repo)?;
                if repo.digest().is_some() {
                    // Moby's `RepoTagReference` shares this text with `docker import`.
                    return Err(ImageError::InvalidArgument(
                        "cannot import digest reference".into(),
                    ));
                }
                Some(match get("tag") {
                    "" => repo.with_default_tag(),
                    tag => Reference::parse(&format!("{}:{tag}", repo.name()))?,
                })
            }
        };
        // `BoolValueOrDefault(r, "pause", true)`: only a given `pause` can turn it off.
        let pause = query
            .iter()
            .find(|(k, _)| k == "pause")
            .is_none_or(|(_, v)| {
                !matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "" | "0" | "no" | "false" | "none"
                )
            });
        Ok(Self {
            container: get("container").to_owned(),
            reference,
            author: get("author").to_owned(),
            comment: get("comment").to_owned(),
            pause,
            changes: query
                .iter()
                .filter(|(k, _)| k == "changes")
                .map(|(_, v)| v.clone())
                .collect(),
            config,
        })
    }

    /// The image the store builds from `source`: the body's config (or the container's) with
    /// the changes applied, completed from the container's config. A change Moby rejects is a
    /// bad request.
    pub fn request(&self, source: CommitSource) -> Result<CommitRequest, ImageError> {
        let base = self.config.clone().unwrap_or_else(|| source.config.clone());
        let mut config =
            changes::apply_to(base, &self.changes).map_err(ImageError::InvalidArgument)?;
        merge(&mut config, &source.config);
        Ok(CommitRequest {
            container: source.id,
            image: source.image,
            reference: self.reference.clone(),
            pause: self.pause,
            author: self.author.clone(),
            comment: self.comment.clone(),
            created_by: source.cmd.join(" "),
            config,
        })
    }

    /// The new name as the `commit` event's `imageRef` names it (familiar), or empty.
    #[must_use]
    pub fn image_ref(&self) -> String {
        self.reference
            .as_ref()
            .map_or_else(String::new, Reference::familiar)
    }
}

/// The body's config: `None` for no body, `null`, or an object without a config field.
fn body_config(body: &[u8]) -> Result<Option<ContainerConfig>, ImageError> {
    let invalid =
        |error: serde_json::Error| ImageError::InvalidArgument(format!("invalid JSON: {error}"));
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let Some(object) = crate::json_body::decode::<Option<Map<String, Value>>>(body)
        .map_err(|error| ImageError::InvalidArgument(error.to_string()))?
    else {
        return Ok(None);
    };
    if !object
        .keys()
        .any(|key| CONFIG_FIELDS.contains(&key.as_str()))
    {
        return Ok(None);
    }
    let config: Config = serde_json::from_value(Value::Object(object)).map_err(invalid)?;
    Ok(Some(container_config(&config)))
}

/// What `docker commit` takes from the container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSource {
    /// The container's ID: its ID and the key of its root file system snapshot in the store.
    pub id: String,
    /// ID of the image the container was created from.
    pub image: String,
    /// The container's config (with its image's defaults merged in at create).
    pub config: ContainerConfig,
    /// The container's `Cmd`.
    pub cmd: Vec<String>,
}

/// What the store commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRequest {
    /// The container's ID.
    pub container: String,
    /// ID of the parent image (the container's).
    pub image: String,
    /// The name, with a tag; `None` for a dangling image.
    pub reference: Option<Reference>,
    /// Pause the container's task while its changes are read, unless it is paused already.
    pub pause: bool,
    /// Empty: the parent image's author.
    pub author: String,
    pub comment: String,
    /// The history entry's `created_by`: the container's command.
    pub created_by: String,
    /// The new image's container config.
    pub config: ContainerConfig,
}

/// One entry of an image's history, as Moby writes it.
#[derive(Debug, Serialize)]
struct History<'a> {
    created: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    created_by: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    author: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    comment: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    empty_layer: bool,
}

impl CommitRequest {
    /// The new image's OCI config (Moby's `generateCommitImageConfig`): from `parent` (the
    /// parent image's OCI config) its author unless the request names one, its architecture
    /// and OS (not its variant), its layers' diff IDs plus `diff_id` (`None`: no changes), and
    /// its history plus this commit; `created` is an RFC 3339 time.
    #[must_use]
    pub fn config_document(&self, parent: &Value, diff_id: Option<&str>, created: &str) -> Value {
        let text = |key: &str| parent.get(key).and_then(Value::as_str).unwrap_or_default();
        let author = if self.author.is_empty() {
            text("author")
        } else {
            &self.author
        };
        let or_default = |value: &str, default: &str| {
            if value.is_empty() {
                default.to_owned()
            } else {
                value.to_owned()
            }
        };
        let architecture = or_default(text("architecture"), crate::GO_ARCH);
        let os = or_default(text("os"), crate::OS_TYPE);
        let list =
            |value: Option<&Value>| value.and_then(Value::as_array).cloned().unwrap_or_default();
        let mut diff_ids = list(parent.pointer("/rootfs/diff_ids"));
        diff_ids.extend(diff_id.map(|id| json!(id)));
        let mut history = list(parent.get("history"));
        history.push(json!(History {
            created,
            created_by: &self.created_by,
            author,
            comment: &self.comment,
            empty_layer: diff_id.is_none(),
        }));
        let mut config = json!({
            "created": created,
            "architecture": architecture,
            "os": os,
            "config": self.config,
            "rootfs": {"type": "layers", "diff_ids": diff_ids},
            "history": history,
        });
        if !author.is_empty() {
            config["author"] = json!(author);
        }
        config
    }
}

/// The OCI image manifest of `config` and `layers` (the parent's descriptors as they are, then
/// the new layer's).
#[must_use]
pub fn manifest(config: &Descriptor, layers: &[Value]) -> Value {
    json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_MEDIA_TYPE,
        "config": config,
        "layers": layers,
    })
}

/// Completes `user` (the commit's config) from `container` (the container's), as Moby's
/// `merge` in `daemon/commit.go` does.
pub fn merge(user: &mut ContainerConfig, container: &ContainerConfig) {
    if user.user.is_empty() {
        user.user.clone_from(&container.user);
    }
    user.exposed_ports
        .extend(container.exposed_ports.iter().cloned());
    if user.env.is_empty() {
        user.env.clone_from(&container.env);
    } else {
        let key = |var: &str| var.split_once('=').map_or(var, |(key, _)| key).to_owned();
        for var in &container.env {
            if !user.env.iter().any(|own| key(own) == key(var)) {
                user.env.push(var.clone());
            }
        }
    }
    for (label, value) in &container.labels {
        user.labels
            .entry(label.clone())
            .or_insert_with(|| value.clone());
    }
    if user.entrypoint.is_empty() {
        if user.cmd.is_empty() {
            user.cmd.clone_from(&container.cmd);
        }
        user.entrypoint.clone_from(&container.entrypoint);
    }
    if let Some(theirs) = &container.healthcheck {
        match &mut user.healthcheck {
            None => user.healthcheck = Some(theirs.clone()),
            Some(own) => {
                if own.test.is_empty() {
                    own.test.clone_from(&theirs.test);
                }
                for (own, theirs) in [
                    (&mut own.interval, theirs.interval),
                    (&mut own.timeout, theirs.timeout),
                    (&mut own.start_period, theirs.start_period),
                    (&mut own.start_interval, theirs.start_interval),
                    (&mut own.retries, theirs.retries),
                ] {
                    if *own == 0 {
                        *own = theirs;
                    }
                }
            }
        }
    }
    if user.working_dir.is_empty() {
        user.working_dir.clone_from(&container.working_dir);
    }
    user.volumes.extend(container.volumes.iter().cloned());
    if user.stop_signal.is_empty() {
        user.stop_signal.clone_from(&container.stop_signal);
    }
}

/// The image-relevant part of a container config (`container.Config`).
#[must_use]
pub fn container_config(config: &Config) -> ContainerConfig {
    let strings = |value: Option<&Value>| -> Vec<String> {
        match value {
            Some(Value::String(one)) => vec![one.clone()],
            Some(Value::Array(many)) => many
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        }
    };
    ContainerConfig {
        user: config.user.clone(),
        exposed_ports: config.exposed_ports.keys().cloned().collect(),
        env: config.env.clone(),
        entrypoint: config.entrypoint.clone().unwrap_or_default(),
        cmd: config.cmd.clone().unwrap_or_default(),
        volumes: config
            .volumes
            .iter()
            .flat_map(BTreeMap::keys)
            .cloned()
            .collect(),
        working_dir: config.working_dir.clone(),
        labels: config.labels.clone(),
        stop_signal: config.stop_signal.clone().unwrap_or_default(),
        healthcheck: config.extra.get("Healthcheck").and_then(healthcheck),
        on_build: config.on_build.clone().unwrap_or_default(),
        shell: strings(config.extra.get("Shell")),
    }
}

/// A `container.HealthConfig` (durations in nanoseconds); `None` for `null` or no object.
fn healthcheck(value: &Value) -> Option<Healthcheck> {
    let object = value.as_object()?;
    let int = |key: &str| object.get(key).and_then(Value::as_i64).unwrap_or(0);
    Some(Healthcheck {
        test: object
            .get("Test")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |test| {
                test.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            }),
        interval: int("Interval"),
        timeout: int("Timeout"),
        start_period: int("StartPeriod"),
        start_interval: int("StartInterval"),
        retries: int("Retries"),
    })
}

/// The image's events of a successful commit, in Moby's order: `create` (named by its ID),
/// then `tag` if it got a name; the image's labels are attributes, as Moby sends them.
#[must_use]
pub fn events(id: &str, request: &CommitRequest) -> Vec<Event> {
    let event = |action: &str, name: String| {
        let mut attributes = request.config.labels.clone();
        attributes.insert("name".to_owned(), name);
        Event::now(EventType::Image, action, id, attributes)
    };
    let mut events = vec![event("create", id.to_owned())];
    if let Some(reference) = &request.reference {
        events.push(event("tag", reference.familiar()));
    }
    events
}

#[cfg(test)]
mod tests;
