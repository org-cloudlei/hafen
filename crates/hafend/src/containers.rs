//! `hafen.v1.ContainerService`: the container list, from the Docker API's in-memory containers
//! (the same view `docker ps` gets), without a round trip through its HTTP socket.

use std::sync::Arc;

use hafen_api::v1::container_service_server::ContainerService;
use hafen_api::v1::{ContainerSummary, ListContainersRequest, ListContainersResponse};
use hafen_api_docker::containers::Summary;
use hafen_api_docker::networks::driver::NetworkDriver;
use hafen_api_docker::{Api, ContainerRuntime, Engine, ImageStore};
use tonic::{Request, Response, Status};

/// Serves the containers of `api`.
#[derive(Debug)]
pub(crate) struct Containers<E, R, I, N> {
    pub(crate) api: Arc<Api<E, R, I, N>>,
}

/// A container as `hafen.v1` sends it.
fn api_summary(summary: Summary) -> ContainerSummary {
    ContainerSummary {
        id: summary.id,
        name: summary.name,
        image: summary.image,
        state: summary.state,
        status: summary.status,
        ports: summary.ports,
    }
}

#[tonic::async_trait]
impl<E, R, I, N> ContainerService for Containers<E, R, I, N>
where
    E: Engine,
    R: ContainerRuntime,
    I: ImageStore,
    N: NetworkDriver,
    Api<E, R, I, N>: Send + Sync + 'static,
{
    async fn list(
        &self,
        request: Request<ListContainersRequest>,
    ) -> Result<Response<ListContainersResponse>, Status> {
        let all = request.into_inner().all;
        let containers = self
            .api
            .container_summaries(all)
            .into_iter()
            .map(api_summary)
            .collect();
        Ok(Response::new(ListContainersResponse { containers }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_every_field() {
        let summary = Summary {
            id: "a".repeat(64),
            name: "web".to_owned(),
            image: "nginx:alpine".to_owned(),
            state: "running".to_owned(),
            status: "Up 2 minutes".to_owned(),
            ports: vec!["0.0.0.0:8080->80/tcp".to_owned()],
        };
        assert_eq!(
            api_summary(summary),
            ContainerSummary {
                id: "a".repeat(64),
                name: "web".to_owned(),
                image: "nginx:alpine".to_owned(),
                state: "running".to_owned(),
                status: "Up 2 minutes".to_owned(),
                ports: vec!["0.0.0.0:8080->80/tcp".to_owned()],
            }
        );
    }
}
