//! `GET /containers/{id}/top` (`docker top`), as Moby's `ContainerTop` on Linux.
//!
//! Moby asks containerd for the task's PIDs, runs the host's `ps` with the client's `ps_args`
//! (default `-ef`) for those PIDs and parses its output. Hafen keeps the first step
//! ([`ContainerRuntime::processes`]: containerd's `tasks.ListPids`, then the guest reads `/proc`
//! for exactly those PIDs) and replaces `ps` with [`ps`], which formats the same columns from
//! that data. No client string is ever executed, and only the container's processes are
//! listed. A successful call publishes Moby's `top` event.
//!
//! [`ContainerRuntime::processes`]: super::runtime::ContainerRuntime::processes

mod ps;
#[cfg(test)]
mod tests;

use std::time::{Duration, SystemTime};

use hafen_guest_api::v1::GuestProcess;
use hyper::Method;
use serde::Serialize;

use super::runtime::{ContainerRuntime, RuntimeError};
use super::{Containers, Error, Status};
use crate::networks::driver::NetworkDriver;

/// The processes of one container's task, as the guest's `/proc` describes them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessTable {
    /// Every process of the task (init and exec'd ones), in no particular order.
    pub processes: Vec<GuestProcess>,
    /// The guest's time since boot when the processes were read; their start times count from
    /// boot.
    pub uptime: Duration,
    /// The guest's memory, for `%MEM`.
    pub memory_total: u64,
}

/// The body of `GET /containers/{id}/top` (Moby's `container.TopResponse`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct TopResponse {
    pub titles: Vec<String>,
    pub processes: Vec<Vec<String>>,
}

/// The container reference of `GET /containers/{id}/top`, if `path` (without the API version)
/// is that endpoint. Other methods are not routed (Moby answers them with 404).
#[must_use]
pub fn route<'a>(method: &Method, path: &'a str) -> Option<&'a str> {
    let id = path.strip_prefix("/containers/")?.strip_suffix("/top")?;
    (*method == Method::GET && !id.is_empty() && !id.contains('/')).then_some(id)
}

impl<R: ContainerRuntime, N: NetworkDriver> Containers<R, N> {
    /// `GET /containers/{id}/top?ps_args=…`: the running container's processes as `ps` with
    /// `ps_args` (default `-ef`) shows them, and a `top` event.
    pub async fn top(&self, reference: &str, ps_args: Option<&str>) -> Result<TopResponse, Error> {
        let ps_args = ps_args
            .filter(|args| !args.is_empty())
            .unwrap_or(ps::DEFAULT_ARGS);
        // As Moby: before the container is looked up, and a plain (500) error.
        ps::validate(ps_args).map_err(Error::Internal)?;
        let container = self.get(reference)?;
        let not_running =
            || Error::Conflict(format!("container {} is not running", container.id()));
        match container.state().status {
            Status::Restarting => {
                return Err(Error::Conflict(format!(
                    "Container {} is restarting, wait until the container is running",
                    container.id()
                )));
            }
            Status::Running => {}
            // No wildcard: a new state must decide whether its task can be listed.
            Status::Created | Status::Removing | Status::Exited | Status::Dead => {
                return Err(not_running());
            }
        }
        // `ps` would fail on bad options only after the PIDs are known; asking the guest is
        // pointless then.
        let ps = ps::Ps::parse(ps_args).map_err(Error::Internal)?;
        let table = match self.runtime.processes(container.id()).await {
            Ok(table) => table,
            // The task exited meanwhile.
            Err(RuntimeError::NotFound(_)) => return Err(not_running()),
            Err(RuntimeError::Failed(message)) => return Err(Error::Internal(message)),
        };
        let top = ps
            .render(&table, SystemTime::now())
            .map_err(Error::Internal)?;
        self.emit(&container.record, "top", &[]);
        Ok(top)
    }
}
