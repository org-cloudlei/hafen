//! The host config checks `POST /containers/create` runs before anything is created, with
//! Moby's messages: `runconfig`'s `validateResources`, `validateHostConfig`
//! (`daemon/container.go`) and `verifyPlatformContainerSettings` with
//! `verifyPlatformContainerResources` (`daemon/daemon_unix.go`), in that order.
//!
//! Hafen accepts several of these settings without acting on them yet (IPC, PID and UTS modes);
//! the checks still reject what Moby rejects, so clients see the same errors.

use serde_json::Value;

use super::config::{Config, HostConfig};
use super::spec;

/// Moby's `linuxMinMemory`: 6 MiB.
const MIN_MEMORY: i64 = 6 * 1024 * 1024;

/// Moby's default `/dev/shm` size (`config.DefaultShmSize`), set when the client sends none.
pub(super) const DEFAULT_SHM_SIZE: i64 = 64 * 1024 * 1024;

fn int(host: &HostConfig, field: &str) -> Option<i64> {
    host.extra.get(field).and_then(Value::as_i64)
}

fn text<'a>(host: &'a HostConfig, field: &str) -> &'a str {
    host.extra
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// `container:<name>`: the name, possibly empty; `None` for another mode.
fn container_mode(mode: &str) -> Option<&str> {
    mode.strip_prefix("container:")
}

fn valid_ipc_mode(mode: &str) -> bool {
    matches!(mode, "" | "none" | "private" | "host" | "shareable") || container_mode(mode).is_some()
}

fn valid_pid_mode(mode: &str) -> bool {
    matches!(mode, "" | "host") || container_mode(mode).is_some_and(|name| !name.is_empty())
}

fn non_empty_list(host: &HostConfig, field: &str) -> bool {
    host.extra
        .get(field)
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
}

/// The links of `--link` (`name[:alias]`).
pub(super) fn links(host: &HostConfig) -> Vec<&str> {
    host.extra
        .get("Links")
        .and_then(Value::as_array)
        .map_or_default(|links| links.iter().filter_map(Value::as_str).collect())
}

/// `opts.ParseLink`: the container a link names (without a leading `/`).
pub(super) fn link_target(link: &str) -> Result<&str, String> {
    let bad = || format!("bad format for links: {link}");
    let mut parts = link.split(':');
    let name = parts.next().unwrap_or_default();
    let alias = parts.next();
    if name.is_empty() || parts.next().is_some() || alias.is_some_and(str::is_empty) {
        return Err(bad());
    }
    Ok(name.strip_prefix('/').unwrap_or(name))
}

/// `runconfig.validateNetMode` with `validateNetContainerMode`: what conflicts with sharing
/// another container's network namespace, the host's UTS namespace or the host network.
fn network_mode(config: &Config, host: &HostConfig) -> Result<(), String> {
    let mode = host.network_mode.as_str();
    if mode == "container" || mode.starts_with("container:") {
        let conflict = |what: &str| Err(format!("conflicting options: {what}"));
        if mode.strip_prefix("container:").is_none_or(str::is_empty) {
            return Err(
                "invalid network mode: invalid container format container:<name|id>".to_owned(),
            );
        }
        if !config.hostname.is_empty() {
            return conflict("hostname and the network mode");
        }
        if non_empty_list(host, "Links") {
            return conflict(
                "container type network can't be used with links. This would result in \
                 undefined behavior",
            );
        }
        if non_empty_list(host, "Dns") {
            return conflict("dns and the network mode");
        }
        if non_empty_list(host, "ExtraHosts") {
            return conflict("custom host-to-IP mapping and the network mode");
        }
        if !host.port_bindings.is_empty() || host.publish_all_ports {
            return conflict("port publishing and the container type network mode");
        }
        if !config.exposed_ports.is_empty() {
            return conflict("port exposing and the container type network mode");
        }
    }
    if text(host, "UTSMode") == "host" && !config.hostname.is_empty() {
        return Err("conflicting options: hostname and the UTS mode".to_owned());
    }
    if mode == "host" && non_empty_list(host, "Links") {
        return Err(
            "conflicting options: host type networking can't be used with links. This would \
             result in undefined behavior"
                .to_owned(),
        );
    }
    Ok(())
}

/// `strconv.ParseUint(text, 10, 16)` succeeds.
fn is_port(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) && text.parse::<u16>().is_ok()
}

/// `nat.ParsePortRangeToInt`: empty, a port, or `start-end` with `start <= end`.
fn is_port_range(text: &str) -> bool {
    if text.is_empty() {
        return true;
    }
    match text.split_once('-') {
        None => is_port(text),
        Some((start, rest)) => {
            let end = rest.split('-').next().unwrap_or(rest);
            is_port(start) && is_port(end) && start.parse::<u16>().ok() <= end.parse::<u16>().ok()
        }
    }
}

/// `nat.SplitProtoPort`'s port.
fn port_of(raw: &str) -> &str {
    raw.split('/').next().unwrap_or(raw)
}

/// Moby's `validatePortBindings`: container ports are single ports, host ports ports or ranges.
fn port_bindings(host: &HostConfig) -> Result<(), String> {
    let invalid = |text: &str| Err(format!("invalid port specification: {text:?}"));
    for (port, bindings) in &host.port_bindings {
        let container_port = port_of(port);
        if !container_port.is_empty() && !is_port(container_port) {
            return invalid(container_port);
        }
        for binding in bindings.as_array().into_iter().flatten() {
            let host_port = binding["HostPort"].as_str().unwrap_or_default();
            if !is_port_range(port_of(host_port)) {
                return invalid(host_port);
            }
        }
    }
    Ok(())
}

/// Checks `config` and `host` as Moby does at create, before the image is looked up; the error
/// is the message for a `400`.
pub(super) fn create(config: &Config, host: &HostConfig) -> Result<(), String> {
    network_mode(config, host)?;
    host_config(host)
}

/// Checks `host` as Moby does at create; the error is the message for a `400`.
fn host_config(host: &HostConfig) -> Result<(), String> {
    // `runconfig.validateResources`.
    if host.cpu_shares < 0 {
        return Err(format!(
            "invalid CPU shares ({}): value must be a positive integer",
            host.cpu_shares
        ));
    }
    // `validateHostConfig`.
    port_bindings(host)?;
    if let Some(Value::Object(annotations)) = host.extra.get("Annotations")
        && annotations.contains_key("")
    {
        return Err(
            "invalid Annotations: the empty string is not permitted as an annotation key"
                .to_owned(),
        );
    }
    resources(host)?;
    // `verifyPlatformContainerSettings`.
    let ipc = text(host, "IpcMode");
    if !valid_ipc_mode(ipc) {
        return Err(format!("invalid IPC mode: {ipc}"));
    }
    let pid = text(host, "PidMode");
    if !valid_pid_mode(pid) {
        return Err(format!("invalid PID mode: {pid}"));
    }
    if host.shm_size < 0 {
        return Err("SHM size can not be less than 0".to_owned());
    }
    let uts = text(host, "UTSMode");
    if !matches!(uts, "" | "host") {
        return Err(format!("invalid UTS mode: {uts}"));
    }
    if let Some(adj) = int(host, "OomScoreAdj")
        && !(-1000..=1000).contains(&adj)
    {
        return Err(format!(
            "Invalid value {adj}, range for oom score adj is [-1000, 1000]"
        ));
    }
    let cgroupns = text(host, "CgroupnsMode");
    if !matches!(cgroupns, "" | "private" | "host") {
        return Err(format!("invalid cgroup namespace mode: {cgroupns}"));
    }
    // `validateCapabilities`.
    for (field, caps) in [("CapAdd", &host.cap_add), ("CapDrop", &host.cap_drop)] {
        capabilities(caps).map_err(|error| format!("invalid {field}: {error}"))?;
    }
    Ok(())
}

/// Moby's `caps.NormalizeLegacyCapabilities`: `ALL` or a known capability, with or without
/// `CAP_`, in any case.
fn capabilities(caps: &[String]) -> Result<(), String> {
    for cap in caps {
        let upper = cap.to_ascii_uppercase();
        if upper == "ALL" {
            continue;
        }
        let name = if upper.starts_with("CAP_") {
            upper
        } else {
            format!("CAP_{upper}")
        };
        if !spec::ALL_CAPABILITIES.contains(&name.as_str()) {
            return Err(format!("unknown capability: {name:?}"));
        }
    }
    Ok(())
}

/// Fills in the defaults Moby's `adaptContainerSettings` sets, which inspect shows: a 64 MiB
/// `/dev/shm`, a private IPC namespace and, with cgroup v2 in the guest, a private cgroup
/// namespace.
pub(super) fn adapt(host: &mut HostConfig) {
    if host.shm_size == 0 {
        host.shm_size = DEFAULT_SHM_SIZE;
    }
    for field in ["IpcMode", "CgroupnsMode"] {
        if text(host, field).is_empty() {
            host.extra
                .insert(field.to_owned(), Value::String("private".to_owned()));
        }
    }
    // Moby's `createContainerOSSpecificSettings`: unset paths get the defaults, except for
    // `--privileged`; an empty list stays empty.
    if !host.privileged {
        for (field, defaults) in [
            ("MaskedPaths", spec::MASKED_PATHS),
            ("ReadonlyPaths", spec::READONLY_PATHS),
        ] {
            if host.extra.get(field).is_none_or(Value::is_null) {
                host.extra.insert(field.to_owned(), defaults.into());
            }
        }
    }
}

/// `verifyPlatformContainerResources`, for the limits the guest kernel supports (memory with
/// swap, CPU CFS, cpusets): the checks that do not depend on the host's CPUs or memory nodes.
fn resources(host: &HostConfig) -> Result<(), String> {
    if host.memory != 0 && host.memory < MIN_MEMORY {
        return Err("Minimum memory limit allowed is 6MB".to_owned());
    }
    if host.memory > 0 && host.memory_swap > 0 && host.memory_swap < host.memory {
        return Err(
            "Minimum memoryswap limit should be larger than memory limit, see usage".to_owned(),
        );
    }
    if host.memory == 0 && host.memory_swap > 0 {
        return Err(
            "You should always set the Memory limit when using Memoryswap limit, see usage"
                .to_owned(),
        );
    }
    if let Some(swappiness) = int(host, "MemorySwappiness")
        && !(0..=100).contains(&swappiness)
        // `-1` is what clients send for "unset" (Moby's `fixMemorySwappiness`).
        && swappiness != -1
    {
        return Err(format!(
            "Invalid value: {swappiness}, valid memory swappiness range is 0-100"
        ));
    }
    if host.memory_reservation > 0 && host.memory_reservation < MIN_MEMORY {
        return Err("Minimum memory reservation allowed is 6MB".to_owned());
    }
    if host.memory > 0 && host.memory_reservation > 0 && host.memory < host.memory_reservation {
        return Err(
            "Minimum memory limit can not be less than memory reservation limit, see usage"
                .to_owned(),
        );
    }
    if host.nano_cpus > 0 && host.cpu_period > 0 {
        return Err("Conflicting options: Nano CPUs and CPU Period cannot both be set".to_owned());
    }
    if host.nano_cpus > 0 && host.cpu_quota > 0 {
        return Err("Conflicting options: Nano CPUs and CPU Quota cannot both be set".to_owned());
    }
    if host.cpu_period != 0 && !(1000..=1_000_000).contains(&host.cpu_period) {
        return Err(
            "CPU cfs period can not be less than 1ms (i.e. 1000) or larger than 1s (i.e. 1000000)"
                .to_owned(),
        );
    }
    if host.cpu_quota > 0 && host.cpu_quota < 1000 {
        return Err("CPU cfs quota can not be less than 1ms (i.e. 1000)".to_owned());
    }
    for (value, what) in [
        (&host.cpuset_cpus, "cpuset cpus"),
        (&host.cpuset_mems, "cpuset mems"),
    ] {
        if !is_uint_list(value) {
            return Err(format!(
                "Invalid value {value} for {what}: invalid format: {value}"
            ));
        }
    }
    if let Some(weight) = int(host, "BlkioWeight")
        && weight > 0
        && !(10..=1000).contains(&weight)
    {
        return Err("Range of blkio weight is from 10 to 1000".to_owned());
    }
    // `runconfig.validateQoS`.
    if int(host, "IOMaximumBandwidth").is_some_and(|v| v != 0) {
        return Err(
            "invalid option: QoS maximum bandwidth configuration is not supported on linux"
                .to_owned(),
        );
    }
    if int(host, "IOMaximumIOps").is_some_and(|v| v != 0) {
        return Err(
            "invalid option: QoS maximum IOPs configuration is not supported on linux".to_owned(),
        );
    }
    Ok(())
}

/// Whether `value` is a list of CPUs or memory nodes as Moby's `sysinfo.parseUintList` reads
/// it: comma-separated numbers and ascending ranges (`0-2,7`); empty means "not set". Whether
/// the guest has those CPUs is the kernel's to say when the container starts.
fn is_uint_list(value: &str) -> bool {
    // Go's `strconv.Atoi` for what can occur here: digits with an optional `+`.
    fn atoi(text: &str) -> Option<i64> {
        let digits = text.strip_prefix('+').unwrap_or(text);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok()
    }
    value.is_empty()
        || value.split(',').all(|part| match part.split_once('-') {
            None => atoi(part).is_some(),
            Some((low, high)) => {
                matches!((atoi(low), atoi(high)), (Some(low), Some(high)) if low <= high)
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_malformed_cpusets_like_moby() {
        // Moby's `TestPostContainersCreateWithWrongCpusetValues`.
        assert_eq!(
            check(json!({"CpusetCpus": "1-42,,"})),
            Err("Invalid value 1-42,, for cpuset cpus: invalid format: 1-42,,".to_owned())
        );
        assert_eq!(
            check(json!({"CpusetMems": "42-3,1--"})),
            Err("Invalid value 42-3,1-- for cpuset mems: invalid format: 42-3,1--".to_owned())
        );
        // `parseUintList`'s own examples, and what else `strconv.Atoi` takes or refuses.
        for valid in [
            "",
            "7",
            "1-6",
            "0,3-4,7,8-10",
            "0-0,0,1-7",
            "03,1-3",
            "3,2,1",
            "+1",
        ] {
            assert!(is_uint_list(valid), "{valid:?}");
        }
        for invalid in [
            ",", "1,", "a", "1-", "-1", "3-1", "1 ,2", "1-2-3", "0x1", "１",
        ] {
            assert!(!is_uint_list(invalid), "{invalid:?}");
        }
        assert_eq!(
            check(json!({"CpusetCpus": "0-1", "CpusetMems": "0"})),
            Ok(())
        );
    }

    fn host(json: Value) -> HostConfig {
        serde_json::from_value(json).expect("host config")
    }

    fn check(json: Value) -> Result<(), String> {
        host_config(&host(json))
    }

    #[test]
    fn rejects_what_create_invalid_host_config_expects() {
        // Moby's `TestCreateInvalidHostConfig`.
        let cases = [
            (json!({"IpcMode": "invalid"}), "invalid IPC mode: invalid"),
            (json!({"PidMode": "invalid"}), "invalid PID mode: invalid"),
            (
                json!({"PidMode": "container"}),
                "invalid PID mode: container",
            ),
            (
                json!({"PidMode": "container:"}),
                "invalid PID mode: container:",
            ),
            (json!({"UTSMode": "invalid"}), "invalid UTS mode: invalid"),
            (
                json!({"Annotations": {"": "a"}}),
                "invalid Annotations: the empty string is not permitted as an annotation key",
            ),
            (
                json!({"CpuShares": -1}),
                "invalid CPU shares (-1): value must be a positive integer",
            ),
            (json!({"ShmSize": -1}), "SHM size can not be less than 0"),
            (
                json!({"OomScoreAdj": 1001}),
                "Invalid value 1001, range for oom score adj is [-1000, 1000]",
            ),
            (
                json!({"OomScoreAdj": -1001}),
                "Invalid value -1001, range for oom score adj is [-1000, 1000]",
            ),
            (
                json!({"CgroupnsMode": "x"}),
                "invalid cgroup namespace mode: x",
            ),
        ];
        for (json, message) in cases {
            assert_eq!(check(json.clone()), Err(message.to_owned()), "{json}");
        }
    }

    #[test]
    fn rejects_bad_port_bindings_like_moby() {
        let bindings = |key: &str, host_port: &str| {
            check(json!({"PortBindings": {key: [{"HostIp": "", "HostPort": host_port}]}}))
        };
        assert_eq!(
            bindings("8080/tcp", "aa80"),
            Err("invalid port specification: \"aa80\"".to_owned())
        );
        assert_eq!(
            bindings("19039;1230", ""),
            Err("invalid port specification: \"19039;1230\"".to_owned())
        );
        assert_eq!(
            bindings("80/tcp", "8081-8080"),
            Err("invalid port specification: \"8081-8080\"".to_owned())
        );
        for (key, host_port) in [
            ("80/tcp", ""),
            ("80/tcp", "8080"),
            ("80/udp", "8000-8010"),
            ("80", "65535"),
        ] {
            assert_eq!(bindings(key, host_port), Ok(()), "{key} {host_port}");
        }
        assert_eq!(check(json!({"PortBindings": {"80/tcp": [{}]}})), Ok(()));
    }

    #[test]
    fn network_mode_conflicts_like_moby() {
        let config = |json: Value| -> Config { serde_json::from_value(json).expect("config") };
        let mode =
            |config_json: Value, host_json: Value| create(&config(config_json), &host(host_json));
        let shared = |extra: Value| {
            let mut host = json!({"NetworkMode": "container:web"});
            if let (Some(host), Some(extra)) = (host.as_object_mut(), extra.as_object()) {
                host.extend(extra.clone());
            }
            host
        };
        let conflict = |what: &str| Err(format!("conflicting options: {what}"));
        assert_eq!(
            mode(json!({}), json!({"NetworkMode": "container:"})),
            Err("invalid network mode: invalid container format container:<name|id>".to_owned())
        );
        assert_eq!(
            mode(json!({"Hostname": "h"}), shared(json!({}))),
            conflict("hostname and the network mode")
        );
        assert_eq!(
            mode(json!({}), shared(json!({"Dns": ["1.1.1.1"]}))),
            conflict("dns and the network mode")
        );
        assert_eq!(
            mode(json!({}), shared(json!({"ExtraHosts": ["a:1.2.3.4"]}))),
            conflict("custom host-to-IP mapping and the network mode")
        );
        assert_eq!(
            mode(json!({}), shared(json!({"PublishAllPorts": true}))),
            conflict("port publishing and the container type network mode")
        );
        assert_eq!(
            mode(json!({"ExposedPorts": {"80/tcp": {}}}), shared(json!({}))),
            conflict("port exposing and the container type network mode")
        );
        assert!(
            mode(json!({}), shared(json!({"Links": ["a:b"]})))
                .expect_err("links")
                .starts_with(
                    "conflicting options: container type network can't be used with links"
                )
        );
        assert!(
            mode(json!({}), json!({"NetworkMode": "host", "Links": ["a"]}))
                .expect_err("links")
                .starts_with("conflicting options: host type networking can't be used with links")
        );
        assert_eq!(
            mode(json!({"Hostname": "h"}), json!({"UTSMode": "host"})),
            conflict("hostname and the UTS mode")
        );
        assert_eq!(mode(json!({}), shared(json!({}))), Ok(()));
        assert_eq!(mode(json!({"Hostname": "h"}), json!({})), Ok(()));
    }

    #[test]
    fn links_parse_like_moby() {
        assert_eq!(link_target("db"), Ok("db"));
        assert_eq!(link_target("/db:alias"), Ok("db"));
        assert_eq!(
            link_target("db:"),
            Err("bad format for links: db:".to_owned())
        );
        assert_eq!(
            link_target(":a"),
            Err("bad format for links: :a".to_owned())
        );
        assert_eq!(
            link_target("a:b:c"),
            Err("bad format for links: a:b:c".to_owned())
        );
    }

    #[test]
    fn accepts_valid_modes() {
        for json in [
            json!({}),
            json!({"IpcMode": "shareable", "PidMode": "host", "UTSMode": "host"}),
            json!({"IpcMode": "container:", "PidMode": "container:web"}),
            json!({"IpcMode": "none", "CgroupnsMode": "private", "OomScoreAdj": -1000}),
            json!({"Annotations": {"a": "b"}, "CpuShares": 0, "ShmSize": 0}),
            json!({"MemorySwappiness": -1, "BlkioWeight": 0}),
        ] {
            assert_eq!(check(json.clone()), Ok(()), "{json}");
        }
    }

    #[test]
    fn capabilities_must_be_known() {
        // Moby's TestRunCapDropInvalid.
        assert_eq!(
            host_config(&host(json!({"CapDrop": ["CHPASS"]}))),
            Err(r#"invalid CapDrop: unknown capability: "CAP_CHPASS""#.to_owned())
        );
        assert_eq!(
            host_config(&host(
                json!({"CapAdd": ["net_admin", "CAP_SYS_ADMIN", "all", "nope"]})
            )),
            Err(r#"invalid CapAdd: unknown capability: "CAP_NOPE""#.to_owned())
        );
        assert_eq!(
            host_config(&host(
                json!({"CapAdd": ["net_admin", "ALL"], "CapDrop": ["chown"]})
            )),
            Ok(())
        );
    }

    #[test]
    fn adapts_defaults_like_moby() {
        let mut defaults = host(json!({}));
        adapt(&mut defaults);
        assert_eq!(defaults.shm_size, 64 << 20);
        assert_eq!(defaults.extra["IpcMode"], "private");
        assert_eq!(defaults.extra["CgroupnsMode"], "private");
        assert_eq!(defaults.extra["MaskedPaths"], json!(spec::MASKED_PATHS));
        assert_eq!(defaults.extra["ReadonlyPaths"], json!(spec::READONLY_PATHS));
        let mut privileged = host(json!({"Privileged": true}));
        adapt(&mut privileged);
        assert_eq!(privileged.extra.get("MaskedPaths"), None);
        let mut empty = host(json!({"MaskedPaths": [], "ReadonlyPaths": ["/proc/bus"]}));
        adapt(&mut empty);
        assert_eq!(empty.extra["MaskedPaths"], json!([]));
        assert_eq!(empty.extra["ReadonlyPaths"], json!(["/proc/bus"]));
        let mut set = host(json!({"ShmSize": 1 << 20, "IpcMode": "host", "CgroupnsMode": "host"}));
        adapt(&mut set);
        assert_eq!(set.shm_size, 1 << 20);
        assert_eq!(set.extra["IpcMode"], "host");
        assert_eq!(set.extra["CgroupnsMode"], "host");
    }

    #[test]
    fn checks_resources_like_moby() {
        let cases = [
            (json!({"Memory": 1}), "Minimum memory limit allowed is 6MB"),
            (json!({"Memory": -1}), "Minimum memory limit allowed is 6MB"),
            (
                json!({"Memory": 8 << 20, "MemorySwap": 7 << 20}),
                "Minimum memoryswap limit should be larger than memory limit, see usage",
            ),
            (
                json!({"MemorySwap": 8 << 20}),
                "You should always set the Memory limit when using Memoryswap limit, see usage",
            ),
            (
                json!({"MemorySwappiness": 101}),
                "Invalid value: 101, valid memory swappiness range is 0-100",
            ),
            (
                json!({"MemoryReservation": 1024}),
                "Minimum memory reservation allowed is 6MB",
            ),
            (
                json!({"Memory": 8 << 20, "MemoryReservation": 9 << 20}),
                "Minimum memory limit can not be less than memory reservation limit, see usage",
            ),
            (
                json!({"NanoCpus": 1_000_000_000, "CpuPeriod": 100_000}),
                "Conflicting options: Nano CPUs and CPU Period cannot both be set",
            ),
            (
                json!({"NanoCpus": 1_000_000_000, "CpuQuota": 100_000}),
                "Conflicting options: Nano CPUs and CPU Quota cannot both be set",
            ),
            (
                json!({"CpuPeriod": 999}),
                "CPU cfs period can not be less than 1ms (i.e. 1000) or larger than 1s (i.e. 1000000)",
            ),
            (
                json!({"CpuQuota": 999}),
                "CPU cfs quota can not be less than 1ms (i.e. 1000)",
            ),
            (
                json!({"BlkioWeight": 5}),
                "Range of blkio weight is from 10 to 1000",
            ),
            (
                json!({"IOMaximumBandwidth": 1}),
                "invalid option: QoS maximum bandwidth configuration is not supported on linux",
            ),
            (
                json!({"IOMaximumIOps": 1}),
                "invalid option: QoS maximum IOPs configuration is not supported on linux",
            ),
        ];
        for (json, message) in cases {
            assert_eq!(check(json.clone()), Err(message.to_owned()), "{json}");
        }
        assert_eq!(
            check(json!({"Memory": 8 << 20, "MemorySwap": -1, "MemoryReservation": 6 << 20})),
            Ok(())
        );
    }
}
