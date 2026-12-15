//! Shared gRPC client for the app, CLI, TUI and MCP server (ADR-003).
//!
//! Every interface talks to `hafend` through this client, over a Unix socket.

use std::path::{Path, PathBuf};

use hafen_api::v1::container_service_client::ContainerServiceClient;
use hafen_api::v1::event_service_client::EventServiceClient;
use hafen_api::v1::system_service_client::SystemServiceClient;
use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

pub use hafen_api::v1;

/// Error while connecting to `hafend`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("could not connect to hafend at {}: {source}", path.display())]
    Connect {
        path: PathBuf,
        #[source]
        source: tonic::transport::Error,
    },
}

/// Connection to `hafend`. Cheap to clone; all clones share one HTTP/2 connection.
#[derive(Debug, Clone)]
pub struct Client {
    channel: Channel,
}

impl Client {
    /// Connects over the Unix socket `socket`.
    pub async fn connect(socket: &Path) -> Result<Self, Error> {
        let path = socket.to_owned();
        let connector = service_fn(move |_: Uri| {
            let path = path.clone();
            async move { Ok::<_, std::io::Error>(TokioIo::new(UnixStream::connect(path).await?)) }
        });
        // The URI is unused for Unix sockets but must be syntactically valid.
        let channel = Endpoint::from_static("http://hafend.sock")
            .connect_with_connector(connector)
            .await
            .map_err(|source| Error::Connect {
                path: socket.to_owned(),
                source,
            })?;
        Ok(Self { channel })
    }

    /// Client for `hafen.v1.SystemService`.
    #[must_use]
    pub fn system(&self) -> SystemServiceClient<Channel> {
        SystemServiceClient::new(self.channel.clone())
    }

    /// Client for `hafen.v1.EventService` (the event stream).
    #[must_use]
    pub fn events(&self) -> EventServiceClient<Channel> {
        EventServiceClient::new(self.channel.clone())
    }

    /// Client for `hafen.v1.ContainerService`: the container list, start/stop/restart and the log
    /// stream.
    #[must_use]
    pub fn containers(&self) -> ContainerServiceClient<Channel> {
        ContainerServiceClient::new(self.channel.clone())
    }
}
