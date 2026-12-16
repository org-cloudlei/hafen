//! Health checks with Moby's semantics (`daemon/health.go` of Moby v28.5.2): the `Healthcheck`
//! configuration, its validation and inheritance from the image, the health state a container
//! reports in inspect, `docker ps` and the `health` filter, and how probe results change it.
//!
//! Everything here is pure; the probes themselves run in `monitor`, as exec'd processes of the
//! container on the regular runtime path
//! ([`ContainerRuntime::exec`](super::runtime::ContainerRuntime::exec)).
//!
//! The rules, as in Moby:
//! - `Test` is `["CMD", args…]`, `["CMD-SHELL", command]` (run with the container's `Shell`,
//!   default `/bin/sh -c`) or `["NONE"]` (disabled; also an image's check). Anything else, or no
//!   test at all, runs no probe and gives the container no health state.
//! - A probe runs `Interval` (default 30 s) after the start and after the previous probe ended;
//!   while the container is `starting` within `StartPeriod`, `StartInterval` (default 5 s) apart.
//! - A probe that exits 0 makes the container `healthy` and resets the failing streak. Any other
//!   result increases the streak, except while `starting` within `StartPeriod`; `Retries`
//!   (default 3) failures in a row make it `unhealthy`.
//! - A probe that runs longer than `Timeout` (default 30 s) is killed and counts as a failure
//!   (exit code `-1`); so does a probe that cannot be started.
//! - The last five results are kept, each with at most 4096 bytes of output (`...` marks a cut).
//! - Every start resets the status to `starting` and the streak to 0 but keeps the results; when
//!   the container stops, the status becomes `unhealthy`.
//! - Status changes publish a `health_status: <status>` event.

pub(super) mod monitor;

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::Config;
use super::runtime::ImageConfig;
use crate::serde_util::null_default;
use crate::time::rfc3339_nanos;

/// Shortest duration Moby accepts for the intervals, the timeout and the start period, other
/// than 0 (`container.MinimumDuration`).
const MIN_DURATION: Duration = Duration::from_millis(1);

/// Longest probe output kept per result.
pub(super) const MAX_OUTPUT_LEN: usize = 4096;

/// Default time between probes.
const DEFAULT_INTERVAL: Duration = Duration::from_secs(30);

/// Default time a probe may run.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default time between probes during the start period.
const DEFAULT_START_INTERVAL: Duration = Duration::from_secs(5);

/// Default number of failures in a row that make a container unhealthy.
const DEFAULT_RETRIES: u64 = 3;

/// Probe results kept.
const MAX_LOG_ENTRIES: usize = 5;

/// `Config.Healthcheck` (`container.HealthConfig`); durations in nanoseconds, zero means
/// "inherit or use the default". Serialized as Moby does, without zero fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct HealthConfig {
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub test: Vec<String>,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "is_zero"
    )]
    pub interval: i64,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "is_zero"
    )]
    pub timeout: i64,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "is_zero"
    )]
    pub start_period: i64,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "is_zero"
    )]
    pub start_interval: i64,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "is_zero"
    )]
    pub retries: i64,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero(value: &i64) -> bool {
    *value == 0
}

/// The `Healthcheck` of a container config: `None` if absent or `null`.
fn parse(value: Option<&Value>) -> Result<Option<HealthConfig>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => HealthConfig::deserialize(value)
            .map(Some)
            .map_err(|error| format!("invalid Healthcheck: {error}")),
    }
}

/// The health check a client sent in `config` (`Config.Healthcheck`, kept in `extra`).
pub(super) fn of_config(config: &Config) -> Result<Option<HealthConfig>, String> {
    parse(config.extra.get("Healthcheck"))
}

/// Checks the health check a client sent as Moby's `validateHealthCheck` does, with its
/// messages.
pub(super) fn validate(config: &Config) -> Result<(), String> {
    let Some(health) = of_config(config)? else {
        return Ok(());
    };
    let min = i64::try_from(MIN_DURATION.as_nanos()).unwrap_or(i64::MAX);
    let too_short = |nanos: i64| nanos != 0 && nanos < min;
    let minimum = go_duration(MIN_DURATION);
    if too_short(health.interval) {
        return Err(format!(
            "Interval in Healthcheck cannot be less than {minimum}"
        ));
    }
    if too_short(health.timeout) {
        return Err(format!(
            "Timeout in Healthcheck cannot be less than {minimum}"
        ));
    }
    if health.retries < 0 {
        return Err("Retries in Healthcheck cannot be negative".to_owned());
    }
    if too_short(health.start_period) {
        return Err(format!(
            "StartPeriod in Healthcheck cannot be less than {minimum}"
        ));
    }
    if too_short(health.start_interval) {
        return Err(format!(
            "StartInterval in Healthcheck cannot be less than {minimum}"
        ));
    }
    Ok(())
}

/// Merges the image's health check into the client's config as Moby's `merge` does: the
/// image's whole check if the client sent none, otherwise each field the client left empty
/// (zero) from the image. An image check that cannot be read is ignored (logged).
pub(super) fn merge_image(config: &mut Config, image: &ImageConfig) -> Result<(), String> {
    let from_image = match parse(image.healthcheck.as_ref()) {
        Ok(Some(check)) => check,
        Ok(None) => return Ok(()),
        Err(error) => {
            tracing::warn!(image = %config.image, %error, "ignoring the image's health check");
            return Ok(());
        }
    };
    let merged = match of_config(config)? {
        None => from_image,
        Some(mut own) => {
            if own.test.is_empty() {
                own.test = from_image.test;
            }
            for (field, inherited) in [
                (&mut own.interval, from_image.interval),
                (&mut own.timeout, from_image.timeout),
                (&mut own.start_period, from_image.start_period),
                (&mut own.start_interval, from_image.start_interval),
                (&mut own.retries, from_image.retries),
            ] {
                if *field == 0 {
                    *field = inherited;
                }
            }
            own
        }
    };
    let value = serde_json::to_value(&merged)
        .map_err(|error| format!("cannot encode the health check: {error}"))?;
    config.extra.insert("Healthcheck".to_owned(), value);
    Ok(())
}

/// A health check that runs probes: what [`monitor`] needs of a container's config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Check {
    /// What a probe runs (`CMD-SHELL`: with the shell). May be empty for a test of just
    /// `["CMD"]`; such a probe fails.
    pub command: Vec<String>,
    pub interval: Duration,
    pub timeout: Duration,
    pub start_period: Duration,
    pub start_interval: Duration,
    pub retries: u64,
}

fn duration_or(nanos: i64, default: Duration) -> Duration {
    match u64::try_from(nanos) {
        Ok(0) | Err(_) => default,
        Ok(nanos) => Duration::from_nanos(nanos),
    }
}

impl Check {
    /// The probe of `config` (merged with the image's), as Moby's `getProbe`: `None` without a
    /// test, for `NONE` and for unknown test types (logged), and for a check that cannot be read.
    pub(super) fn of(config: &Config) -> Option<Self> {
        let health = match of_config(config) {
            Ok(health) => health?,
            Err(error) => {
                tracing::warn!(%error, "ignoring the container's health check");
                return None;
            }
        };
        let (kind, args) = health.test.split_first()?;
        let command = match kind.as_str() {
            "CMD" => args.to_vec(),
            "CMD-SHELL" => shell(config).into_iter().chain(args.to_vec()).collect(),
            "NONE" => return None,
            other => {
                tracing::warn!(kind = other, "unknown health check type (expected CMD)");
                return None;
            }
        };
        Some(Self {
            command,
            interval: duration_or(health.interval, DEFAULT_INTERVAL),
            timeout: duration_or(health.timeout, DEFAULT_TIMEOUT),
            start_period: duration_or(health.start_period, Duration::ZERO),
            start_interval: duration_or(health.start_interval, DEFAULT_START_INTERVAL),
            retries: u64::try_from(health.retries)
                .ok()
                .filter(|&retries| retries > 0)
                .unwrap_or(DEFAULT_RETRIES),
        })
    }

    /// How long to wait before the next probe (Moby's `getInterval`): `StartInterval` while the
    /// container is `starting` within the start period, `Interval` otherwise. `since_start` is
    /// the time since the container started.
    pub(super) fn next_interval(&self, since_start: Duration, status: Option<Status>) -> Duration {
        if since_start < self.start_period && status == Some(Status::Starting) {
            self.start_interval
        } else {
            self.interval
        }
    }
}

/// The container's `Shell` (`CMD-SHELL` probes), default `/bin/sh -c`.
fn shell(config: &Config) -> Vec<String> {
    config
        .extra
        .get("Shell")
        .and_then(|shell| Vec::<String>::deserialize(shell).ok())
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| vec!["/bin/sh".to_owned(), "-c".to_owned()])
}

/// `State.Health.Status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Starting,
    Healthy,
    Unhealthy,
}

impl Status {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Healthy => "healthy",
            Self::Unhealthy => "unhealthy",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [Self::Starting, Self::Healthy, Self::Unhealthy]
            .into_iter()
            .find(|status| status.as_str() == text)
    }
}

/// The values the `health` filter of `GET /containers/json` accepts; `none` matches containers
/// without health state.
pub(super) const FILTER_VALUES: &[&str] = &["none", "starting", "healthy", "unhealthy"];

/// Moby's error for an invalid `health` filter value.
pub(super) fn invalid_filter(value: &str) -> String {
    format!(
        "invalid filter 'health={value}': invalid value for health ({value}): must be one of {}",
        FILTER_VALUES.join(", ")
    )
}

/// The health filter value of a container with `health` (Moby's snapshot `Health`).
pub(super) fn filter_value(health: Option<&Health>) -> &'static str {
    health.map_or("none", |health| health.status.as_str())
}

/// One probe's result (`container.HealthcheckResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProbeResult {
    pub start: SystemTime,
    pub end: SystemTime,
    /// The probe's exit code; `-1` if it timed out or could not run.
    pub exit_code: i64,
    pub output: String,
}

/// A container's health state (`State.Health`). Only containers whose health check runs probes
/// have one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Health {
    pub status: Status,
    pub failing_streak: u64,
    /// The last results, oldest first.
    pub log: VecDeque<ProbeResult>,
}

impl Health {
    /// The state at a (re)start: `starting`, no failures, the results of earlier runs kept.
    pub(super) fn starting(previous: Option<Self>) -> Self {
        Self {
            status: Status::Starting,
            failing_streak: 0,
            log: previous.map_or_default(|health| health.log),
        }
    }

    /// The probes stopped with the container: `unhealthy`, as Moby reports a stopped check.
    pub(super) fn stopped(&mut self) {
        self.status = Status::Unhealthy;
    }

    /// Records a probe result (Moby's `handleProbeResult`); `in_start_period`: the probe began
    /// within the check's start period. Returns the new status if it changed.
    pub(super) fn record(
        &mut self,
        result: ProbeResult,
        retries: u64,
        in_start_period: bool,
    ) -> Option<Status> {
        let old = self.status;
        if self.log.len() >= MAX_LOG_ENTRIES {
            self.log.drain(..=self.log.len() - MAX_LOG_ENTRIES);
        }
        let healthy = result.exit_code == 0;
        self.log.push_back(result);
        if healthy {
            self.failing_streak = 0;
            self.status = Status::Healthy;
        } else if !(self.status == Status::Starting && in_start_period) {
            self.failing_streak += 1;
            if self.failing_streak >= retries {
                self.status = Status::Unhealthy;
            }
        }
        (self.status != old).then_some(self.status)
    }

    /// `State.Health` of inspect.
    pub(super) fn api(&self) -> Value {
        let log: Vec<Value> = self
            .log
            .iter()
            .map(|result| {
                json!({
                    "Start": rfc3339_nanos(result.start),
                    "End": rfc3339_nanos(result.end),
                    "ExitCode": result.exit_code,
                    "Output": result.output,
                })
            })
            .collect();
        json!({
            "Status": self.status.as_str(),
            "FailingStreak": self.failing_streak,
            "Log": log,
        })
    }

    /// The `docker ps` status suffix (Moby's `Health.String`).
    pub(super) fn display(&self) -> &'static str {
        match self.status {
            Status::Starting => "health: starting",
            status => status.as_str(),
        }
    }
}

/// The health state as stored with a container's state. Times in nanoseconds since the Unix
/// epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct StoredHealth {
    status: String,
    #[serde(default)]
    failing_streak: u64,
    #[serde(default)]
    log: Vec<StoredResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StoredResult {
    start: i64,
    end: i64,
    exit_code: i64,
    #[serde(default)]
    output: String,
}

impl StoredHealth {
    pub(super) fn of(health: &Health, nanos: impl Fn(SystemTime) -> i64) -> Self {
        Self {
            status: health.status.as_str().to_owned(),
            failing_streak: health.failing_streak,
            log: health
                .log
                .iter()
                .map(|result| StoredResult {
                    start: nanos(result.start),
                    end: nanos(result.end),
                    exit_code: result.exit_code,
                    output: result.output.clone(),
                })
                .collect(),
        }
    }

    /// The health state; an unknown status reads as `unhealthy`.
    pub(super) fn health(self, time: impl Fn(i64) -> SystemTime) -> Health {
        Health {
            status: Status::parse(&self.status).unwrap_or(Status::Unhealthy),
            failing_streak: self.failing_streak,
            log: self
                .log
                .into_iter()
                .map(|result| ProbeResult {
                    start: time(result.start),
                    end: time(result.end),
                    exit_code: result.exit_code,
                    output: result.output,
                })
                .collect(),
        }
    }
}

/// Probe output, at most [`MAX_OUTPUT_LEN`] bytes; the rest is dropped (Moby's
/// `limitedBuffer`).
#[derive(Debug, Default)]
pub(super) struct LimitedBuffer {
    data: Vec<u8>,
    truncated: bool,
}

impl LimitedBuffer {
    pub(super) fn push(&mut self, data: &[u8]) {
        let keep = MAX_OUTPUT_LEN
            .saturating_sub(self.data.len())
            .min(data.len());
        self.data.extend_from_slice(&data[..keep]);
        if keep < data.len() {
            self.truncated = true;
        }
    }

    /// The output, with `...` appended if some was dropped. Invalid UTF-8 is replaced, as Go's
    /// JSON encoder does.
    pub(super) fn text(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.data).into_owned();
        if self.truncated {
            text.push_str("...");
        }
        text
    }
}

/// `duration` as Go's `time.Duration.String` writes it (`50ms`, `1.5s`, `1m30s`, `1h0m0s`), for
/// Moby's messages.
#[must_use]
pub fn go_duration(duration: Duration) -> String {
    const SECOND: u128 = 1_000_000_000;
    let nanos = duration.as_nanos();
    if nanos == 0 {
        return "0s".to_owned();
    }
    if nanos < SECOND {
        let (scale, digits, unit) = if nanos < 1_000 {
            (1, 0, "ns")
        } else if nanos < 1_000_000 {
            (1_000, 3, "µs")
        } else {
            (1_000_000, 6, "ms")
        };
        return format!("{}{}{unit}", nanos / scale, fraction(nanos % scale, digits));
    }
    let seconds = nanos / SECOND;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let mut text = String::new();
    if hours > 0 {
        let _ = write!(text, "{hours}h");
    }
    if hours > 0 || minutes > 0 {
        let _ = write!(text, "{minutes}m");
    }
    let _ = write!(text, "{seconds}{}s", fraction(nanos % SECOND, 9));
    text
}

/// `.digits` of `remainder` (a fraction with `digits` decimal places), trailing zeros
/// trimmed; empty for zero.
fn fraction(remainder: u128, digits: usize) -> String {
    if remainder == 0 {
        return String::new();
    }
    let padded = format!("{remainder:0digits$}");
    format!(".{}", padded.trim_end_matches('0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(health: &Value) -> Config {
        serde_json::from_value(json!({"Image": "alpine", "Healthcheck": health})).expect("config")
    }

    const MS: i64 = 1_000_000;
    const SEC: i64 = 1_000_000_000;

    #[test]
    fn go_durations() {
        for (nanos, text) in [
            (0, "0s"),
            (1, "1ns"),
            (1_500, "1.5µs"),
            (500_000, "500µs"),
            (1_000_000, "1ms"),
            (50_000_000, "50ms"),
            (1_500_000, "1.5ms"),
            (1_000_000_000, "1s"),
            (1_500_000_000, "1.5s"),
            (30_000_000_000, "30s"),
            (90_000_000_000, "1m30s"),
            (300_000_000_000, "5m0s"),
            (3_600_000_000_000, "1h0m0s"),
            (3_723_000_000_001, "1h2m3.000000001s"),
        ] {
            assert_eq!(go_duration(Duration::from_nanos(nanos)), text, "{nanos}");
        }
    }

    #[test]
    fn validation_with_moby_messages() {
        let cases = [
            (
                json!({"Interval": -10 * MS, "Timeout": SEC, "Retries": 1000}),
                "Interval in Healthcheck cannot be less than 1ms",
            ),
            (
                json!({"Interval": 500_000, "Timeout": SEC, "Retries": 1000}),
                "Interval in Healthcheck cannot be less than 1ms",
            ),
            (
                json!({"Interval": SEC, "Timeout": -100 * MS, "Retries": 1000}),
                "Timeout in Healthcheck cannot be less than 1ms",
            ),
            (
                json!({"Interval": SEC, "Timeout": SEC, "Retries": -10}),
                "Retries in Healthcheck cannot be negative",
            ),
            (
                json!({"Interval": SEC, "Timeout": SEC, "Retries": 1000, "StartPeriod": 100_000}),
                "StartPeriod in Healthcheck cannot be less than 1ms",
            ),
            (
                json!({"Interval": SEC, "Timeout": SEC, "Retries": 1000, "StartInterval": 100_000}),
                "StartInterval in Healthcheck cannot be less than 1ms",
            ),
        ];
        for (health, message) in cases {
            assert_eq!(
                validate(&config(&health)),
                Err(message.to_owned()),
                "{health}"
            );
        }
        for ok in [
            json!(null),
            json!({}),
            json!({"Test": ["NONE"]}),
            json!({"Test": ["CMD", "true"], "Interval": MS, "Timeout": MS, "StartPeriod": MS, "StartInterval": MS}),
        ] {
            assert_eq!(validate(&config(&ok)), Ok(()), "{ok}");
        }
        assert!(
            validate(&config(&json!({"Interval": "1s"})))
                .expect_err("a string is no duration")
                .starts_with("invalid Healthcheck")
        );
    }

    fn image(health: Value) -> ImageConfig {
        ImageConfig {
            healthcheck: Some(health),
            ..ImageConfig::default()
        }
    }

    #[test]
    fn inherits_from_the_image_field_by_field() {
        let from_image = json!({"Test": ["CMD-SHELL", "cat /status"], "Interval": SEC, "Timeout": 30 * SEC, "Retries": 2, "StartPeriod": 5 * SEC, "StartInterval": 2 * SEC});
        // No check of its own: the image's.
        let mut own = serde_json::from_value::<Config>(json!({"Image": "x"})).expect("config");
        merge_image(&mut own, &image(from_image.clone())).expect("merge");
        assert_eq!(own.extra["Healthcheck"], from_image);

        // Its own fields win; empty ones come from the image.
        let mut own = config(&json!({"Interval": 3 * SEC, "Retries": 7}));
        merge_image(&mut own, &image(from_image.clone())).expect("merge");
        assert_eq!(
            own.extra["Healthcheck"],
            json!({"Test": ["CMD-SHELL", "cat /status"], "Interval": 3 * SEC, "Timeout": 30 * SEC, "Retries": 7, "StartPeriod": 5 * SEC, "StartInterval": 2 * SEC})
        );

        // `--no-healthcheck` keeps NONE, the timings are inherited but unused.
        let mut own = config(&json!({"Test": ["NONE"]}));
        merge_image(&mut own, &image(from_image)).expect("merge");
        assert_eq!(own.extra["Healthcheck"]["Test"], json!(["NONE"]));
        assert_eq!(Check::of(&own), None);

        // An image without a check changes nothing.
        let mut own = config(&json!({"Test": ["CMD", "true"]}));
        merge_image(&mut own, &ImageConfig::default()).expect("merge");
        assert_eq!(own.extra["Healthcheck"], json!({"Test": ["CMD", "true"]}));
        let mut none = serde_json::from_value::<Config>(json!({"Image": "x"})).expect("config");
        merge_image(&mut none, &image(Value::Null)).expect("merge");
        assert!(!none.extra.contains_key("Healthcheck"));

        // An unreadable image check is ignored.
        let mut own = config(&json!({"Test": ["CMD", "true"]}));
        merge_image(&mut own, &image(json!({"Interval": "soon"}))).expect("merge");
        assert_eq!(own.extra["Healthcheck"], json!({"Test": ["CMD", "true"]}));
    }

    #[test]
    fn probes_and_defaults() {
        let check =
            Check::of(&config(&json!({"Test": ["CMD", "cat", "/my status"]}))).expect("probe");
        assert_eq!(check.command, ["cat", "/my status"]);
        assert_eq!(check.interval, Duration::from_secs(30));
        assert_eq!(check.timeout, Duration::from_secs(30));
        assert_eq!(check.start_period, Duration::ZERO);
        assert_eq!(check.start_interval, Duration::from_secs(5));
        assert_eq!(check.retries, 3);

        let check = Check::of(&config(&json!({"Test": ["CMD-SHELL", "exit 1"], "Interval": 50 * MS, "Timeout": MS, "Retries": 1, "StartPeriod": SEC, "StartInterval": 10 * MS}))).expect("probe");
        assert_eq!(check.command, ["/bin/sh", "-c", "exit 1"]);
        assert_eq!(check.interval, Duration::from_millis(50));
        assert_eq!(check.timeout, Duration::from_millis(1));
        assert_eq!(check.retries, 1);
        assert_eq!(check.start_period, Duration::from_secs(1));
        assert_eq!(check.start_interval, Duration::from_millis(10));

        let mut with_shell: Config = serde_json::from_value(
            json!({"Image": "x", "Shell": ["/bin/bash", "-eu", "-c"], "Healthcheck": {"Test": ["CMD-SHELL", "true"]}}),
        )
        .expect("config");
        assert_eq!(
            Check::of(&with_shell).expect("probe").command,
            ["/bin/bash", "-eu", "-c", "true"]
        );
        with_shell.extra.insert("Shell".to_owned(), json!([]));
        assert_eq!(
            Check::of(&with_shell).expect("probe").command,
            ["/bin/sh", "-c", "true"]
        );

        for none in [
            json!(null),
            json!({}),
            json!({"Test": []}),
            json!({"Test": ["NONE"]}),
            json!({"Test": ["HTTP", "/"]}),
        ] {
            assert_eq!(Check::of(&config(&none)), None, "{none}");
        }
        // `["CMD"]` runs a probe that fails for lack of a command.
        assert_eq!(
            Check::of(&config(&json!({"Test": ["CMD"]})))
                .expect("probe")
                .command,
            Vec::<String>::new()
        );
    }

    #[test]
    fn start_interval_only_while_starting_in_the_start_period() {
        let check = Check::of(&config(&json!({"Test": ["CMD", "true"], "Interval": 30 * SEC, "StartInterval": SEC, "StartPeriod": 30 * SEC}))).expect("probe");
        let s = Duration::from_secs;
        assert_eq!(check.next_interval(s(0), Some(Status::Starting)), s(1));
        assert_eq!(check.next_interval(s(29), Some(Status::Starting)), s(1));
        assert_eq!(check.next_interval(s(30), Some(Status::Starting)), s(30));
        assert_eq!(check.next_interval(s(5), Some(Status::Healthy)), s(30));
        assert_eq!(check.next_interval(s(5), Some(Status::Unhealthy)), s(30));
        // Without a start period the start interval never applies.
        let check = Check::of(&config(
            &json!({"Test": ["CMD", "true"], "Interval": 30 * SEC, "StartInterval": SEC}),
        ))
        .expect("probe");
        assert_eq!(check.next_interval(s(0), Some(Status::Starting)), s(30));
    }

    fn result(exit_code: i64, output: &str) -> ProbeResult {
        ProbeResult {
            start: SystemTime::UNIX_EPOCH,
            end: SystemTime::UNIX_EPOCH,
            exit_code,
            output: output.to_owned(),
        }
    }

    #[test]
    fn transitions() {
        let mut health = Health::starting(None);
        // Failures within the start period do not count.
        assert_eq!(health.record(result(1, "no"), 2, true), None);
        assert_eq!(
            (health.status, health.failing_streak),
            (Status::Starting, 0)
        );
        // After it, they do; two make it unhealthy.
        assert_eq!(health.record(result(1, "no"), 2, false), None);
        assert_eq!(health.failing_streak, 1);
        assert_eq!(
            health.record(result(-1, "timeout"), 2, false),
            Some(Status::Unhealthy)
        );
        assert_eq!(health.failing_streak, 2);
        assert_eq!(health.record(result(1, "no"), 2, false), None);
        assert_eq!(health.failing_streak, 3);
        // One success: healthy, streak reset.
        assert_eq!(
            health.record(result(0, "ok"), 2, false),
            Some(Status::Healthy)
        );
        assert_eq!(health.failing_streak, 0);
        // A healthy container counts failures even within the start period.
        assert_eq!(health.record(result(2, "no"), 2, true), None);
        assert_eq!(health.failing_streak, 1);
        assert_eq!(
            health.record(result(2, "no"), 2, true),
            Some(Status::Unhealthy)
        );
        // Only the last five results are kept.
        assert_eq!(health.log.len(), 5);
        assert_eq!(health.log[0].output, "timeout");
        assert_eq!(health.log[4].exit_code, 2);

        // A restart: starting, streak reset, results kept.
        health.stopped();
        assert_eq!(health.status, Status::Unhealthy);
        let restarted = Health::starting(Some(health));
        assert_eq!(
            (restarted.status, restarted.failing_streak),
            (Status::Starting, 0)
        );
        assert_eq!(restarted.log.len(), 5);
    }

    #[test]
    fn inspect_and_ps_views() {
        let mut health = Health::starting(None);
        assert_eq!(health.display(), "health: starting");
        assert_eq!(
            health.api(),
            json!({"Status": "starting", "FailingStreak": 0, "Log": []})
        );
        health.record(
            ProbeResult {
                start: SystemTime::UNIX_EPOCH + Duration::from_nanos(1_500),
                end: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
                exit_code: 0,
                output: "OK\n".to_owned(),
            },
            3,
            false,
        );
        assert_eq!(health.display(), "healthy");
        assert_eq!(health.api()["Log"][0]["ExitCode"], 0);
        assert_eq!(health.api()["Log"][0]["Output"], "OK\n");
        assert_eq!(
            health.api()["Log"][0]["Start"],
            rfc3339_nanos(health.log[0].start)
        );
        assert_eq!(filter_value(Some(&health)), "healthy");
        assert_eq!(filter_value(None), "none");
        health.stopped();
        assert_eq!(health.display(), "unhealthy");
        assert_eq!(
            invalid_filter("sick"),
            "invalid filter 'health=sick': invalid value for health (sick): must be one of none, starting, healthy, unhealthy"
        );
    }

    #[test]
    fn stored_round_trip() {
        let mut health = Health::starting(None);
        health.record(result(1, "bad"), 1, false);
        let stored = StoredHealth::of(&health, |_| 42);
        let text = serde_json::to_string(&stored).expect("encode");
        let back: StoredHealth = serde_json::from_str(&text).expect("decode");
        let restored = back.health(|_| SystemTime::UNIX_EPOCH);
        assert_eq!(restored, health);
        let unknown: StoredHealth = serde_json::from_str(r#"{"Status": "dizzy"}"#).expect("decode");
        assert_eq!(
            unknown.health(|_| SystemTime::UNIX_EPOCH).status,
            Status::Unhealthy
        );
    }

    #[test]
    fn output_is_limited() {
        let mut buffer = LimitedBuffer::default();
        buffer.push(b"logs ");
        buffer.push(b"logs\n");
        assert_eq!(buffer.text(), "logs logs\n");

        let mut buffer = LimitedBuffer::default();
        buffer.push(&[b'a'; 4000]);
        buffer.push(&[b'b'; 200]);
        buffer.push(b"c");
        let text = buffer.text();
        assert_eq!(text.len(), MAX_OUTPUT_LEN + 3);
        assert!(text.ends_with("bbb..."));
        assert_eq!(text.matches('b').count(), 96);

        let mut exact = LimitedBuffer::default();
        exact.push(&[b'x'; MAX_OUTPUT_LEN]);
        assert!(!exact.text().ends_with("..."));
        exact.push(b"");
        assert!(!exact.text().ends_with("..."));

        let mut invalid = LimitedBuffer::default();
        invalid.push(&[0xff, b'o', b'k']);
        assert_eq!(invalid.text(), "\u{fffd}ok");
    }

    #[test]
    fn serializes_without_zero_fields() {
        let check = HealthConfig {
            test: vec!["CMD".to_owned(), "true".to_owned()],
            interval: SEC,
            ..HealthConfig::default()
        };
        assert_eq!(
            serde_json::to_value(&check).expect("encode"),
            json!({"Test": ["CMD", "true"], "Interval": SEC})
        );
    }
}
