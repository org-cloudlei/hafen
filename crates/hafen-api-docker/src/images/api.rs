//! The image endpoints as HTTP: requests to [`ImageStore`] calls, results to Docker's responses.

use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use hyper::{Response, StatusCode};

use super::{
    DeleteItem, ImageError, ImageStore, JsonMessage, LoginRequest, LoginResponse, PullRequest,
    PullStream, REGISTRY_AUTH_HEADER, Route, SaveStream, tag_target,
};
use crate::query::Query;
use crate::{ApiRequest, ApiResponse, body, error_response, json_response};

/// Messages buffered for a client that reads slowly.
const STREAM_BUFFER: usize = 16;

fn image_error(error: &ImageError) -> ApiResponse {
    error_response(error.status(), error.to_string())
}

/// Answers one image request.
pub(crate) async fn handle<I: ImageStore>(
    store: &I,
    route: Route<'_>,
    request: &ApiRequest,
) -> ApiResponse {
    let query = Query::parse(request.query.as_deref());
    let result = match route {
        Route::Auth => match LoginRequest::from_body(&request.body) {
            Ok(login) => store
                .login(login)
                .await
                .map(|()| json_response(StatusCode::OK, &LoginResponse::succeeded())),
            Err(error) => Err(error),
        },
        Route::Save(name) => {
            let names: Vec<String> = match name {
                Some(name) => vec![name.to_owned()],
                None => query
                    .pairs()
                    .iter()
                    .filter(|(key, value)| key == "names" && !value.is_empty())
                    .map(|(_, value)| value.clone())
                    .collect(),
            };
            if names.is_empty() {
                Err(ImageError::InvalidArgument("no images to save".into()))
            } else {
                store.save(names).await.map(tar_response)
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
                Ok(pull) => Ok(streamed(store.pull(pull)).await),
                Err(error) => Err(error),
            }
        }
        Route::Load => match request.upload.as_ref().and_then(super::Upload::take) {
            Some(archive) => Ok(streamed(store.load(archive)).await),
            None => Err(ImageError::InvalidArgument(
                "the request has no archive".into(),
            )),
        },
        Route::List => store
            .list()
            .await
            .map(|list| json_response(StatusCode::OK, &list)),
        Route::Inspect(name) => store
            .inspect(name)
            .await
            .map(|image| json_response(StatusCode::OK, &image)),
        Route::Remove(name) => store
            .remove(name, query.bool("force"))
            .await
            .map(|items| json_response(StatusCode::OK, &delete_items(&items))),
        Route::Tag(name) => match tag_target(query.pairs()) {
            Ok(target) => store.tag(name, target).await.map(|()| {
                let mut response = Response::new(body::full(Bytes::new()));
                *response.status_mut() = StatusCode::CREATED;
                response
            }),
            Err(error) => Err(error),
        },
    };
    result.unwrap_or_else(|error| image_error(&error))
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
/// message, as Moby does once the status line is out.
async fn streamed(mut messages: PullStream) -> ApiResponse {
    let first = match messages.recv().await {
        Some(Ok(message)) => Some(message),
        Some(Err(error)) => return image_error(&error),
        None => None,
    };
    let (sender, body) = body::stream(STREAM_BUFFER);
    tokio::spawn(async move {
        if let Some(first) = first
            && sender.send(Bytes::from(first.to_line())).await.is_err()
        {
            return;
        }
        while let Some(message) = messages.recv().await {
            let (line, last) = match message {
                Ok(message) => (message.to_line(), false),
                Err(error) => (JsonMessage::error(error.to_string()).to_line(), true),
            };
            // A failed send means the client is gone; dropping `messages` stops the producer.
            if sender.send(Bytes::from(line)).await.is_err() || last {
                return;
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
        let (status, body) = text(streamed(receiver).await).await;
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
        let (status, body) = text(streamed(receiver).await).await;
        assert_eq!(status, StatusCode::OK);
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
