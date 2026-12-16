//! Supervision of long-running guest services such as containerd (pure state, no system calls).
//!
//! `pid1` starts the process, reports its exit and arms a timer with the delay
//! [`Service::exited`] returns; nothing here polls. The restart policy is "always", with an
//! exponential back-off that is reset once a run has lasted [`RestartPolicy::reset_after`].

use std::time::{Duration, Instant};

use hafen_guest_api::v1::{ServiceState, ServiceStatus};

/// containerd: the binary, its configuration and the address it serves (guest/rootfs).
pub mod containerd {
    /// The daemon (static, from the official release).
    pub const PROGRAM: &str = "/usr/bin/containerd";
    /// Its arguments. The configuration lives in the read-only rootfs.
    pub const ARGS: &[&str] = &["--config", "/etc/containerd/config.toml"];
    /// The gRPC socket clients use.
    pub const SOCKET: &str = "/run/containerd/containerd.sock";
}

/// buildkitd: `BuildKit`'s daemon with its containerd worker (guest/rootfs). Started on the
/// first connection to `BUILDKIT_PORT`, not at boot: a guest that never builds does not pay
/// for it.
pub mod buildkitd {
    /// The daemon (static, from the official release).
    pub const PROGRAM: &str = "/usr/bin/buildkitd";
    /// Its arguments. The configuration lives in the read-only rootfs.
    pub const ARGS: &[&str] = &["--config", "/etc/buildkit/buildkitd.toml"];
    /// The gRPC socket clients use (`grpc.address` in the configuration).
    pub const SOCKET: &str = "/run/buildkit/buildkitd.sock";
}

/// The `PATH` of every process `hafen-init` starts. containerd finds the shim and the shim
/// finds the OCI runtime (`runc`, a link to youki) through it.
pub const PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

/// When to restart a service that ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartPolicy {
    /// Delay before the first restart.
    pub initial: Duration,
    /// Upper bound of the delay.
    pub max: Duration,
    /// A run at least this long counts as healthy: the next delay starts from `initial` again.
    pub reset_after: Duration,
}

impl RestartPolicy {
    /// 100 ms, doubling up to 10 s; reset after one minute of uptime. A crash loop costs one
    /// start every 10 s, a single crash only 100 ms of downtime.
    pub const DEFAULT: Self = Self {
        initial: Duration::from_millis(100),
        max: Duration::from_secs(10),
        reset_after: Duration::from_secs(60),
    };
}

/// What `pid1` must do after a state change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Start the service again after this delay.
    RestartIn(Duration),
    /// Nothing (shutting down, or the service is not installed).
    Nothing,
}

/// State of one supervised service.
#[derive(Debug, Clone)]
pub struct Service {
    name: &'static str,
    policy: RestartPolicy,
    state: ServiceState,
    pid: Option<u32>,
    started_at: Option<Instant>,
    restarts: u32,
    last_exit: String,
    /// Delay of the next restart.
    backoff: Duration,
}

impl Service {
    /// A service that has not been started yet.
    #[must_use]
    pub fn new(name: &'static str, policy: RestartPolicy) -> Self {
        Self {
            name,
            policy,
            state: ServiceState::Unspecified,
            pid: None,
            started_at: None,
            restarts: 0,
            last_exit: String::new(),
            backoff: policy.initial,
        }
    }

    /// Name for logs.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The running process, if any.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// `true` until the service is started the first time.
    #[must_use]
    pub fn never_started(&self) -> bool {
        self.state == ServiceState::Unspecified
    }

    /// `true` once `hafen-init` has stopped supervising it (shutdown) or it is not installed.
    #[must_use]
    pub fn is_settled(&self) -> bool {
        matches!(
            self.state,
            ServiceState::Stopped | ServiceState::Unavailable
        )
    }

    /// The process was started. Counts as a restart unless it is the first start.
    pub fn started(&mut self, pid: u32, now: Instant) {
        if self.state != ServiceState::Unspecified {
            self.restarts = self.restarts.saturating_add(1);
        }
        self.state = ServiceState::Running;
        self.pid = Some(pid);
        self.started_at = Some(now);
    }

    /// The binary does not exist in this guest: never try again.
    pub fn unavailable(&mut self, reason: String) {
        self.state = ServiceState::Unavailable;
        self.pid = None;
        self.last_exit = reason;
    }

    /// Starting failed for another reason: try again after the back-off.
    pub fn start_failed(&mut self, reason: String) -> Next {
        self.pid = None;
        self.started_at = None;
        self.last_exit = reason;
        self.schedule_restart()
    }

    /// The process ended (`how` describes it). Returns when to start it again.
    pub fn exited(&mut self, how: String, now: Instant) -> Next {
        let ran_for = self.started_at.map_or(Duration::ZERO, |started| {
            now.saturating_duration_since(started)
        });
        self.pid = None;
        self.started_at = None;
        self.last_exit = how;
        if self.state == ServiceState::Stopped {
            return Next::Nothing;
        }
        if ran_for >= self.policy.reset_after {
            self.backoff = self.policy.initial;
        }
        self.schedule_restart()
    }

    /// The guest shuts down: no more restarts. The process (if any) is stopped by `pid1`.
    pub fn stop(&mut self) {
        if self.state != ServiceState::Unavailable {
            self.state = ServiceState::Stopped;
        }
    }

    fn schedule_restart(&mut self) -> Next {
        if self.is_settled() {
            return Next::Nothing;
        }
        self.state = ServiceState::Restarting;
        let delay = self.backoff;
        self.backoff = (self.backoff * 2).min(self.policy.max);
        Next::RestartIn(delay)
    }

    /// The status reported over the control channel.
    #[must_use]
    pub fn status(&self) -> ServiceStatus {
        ServiceStatus {
            state: self.state.into(),
            pid: self.pid.unwrap_or_default(),
            restarts: self.restarts,
            last_exit: self.last_exit.clone(),
        }
    }
}

/// Describes how a process ended, for logs and [`ServiceStatus::last_exit`]: an exit status or
/// the name of the signal that killed it.
#[must_use]
pub fn describe_exit(code: Option<i32>, signal: Option<&str>) -> String {
    match (code, signal) {
        (Some(code), _) => format!("exited with status {code}"),
        (None, Some(signal)) => format!("killed by {signal}"),
        (None, None) => "ended".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn service() -> Service {
        Service::new("containerd", RestartPolicy::DEFAULT)
    }

    #[test]
    fn first_start_is_not_a_restart() {
        let mut s = service();
        let t0 = Instant::now();
        s.started(42, t0);
        let status = s.status();
        assert_eq!(status.state(), ServiceState::Running);
        assert_eq!((status.pid, status.restarts), (42, 0));
        assert_eq!(status.last_exit, "");
    }

    #[test]
    fn crash_loop_backs_off_exponentially_up_to_the_cap() {
        let mut s = service();
        let mut now = Instant::now();
        let mut delays = Vec::new();
        for pid in 1..=10 {
            s.started(pid, now);
            now += 5 * MS;
            match s.exited("exited with status 1".into(), now) {
                Next::RestartIn(delay) => delays.push(delay.as_millis()),
                Next::Nothing => panic!("must restart"),
            }
            now += delays.last().map_or(Duration::ZERO, |&d| {
                Duration::from_millis(u64::try_from(d).expect("small"))
            });
        }
        assert_eq!(
            delays,
            [100, 200, 400, 800, 1600, 3200, 6400, 10_000, 10_000, 10_000]
        );
        let status = s.status();
        assert_eq!(status.state(), ServiceState::Restarting);
        assert_eq!((status.pid, status.restarts), (0, 9));
        assert_eq!(status.last_exit, "exited with status 1");
    }

    #[test]
    fn a_long_healthy_run_resets_the_back_off() {
        let mut s = service();
        let t0 = Instant::now();
        s.started(1, t0);
        assert_eq!(s.exited("x".into(), t0), Next::RestartIn(100 * MS));
        s.started(2, t0);
        assert_eq!(s.exited("x".into(), t0), Next::RestartIn(200 * MS));
        s.started(3, t0);
        let later = t0 + RestartPolicy::DEFAULT.reset_after;
        assert_eq!(s.exited("x".into(), later), Next::RestartIn(100 * MS));
    }

    #[test]
    fn failed_starts_back_off_too() {
        let mut s = service();
        assert_eq!(s.start_failed("EAGAIN".into()), Next::RestartIn(100 * MS));
        assert_eq!(s.start_failed("EAGAIN".into()), Next::RestartIn(200 * MS));
        assert_eq!(s.status().state(), ServiceState::Restarting);
    }

    #[test]
    fn no_restart_after_stop() {
        let mut s = service();
        let t0 = Instant::now();
        s.started(7, t0);
        s.stop();
        assert!(s.is_settled());
        assert_eq!(s.exited("killed by SIGTERM".into(), t0), Next::Nothing);
        let status = s.status();
        assert_eq!(status.state(), ServiceState::Stopped);
        assert_eq!(status.pid, 0);
        assert_eq!(status.last_exit, "killed by SIGTERM");
        assert_eq!(s.start_failed("x".into()), Next::Nothing);
    }

    #[test]
    fn unavailable_stays_unavailable() {
        let mut s = service();
        s.unavailable("/usr/bin/containerd is not installed".into());
        s.stop();
        assert_eq!(s.status().state(), ServiceState::Unavailable);
        assert!(s.is_settled());
    }

    #[test]
    fn knows_whether_it_was_ever_started() {
        let mut s = Service::new("buildkitd", RestartPolicy::DEFAULT);
        assert!(s.never_started());
        s.started(9, Instant::now());
        assert!(!s.never_started());
        let mut missing = Service::new("buildkitd", RestartPolicy::DEFAULT);
        missing.unavailable("not installed".into());
        assert!(!missing.never_started());
    }

    #[test]
    fn describes_exits() {
        assert_eq!(describe_exit(Some(0), None), "exited with status 0");
        assert_eq!(describe_exit(None, Some("SIGSEGV")), "killed by SIGSEGV");
        assert_eq!(describe_exit(None, None), "ended");
    }
}
