//! `docker pause` and `docker unpause` (Moby's `daemon/pause.go` and `daemon/unpause.go`): the
//! container's task is frozen and thawed in the guest ([`ContainerRuntime::pause`],
//! [`ContainerRuntime::resume`]; containerd's `tasks.Pause`/`tasks.Resume`, the cgroup v2
//! freezer).
//!
//! A paused container is still running, as in Moby: `State.Running` and `State.Paused` are both
//! true, `State.Status` is `paused`, `docker ps` lists it as `Up … (Paused)` and `GET /info`
//! counts it as paused, not running. Its health check probes are suspended and the check reads
//! `unhealthy` until the next probe after `unpause` ([`health::monitor`](super::health::monitor)).
//! `start`, `exec`, `attach` and a plain `rm` are refused; `stop`, `kill`, `restart` and `rm -f`
//! signal the frozen task and then thaw it when the signal ends the container (Moby's
//! `killWithSignal`), so the signal arrives. The exit clears the flag, and a daemon restart loses
//! the task like any other.
//!
//! Pause and unpause hold the operation lock and the freeze lock, which signals also take, so a
//! signal never races a freeze.

use super::runtime::{ContainerRuntime, RuntimeError};
use super::{Container, Containers, Error, Record, Status, health, signal};
use crate::networks::driver::NetworkDriver;

/// Moby's `errExecPaused`.
pub(super) fn exec_paused(reference: &str) -> String {
    format!("Container {reference} is paused, unpause the container before exec")
}

/// Moby's `errNotRunning`.
fn not_running(id: &str) -> Error {
    Error::Conflict(format!("container {id} is not running"))
}

impl Record {
    /// Whether `signal` ends the container rather than just notifying it: `SIGKILL`, its stop
    /// signal, or any signal if it has none of its own (Moby's `killWithSignal`). Such a signal
    /// cancels restarts and thaws a paused container.
    pub(super) fn exits_on(&self, signal: i32) -> bool {
        let stop_signal = self
            .config
            .stop_signal
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|s| signal::parse(s).ok());
        signal == signal::SIGKILL || stop_signal.is_none_or(|stop| stop == signal)
    }
}

impl<R: ContainerRuntime, N: NetworkDriver> Containers<R, N> {
    /// `POST /containers/{id}/pause`.
    pub async fn pause(&self, reference: &str) -> Result<(), Error> {
        let container = self.get(reference)?;
        let _ops = container.ops.lock().await;
        let _freeze = container.freeze.lock().await;
        let id = container.id();
        let state = container.state();
        if state.removed {
            return Err(Error::NoSuchContainer(reference.to_owned()));
        }
        // Moby's order: not running, already paused, restarting.
        if !state.active() {
            return Err(not_running(id));
        }
        if state.paused {
            return Err(Error::Conflict(format!("Container {id} is already paused")));
        }
        if state.status == Status::Restarting {
            return Err(Error::Conflict(format!(
                "Container {id} is restarting, wait until the container is running"
            )));
        }
        if state.live_since.is_none() {
            // The task has exited; its monitor is recording the exit.
            return Err(not_running(id));
        }
        self.runtime.pause(id).await.map_err(|error| match error {
            RuntimeError::NotFound(_) => not_running(id),
            RuntimeError::Failed(message) => {
                Error::Internal(format!("cannot pause container {id}: {message}"))
            }
        })?;
        let mut paused = false;
        self.update_state(&container, |state| {
            // The task may have exited meanwhile; an exited container is never paused.
            if state.status != Status::Running || state.live_since.is_none() {
                return;
            }
            state.paused = true;
            state.pauses += 1;
            // Moby's `CloseMonitorChannel`: the stopped check reads `unhealthy`.
            health::monitor::on_stop(state);
            paused = true;
        });
        if !paused {
            return Err(not_running(id));
        }
        tracing::info!(container = %id, "paused");
        self.emit(&container.record, "pause", &[]);
        Ok(())
    }

    /// `POST /containers/{id}/unpause`.
    pub async fn unpause(&self, reference: &str) -> Result<(), Error> {
        let container = self.get(reference)?;
        let _ops = container.ops.lock().await;
        let _freeze = container.freeze.lock().await;
        let id = container.id();
        let state = container.state();
        if state.removed {
            return Err(Error::NoSuchContainer(reference.to_owned()));
        }
        if !state.paused {
            // A plain error in Moby: `500`.
            return Err(Error::Internal(format!("Container {id} is not paused")));
        }
        self.runtime.resume(id).await.map_err(|error| match error {
            RuntimeError::NotFound(_) => not_running(id),
            RuntimeError::Failed(message) => {
                Error::Internal(format!("Cannot unpause container {id}: {message}"))
            }
        })?;
        self.resumed(&container);
        Ok(())
    }

    /// Thaws a paused container after `signal` was sent to it, if the signal ends it (Moby's
    /// `killWithSignal`; without it a stop would wait for a frozen process). Returns whether it
    /// was thawed; the caller holds the freeze lock and then calls [`Self::resumed`].
    pub(super) async fn thaw_after_signal(&self, container: &Container, signal: i32) -> bool {
        if !container.state.borrow().paused || !container.record.exits_on(signal) {
            return false;
        }
        match self.runtime.resume(container.id()).await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(container = %container.id(), %error, "cannot unpause the container");
                false
            }
        }
    }

    /// Records that the container's task was thawed and publishes `unpause`; its health check
    /// probes run again.
    pub(super) fn resumed(&self, container: &Container) {
        let mut changed = false;
        self.update_state(container, |state| {
            changed = std::mem::take(&mut state.paused);
        });
        if changed {
            tracing::info!(container = %container.id(), "unpaused");
            self.emit(&container.record, "unpause", &[]);
        }
    }
}
