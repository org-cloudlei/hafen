//! Starting, supervising and stopping processes (Linux runtime of [`crate::service`] and
//! [`crate::cgroups`]).
//!
//! Every process `hafen-init` starts goes into the `system` cgroup. containerd is restarted with
//! a back-off timer (a timerfd in PID 1's `poll` set, armed only while a restart is pending). At
//! shutdown, containers (every other top-level cgroup) are stopped before the services; their
//! end is awaited through inotify on `cgroup.events`, not by polling.
//!
//! `unsafe` is limited to the `pre_exec` hook that clears the signal mask of a new process.

#![allow(unsafe_code)]
#![warn(clippy::undocumented_unsafe_blocks)]

use std::fs;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use hafen_guest_api::v1::ServiceStatus;
use nix::errno::Errno;
use nix::mount::{MsFlags, mount};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use nix::sys::signal::{SigSet, Signal, kill};
use nix::sys::signalfd::SignalFd;
use nix::sys::time::TimeSpec;
use nix::sys::timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};
use nix::sys::wait::WaitStatus;
use nix::unistd::Pid;
use tracing::{debug, error, info, warn};

use crate::cgroups::{self, is_container_group, parse_populated, parse_procs};
use crate::service::{self, Next, RestartPolicy, Service, describe_exit};

/// Where the self-test disk is mounted; its entry point is `run` in there.
pub const SELFTEST_MOUNT: &str = "/run/selftest";

/// How long containers get to die after `cgroup.kill` (processes in uninterruptible sleep may
/// take a moment).
const CONTAINER_KILL_TIMEOUT: Duration = Duration::from_secs(2);

/// Creates the `system` cgroup. Without cgroup v2 (the mount is optional) services still start,
/// only the shutdown order is lost.
pub fn prepare_system_cgroup() {
    let path = Path::new(cgroups::ROOT).join(cgroups::SYSTEM);
    if let Err(error) = fs::create_dir_all(&path) {
        warn!(%error, path = %path.display(), "cannot create the system cgroup");
    }
}

/// Starts `program` with an empty environment except `PATH`, stdin from `/dev/null` and
/// stdout/stderr on PID 1's console, in its own process group and the `system` cgroup.
/// The child handle is dropped without waiting; PID 1 reaps every child on `SIGCHLD`.
pub fn spawn(program: &str, args: &[&str]) -> io::Result<Pid> {
    let child = service_command(program, args).spawn()?;
    let pid = Pid::from_raw(i32::try_from(child.id()).map_err(io::Error::other)?);
    // A short window remains between fork and this write; the services started here do not
    // fork before they serve requests, so nothing escapes the cgroup.
    let procs = Path::new(cgroups::ROOT)
        .join(cgroups::SYSTEM)
        .join("cgroup.procs");
    if let Err(error) = fs::write(&procs, pid.to_string()) {
        warn!(%error, %pid, program, "cannot move the process into the system cgroup");
    }
    Ok(pid)
}

/// The command [`spawn`] runs: a clean environment, signal mask and signal dispositions.
///
/// PID 1 blocks every signal (it reads them from a signalfd), and the standard library lets a
/// child inherit the signal mask (only `SIGPIPE` goes back to its default action). Without the
/// reset, containerd started with every signal blocked; Go keeps that mask for the shim and the
/// shim for youki, which passes it on to every container and exec process. A process there
/// then never got `SIGPIPE` (or `SIGTERM` from `docker stop`, …): `yes | head` spun forever
/// after `head` exited. Docker starts containers with an empty mask.
fn service_command(program: &str, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .env("PATH", service::PATH)
        .stdin(Stdio::null())
        .process_group(0);
    let empty = SigSet::empty();
    // SAFETY: the hook runs in the child between fork and exec, where only async-signal-safe
    // calls are allowed: it calls `pthread_sigmask` (async-signal-safe) on a set built here,
    // before the fork, and allocates nothing.
    unsafe {
        command.pre_exec(move || empty.thread_set_mask().map_err(io::Error::from));
    }
    command
}

/// A service `hafen-init` keeps running.
#[derive(Debug)]
pub struct Supervised {
    service: Service,
    program: &'static str,
    args: &'static [&'static str],
    /// Fires when a pending restart is due; disarmed otherwise.
    timer: TimerFd,
}

impl Supervised {
    /// containerd with the default restart policy. Call [`Supervised::start`] to run it.
    pub fn containerd() -> nix::Result<Self> {
        Ok(Self {
            service: Service::new("containerd", RestartPolicy::DEFAULT),
            program: service::containerd::PROGRAM,
            args: service::containerd::ARGS,
            timer: TimerFd::new(
                ClockId::CLOCK_MONOTONIC,
                TimerFlags::TFD_NONBLOCK | TimerFlags::TFD_CLOEXEC,
            )?,
        })
    }

    /// `buildkitd` with the default restart policy, started on demand
    /// ([`Supervised::start_on_demand`]).
    pub fn buildkitd() -> nix::Result<Self> {
        Ok(Self {
            service: Service::new("buildkitd", RestartPolicy::DEFAULT),
            program: service::buildkitd::PROGRAM,
            args: service::buildkitd::ARGS,
            timer: TimerFd::new(
                ClockId::CLOCK_MONOTONIC,
                TimerFlags::TFD_NONBLOCK | TimerFlags::TFD_CLOEXEC,
            )?,
        })
    }

    /// Starts the service if it was never started; from then on it is supervised like any
    /// other. Returns `false` if it is not installed or no longer supervised (shutdown).
    pub fn start_on_demand(&mut self) -> bool {
        if self.service.never_started() {
            self.start();
        }
        !self.service.is_settled()
    }

    /// Starts the process. A missing binary marks the service unavailable for good (the test
    /// initramfs has none); other failures are retried after the back-off.
    pub fn start(&mut self) {
        let name = self.service.name();
        if !Path::new(self.program).exists() {
            info!(
                service = name,
                program = self.program,
                "not installed, not starting"
            );
            self.service
                .unavailable(format!("{} is not installed", self.program));
            return;
        }
        match spawn(self.program, self.args) {
            Ok(pid) => {
                let pid = pid.as_raw().unsigned_abs();
                self.service.started(pid, Instant::now());
                info!(service = name, pid, "started");
            }
            Err(error) => {
                error!(service = name, %error, "cannot start");
                let next = self.service.start_failed(error.to_string());
                self.schedule(next);
            }
        }
    }

    /// The restart timer, for PID 1's `poll` set.
    #[must_use]
    pub fn timer(&self) -> BorrowedFd<'_> {
        self.timer.as_fd()
    }

    /// The timer fired: start the service again if a restart is still pending.
    pub fn on_timer(&mut self) {
        match self.timer.wait() {
            Ok(()) => {}
            Err(Errno::EAGAIN) => return,
            Err(error) => warn!(%error, "cannot read the restart timer"),
        }
        if self.service.pid().is_none() && !self.service.is_settled() {
            self.start();
        }
    }

    /// Handles a reaped child. Returns `false` if it is not this service's process.
    pub fn on_exit(&mut self, status: WaitStatus) -> bool {
        let Some(pid) = status.pid() else {
            return false;
        };
        if self.service.pid() != Some(pid.as_raw().unsigned_abs()) {
            return false;
        }
        let how = describe(status);
        let next = self.service.exited(how.clone(), Instant::now());
        match next {
            Next::RestartIn(delay) => {
                warn!(service = self.service.name(), %pid, how, ?delay, "ended, restarting");
            }
            Next::Nothing => info!(service = self.service.name(), %pid, how, "ended"),
        }
        self.schedule(next);
        true
    }

    /// Stops supervising (shutdown): no more restarts. The process itself is signalled with
    /// every other service.
    pub fn stop(&mut self) {
        self.service.stop();
        if let Err(error) = self.timer.unset() {
            debug!(%error, "cannot disarm the restart timer");
        }
    }

    /// Supervision state for `GetInfo`.
    #[must_use]
    pub fn status(&self) -> ServiceStatus {
        self.service.status()
    }

    fn schedule(&mut self, next: Next) {
        let Next::RestartIn(delay) = next else {
            return;
        };
        // A zero `it_value` would disarm the timer.
        let delay = TimeSpec::from_duration(delay.max(Duration::from_millis(1)));
        if let Err(error) = self
            .timer
            .set(Expiration::OneShot(delay), TimerSetTimeFlags::empty())
        {
            error!(%error, service = self.service.name(), "cannot arm the restart timer");
        }
    }
}

/// How a reaped child ended, for logs.
#[must_use]
pub fn describe(status: WaitStatus) -> String {
    match status {
        WaitStatus::Exited(_, code) => describe_exit(Some(code), None),
        WaitStatus::Signaled(_, signal, _) => describe_exit(None, Some(signal.as_str())),
        other => format!("{other:?}"),
    }
}

/// Mounts the self-test disk (erofs, read-only) and starts its `run`.
pub fn start_selftest(device: &str) -> Result<Pid> {
    fs::create_dir_all(SELFTEST_MOUNT)
        .with_context(|| format!("cannot create {SELFTEST_MOUNT}"))?;
    mount(
        Some(device),
        SELFTEST_MOUNT,
        Some("erofs"),
        MsFlags::MS_RDONLY | MsFlags::MS_NODEV | MsFlags::MS_NOSUID,
        None::<&str>,
    )
    .with_context(|| format!("cannot mount the self-test disk {device}"))?;
    let program = format!("{SELFTEST_MOUNT}/run");
    let pid = spawn(&program, &[]).with_context(|| format!("cannot start {program}"))?;
    info!(%pid, device, "selftest started");
    Ok(pid)
}

/// Stops every container: SIGTERM to each process in a container cgroup, then waits until those
/// cgroups are empty or `deadline` passes, then `cgroup.kill` for what is left. `reap` is called
/// whenever PID 1's signalfd has something, so children are still reaped meanwhile.
pub fn stop_containers(signals: &SignalFd, deadline: Instant, mut reap: impl FnMut()) {
    let groups = container_groups();
    if groups.is_empty() {
        return;
    }
    info!(groups = ?groups, "stopping containers");
    for group in &groups {
        signal_tree(
            Path::new(cgroups::ROOT).join(group).as_path(),
            Signal::SIGTERM,
        );
    }
    if wait_until_empty(&groups, signals, deadline, &mut reap) {
        info!("containers stopped");
        return;
    }
    let left: Vec<_> = groups.iter().filter(|g| is_populated(g)).collect();
    warn!(groups = ?left, "containers still running after the grace period, killing them");
    for group in &left {
        let file = Path::new(cgroups::ROOT).join(group).join("cgroup.kill");
        if let Err(error) = fs::write(&file, "1") {
            warn!(%error, group = %group, "cannot kill cgroup");
        }
    }
    if !wait_until_empty(
        &groups,
        signals,
        Instant::now() + CONTAINER_KILL_TIMEOUT,
        &mut reap,
    ) {
        warn!("containers still present after cgroup.kill");
    }
}

/// Top-level container cgroups that have processes.
fn container_groups() -> Vec<String> {
    let Ok(entries) = fs::read_dir(cgroups::ROOT) else {
        return Vec::new();
    };
    let mut groups: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| is_container_group(name) && is_populated(name))
        .collect();
    groups.sort();
    groups
}

fn is_populated(group: &str) -> bool {
    let events = Path::new(cgroups::ROOT).join(group).join("cgroup.events");
    // An unreadable file (cgroup removed meanwhile) counts as empty.
    fs::read_to_string(events)
        .ok()
        .and_then(|e| parse_populated(&e))
        .unwrap_or(false)
}

/// Sends `signal` to every process in the cgroup `dir` and its descendants.
fn signal_tree(dir: &Path, signal: Signal) {
    if let Ok(procs) = fs::read_to_string(dir.join("cgroup.procs")) {
        for pid in parse_procs(&procs) {
            match kill(Pid::from_raw(pid), signal) {
                Ok(()) | Err(Errno::ESRCH) => {}
                Err(error) => debug!(%error, pid, "cannot signal"),
            }
        }
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.filter_map(Result::ok) {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                signal_tree(&entry.path(), signal);
            }
        }
    }
}

/// Waits until none of `groups` is populated (`true`) or `deadline` passes (`false`).
fn wait_until_empty(
    groups: &[String],
    signals: &SignalFd,
    deadline: Instant,
    reap: &mut impl FnMut(),
) -> bool {
    let inotify = match Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC) {
        Ok(inotify) => Some(inotify),
        Err(error) => {
            warn!(%error, "inotify unavailable, waiting for the deadline");
            None
        }
    };
    if let Some(inotify) = &inotify {
        for group in groups {
            let events = Path::new(cgroups::ROOT).join(group).join("cgroup.events");
            // A cgroup removed meanwhile is empty; the check below sees that.
            let _ = inotify.add_watch(&events, AddWatchFlags::IN_MODIFY);
        }
    }
    loop {
        if !groups.iter().any(|g| is_populated(g)) {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let timeout = PollTimeout::try_from(remaining).unwrap_or(PollTimeout::MAX);
        let mut fds = vec![PollFd::new(signals.as_fd(), PollFlags::POLLIN)];
        if let Some(inotify) = &inotify {
            fds.push(PollFd::new(inotify.as_fd(), PollFlags::POLLIN));
        }
        match poll(&mut fds, timeout) {
            Ok(_) | Err(Errno::EINTR) => {}
            Err(error) => {
                warn!(%error, "poll failed while waiting for containers");
                return false;
            }
        }
        let signalled = fds[0].revents().is_some_and(|r| !r.is_empty());
        drop(fds);
        if signalled {
            while let Ok(Some(_)) = signals.read_signal() {}
            reap();
        }
        if let Some(inotify) = &inotify {
            // Drain; the populated check above decides.
            while inotify.read_events().is_ok_and(|events| !events.is_empty()) {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;

    use nix::sys::signal::{SigSet, SigmaskHow, Signal};

    use super::service_command;

    /// The `Sig…` line `name` of a `/proc/<pid>/status` text, as a number.
    fn mask(status: &str, name: &str) -> u64 {
        let line = status
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .unwrap_or_else(|| panic!("no {name} in {status}"));
        u64::from_str_radix(line.trim(), 16).expect("hex mask")
    }

    /// Regression test for the inherited signal mask: a service started while the caller
    /// blocks every signal (as PID 1 does) runs with nothing blocked and `SIGPIPE` at its
    /// default action. `cat` ends on its own, so the test cannot hang.
    #[test]
    fn services_start_with_a_clean_signal_mask() {
        let previous = SigSet::all()
            .thread_swap_mask(SigmaskHow::SIG_SETMASK)
            .expect("block every signal");
        let own = std::fs::read_to_string("/proc/thread-self/status").expect("own status");
        assert_ne!(
            mask(&own, "SigBlk"),
            0,
            "precondition: the caller blocks signals"
        );

        let output = service_command("cat", &["/proc/self/status"])
            .stdout(Stdio::piped())
            .output();
        previous.thread_set_mask().expect("restore the signal mask");

        let output = output.expect("run cat");
        assert!(output.status.success(), "cat failed: {output:?}");
        let status = String::from_utf8(output.stdout).expect("UTF-8 status");
        assert_eq!(mask(&status, "SigBlk"), 0, "blocked signals in {status}");
        // The test runner ignores SIGPIPE (the Rust runtime does, like PID 1); dispositions the
        // environment ignored before may stay, as for any process.
        let sigpipe = 1 << (Signal::SIGPIPE as u64 - 1);
        assert_eq!(
            mask(&status, "SigIgn") & sigpipe,
            0,
            "SIGPIPE ignored in {status}"
        );
    }
}
