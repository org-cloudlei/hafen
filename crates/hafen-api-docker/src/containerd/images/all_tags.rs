//! `docker pull --all-tags`: list the repository's tags with the registry client
//! ([`crate::registry`], over the guest's network), then pull them one after the other through
//! the ordinary pull ([`pull::run`]), as Moby does with the containerd image store.
//!
//! The messages are those of the single pulls in a row (`Pulling from …` with the tag as its id,
//! the layers, `Digest: …`, `Status: … for <repo>:<tag>`). A failed listing, or a failed pull of
//! the first tag before anything was sent, becomes an HTTP error; a later failure ends the stream
//! with `error pulling <reference>: …`, and the remaining tags are not pulled (Moby stops there,
//! too). Tags that are not valid Docker tags are skipped.

use tokio::sync::mpsc;

use crate::images::{ImageError, JsonMessage, PullRequest, PullStream, Reference};
use crate::registry::{Client, RegistryError};

use super::{ContainerdImages, pull};

/// Starts listing and pulling and returns the messages.
pub(super) fn start(images: ContainerdImages, request: PullRequest) -> PullStream {
    let (sender, receiver) = mpsc::channel(pull::BUFFER);
    tokio::spawn(async move {
        let name = request.reference.to_string();
        if let Err(error) = run(&images, request, &sender).await {
            tracing::info!(repository = name, %error, "pull of all tags failed");
            let _ = sender.send(Err(error)).await;
        }
    });
    receiver
}

/// A failed tag listing in Docker's words: the registry's refusals read like a failed pull.
fn list_error(error: RegistryError, repository: &Reference) -> ImageError {
    match error {
        RegistryError::Unauthorized(message) | RegistryError::NotFound(message) => {
            ImageError::NotFound(format!(
                "pull access denied for {}, repository does not exist or may require 'docker login': {message}",
                repository.familiar_name()
            ))
        }
        RegistryError::Refused(message) | RegistryError::Failed(message) => {
            ImageError::Internal(message)
        }
    }
}

/// `error pulling <reference>: …`, Moby's wrapping, with the kind kept.
fn tag_error(error: ImageError, reference: &Reference) -> ImageError {
    let wrap = |message: String| format!("error pulling {reference}: {message}");
    match error {
        ImageError::NotFound(m) => ImageError::NotFound(wrap(m)),
        ImageError::Conflict(m) => ImageError::Conflict(wrap(m)),
        ImageError::InvalidArgument(m) => ImageError::InvalidArgument(wrap(m)),
        ImageError::Unauthorized(m) => ImageError::Unauthorized(wrap(m)),
        ImageError::Internal(m) => ImageError::Internal(wrap(m)),
    }
}

/// The references to pull: `repository` with each valid tag, in the registry's order, once.
fn tagged(repository: &Reference, tags: Vec<String>) -> Vec<Reference> {
    let mut seen = std::collections::HashSet::new();
    tags.into_iter()
        .filter(|tag| seen.insert(tag.clone()))
        .filter_map(
            |tag| match Reference::parse(&format!("{}:{tag}", repository.name())) {
                Ok(reference) if reference.tag() == Some(tag.as_str()) => Some(reference),
                _ => {
                    tracing::warn!(repository = %repository, tag, "invalid tag, won't pull");
                    None
                }
            },
        )
        .collect()
}

async fn run(
    images: &ContainerdImages,
    request: PullRequest,
    sender: &mpsc::Sender<Result<JsonMessage, ImageError>>,
) -> Result<(), ImageError> {
    let repository = request.reference.clone();
    let Some(dialer) = &images.registry else {
        return Err(ImageError::Internal(
            "this daemon cannot list the tags of a repository".into(),
        ));
    };
    let client = Client::new(dialer.0.as_ref(), &images.insecure_registries);
    tracing::info!(repository = %repository, "listing tags");
    let tags = client
        .tags(
            repository.domain(),
            repository.path(),
            &request.auth.credentials(),
        )
        .await
        .map_err(|error| list_error(error, &repository))?;
    let references = tagged(&repository, tags);
    tracing::info!(repository = %repository, tags = references.len(), "pulling all tags");
    for reference in references {
        if sender.is_closed() {
            return Ok(());
        }
        let pull = PullRequest {
            reference: reference.clone(),
            ..request.clone()
        };
        pull::run(images, pull, sender)
            .await
            .map_err(|error| tag_error(error, &reference))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(s: &str) -> Reference {
        Reference::parse(s).expect("valid")
    }

    #[test]
    fn listing_errors_read_like_docker() {
        let error = list_error(
            RegistryError::Unauthorized("unauthorized: authentication required".into()),
            &reference("me/app"),
        );
        assert_eq!(
            error,
            ImageError::NotFound(
                "pull access denied for me/app, repository does not exist or may require 'docker login': unauthorized: authentication required".into()
            )
        );
        assert!(matches!(
            list_error(RegistryError::Refused("no".into()), &reference("a")),
            ImageError::Internal(_)
        ));
    }

    #[test]
    fn tag_errors_name_the_reference() {
        let error = tag_error(
            ImageError::NotFound("no matching manifest".into()),
            &reference("alpine:3"),
        );
        assert_eq!(
            error,
            ImageError::NotFound(
                "error pulling docker.io/library/alpine:3: no matching manifest".into()
            )
        );
    }

    #[test]
    fn invalid_and_repeated_tags_are_skipped() {
        let references = tagged(
            &reference("ghcr.io/o/a"),
            vec![
                "v1".into(),
                "bad tag".into(),
                "v1".into(),
                ".hidden".into(),
                "x@sha256".into(),
                "latest".into(),
            ],
        );
        let names: Vec<String> = references.iter().map(Reference::familiar).collect();
        assert_eq!(names, ["ghcr.io/o/a:v1", "ghcr.io/o/a:latest"]);
    }
}
