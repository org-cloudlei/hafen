//! The container's side of `docker commit` (`POST /commit`), as Moby's
//! `CreateImageFromContainer` does it: find the container, refuse one that is being removed or
//! dead, hand its config and image to the image store, and publish the container's `commit`
//! event once the image exists. Other lifecycle operations of the container wait meanwhile.

use std::future::Future;

use super::{Containers, Error, Status};
use crate::containers::runtime::ContainerRuntime;
use crate::images::commit::container_config;
use crate::images::{CommitSource, ImageError};
use crate::networks::driver::NetworkDriver;

/// Why a commit failed: the container (lookup, state) or the image store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitError {
    Container(Error),
    Image(ImageError),
}

impl From<Error> for CommitError {
    fn from(error: Error) -> Self {
        Self::Container(error)
    }
}

impl<R: ContainerRuntime, N: NetworkDriver> Containers<R, N> {
    /// Commits container `reference` with `run` (the image store's side), which gets what the
    /// image is made from and returns the new image's ID. Publishes the container's `commit`
    /// event with `comment` and `image_ref` (the new name, familiar, or empty) once it
    /// succeeded, and returns the ID.
    pub async fn commit<F, Fut>(
        &self,
        reference: &str,
        comment: &str,
        image_ref: &str,
        run: F,
    ) -> Result<String, CommitError>
    where
        F: FnOnce(CommitSource) -> Fut,
        Fut: Future<Output = Result<String, ImageError>>,
    {
        if reference.is_empty() {
            // Moby's `invalidIdentifier`.
            return Err(
                Error::InvalidParameter("invalid name or ID supplied: \"\"".to_owned()).into(),
            );
        }
        let container = self.get(reference)?;
        let _ops = container.ops.lock().await;
        let state = container.state();
        if state.removed {
            return Err(Error::NoSuchContainer(reference.to_owned()).into());
        }
        let id = container.id().to_owned();
        match state.status {
            Status::Dead => {
                return Err(Error::Conflict(format!(
                    "You cannot commit container {id} which is Dead"
                ))
                .into());
            }
            Status::Removing => {
                return Err(Error::Conflict(format!(
                    "You cannot commit container {id} which is being removed"
                ))
                .into());
            }
            _ => {}
        }
        let record = &container.record;
        let source = CommitSource {
            id: id.clone(),
            image: record.image_id.clone(),
            config: container_config(&record.config),
            cmd: record.config.cmd.clone().unwrap_or_default(),
        };
        let image = run(source).await.map_err(CommitError::Image)?;
        self.emit(
            record,
            "commit",
            &[
                ("comment", comment.to_owned()),
                ("imageID", image.clone()),
                ("imageRef", image_ref.to_owned()),
            ],
        );
        Ok(image)
    }
}
