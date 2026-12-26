//! The probes of a running container's health check (Moby's `monitor` and `cmdProbe`).
//!
//! One monitor task runs per container run, and only while the container runs and has a check
//! with probes: [`Containers::start_health`] spawns it after a start, and it ends by itself once
//! the run is over (exit, stop, kill, removal) or the daemon drops the container. Between probes
//! it only sleeps; containers without a check never get one.
//!
//! A probe is an exec'd process on the regular runtime path: the container's user (resolved once
//! per run), environment and working directory, no terminal, no stdin. Its output is read while
//! it runs, at most [`MAX_OUTPUT_LEN`](super::MAX_OUTPUT_LEN) bytes. A probe that outlives the
//! timeout is killed (`SIGKILL`) and waited for, so dying probes never pile up. Probes publish the
//! same `exec_create`, `exec_start` and `exec_die` events as Moby's; they are not `docker exec`
//! instances (no exec ID to inspect), so a check every second does not grow the exec table.
//!
//! While the container is paused the monitor only waits (Moby closes its monitor and opens a new
//! one on unpause): a pause interrupts the interval, and after the unpause a full interval passes
//! before the next probe. A probe that was running when the container froze is still waited for
//! (its timeout kills it), so no exec'd process is left behind, but its result is dropped.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc;
use tokio::time::Instant;

use super::{Check, Health, LimitedBuffer, ProbeResult, go_duration};
use crate::containers::runtime::{
    ContainerRuntime, ExecProcess, Exit, Output, RuntimeError, Stdio,
};
use crate::containers::user::ProcessUser;
use crate::containers::{Container, Containers, State, Status, names, signal, spec};
use crate::networks::driver::NetworkDriver;

/// How long starting a probe may take; this time does not count towards the check's timeout
/// (Moby's).
const START_TIMEOUT: Duration = Duration::from_secs(30);

/// How long to read a probe's output after it exited (a process it left behind may hold the
/// output open).
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// How long to wait for a killed probe to exit.
const KILL_TIMEOUT: Duration = Duration::from_secs(30);

/// What the monitor of one run watches: the run is over once this holds.
fn run_over(state: &State, run: u64) -> bool {
    state.removed
        || state.exits != run
        || state.status != Status::Running
        || state.live_since.is_none()
}

/// The container was paused since `pauses` was read, or is paused now.
fn suspended(state: &State, pauses: u64) -> bool {
    state.paused || state.pauses != pauses
}

impl<R: ContainerRuntime, N: NetworkDriver> Containers<R, N> {
    /// Starts the monitor of run `run` (the container's exit count when it started at
    /// `started`); the state is `running` already, with its health reset to `starting`.
    pub(in crate::containers) fn start_health(
        self: &Arc<Self>,
        container: &Arc<Container>,
        check: Check,
        run: u64,
        started: Instant,
    ) {
        tokio::spawn(Arc::clone(self).health_monitor(Arc::clone(container), check, run, started));
    }

    async fn health_monitor(
        self: Arc<Self>,
        container: Arc<Container>,
        check: Check,
        run: u64,
        started: Instant,
    ) {
        let id = container.id().to_owned();
        tracing::debug!(container = %id, "health checks started");
        let mut state = container.state.subscribe();
        let mut user = None;
        loop {
            // Paused: wait for the unpause (or the end of the run).
            let over = state
                .wait_for(|state| run_over(state, run) || !state.paused)
                .await
                .map_or(true, |state| run_over(&state, run));
            if over {
                break;
            }
            let (status, pauses) = {
                let state = container.state.borrow();
                (state.health.as_ref().map(|h| h.status), state.pauses)
            };
            let delay = check.next_interval(started.elapsed(), status);
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                changed = state.wait_for(|state| run_over(state, run) || suspended(state, pauses)) => {
                    // A pause interrupts the interval; the loop waits for the unpause.
                    if changed.map_or(true, |state| run_over(&state, run)) {
                        break;
                    }
                    continue;
                }
            }
            let began = Instant::now();
            let start = SystemTime::now();
            let probe = self.probe(&container, &check, &mut user);
            tokio::pin!(probe);
            let outcome = tokio::select! {
                outcome = &mut probe => outcome,
                _ = state.wait_for(|state| run_over(state, run)) => break,
            };
            if suspended(&container.state.borrow(), pauses) {
                // The container froze during the probe: Moby drops its result.
                tracing::debug!(container = %id, "dropping a health check result across a pause");
                continue;
            }
            let (exit_code, output) = outcome.unwrap_or_else(|error| {
                tracing::warn!(container = %id, %error, "health check error");
                (-1, error)
            });
            let result = ProbeResult {
                start,
                end: SystemTime::now(),
                exit_code,
                output,
            };
            let in_start_period = began.duration_since(started) < check.start_period;
            // In memory only, as in Moby: the next lifecycle change stores it.
            let mut changed = None;
            container.state.send_if_modified(|state| {
                if run_over(state, run) || suspended(state, pauses) {
                    return false;
                }
                let Some(health) = state.health.as_mut() else {
                    return false;
                };
                changed = health.record(result, check.retries, in_start_period);
                true
            });
            if let Some(status) = changed {
                tracing::info!(container = %id, status = status.as_str(), "health status changed");
                self.emit(
                    &container.record,
                    &format!("health_status: {}", status.as_str()),
                    &[],
                );
            }
        }
        tracing::debug!(container = %id, "health checks stopped");
    }

    /// Runs one probe: its exit code and output, or why it could not run (Moby's
    /// `cmdProbe.run`). `user` caches the resolved user for the run.
    async fn probe(
        &self,
        container: &Container,
        check: &Check,
        user: &mut Option<ProcessUser>,
    ) -> Result<(i64, String), String> {
        let id = container.id();
        if check.command.is_empty() {
            return Err(format!("health check of container {id} has no command"));
        }
        let user = match user {
            Some(user) => user.clone(),
            None => user
                .insert(self.process_user(container, None).await?)
                .clone(),
        };
        let record = &container.record;
        let working_dir = &record.config.working_dir;
        let process = ExecProcess {
            args: check.command.clone(),
            env: spec::process_env(
                &record.config,
                false,
                &self
                    .link_env(container)
                    .map_err(|error| error.to_string())?,
                &[],
            ),
            cwd: if working_dir.is_empty() {
                "/".to_owned()
            } else {
                working_dir.clone()
            },
            user,
            terminal: false,
            console_size: None,
            privileged: false,
        };
        let exec_id = names::random_id().map_err(|error| error.to_string())?;
        // As Moby writes it: the executable, a space, the arguments.
        let command = format!("{} {}", check.command[0], check.command[1..].join(" "));
        let exec_attribute = ("execID", exec_id.clone());
        self.emit(
            record,
            &format!("exec_create: {command}"),
            std::slice::from_ref(&exec_attribute),
        );
        let stdio = Stdio {
            stdin: false,
            terminal: false,
        };
        let started = tokio::time::timeout(
            START_TIMEOUT,
            self.runtime.exec(id, &exec_id, process, stdio),
        )
        .await
        .map_err(|_| format!("timed out starting health check for container {id}"))?
        .map_err(|error| error.to_string())?;
        self.emit(
            record,
            &format!("exec_start: {command}"),
            std::slice::from_ref(&exec_attribute),
        );
        drop(started.io.stdin);
        let (exit, output) = self
            .await_probe(id, &exec_id, check.timeout, started.io.output)
            .await;
        let code = match &exit {
            Some(Ok(exit)) => exit.code,
            _ => -1,
        };
        self.emit(
            record,
            "exec_die",
            &[exec_attribute, ("exitCode", code.to_string())],
        );
        match exit {
            Some(Ok(_)) => Ok((code, output)),
            Some(Err(error)) => Err(format!(
                "health check for container {id} has no exit code: {error}"
            )),
            None => {
                let timeout = go_duration(check.timeout);
                Ok((
                    -1,
                    if output.is_empty() {
                        format!("Health check exceeded timeout ({timeout})")
                    } else {
                        format!("Health check exceeded timeout ({timeout}): {output}")
                    },
                ))
            }
        }
    }

    /// Waits for the started probe `exec_id` to exit, at most `timeout`, reading its output.
    /// Returns its exit (`None`: it timed out and was killed) and its output.
    async fn await_probe(
        &self,
        id: &str,
        exec_id: &str,
        timeout: Duration,
        mut output: mpsc::Receiver<Output>,
    ) -> (Option<Result<Exit, RuntimeError>>, String) {
        let mut buffer = LimitedBuffer::default();
        let mut output_open = true;
        let wait = self.runtime.wait_exec(id, exec_id);
        tokio::pin!(wait);
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        let exit = loop {
            tokio::select! {
                chunk = output.recv(), if output_open => match chunk {
                    Some(chunk) => buffer.push(&chunk.data),
                    None => output_open = false,
                },
                exit = &mut wait => break Some(exit),
                () = &mut deadline => break None,
            }
        };
        if exit.is_none() {
            tracing::debug!(container = %id, exec = %exec_id, "health check timed out; killing it");
            match self.runtime.kill_exec(id, exec_id, signal::SIGKILL).await {
                Ok(()) | Err(RuntimeError::NotFound(_)) => {}
                Err(error) => {
                    tracing::warn!(container = %id, exec = %exec_id, %error, "cannot kill the health check");
                }
            }
            // Wait for it to die, so dying probes never pile up.
            if tokio::time::timeout(KILL_TIMEOUT, &mut wait).await.is_err() {
                tracing::warn!(container = %id, exec = %exec_id, "the killed health check did not exit");
            }
        }
        if output_open {
            drain(&mut output, &mut buffer).await;
        }
        (exit, buffer.text())
    }
}

/// Reads what is left of a probe's output, for a short while.
async fn drain(output: &mut mpsc::Receiver<Output>, buffer: &mut LimitedBuffer) {
    let read = async {
        while let Some(chunk) = output.recv().await {
            buffer.push(&chunk.data);
        }
    };
    if tokio::time::timeout(DRAIN_TIMEOUT, read).await.is_err() {
        tracing::debug!("health check output still open after its exit");
    }
}

/// Resets the health state for a new run of a container whose check has probes.
pub(in crate::containers) fn on_start(state: &mut State) {
    state.health = Some(Health::starting(state.health.take()));
}

/// The probes ended with the run: `unhealthy`, as Moby reports a stopped check.
pub(in crate::containers) fn on_stop(state: &mut State) {
    if let Some(health) = state.health.as_mut() {
        health.stopped();
    }
}
