//! Restart policies (`HostConfig.RestartPolicy`), decided as Moby's `restartmanager` decides
//! them.
//!
//! After every exit, [`RestartManager::should_restart`] says whether and after which delay the
//! container starts again:
//!
//! - `no`: never.
//! - `always`: after every exit, unless a stop or kill cancelled the restarts
//!   ([`RestartManager::cancel`]); the daemon or VM starting brings it back even then.
//! - `unless-stopped`: like `always`, but not after a manual stop, not even at boot.
//! - `on-failure[:N]`: after a non-zero exit, at most `N` times (`0`: no limit).
//!
//! The delay starts at 100 ms and doubles with every restart up to one minute; a run of at least
//! ten seconds resets it. A manual start resets everything ([`RestartManager::reset`]).
//!
//! Everything here is pure: no clock, no timers. The caller measures how long the container ran
//! and sleeps for the delay, so a timer exists only while a restart is pending.

use std::time::Duration;

use super::config::RestartPolicy;

/// The first delay (Moby's `defaultTimeout`).
pub const INITIAL_DELAY: Duration = Duration::from_millis(100);
/// The longest delay (Moby's `maxRestartTimeout`).
pub const MAX_DELAY: Duration = Duration::from_secs(60);
/// A run at least this long resets the delay to [`INITIAL_DELAY`].
pub const RESET_AFTER: Duration = Duration::from_secs(10);

/// A validated restart policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    No,
    Always,
    UnlessStopped,
    /// `max_retries == 0`: no limit.
    OnFailure {
        max_retries: u64,
    },
}

impl Policy {
    /// The policy of a container's (validated) `RestartPolicy`; anything unknown is `no`.
    #[must_use]
    pub fn from_config(policy: &RestartPolicy) -> Self {
        match policy.name.as_str() {
            "always" => Self::Always,
            "unless-stopped" => Self::UnlessStopped,
            "on-failure" => Self::OnFailure {
                max_retries: u64::try_from(policy.maximum_retry_count).unwrap_or(0),
            },
            _ => Self::No,
        }
    }

    /// Whether this exit calls for a restart, before cancellation and back-off.
    fn wants_restart(self, exit: &ExitInfo) -> bool {
        match self {
            Self::No => false,
            Self::Always => true,
            Self::UnlessStopped => !exit.manually_stopped,
            Self::OnFailure { max_retries } => {
                exit.code != 0 && (max_retries == 0 || exit.restart_count < max_retries)
            }
        }
    }
}

/// What the decision depends on, from the container's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitInfo {
    /// The exit code of the last run.
    pub code: i64,
    /// A stop or kill since the last manual start (Moby's `HasBeenManuallyStopped`).
    pub manually_stopped: bool,
    /// Restarts since the last manual start (`RestartCount`).
    pub restart_count: u64,
    /// How long the last run took.
    pub ran_for: Duration,
}

/// A restart decided by [`RestartManager::should_restart`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pending {
    /// How long to wait before starting.
    pub delay: Duration,
    /// Identifies this restart, so a timer that outlived it does nothing
    /// ([`RestartManager::take`]).
    pub ticket: u64,
}

/// The restart bookkeeping of one container (Moby's `RestartManager`, without its timer).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestartManager {
    /// The delay of the last decision; zero before the first one.
    delay: Duration,
    /// A stop or kill cancelled restarts until the next manual start.
    cancelled: bool,
    /// The restart waiting for its delay, if any.
    pending: Option<u64>,
    /// The last ticket handed out; never reset, so tickets stay unique.
    tickets: u64,
}

impl RestartManager {
    /// Decides whether to restart after an exit (Moby's `ShouldRestart`). If so, the restart is
    /// pending until [`take`](Self::take)n or [`cancel`](Self::cancel)led.
    pub fn should_restart(&mut self, policy: Policy, exit: &ExitInfo) -> Option<Pending> {
        if policy == Policy::No || self.cancelled {
            return None;
        }
        // The back-off advances with every exit, restarted or not, as in Moby.
        if exit.ran_for >= RESET_AFTER {
            self.delay = Duration::ZERO;
        }
        self.delay = if self.delay.is_zero() {
            INITIAL_DELAY
        } else {
            self.delay.saturating_mul(2).min(MAX_DELAY)
        };
        if !policy.wants_restart(exit) {
            return None;
        }
        self.tickets += 1;
        self.pending = Some(self.tickets);
        Some(Pending {
            delay: self.delay,
            ticket: self.tickets,
        })
    }

    /// Cancels restarts until the next [`reset`](Self::reset), including a pending one. Returns
    /// whether one was pending.
    pub fn cancel(&mut self) -> bool {
        self.cancelled = true;
        self.pending.take().is_some()
    }

    /// Claims the pending restart `ticket` once its delay is over: `false` if it was cancelled
    /// or replaced meanwhile.
    pub fn take(&mut self, ticket: u64) -> bool {
        if self.pending == Some(ticket) {
            self.pending = None;
            true
        } else {
            false
        }
    }

    /// Whether restart `ticket` is still pending.
    #[must_use]
    pub fn is_pending(&self, ticket: u64) -> bool {
        self.pending == Some(ticket)
    }

    /// Forgets the back-off, a cancellation and a pending restart: a manual start.
    pub fn reset(&mut self) {
        *self = Self {
            tickets: self.tickets,
            ..Self::default()
        };
    }
}

/// Whether a container that is not running starts when the daemon or the VM starts (Moby's
/// `daemon.restore` with `Container.ShouldRestart`): only if it ran before and its policy would
/// restart it after its last exit. `always` ignores a manual stop here, `unless-stopped` does
/// not.
#[must_use]
pub fn start_at_boot(policy: Policy, exit: &ExitInfo, has_been_started: bool) -> bool {
    has_been_started
        && RestartManager::default()
            .should_restart(policy, exit)
            .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exit(code: i64) -> ExitInfo {
        ExitInfo {
            code,
            manually_stopped: false,
            restart_count: 0,
            ran_for: Duration::from_secs(1),
        }
    }

    fn policy(name: &str, max: i64) -> Policy {
        Policy::from_config(&RestartPolicy {
            name: name.to_owned(),
            maximum_retry_count: max,
        })
    }

    #[test]
    fn policies_from_config() {
        assert_eq!(policy("no", 0), Policy::No);
        assert_eq!(policy("", 0), Policy::No);
        assert_eq!(policy("always", 0), Policy::Always);
        assert_eq!(policy("unless-stopped", 0), Policy::UnlessStopped);
        assert_eq!(
            policy("on-failure", 3),
            Policy::OnFailure { max_retries: 3 }
        );
        assert_eq!(
            policy("on-failure", 0),
            Policy::OnFailure { max_retries: 0 }
        );
    }

    #[test]
    fn which_exits_restart() {
        let decide = |policy: Policy, exit: ExitInfo| {
            RestartManager::default()
                .should_restart(policy, &exit)
                .is_some()
        };
        let stopped = |code| ExitInfo {
            manually_stopped: true,
            ..exit(code)
        };
        assert!(!decide(Policy::No, exit(1)));
        assert!(decide(Policy::Always, exit(0)));
        assert!(decide(Policy::Always, exit(1)));
        assert!(decide(Policy::Always, stopped(0)));
        assert!(decide(Policy::UnlessStopped, exit(0)));
        assert!(!decide(Policy::UnlessStopped, stopped(0)));
        let on_failure = Policy::OnFailure { max_retries: 0 };
        assert!(!decide(on_failure, exit(0)));
        assert!(decide(on_failure, exit(1)));
        assert!(decide(on_failure, exit(137)));
        assert!(decide(on_failure, stopped(1)));
    }

    #[test]
    fn on_failure_stops_at_the_retry_limit() {
        let mut manager = RestartManager::default();
        let policy = Policy::OnFailure { max_retries: 2 };
        let mut count = 0;
        while let Some(pending) = manager.should_restart(
            policy,
            &ExitInfo {
                restart_count: count,
                ..exit(1)
            },
        ) {
            assert!(manager.take(pending.ticket));
            count += 1;
            assert!(count <= 2, "restarted more than twice");
        }
        assert_eq!(count, 2);

        // Unlimited.
        let mut manager = RestartManager::default();
        let unlimited = ExitInfo {
            restart_count: 1000,
            ..exit(1)
        };
        assert!(
            manager
                .should_restart(Policy::OnFailure { max_retries: 0 }, &unlimited)
                .is_some()
        );
    }

    #[test]
    fn back_off_doubles_up_to_a_minute() {
        let mut manager = RestartManager::default();
        let delays: Vec<u128> = (0..12)
            .map(|_| {
                let pending = manager
                    .should_restart(Policy::Always, &exit(1))
                    .expect("restart");
                assert!(manager.take(pending.ticket));
                pending.delay.as_millis()
            })
            .collect();
        assert_eq!(
            delays,
            [
                100, 200, 400, 800, 1600, 3200, 6400, 12_800, 25_600, 51_200, 60_000, 60_000
            ]
        );
    }

    #[test]
    fn a_long_run_resets_the_back_off() {
        let mut manager = RestartManager::default();
        for _ in 0..4 {
            manager.should_restart(Policy::Always, &exit(1));
        }
        let almost = ExitInfo {
            ran_for: Duration::from_millis(9_999),
            ..exit(1)
        };
        let pending = manager.should_restart(Policy::Always, &almost);
        assert_eq!(pending.map(|p| p.delay.as_millis()), Some(1600));
        let long = ExitInfo {
            ran_for: RESET_AFTER,
            ..exit(1)
        };
        let pending = manager.should_restart(Policy::Always, &long);
        assert_eq!(pending.map(|p| p.delay), Some(INITIAL_DELAY));
    }

    #[test]
    fn the_back_off_advances_without_a_restart() {
        // As in Moby: an exit that does not restart still counts for the next delay.
        let mut manager = RestartManager::default();
        let policy = Policy::OnFailure { max_retries: 0 };
        assert_eq!(manager.should_restart(policy, &exit(0)), None);
        let pending = manager.should_restart(policy, &exit(1)).expect("restart");
        assert_eq!(pending.delay.as_millis(), 200);
    }

    #[test]
    fn cancel_stops_restarts_until_reset() {
        let mut manager = RestartManager::default();
        let pending = manager
            .should_restart(Policy::Always, &exit(0))
            .expect("restart");
        assert!(manager.is_pending(pending.ticket));
        assert!(manager.cancel());
        assert!(!manager.is_pending(pending.ticket));
        assert!(
            !manager.take(pending.ticket),
            "cancelled timer does nothing"
        );
        assert_eq!(manager.should_restart(Policy::Always, &exit(0)), None);
        assert!(!manager.cancel(), "nothing pending");

        manager.reset();
        let again = manager
            .should_restart(Policy::Always, &exit(0))
            .expect("restart after reset");
        assert_eq!(again.delay, INITIAL_DELAY);
        assert_ne!(again.ticket, pending.ticket, "tickets stay unique");
        assert!(
            !manager.take(pending.ticket),
            "a stale timer cannot claim it"
        );
        assert!(manager.take(again.ticket));
        assert!(!manager.take(again.ticket), "claimed once");
    }

    #[test]
    fn which_containers_start_at_boot() {
        let stopped = |code| ExitInfo {
            manually_stopped: true,
            ..exit(code)
        };
        let on_failure = |max| Policy::OnFailure { max_retries: max };
        // VM gone: tasks are lost with 255.
        assert!(start_at_boot(Policy::Always, &exit(255), true));
        assert!(start_at_boot(Policy::Always, &stopped(143), true));
        assert!(start_at_boot(Policy::UnlessStopped, &exit(255), true));
        assert!(!start_at_boot(Policy::UnlessStopped, &stopped(143), true));
        assert!(start_at_boot(on_failure(0), &exit(255), true));
        assert!(!start_at_boot(on_failure(0), &exit(0), true));
        let exhausted = ExitInfo {
            restart_count: 3,
            ..exit(1)
        };
        assert!(!start_at_boot(on_failure(3), &exhausted, true));
        assert!(!start_at_boot(Policy::No, &exit(255), true));
        // Never started: stays created.
        assert!(!start_at_boot(Policy::Always, &exit(0), false));
    }
}
