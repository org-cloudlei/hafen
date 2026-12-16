//! Moby's `moby` exporter on `BuildKit`'s `image` exporter, and the image events of an export.
//!
//! Moby registers an exporter named `moby` in its embedded `BuildKit`
//! (`builder/builder-next/exporter/wrapper.go`): `BuildKit`'s `image` exporter with the names
//! sanitized, `unpack=true` and dangling images named `moby-dangling@<digest>`; once it exported
//! an image it logs an image `create` event for the image and a `tag` event for every name.
//! `buildkitd` in the guest knows no `moby` exporter, so [`moby_attrs`] makes the same change
//! before a solve reaches it ([`MobyHook`] for `/grpc` clients, `POST /build` directly), and
//! [`publish`] sends the events from the solve's exporter response.

use std::collections::{BTreeMap, HashMap};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hafen_buildkit::proxy::{SolveDone, SolveHook};
use hafen_buildkit::wire::Exporter;
use hafen_core::events::{Event, EventBus, EventType};

use crate::images::reference::Reference;

/// Moby's exporter name.
pub(crate) const MOBY: &str = "moby";

/// `BuildKit`'s image exporter.
pub(crate) const IMAGE: &str = "image";

/// Exporter response: the digest of the exported image (Moby's image ID).
const IMAGE_DIGEST_KEY: &str = "containerimage.digest";

/// Exporter response: the names the image got, comma separated.
const IMAGE_NAME_KEY: &str = "image.name";

/// Exporter response: the image config, base64 encoded.
const IMAGE_CONFIG_KEY: &str = "containerimage.config";

/// Prefix of the name of an image built without one (`moby-dangling@sha256:…`); the image store
/// lists such records as dangling (`<none>`).
const DANGLING_PREFIX: &str = "moby-dangling";

/// The names of `t` (or an exporter's `name`) as Moby's `SanitizeRepoAndTags` returns them: full
/// references with a tag (`docker.io/library/app:latest`), without empty names and duplicates.
/// A reference with a digest is refused.
pub(crate) fn sanitize_names<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<Reference>, String> {
    let mut sanitized: Vec<Reference> = Vec::new();
    for name in names {
        if name.is_empty() {
            continue;
        }
        let reference = Reference::parse(name).map_err(|error| error.to_string())?;
        if reference.digest().is_some() {
            return Err("build tag cannot contain a digest".to_owned());
        }
        let reference = reference.with_default_tag();
        if !sanitized.contains(&reference) {
            sanitized.push(reference);
        }
    }
    Ok(sanitized)
}

/// Turns the attributes of a `moby` exporter into those of `BuildKit`'s `image` exporter, as
/// Moby's wrapper does.
pub(crate) fn moby_attrs(attrs: &mut BTreeMap<String, String>) -> Result<(), String> {
    let names = attrs.get("name").map_or("", String::as_str);
    let names = sanitize_names(names.split(','))?;
    attrs.insert(
        "name".to_owned(),
        names
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(","),
    );
    attrs.insert("unpack".to_owned(), "true".to_owned());
    attrs
        .entry("dangling-name-prefix".to_owned())
        .or_insert_with(|| DANGLING_PREFIX.to_owned());
    // BuildKit's key, misspelled as it is.
    attrs.insert("danging-name-empty-only".to_owned(), "true".to_owned());
    Ok(())
}

/// The image ID in an exporter response.
pub(crate) fn image_id(response: &HashMap<String, String>) -> Option<&str> {
    response
        .get(IMAGE_DIGEST_KEY)
        .map(String::as_str)
        .filter(|id| !id.is_empty())
}

/// The labels of the image config in an exporter response (none if it carries no config).
fn labels(response: &HashMap<String, String>) -> BTreeMap<String, String> {
    let Some(config) = response
        .get(IMAGE_CONFIG_KEY)
        .and_then(|config| STANDARD.decode(config).ok())
        .and_then(|config| serde_json::from_slice::<serde_json::Value>(&config).ok())
    else {
        return BTreeMap::new();
    };
    config
        .pointer("/config/Labels")
        .and_then(serde_json::Value::as_object)
        .map_or_else(BTreeMap::new, |labels| {
            labels
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        })
}

/// Publishes Moby's events for an exported image: `create` for the image, `tag` for each of its
/// names (familiar form), the image's labels as attributes. Nothing without an image ID.
pub(crate) fn publish(events: &EventBus, response: &HashMap<String, String>) {
    let Some(id) = image_id(response) else {
        return;
    };
    let labels = labels(response);
    let event = |action: &str, name: &str| {
        let mut attributes = labels.clone();
        attributes.insert("name".to_owned(), name.to_owned());
        Event::now(EventType::Image, action, id, attributes)
    };
    events.publish(event("create", id));
    let names = response.get(IMAGE_NAME_KEY).map_or("", String::as_str);
    for name in names.split(',').filter(|name| !name.is_empty()) {
        match Reference::parse(name) {
            Ok(reference) if reference.digest().is_none() => {
                events.publish(event("tag", &reference.with_default_tag().familiar()));
            }
            // Names of dangling records (`moby-dangling@…`) and digests are no tags.
            _ => {}
        }
    }
}

/// The [`SolveHook`] of `/grpc` clients: `moby` exporters become `image` exporters
/// ([`moby_attrs`]), and an image they export gets its events.
#[derive(Debug, Clone)]
pub(crate) struct MobyHook {
    pub(crate) events: EventBus,
}

impl SolveHook for MobyHook {
    fn exporters(&self, exporters: &mut Vec<Exporter>) -> Result<Option<SolveDone>, tonic::Status> {
        let mut moby = false;
        for exporter in exporters.iter_mut().filter(|e| e.kind == MOBY) {
            moby_attrs(&mut exporter.attrs).map_err(tonic::Status::invalid_argument)?;
            IMAGE.clone_into(&mut exporter.kind);
            moby = true;
        }
        if !moby {
            return Ok(None);
        }
        let events = self.events.clone();
        Ok(Some(Box::new(move |response: &HashMap<String, String>| {
            publish(&events, response);
        })))
    }
}
