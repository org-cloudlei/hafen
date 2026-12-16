//! `hafen.v1.ContainerService`: the container list, the start/stop/restart actions and the log
//! stream, served from the Docker API's in-memory containers (the same ones `docker ps`,
//! `docker start` and `docker logs` use), without a round trip through its HTTP socket.

use std::sync::Arc;

use hafen_api::v1::container_service_server::ContainerService;
use hafen_api::v1::{
    ContainerLogChunk, ContainerLogsRequest, ContainerSummary, ListContainersRequest,
    ListContainersResponse, RestartContainerRequest, RestartContainerResponse,
    StartContainerRequest, StartContainerResponse, StopContainerRequest, StopContainerResponse,
};
use hafen_api_docker::containers::logs::LogChunk;
use hafen_api_docker::containers::runtime::OutputStream;
use hafen_api_docker::containers::{self, Summary};
use hafen_api_docker::networks::driver::NetworkDriver;
use hafen_api_docker::{Api, ContainerRuntime, Engine, ImageStore};
use tokio::sync::mpsc;
use tokio_stream::Stream;
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::ReceiverStream;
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

/// A Docker API error as a gRPC status, with Docker's message.
fn status(error: &containers::Error) -> Status {
    use containers::Error;
    let message = error.to_string();
    match error {
        Error::NoSuchContainer(_) | Error::NotFound(_) => Status::not_found(message),
        Error::NoSuchImage(_)
        | Error::NoSuchExec(_)
        | Error::NoSuchNetwork(_)
        | Error::Conflict(_) => Status::failed_precondition(message),
        Error::InvalidParameter(_) => Status::invalid_argument(message),
        Error::Forbidden(_) => Status::permission_denied(message),
        Error::NotImplemented(_) => Status::unimplemented(message),
        // Callers treat "already in that state" as success; anything left is a bug.
        Error::NotModified | Error::Internal(_) => Status::internal(message),
    }
}

/// The container a request names; an empty reference is refused before the lookup.
fn container_id(id: String) -> Result<String, Status> {
    if id.is_empty() {
        return Err(Status::invalid_argument("container id is empty"));
    }
    Ok(id)
}

/// The outcome of a start, stop or restart: already in the requested state is success, as the
/// `docker` CLI treats Docker's `304 Not Modified`.
fn action_result(result: Result<(), containers::Error>) -> Result<(), Status> {
    match result {
        Ok(()) | Err(containers::Error::NotModified) => Ok(()),
        Err(error) => Err(status(&error)),
    }
}

/// A log chunk as `hafen.v1` sends it.
fn api_chunk(chunk: Result<LogChunk, containers::Error>) -> Result<ContainerLogChunk, Status> {
    let chunk = chunk.map_err(|error| status(&error))?;
    Ok(ContainerLogChunk {
        data: chunk.data.to_vec(),
        stderr: chunk.stream == OutputStream::Stderr,
    })
}

/// The gRPC stream of a log reader: dropping it (the client cancelled or went away) drops the
/// receiver, which ends the reader.
fn log_stream(
    receiver: mpsc::Receiver<Result<LogChunk, containers::Error>>,
) -> impl Stream<Item = Result<ContainerLogChunk, Status>> + Send + 'static {
    ReceiverStream::new(receiver).map(api_chunk)
}

/// The response stream of `Logs`.
type LogStream = std::pin::Pin<Box<dyn Stream<Item = Result<ContainerLogChunk, Status>> + Send>>;

impl<E, R, I, N> Containers<E, R, I, N>
where
    E: Engine,
    R: ContainerRuntime,
    I: ImageStore,
    N: NetworkDriver,
    Api<E, R, I, N>: Send + Sync + 'static,
{
    /// Runs `action` on its own task, so it finishes even if the client cancels the call (tonic
    /// drops the handler's future then), as a container half started or stopped would not
    /// match Docker's semantics.
    async fn run<F>(&self, action: impl FnOnce(Arc<Api<E, R, I, N>>) -> F) -> Result<(), Status>
    where
        F: Future<Output = Result<(), containers::Error>> + Send + 'static,
    {
        let task = tokio::spawn(action(Arc::clone(&self.api)));
        let result = task.await.map_err(|error| {
            Status::internal(format!("the container operation failed: {error}"))
        })?;
        action_result(result)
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
    type LogsStream = LogStream;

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

    async fn start(
        &self,
        request: Request<StartContainerRequest>,
    ) -> Result<Response<StartContainerResponse>, Status> {
        let id = container_id(request.into_inner().id)?;
        self.run(|api| async move { api.start_container(&id).await })
            .await?;
        Ok(Response::new(StartContainerResponse {}))
    }

    async fn stop(
        &self,
        request: Request<StopContainerRequest>,
    ) -> Result<Response<StopContainerResponse>, Status> {
        let id = container_id(request.into_inner().id)?;
        self.run(|api| async move { api.stop_container(&id).await })
            .await?;
        Ok(Response::new(StopContainerResponse {}))
    }

    async fn restart(
        &self,
        request: Request<RestartContainerRequest>,
    ) -> Result<Response<RestartContainerResponse>, Status> {
        let id = container_id(request.into_inner().id)?;
        self.run(|api| async move { api.restart_container(&id).await })
            .await?;
        Ok(Response::new(RestartContainerResponse {}))
    }

    async fn logs(
        &self,
        request: Request<ContainerLogsRequest>,
    ) -> Result<Response<Self::LogsStream>, Status> {
        let request = request.into_inner();
        let id = container_id(request.id)?;
        // 0 is proto3's unset: the whole log.
        let tail = (request.tail != 0).then(|| usize::try_from(request.tail).unwrap_or(usize::MAX));
        let receiver = self
            .api
            .container_log_chunks(&id, tail, request.follow)
            .map_err(|error| status(&error))?;
        Ok(Response::new(Box::pin(log_stream(receiver))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hafen_api_docker::containers::Error;
    use tonic::Code;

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

    #[test]
    fn maps_docker_errors_to_grpc_codes() {
        for (error, code) in [
            (Error::NoSuchContainer("x".to_owned()), Code::NotFound),
            (
                Error::NoSuchImage("alpine".to_owned()),
                Code::FailedPrecondition,
            ),
            (
                Error::NoSuchNetwork("n".to_owned()),
                Code::FailedPrecondition,
            ),
            (
                Error::Conflict("marked for removal".to_owned()),
                Code::FailedPrecondition,
            ),
            (
                Error::InvalidParameter("bad".to_owned()),
                Code::InvalidArgument,
            ),
            (Error::Forbidden("no".to_owned()), Code::PermissionDenied),
            (
                Error::NotImplemented("none".to_owned()),
                Code::Unimplemented,
            ),
            (Error::Internal("vm".to_owned()), Code::Internal),
        ] {
            let message = error.to_string();
            let status = status(&error);
            assert_eq!(status.code(), code, "{message}");
            assert_eq!(status.message(), message);
        }
        assert!(
            action_result(Err(Error::NotModified)).is_ok(),
            "already there"
        );
        assert_eq!(
            action_result(Err(Error::Conflict("c".to_owned())))
                .expect_err("fails")
                .code(),
            Code::FailedPrecondition
        );
        assert_eq!(
            container_id(String::new()).expect_err("empty").code(),
            Code::InvalidArgument
        );
    }

    #[tokio::test]
    async fn log_chunks_keep_their_bytes_and_streams() {
        let (sender, receiver) = mpsc::channel(4);
        let mut stream = log_stream(receiver);
        for (stream, data) in [
            (OutputStream::Stdout, &b"out\n"[..]),
            (OutputStream::Stderr, b"err without a newline"),
        ] {
            sender
                .send(Ok(LogChunk {
                    stream,
                    data: data.to_vec().into(),
                }))
                .await
                .expect("send");
        }
        sender
            .send(Err(Error::Internal("cannot read".to_owned())))
            .await
            .expect("send");
        drop(sender);
        let first = stream.next().await.expect("item").expect("chunk");
        assert_eq!(
            (first.data.as_slice(), first.stderr),
            (&b"out\n"[..], false)
        );
        let second = stream.next().await.expect("item").expect("chunk");
        assert_eq!(
            (second.data.as_slice(), second.stderr),
            (&b"err without a newline"[..], true)
        );
        let error = stream.next().await.expect("item").expect_err("read error");
        assert_eq!(error.code(), Code::Internal);
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn dropping_the_stream_closes_the_reader() {
        let (sender, receiver) = mpsc::channel(4);
        let stream = log_stream(receiver);
        drop(stream);
        tokio::time::timeout(std::time::Duration::from_secs(1), sender.closed())
            .await
            .expect("the reader sees the client is gone");
    }
}
