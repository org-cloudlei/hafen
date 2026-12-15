//! What a shutdown does: power off or reboot, and how long processes get to exit.

use std::time::Duration;

use hafen_guest_api::v1::{ShutdownAction, ShutdownRequest};

/// Grace period between SIGTERM and SIGKILL when the host does not choose one.
/// Matches the default of `docker stop`.
pub const DEFAULT_GRACE_PERIOD: Duration = Duration::from_secs(10);

/// Upper bound for a host-chosen grace period, so a bad value cannot hang the VM.
pub const MAX_GRACE_PERIOD: Duration = Duration::from_secs(300);

/// Part of the grace period kept for the services (containerd and its shims) after the
/// containers: they only record the containers' exits and stop. At most a quarter of the grace
/// period, so containers always get most of it.
pub const SERVICE_STOP_TIME: Duration = Duration::from_secs(2);

/// What happens to the VM once every process is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    /// Power the VM off (the host sees it stop).
    PowerOff,
    /// Restart the guest kernel.
    Reboot,
}

/// A shutdown that has been requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownPlan {
    /// What happens at the end.
    pub action: PowerAction,
    /// Time between SIGTERM and SIGKILL.
    pub grace_period: Duration,
}

impl ShutdownPlan {
    /// Power off with the default grace period (SIGTERM, SIGPWR, fatal errors).
    pub const POWER_OFF: Self = Self {
        action: PowerAction::PowerOff,
        grace_period: DEFAULT_GRACE_PERIOD,
    };

    /// Reboot with the default grace period (Ctrl-Alt-Del, which the kernel turns into SIGINT).
    pub const REBOOT: Self = Self {
        action: PowerAction::Reboot,
        grace_period: DEFAULT_GRACE_PERIOD,
    };

    /// How long containers get between SIGTERM and SIGKILL: the grace period minus the time kept
    /// for the services. Containers stop first, then containerd and its shims, all within the
    /// grace period the host chose (hafend waits only that long plus a margin).
    #[must_use]
    pub fn container_grace_period(&self) -> Duration {
        self.grace_period
            .saturating_sub(SERVICE_STOP_TIME.min(self.grace_period / 4))
    }

    /// Builds the plan for a `ShutdownRequest` from the host.
    #[must_use]
    pub fn from_request(request: &ShutdownRequest) -> Self {
        // Unknown enum values decode as `Unspecified`, which means power off.
        let action = match request.action() {
            ShutdownAction::Reboot => PowerAction::Reboot,
            ShutdownAction::PowerOff | ShutdownAction::Unspecified => PowerAction::PowerOff,
        };
        let grace_period = match request.grace_period_ms {
            0 => DEFAULT_GRACE_PERIOD,
            ms => Duration::from_millis(ms.into()).min(MAX_GRACE_PERIOD),
        };
        Self {
            action,
            grace_period,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(action: i32, grace_period_ms: u32) -> ShutdownRequest {
        ShutdownRequest {
            action,
            grace_period_ms,
        }
    }

    #[test]
    fn maps_actions() {
        let plan = |action: ShutdownAction| ShutdownPlan::from_request(&request(action.into(), 0));
        assert_eq!(plan(ShutdownAction::PowerOff).action, PowerAction::PowerOff);
        assert_eq!(plan(ShutdownAction::Reboot).action, PowerAction::Reboot);
        assert_eq!(
            plan(ShutdownAction::Unspecified).action,
            PowerAction::PowerOff
        );
    }

    #[test]
    fn unknown_action_from_a_newer_host_powers_off() {
        assert_eq!(
            ShutdownPlan::from_request(&request(99, 0)).action,
            PowerAction::PowerOff
        );
    }

    #[test]
    fn zero_grace_period_means_default() {
        assert_eq!(
            ShutdownPlan::from_request(&request(1, 0)).grace_period,
            DEFAULT_GRACE_PERIOD
        );
    }

    #[test]
    fn containers_get_most_of_the_grace_period() {
        let containers = |ms| ShutdownPlan::from_request(&request(1, ms)).container_grace_period();
        assert_eq!(containers(10_000), Duration::from_secs(8));
        assert_eq!(containers(2_000), Duration::from_millis(1_500));
        assert_eq!(containers(1), Duration::from_micros(750));
        assert_eq!(
            ShutdownPlan::POWER_OFF.container_grace_period(),
            DEFAULT_GRACE_PERIOD.saturating_sub(SERVICE_STOP_TIME)
        );
    }

    #[test]
    fn grace_period_is_taken_from_the_request_and_capped() {
        assert_eq!(
            ShutdownPlan::from_request(&request(1, 2_500)).grace_period,
            Duration::from_millis(2_500)
        );
        assert_eq!(
            ShutdownPlan::from_request(&request(1, u32::MAX)).grace_period,
            MAX_GRACE_PERIOD
        );
    }
}
