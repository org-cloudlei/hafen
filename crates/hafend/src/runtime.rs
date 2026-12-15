//! The container runtime behind the Docker API's container endpoints.
//!
//! Placeholder until hafend talks to containerd in the guest (#40): every operation fails with
//! a message saying so, and nothing is created.

use std::future::Future;

use hafen_api_docker::containers::runtime::{
    ContainerRuntime, CreateRequest, Exit, Image, RuntimeError,
};

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct NotConnected;

fn not_connected() -> RuntimeError {
    RuntimeError::Failed("hafend cannot reach containerd in the guest yet".to_owned())
}

impl ContainerRuntime for NotConnected {
    fn image(
        &self,
        _reference: &str,
    ) -> impl Future<Output = Result<Option<Image>, RuntimeError>> + Send {
        std::future::ready(Err(not_connected()))
    }

    fn create(
        &self,
        _request: CreateRequest,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Err(not_connected()))
    }

    fn start(&self, _id: &str) -> impl Future<Output = Result<u32, RuntimeError>> + Send {
        std::future::ready(Err(not_connected()))
    }

    fn kill(
        &self,
        _id: &str,
        _signal: i32,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Err(not_connected()))
    }

    fn wait(&self, _id: &str) -> impl Future<Output = Result<Exit, RuntimeError>> + Send {
        std::future::ready(Err(not_connected()))
    }

    fn delete_task(&self, _id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Err(not_connected()))
    }

    fn remove(&self, _id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(Err(not_connected()))
    }
}
