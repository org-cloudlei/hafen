//! The image endpoints as HTTP: requests to [`ImageStore`] calls, results to Docker's responses,
//! and Docker's image events (`pull`, `import`, `load`, `save`, `tag`, `untag`, `delete`) for
//! what succeeded. As in Moby's containerd image store, `load`, `save`, `import` and `delete`
//! name the image by its ID (both actor and `name`).

use std::collections::BTreeMap;
use std::time::SystemTime;

use hafen_core::events::{Event, EventBus, EventType};
use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use hyper::{Response, StatusCode};

use super::{
    DeleteItem, ImageError, ImageStore, ImportRequest, InspectOptions, JsonMessage, ListOptions,
    LoginRequest, LoginResponse, PullRequest, PullStream, REGISTRY_AUTH_HEADER, Route, SaveRequest,
    SaveStream, tag_target,
};
use crate::query::Query;
use crate::{ApiRequest, ApiResponse, body, error_response, json_response};

/// Messages buffered for a client that reads slowly.
const STREAM_BUFFER: usize = 16;

fn image_error(error: &ImageError) -> ApiResponse {
    error_response(error.status(), error.to_string())
}

/// What a streamed request publishes once it succeeded.
#[derive(Debug, Clone)]
enum Done {
    /// `pull` of this reference (familiar form).
    Pull(String),
    /// `pull` of every tag a `Status: … for …` message names (`docker pull --all-tags`).
    PullAll,
    /// `load` of every image a `Loaded image` message names.
    Load,
    /// `import` of the image whose ID the last status message is.
    Import,
}

/// An image event; `name` and the image's labels are its attributes, as Moby sends them.
fn image_event(action: &str, id: &str, name: &str, labels: BTreeMap<String, String>) -> Event {
    let mut attributes = labels;
    attributes.insert("name".to_owned(), name.to_owned());
    Event::now(EventType::Image, action, id, attributes)
}

/// The ID and labels of image `name`, for the events of a change to it.
async fn identify<I: ImageStore>(
    store: &I,
    name: &str,
) -> Option<(String, BTreeMap<String, String>)> {
    let image = store.inspect(name, InspectOptions::default()).await.ok()?;
    let labels = image
        .config
        .get("Labels")
        .and_then(serde_json::Value::as_object)
        .map_or_else(BTreeMap::new, |labels| {
            labels
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        });
    Some((image.id, labels))
}

/// Answers one image request.
pub(crate) async fn handle<I: ImageStore>(
    store: &I,
    route: Route<'_>,
    request: &ApiRequest,
    events: &EventBus,
) -> ApiResponse {
    let name = route.name().map(super::path_name);
    let route = route.with_name(name.as_deref());
    let query = Query::parse(request.query.as_deref());
    let version = crate::version::split_path(&request.path)
        .0
        .unwrap_or(crate::version::MAX_VERSION);
    let result = match route {
        Route::Auth => match LoginRequest::from_body(&request.body) {
            Ok(login) => store
                .login(login)
                .await
                .map(|()| json_response(StatusCode::OK, &LoginResponse::succeeded())),
            Err(error) => Err(error),
        },
        Route::Save(name) => match SaveRequest::new(name, query.pairs(), version) {
            Ok(save) => save_archive(store, save, events).await,
            Err(error) => Err(error),
        },
        // Moby pulls when `fromImage` is set and imports otherwise.
        Route::Create if query.get("fromImage").is_none_or(str::is_empty) => {
            let upload = request.upload.as_ref().and_then(super::Upload::take);
            match ImportRequest::from_query(query.pairs(), upload) {
                Ok(import) => {
                    Ok(streamed(store.import(import), events.clone(), Done::Import).await)
                }
                Err(error) => Err(error),
            }
        }
        Route::Create => {
            let auth = request
                .headers
                .get(REGISTRY_AUTH_HEADER)
                .map_or_else(String::new, |value| {
                    String::from_utf8_lossy(value.as_bytes()).into_owned()
                });
            match PullRequest::from_query(query.pairs(), &auth) {
                Ok(pull) => {
                    let done = if pull.all_tags() {
                        Done::PullAll
                    } else {
                        Done::Pull(pull.reference.familiar())
                    };
                    Ok(streamed(store.pull(pull), events.clone(), done).await)
                }
                Err(error) => Err(error),
            }
        }
        Route::Load => match request.upload.as_ref().and_then(super::Upload::take) {
            Some(archive) => Ok(streamed(store.load(archive), events.clone(), Done::Load).await),
            None => Err(ImageError::InvalidArgument(
                "the request has no archive".into(),
            )),
        },
        Route::List => match ListOptions::from_query(&query, version, SystemTime::now()) {
            Ok(options) => store
                .list(options.clone())
                .await
                .map(|list| json_response(StatusCode::OK, &options.shape(list))),
            Err(error) => Err(error),
        },
        Route::History(name) => history(store, name, &query, version).await,
        Route::Inspect(name) => match InspectOptions::from_query(&query, version) {
            Ok(options) => store
                .inspect(name, options)
                .await
                .map(|image| json_response(StatusCode::OK, &super::inspect::shape(image, version))),
            Err(error) => Err(error),
        },
        Route::Remove(name) if name.trim().is_empty() => Err(ImageError::InvalidArgument(
            "image name cannot be blank".into(),
        )),
        Route::Remove(name) => {
            let image = identify(store, name).await;
            store.remove(name, query.bool("force")).await.map(|items| {
                publish_removal(events, image, &items);
                json_response(StatusCode::OK, &delete_items(&items))
            })
        }
        Route::Tag(name) => match tag_target(query.pairs()) {
            Ok(target) => {
                let new_name = target.familiar();
                match store.tag(name, target).await {
                    Ok(()) => {
                        let (id, labels) = identify(store, &new_name)
                            .await
                            .unwrap_or_else(|| (name.to_owned(), BTreeMap::new()));
                        events.publish(image_event("tag", &id, &new_name, labels));
                        let mut response = Response::new(body::full(Bytes::new()));
                        *response.status_mut() = StatusCode::CREATED;
                        Ok(response)
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        },
    };
    result.unwrap_or_else(|error| image_error(&error))
}

/// `GET /images/{name}/history`; Moby reads `platform` from API 1.48 on, as for `save`.
async fn history<I: ImageStore>(
    store: &I,
    name: &str,
    query: &Query,
    version: crate::version::ApiVersion,
) -> Result<ApiResponse, ImageError> {
    let platform = if version >= super::save::PLATFORM_VERSION {
        super::save::decode_platforms(query.pairs())?
    } else {
        None
    };
    let history = store.history(name, platform).await?;
    Ok(json_response(StatusCode::OK, &history))
}

async fn save_archive<I: ImageStore>(
    store: &I,
    save: SaveRequest,
    events: &EventBus,
) -> Result<ApiResponse, ImageError> {
    let names = save.names.clone();
    let chunks = store.save(save).await?;
    publish_saved(store, events, &names).await;
    Ok(tar_response(chunks))
}

/// A saved archive as a streamed `200` (`application/x-tar`). A failure while streaming aborts
/// the response, so `docker save` reports it instead of writing a cut-off archive.
fn tar_response(mut chunks: SaveStream) -> ApiResponse {
    let (sender, body) = body::fallible_stream(STREAM_BUFFER);
    tokio::spawn(async move {
        while let Some(chunk) = chunks.recv().await {
            let (chunk, last) = match chunk {
                Ok(bytes) => (Ok(bytes), false),
                Err(error) => {
                    tracing::warn!(%error, "saving images failed");
                    (Err(error.to_string().into()), true)
                }
            };
            // A failed send means the client is gone; dropping `chunks` stops the producer.
            if sender.send(chunk).await.is_err() || last {
                return;
            }
        }
    });
    let mut response = Response::new(body);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-tar"),
    );
    response
}

/// One `save` event per saved image (Moby's `exportImage`), by ID; names of one image count
/// once.
async fn publish_saved<I: ImageStore>(store: &I, events: &EventBus, names: &[String]) {
    let mut saved = Vec::new();
    for name in names {
        if let Some((id, labels)) = identify(store, name).await
            && !saved.contains(&id)
        {
            events.publish(image_event("save", &id, &id, labels));
            saved.push(id);
        }
    }
}

/// `untag` and `delete` events for what a removal did, in its order. `image` is what the name
/// referred to before.
fn publish_removal(
    events: &EventBus,
    image: Option<(String, BTreeMap<String, String>)>,
    items: &[DeleteItem],
) {
    let deleted = items.iter().find_map(|item| match item {
        DeleteItem::Deleted(id) => Some(id.clone()),
        DeleteItem::Untagged(_) => None,
    });
    let (id, labels) = image.unwrap_or_else(|| (deleted.unwrap_or_default(), BTreeMap::new()));
    for item in items {
        let event = match item {
            DeleteItem::Untagged(name) => image_event("untag", &id, name, labels.clone()),
            DeleteItem::Deleted(deleted) => image_event("delete", deleted, deleted, labels.clone()),
        };
        events.publish(event);
    }
}

/// The image a `Loaded image: …` (or `Loaded image ID: …`) message names.
fn loaded_image(message: &JsonMessage) -> Option<&str> {
    let text = message.stream.trim_end();
    text.strip_prefix("Loaded image ID: ")
        .or_else(|| text.strip_prefix("Loaded image: "))
}

/// The image a pull's last message (`Status: Downloaded newer image for …`, `Status: Image is
/// up to date for …`) names.
fn pulled_image(message: &JsonMessage) -> Option<&str> {
    let status = message.status.strip_prefix("Status: ")?;
    status
        .strip_prefix("Downloaded newer image for ")
        .or_else(|| status.strip_prefix("Image is up to date for "))
}

/// `[{"Untagged": "…"}, {"Deleted": "…"}]`.
fn delete_items(items: &[DeleteItem]) -> Vec<serde_json::Value> {
    items
        .iter()
        .map(|item| match item {
            DeleteItem::Untagged(name) => serde_json::json!({ "Untagged": name }),
            DeleteItem::Deleted(id) => serde_json::json!({ "Deleted": id }),
        })
        .collect()
}

/// The messages as a streamed `200` (`application/json`, one message per line), or an error
/// status if the first message is an error. A later error ends the stream with an error
/// message, as Moby does once the status line is out. The events of `done` are published once
/// the stream ended without an error.
async fn streamed(mut messages: PullStream, events: EventBus, done: Done) -> ApiResponse {
    let first = match messages.recv().await {
        Some(Ok(message)) => Some(message),
        Some(Err(error)) => return image_error(&error),
        None => None,
    };
    let (sender, body) = body::stream(STREAM_BUFFER);
    tokio::spawn(async move {
        let mut loaded = Vec::new();
        let mut imported = None;
        let mut pulled = Vec::new();
        let mut note = |message: &JsonMessage| {
            if let Some(image) = loaded_image(message) {
                // Moby names a loaded image by its ID; stores that cannot tell it give the name.
                let id = if message.image_id.is_empty() {
                    image
                } else {
                    &message.image_id
                };
                loaded.push(id.to_owned());
            }
            if message.status.starts_with("sha256:") {
                imported = Some(message.status.clone());
            }
            if let Some(image) = pulled_image(message) {
                pulled.push(image.to_owned());
            }
        };
        if let Some(first) = first {
            note(&first);
            if sender.send(Bytes::from(first.to_line())).await.is_err() {
                return;
            }
        }
        loop {
            // A download can stall indefinitely between progress reports. Stop it even when
            // there is no next send on which to observe a disconnected client.
            let message = tokio::select! {
                () = sender.closed() => return,
                next = messages.recv() => match next {
                    Some(message) => message,
                    None => break,
                },
            };
            let (line, last) = match message {
                Ok(message) => {
                    note(&message);
                    (message.to_line(), false)
                }
                Err(error) => (JsonMessage::error(error.to_string()).to_line(), true),
            };
            // A failed send means the client is gone; dropping `messages` stops the producer.
            if sender.send(Bytes::from(line)).await.is_err() || last {
                return;
            }
        }
        match done {
            Done::Pull(reference) => {
                events.publish(image_event("pull", &reference, &reference, BTreeMap::new()));
            }
            Done::PullAll => {
                for image in pulled {
                    events.publish(image_event("pull", &image, &image, BTreeMap::new()));
                }
            }
            Done::Load => {
                for image in loaded {
                    events.publish(image_event("load", &image, &image, BTreeMap::new()));
                }
            }
            Done::Import => {
                if let Some(id) = imported {
                    events.publish(image_event("import", &id, &id, BTreeMap::new()));
                }
            }
        }
    });
    let mut response = Response::new(body);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt as _;
    use tokio::sync::mpsc;

    use super::*;

    async fn text(response: ApiResponse) -> (StatusCode, String) {
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("complete body")
            .to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn a_first_error_is_an_http_error() {
        let (sender, receiver) = mpsc::channel(2);
        sender
            .send(Err(ImageError::NotFound("pull access denied".into())))
            .await
            .expect("open");
        let (status, body) = text(streamed(receiver, EventBus::new(), Done::Load).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "{\"message\":\"pull access denied\"}\n");
    }

    #[tokio::test]
    async fn later_errors_end_the_stream() {
        let (sender, receiver) = mpsc::channel(4);
        sender
            .send(Ok(JsonMessage::status("a")))
            .await
            .expect("open");
        sender
            .send(Err(ImageError::Internal("broke".into())))
            .await
            .expect("open");
        sender
            .send(Ok(JsonMessage::status("never")))
            .await
            .expect("open");
        drop(sender);
        let bus = EventBus::new();
        let (_, mut subscription) = bus.subscribe(
            hafen_core::events::EventFilter::default(),
            hafen_core::events::Window::default(),
        );
        let (status, body) =
            text(streamed(receiver, bus.clone(), Done::Pull("a".into())).await).await;
        assert_eq!(status, StatusCode::OK);
        drop(bus);
        assert!(
            subscription.next().await.is_none(),
            "no pull event after an error"
        );
        assert_eq!(
            body,
            "{\"status\":\"a\"}\r\n{\"errorDetail\":{\"message\":\"broke\"},\"error\":\"broke\"}\r\n"
        );
    }

    #[tokio::test]
    async fn a_saved_archive_streams_until_it_fails() {
        let (sender, receiver) = mpsc::channel(4);
        sender.send(Ok(Bytes::from("tar"))).await.expect("open");
        drop(sender);
        let response = tar_response(receiver);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE),
            Some(&HeaderValue::from_static("application/x-tar"))
        );
        let (status, body) = text(response).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "tar"));

        let (sender, receiver) = mpsc::channel(4);
        sender.send(Ok(Bytes::from("ta"))).await.expect("open");
        sender
            .send(Err(ImageError::Internal("gone".into())))
            .await
            .expect("open");
        let collected = tar_response(receiver).into_body().collect().await;
        assert_eq!(
            collected.err().map(|e| e.to_string()).as_deref(),
            Some("gone")
        );
    }

    #[tokio::test]
    async fn a_successful_stream_publishes_its_events() {
        let (sender, receiver) = mpsc::channel(4);
        sender
            .send(Ok(JsonMessage::stream("Loaded image: alpine:latest\n")))
            .await
            .expect("open");
        sender
            .send(Ok(JsonMessage::stream("Loaded image ID: sha256:1\n")))
            .await
            .expect("open");
        let mut named = JsonMessage::stream("Loaded image: busybox:latest");
        "sha256:2".clone_into(&mut named.image_id);
        sender.send(Ok(named)).await.expect("open");
        drop(sender);
        let bus = EventBus::new();
        let (_, mut subscription) = bus.subscribe(
            hafen_core::events::EventFilter::default(),
            hafen_core::events::Window::default(),
        );
        let (status, _) = text(streamed(receiver, bus, Done::Load).await).await;
        assert_eq!(status, StatusCode::OK);
        // A store that names the image's ID is reported by it, as Moby does.
        for expected in ["alpine:latest", "sha256:1", "sha256:2"] {
            let event = subscription.next().await.expect("load event");
            assert_eq!(
                (event.action.as_str(), event.actor_id.as_str()),
                ("load", expected)
            );
            assert_eq!(event.attributes["name"], expected);
        }
    }

    #[tokio::test]
    async fn disconnect_between_progress_messages_stops_the_producer() {
        let (sender, receiver) = mpsc::channel(1);
        sender
            .send(Ok(JsonMessage::status("Downloading")))
            .await
            .expect("first message");
        let mut response = streamed(receiver, EventBus::new(), Done::Import).await;
        response
            .body_mut()
            .frame()
            .await
            .expect("progress")
            .expect("data");
        drop(response);
        tokio::time::timeout(std::time::Duration::from_secs(2), sender.closed())
            .await
            .expect("the client left during a stalled download");
    }

    #[tokio::test]
    async fn an_import_publishes_its_image_id() {
        let (sender, receiver) = mpsc::channel(4);
        sender
            .send(Ok(JsonMessage::status("Downloading from http://x/r.tar")))
            .await
            .expect("open");
        sender
            .send(Ok(JsonMessage::status("sha256:1")))
            .await
            .expect("open");
        drop(sender);
        let bus = EventBus::new();
        let (_, mut subscription) = bus.subscribe(
            hafen_core::events::EventFilter::default(),
            hafen_core::events::Window::default(),
        );
        let (status, body) = text(streamed(receiver, bus, Done::Import).await).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.ends_with("{\"status\":\"sha256:1\"}\r\n"), "{body}");
        let event = subscription.next().await.expect("import event");
        assert_eq!(
            (event.action.as_str(), event.actor_id.as_str()),
            ("import", "sha256:1")
        );
    }

    #[tokio::test]
    async fn a_pull_of_all_tags_publishes_one_event_per_tag() {
        let (sender, receiver) = mpsc::channel(4);
        for status in [
            "Status: Downloaded newer image for ghcr.io/o/a:1",
            "Digest: sha256:2",
            "Status: Image is up to date for ghcr.io/o/a:2",
        ] {
            sender
                .send(Ok(JsonMessage::status(status)))
                .await
                .expect("open");
        }
        drop(sender);
        let bus = EventBus::new();
        let (_, mut subscription) = bus.subscribe(
            hafen_core::events::EventFilter::default(),
            hafen_core::events::Window::default(),
        );
        let (status, _) = text(streamed(receiver, bus.clone(), Done::PullAll).await).await;
        assert_eq!(status, StatusCode::OK);
        drop(bus);
        for expected in ["ghcr.io/o/a:1", "ghcr.io/o/a:2"] {
            let event = subscription.next().await.expect("pull event");
            assert_eq!(
                (event.action.as_str(), event.actor_id.as_str()),
                ("pull", expected)
            );
        }
        assert!(subscription.next().await.is_none());
    }

    #[tokio::test]
    async fn removals_publish_untag_and_delete() {
        let bus = EventBus::new();
        let (_, mut subscription) = bus.subscribe(
            hafen_core::events::EventFilter::default(),
            hafen_core::events::Window::default(),
        );
        let labels = BTreeMap::from([("team".to_owned(), "infra".to_owned())]);
        publish_removal(
            &bus,
            Some(("sha256:1".into(), labels)),
            &[
                DeleteItem::Untagged("alpine:latest".into()),
                DeleteItem::Deleted("sha256:1".into()),
            ],
        );
        let untag = subscription.next().await.expect("untag");
        assert_eq!(
            (untag.action.as_str(), untag.actor_id.as_str()),
            ("untag", "sha256:1")
        );
        assert_eq!(untag.attributes["name"], "alpine:latest");
        assert_eq!(untag.attributes["team"], "infra");
        let delete = subscription.next().await.expect("delete");
        assert_eq!(
            (delete.action.as_str(), delete.actor_id.as_str()),
            ("delete", "sha256:1")
        );
    }

    #[test]
    fn delete_items_as_moby_writes_them() {
        let items = delete_items(&[
            DeleteItem::Untagged("alpine:latest".into()),
            DeleteItem::Deleted("sha256:1".into()),
        ]);
        assert_eq!(
            serde_json::to_string(&items).expect("json"),
            r#"[{"Untagged":"alpine:latest"},{"Deleted":"sha256:1"}]"#
        );
    }
}
