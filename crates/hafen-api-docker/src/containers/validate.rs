//! The host config checks `POST /containers/create` runs before anything is created, with
//! Moby's messages: `runconfig`'s `validateResources`, `validateHostConfig`
//! (`daemon/container.go`) and `verifyPlatformContainerSettings` with
//! `verifyPlatformContainerResources` (`daemon/daemon_unix.go`), in that order.
//!
//! Hafen accepts several of these settings without acting on them yet (IPC, PID and UTS modes);
//! the checks still reject what Moby rejects, so clients see the same errors.

use serde_json::Value;

use super::config::HostConfig;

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

/// Checks `host` as Moby does at create; the error is the message for a `400`.
pub(super) fn host_config(host: &HostConfig) -> Result<(), String> {
    // `runconfig.validateResources`.
    if host.cpu_shares < 0 {
        return Err(format!(
            "invalid CPU shares ({}): value must be a positive integer",
            host.cpu_shares
        ));
    }
    // `validateHostConfig`.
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
    fn adapts_defaults_like_moby() {
        let mut defaults = host(json!({}));
        adapt(&mut defaults);
        assert_eq!(defaults.shm_size, 64 << 20);
        assert_eq!(defaults.extra["IpcMode"], "private");
        assert_eq!(defaults.extra["CgroupnsMode"], "private");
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
