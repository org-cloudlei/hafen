//! JSON of `GET /containers/{id}/json` (`container.InspectResponse`) and `GET /containers/json`
//! (`container.Summary`), with Moby's field names, zero values and status texts.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::network::{self, NetState};
use super::{Error, Record, State, Status, health};
use crate::networks::driver::SandboxPaths;
use crate::query::Filters;
use crate::time::{GO_ZERO_TIME, rfc3339_nanos};
use crate::version::ApiVersion;

/// The storage driver containers report (containerd's snapshotter).
const DRIVER: &str = "overlayfs";

fn time_or_zero(time: Option<SystemTime>) -> String {
    time.map_or_else(|| GO_ZERO_TIME.to_owned(), rfc3339_nanos)
}

/// `State.Status` (Moby's `StateString`): a paused container is `paused`, not `running`.
fn status(state: &State) -> &'static str {
    if state.paused {
        "paused"
    } else {
        state.status.as_str()
    }
}

/// The `Status` text of `docker ps` (Moby's `State.String`).
pub(super) fn status_text(state: &State, now: SystemTime) -> String {
    let since = |time: Option<SystemTime>| {
        human_duration(
            time.and_then(|t| now.duration_since(t).ok())
                .unwrap_or_default(),
        )
    };
    match state.status {
        Status::Running if state.paused => format!("Up {} (Paused)", since(state.started_at)),
        Status::Running => match &state.health {
            Some(health) => format!("Up {} ({})", since(state.started_at), health.display()),
            None => format!("Up {}", since(state.started_at)),
        },
        Status::Restarting => format!(
            "Restarting ({}) {} ago",
            state.exit_code,
            since(state.finished_at)
        ),
        Status::Removing => "Removal In Progress".to_owned(),
        Status::Dead => "Dead".to_owned(),
        Status::Created => "Created".to_owned(),
        Status::Exited if state.started_at.is_none() => "Created".to_owned(),
        Status::Exited => format!(
            "Exited ({}) {} ago",
            state.exit_code,
            since(state.finished_at)
        ),
    }
}

/// `units.HumanDuration` of Docker's `go-units`.
pub(super) fn human_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let minutes = seconds / 60;
    // Hours are rounded, as Go's `d.Round(time.Hour)`.
    let hours = (seconds + 1800) / 3600;
    if seconds < 1 {
        "Less than a second".to_owned()
    } else if seconds == 1 {
        "1 second".to_owned()
    } else if seconds < 60 {
        format!("{seconds} seconds")
    } else if minutes == 1 {
        "About a minute".to_owned()
    } else if minutes < 60 {
        format!("{minutes} minutes")
    } else if hours == 1 {
        "About an hour".to_owned()
    } else if hours < 48 {
        format!("{hours} hours")
    } else if hours < 24 * 7 * 2 {
        format!("{} days", hours / 24)
    } else if hours < 24 * 30 * 2 {
        format!("{} weeks", hours / 24 / 7)
    } else if hours < 24 * 365 * 2 {
        format!("{} months", hours / 24 / 30)
    } else {
        format!("{} years", seconds / 3600 / 24 / 365)
    }
}

/// `GET /containers/{id}/json`.
pub(super) fn inspect(
    record: &Record,
    state: &State,
    net: &NetState,
    paths: Option<&SandboxPaths>,
    exec_ids: &[String],
    size: bool,
    _now: SystemTime,
) -> Value {
    let path = |f: fn(&SandboxPaths) -> &String| paths.map_or_else(String::new, |p| f(p).clone());
    let log_path = record
        .log_path
        .as_ref()
        .map_or_else(String::new, |path| path.to_string_lossy().into_owned());
    let exec_ids = (!exec_ids.is_empty()).then_some(exec_ids);
    let mut body = json!({
        "Id": record.id,
        "Created": rfc3339_nanos(record.created),
        "Path": record.command.path,
        "Args": record.command.args,
        "State": {
            "Status": status(state),
            "Running": state.active(),
            "Paused": state.paused,
            "Restarting": state.status == Status::Restarting,
            "OOMKilled": state.oom_killed,
            "Dead": state.status == Status::Dead,
            "Pid": state.pid,
            "ExitCode": state.exit_code,
            "Error": state.error,
            "StartedAt": time_or_zero(state.started_at),
            "FinishedAt": time_or_zero(state.finished_at),
        },
        "Image": record.image_id,
        "ResolvConfPath": path(|p| &p.resolv_conf),
        "HostnamePath": path(|p| &p.hostname),
        "HostsPath": path(|p| &p.hosts),
        "LogPath": log_path,
        "Name": record.name.get(),
        "RestartCount": state.restart_count,
        "Driver": DRIVER,
        "Platform": crate::OS_TYPE,
        "MountLabel": "",
        "ProcessLabel": "",
        "AppArmorProfile": "",
        "ExecIDs": exec_ids,
        "HostConfig": record.host_config,
        "GraphDriver": {"Data": null, "Name": DRIVER},
        "Mounts": mounts(record),
        "Config": record.config,
        "NetworkSettings": network::settings(record, net, paths, state.running()),
    });
    if let Some(health) = &state.health {
        body["State"]["Health"] = health.api();
    }
    // `docker update` may have changed it since the container was created.
    body["HostConfig"]["RestartPolicy"] = json!(state.restart_policy);
    if size {
        // Not measured yet; reported as empty.
        body["SizeRw"] = json!(0);
        body["SizeRootFs"] = json!(0);
    }
    body
}

/// Options of `GET /containers/json`.
#[derive(Debug, Clone)]
pub(super) struct ListOptions {
    pub all: bool,
    pub limit: i64,
    pub size: bool,
    pub filters: Filters,
    /// ID of the `before` container.
    pub before: Option<String>,
    /// ID of the `since` container.
    pub since: Option<String>,
    /// The request's API version (shapes the entries).
    pub version: ApiVersion,
}

/// The first API version whose list entries carry `HostConfig.Annotations` (Moby clears them
/// for older requests).
const LIST_ANNOTATIONS_SINCE: ApiVersion = ApiVersion::new(1, 46);

const FILTERS: &[&str] = &[
    "ancestor", "before", "exited", "health", "id", "is-task", "label", "name", "since", "status",
    "volume",
];

/// Filters Moby knows but Hafen cannot answer yet (networks, ports).
const UNSUPPORTED_FILTERS: &[&str] = &["expose", "isolation", "network", "publish"];

const STATUSES: &[&str] = &[
    "created",
    "restarting",
    "running",
    "removing",
    "paused",
    "exited",
    "dead",
];

/// `GET /containers/json` over `containers` (newest first), as Moby's `reduceContainers`.
pub(super) fn list(
    containers: &[(Record, State, NetState)],
    mut options: ListOptions,
    now: SystemTime,
) -> Result<Vec<Value>, Error> {
    let filters = &options.filters;
    if let Some(key) = filters.unknown_key(FILTERS) {
        return Err(Error::InvalidParameter(
            if UNSUPPORTED_FILTERS.contains(&key) {
                format!("filter '{key}' is not supported by Hafen yet")
            } else {
                format!("invalid filter '{key}'")
            },
        ));
    }
    for value in filters.values("status") {
        if !STATUSES.contains(&value.as_str()) {
            return Err(Error::InvalidParameter(format!(
                "invalid filter 'status={value}'"
            )));
        }
    }
    if filters.contains("status") {
        options.all = true;
    }
    let mut exited = Vec::new();
    for value in filters.values("exited") {
        exited.push(
            value
                .parse::<i64>()
                .map_err(|_| Error::InvalidParameter(format!("invalid filter 'exited={value}'")))?,
        );
    }
    for value in filters.values("health") {
        if !health::FILTER_VALUES.contains(&value.as_str()) {
            return Err(Error::InvalidParameter(health::invalid_filter(value)));
        }
    }
    for value in filters.values("is-task") {
        if value != "true" && value != "false" {
            return Err(Error::InvalidParameter(format!(
                "invalid filter 'is-task={value}'"
            )));
        }
    }

    let mut before = options.before.clone();
    let mut out = Vec::new();
    for (record, state, net) in containers {
        if let Some(id) = &before {
            if *id == record.id {
                before = None;
            }
            continue;
        }
        if options.since.as_deref() == Some(record.id.as_str()) {
            break;
        }
        if !state.active() && !options.all && options.limit <= 0 {
            continue;
        }
        if !matches_filters(record, state, filters, &exited) {
            continue;
        }
        out.push(summary(record, state, net, &options, now));
        if options.limit > 0 && out.len() >= usize::try_from(options.limit).unwrap_or(usize::MAX) {
            break;
        }
    }
    Ok(out)
}

fn matches_filters(record: &Record, state: &State, filters: &Filters, exited: &[i64]) -> bool {
    let any = |key: &str, test: &dyn Fn(&str) -> bool| {
        let values = filters.values(key);
        values.is_empty() || values.iter().any(|v| test(v))
    };
    let all = |key: &str, test: &dyn Fn(&str) -> bool| filters.values(key).iter().all(|v| test(v));

    any("id", &|v| pattern_matches(v, &record.id))
        && any("name", &|v| pattern_matches(v, &record.name.get()))
        && any("status", &|v| v == status(state))
        && all("label", &|v| label_matches(v, &record.config.labels))
        && any("ancestor", &|v| ancestor_matches(v, record))
        && any("health", &|v| {
            v == health::filter_value(state.health.as_ref())
        })
        && any("is-task", &|v| v == "false")
        && any("volume", &|v| {
            record
                .mounts
                .iter()
                .any(|m| m.shown && (m.name == v || m.destination == v))
        })
        && (exited.is_empty()
            || (state.status == Status::Exited
                && state.started_at.is_some()
                && exited.contains(&state.exit_code)))
}

/// Moby matches `id` and `name` filters as regular expressions; Hafen supports the anchors `^`
/// and `$` and otherwise matches substrings, which covers the patterns clients send.
fn pattern_matches(pattern: &str, value: &str) -> bool {
    let (anchored_start, rest) = pattern
        .strip_prefix('^')
        .map_or((false, pattern), |rest| (true, rest));
    let (anchored_end, needle) = rest
        .strip_suffix('$')
        .map_or((false, rest), |needle| (true, needle));
    match (anchored_start, anchored_end) {
        (true, true) => value == needle,
        (true, false) => value.starts_with(needle),
        (false, true) => value.ends_with(needle),
        (false, false) => value.contains(needle),
    }
}

/// `key`, `key=value` or `key!=value`.
fn label_matches(filter: &str, labels: &std::collections::BTreeMap<String, String>) -> bool {
    if let Some((key, value)) = filter.split_once("!=") {
        return labels.get(key).is_none_or(|v| v != value);
    }
    match filter.split_once('=') {
        Some((key, value)) => labels.get(key).is_some_and(|v| v == value),
        None => labels.contains_key(filter),
    }
}

fn ancestor_matches(filter: &str, record: &Record) -> bool {
    let image = &record.config.image;
    let with_latest = |r: &str| super::familiar_reference(r);
    image == filter
        || with_latest(image) == with_latest(filter)
        || record.image_id == filter
        || record.image_id.strip_prefix("sha256:").is_some_and(|hex| {
            filter.len() >= 4 && hex.starts_with(filter.trim_start_matches("sha256:"))
        })
}

/// `Mounts`: the container's mount points as Docker shows them, by destination.
fn mounts(record: &Record) -> Vec<Value> {
    let mut points: Vec<_> = record.mounts.iter().filter(|m| m.shown).collect();
    points.sort_by(|a, b| a.destination.cmp(&b.destination));
    points.iter().map(|m| m.api()).collect()
}

/// One entry of `GET /containers/json`.
fn summary(
    record: &Record,
    state: &State,
    net: &NetState,
    options: &ListOptions,
    now: SystemTime,
) -> Value {
    let (networks, ports) = network::summary(record, net, state.running());
    let created = record
        .created
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut body = json!({
        "Id": record.id,
        "Names": [record.name.get()],
        "Image": record.config.image,
        "ImageID": record.image_id,
        "Command": record.command.display(),
        "Created": created,
        "Ports": ports,
        "Labels": record.config.labels,
        "State": status(state),
        "Status": status_text(state, now),
        "HostConfig": {"NetworkMode": record.host_config.network_mode},
        "NetworkSettings": {"Networks": networks},
        "Mounts": mounts(record),
    });
    // `HostConfig.Annotations` is `omitempty` in Moby's summary and cleared below API 1.46.
    if options.version >= LIST_ANNOTATIONS_SINCE
        && let Some(annotations) = record.host_config.extra.get("Annotations")
        && annotations.as_object().is_some_and(|map| !map.is_empty())
    {
        body["HostConfig"]["Annotations"] = annotations.clone();
    }
    if options.size {
        body["SizeRw"] = json!(0);
        body["SizeRootFs"] = json!(0);
    }
    body
}

/// One container as `docker ps` shows it, typed for Hafen's own API (`hafen.v1.ContainerSummary`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// Full ID.
    pub id: String,
    /// Name without the leading `/`.
    pub name: String,
    /// The image as the container was created from it (`Config.Image`).
    pub image: String,
    /// Docker's state token: `created`, `running`, `restarting`, `exited`, ...
    pub state: String,
    /// Docker's status text: `Up 2 minutes`, `Exited (0) 5 seconds ago`, ...
    pub status: String,
    /// Published and exposed ports ([`crate::networks::ports::display`]).
    pub ports: Vec<String>,
}

/// The typed container list (`containers` newest first): running and restarting containers,
/// with `all` every container, as `GET /containers/json` without filters.
pub(super) fn summaries(
    containers: &[(Record, State, NetState)],
    all: bool,
    now: SystemTime,
) -> Vec<Summary> {
    containers
        .iter()
        .filter(|(_, state, _)| all || state.active())
        .map(|(record, state, net)| Summary {
            id: record.id.clone(),
            name: record.name.bare(),
            image: record.config.image.clone(),
            state: status(state).to_owned(),
            status: status_text(state, now),
            ports: network::display_ports(record, net, state.running()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_durations_like_go_units() {
        for (secs, text) in [
            (0, "Less than a second"),
            (1, "1 second"),
            (59, "59 seconds"),
            (60, "About a minute"),
            (119, "About a minute"),
            (120, "2 minutes"),
            (3599, "59 minutes"),
            (3600, "About an hour"),
            (5399, "About an hour"),
            (5400, "2 hours"),
            (47 * 3600, "47 hours"),
            (48 * 3600, "2 days"),
            (14 * 86_400, "2 weeks"),
            (60 * 86_400, "2 months"),
            (2 * 365 * 86_400, "2 years"),
        ] {
            assert_eq!(human_duration(Duration::from_secs(secs)), text, "{secs}");
        }
    }

    #[test]
    fn patterns() {
        assert!(pattern_matches("web", "/my-web-1"));
        assert!(pattern_matches("^/web$", "/web"));
        assert!(!pattern_matches("^/web$", "/web2"));
        assert!(pattern_matches("^/we", "/web2"));
        assert!(pattern_matches("b2$", "/web2"));
    }

    #[test]
    fn labels() {
        let labels = std::collections::BTreeMap::from([("a".to_owned(), "1".to_owned())]);
        assert!(label_matches("a", &labels));
        assert!(label_matches("a=1", &labels));
        assert!(!label_matches("a=2", &labels));
        assert!(label_matches("a!=2", &labels));
        assert!(!label_matches("a!=1", &labels));
        assert!(!label_matches("b", &labels));
        assert!(label_matches("b!=1", &labels));
    }
}
