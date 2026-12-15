//! The OCI runtime spec of a container, built from its Docker configuration with Moby's defaults
//! (`oci/defaults.go`, `daemon/oci_linux.go`).
//!
//! Not yet part of it: bind mounts and volumes (#41), `/etc/hosts`, `/etc/resolv.conf` and
//! network setup (#42; containers get an empty network namespace), Docker's default seccomp
//! profile and `--init`.

use serde_json::{Value, json};

use super::config::{Config, HostConfig};

/// Capabilities a container gets by default (Moby's `caps.DefaultCapabilities`).
pub const DEFAULT_CAPABILITIES: &[&str] = &[
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_FSETID",
    "CAP_FOWNER",
    "CAP_MKNOD",
    "CAP_NET_RAW",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETFCAP",
    "CAP_SETPCAP",
    "CAP_NET_BIND_SERVICE",
    "CAP_SYS_CHROOT",
    "CAP_KILL",
    "CAP_AUDIT_WRITE",
];

/// Every capability of the guest kernel, for `--privileged` and `--cap-add ALL`.
const ALL_CAPABILITIES: &[&str] = &[
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_DAC_READ_SEARCH",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_KILL",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETPCAP",
    "CAP_LINUX_IMMUTABLE",
    "CAP_NET_BIND_SERVICE",
    "CAP_NET_BROADCAST",
    "CAP_NET_ADMIN",
    "CAP_NET_RAW",
    "CAP_IPC_LOCK",
    "CAP_IPC_OWNER",
    "CAP_SYS_MODULE",
    "CAP_SYS_RAWIO",
    "CAP_SYS_CHROOT",
    "CAP_SYS_PTRACE",
    "CAP_SYS_PACCT",
    "CAP_SYS_ADMIN",
    "CAP_SYS_BOOT",
    "CAP_SYS_NICE",
    "CAP_SYS_RESOURCE",
    "CAP_SYS_TIME",
    "CAP_SYS_TTY_CONFIG",
    "CAP_MKNOD",
    "CAP_LEASE",
    "CAP_AUDIT_WRITE",
    "CAP_AUDIT_CONTROL",
    "CAP_SETFCAP",
    "CAP_MAC_OVERRIDE",
    "CAP_MAC_ADMIN",
    "CAP_SYSLOG",
    "CAP_WAKE_ALARM",
    "CAP_BLOCK_SUSPEND",
    "CAP_AUDIT_READ",
    "CAP_PERFMON",
    "CAP_BPF",
    "CAP_CHECKPOINT_RESTORE",
];

const MASKED_PATHS: &[&str] = &[
    "/proc/asound",
    "/proc/acpi",
    "/proc/interrupts",
    "/proc/kcore",
    "/proc/keys",
    "/proc/latency_stats",
    "/proc/timer_list",
    "/proc/timer_stats",
    "/proc/sched_debug",
    "/proc/scsi",
    "/sys/firmware",
    "/sys/devices/virtual/powercap",
];

const READONLY_PATHS: &[&str] = &[
    "/proc/bus",
    "/proc/fs",
    "/proc/irq",
    "/proc/sys",
    "/proc/sysrq-trigger",
];

/// `PATH` for containers whose image sets none (Moby's `oci.DefaultPathEnv` on Linux).
pub const DEFAULT_PATH_ENV: &str =
    "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// `CFS` period Docker uses to turn `--cpus` into a quota.
const CPU_PERIOD_US: i64 = 100_000;

/// What [`build`] needs besides the configuration.
#[derive(Debug, Clone, Copy)]
pub struct SpecInput<'a> {
    pub id: &'a str,
    pub config: &'a Config,
    pub host_config: &'a HostConfig,
    pub path: &'a str,
    pub args: &'a [String],
}

/// A Docker user (`uid`, `uid:gid`, `name`, `name:group`) as numbers, if it is numeric.
/// `None` means it names a user or group only the container's `/etc/passwd` can resolve.
#[must_use]
pub fn numeric_user(user: &str) -> Option<(u32, u32)> {
    if user.is_empty() {
        return Some((0, 0));
    }
    let (uid, gid) = user.split_once(':').unwrap_or((user, ""));
    let uid = uid.parse().ok()?;
    let gid = if gid.is_empty() { 0 } else { gid.parse().ok()? };
    Some((uid, gid))
}

/// The container's OCI runtime spec.
#[must_use]
pub fn build(input: &SpecInput<'_>) -> Value {
    let SpecInput {
        id,
        config,
        host_config: host,
        path,
        args,
    } = *input;
    let hostname = if config.hostname.is_empty() {
        &id[..super::names::SHORT_ID_LEN.min(id.len())]
    } else {
        &config.hostname
    };
    let (uid, gid) = numeric_user(&config.user).unwrap_or((0, 0));

    let argv: Vec<&str> = std::iter::once(path)
        .chain(args.iter().map(String::as_str))
        .collect();
    let capabilities = capabilities(host);
    let cwd = if config.working_dir.is_empty() {
        "/"
    } else {
        &config.working_dir
    };

    let (masked, readonly): (&[&str], &[&str]) = if host.privileged {
        (&[], &[])
    } else {
        (MASKED_PATHS, READONLY_PATHS)
    };

    json!({
        "ociVersion": "1.2.0",
        "process": {
            "terminal": config.tty,
            "user": {"uid": uid, "gid": gid},
            "args": argv,
            "env": env(config, hostname),
            "cwd": cwd,
            "capabilities": {
                "bounding": capabilities,
                "effective": capabilities,
                "permitted": capabilities,
            },
            "noNewPrivileges": false,
        },
        "root": {"path": "rootfs", "readonly": host.readonly_rootfs},
        "hostname": hostname,
        "domainname": config.domainname,
        "mounts": mounts(host),
        "linux": {
            "sysctl": {
                // Moby's defaults for containers with their own network namespace.
                "net.ipv4.ip_unprivileged_port_start": "0",
                "net.ipv4.ping_group_range": "0 2147483647",
            },
            "resources": resources(host),
            // Docker's cgroupfs layout; the container sees its own cgroup namespace as `/`.
            "cgroupsPath": format!("/docker/{id}"),
            "namespaces": [
                {"type": "pid"}, {"type": "ipc"}, {"type": "uts"}, {"type": "mount"},
                {"type": "network"}, {"type": "cgroup"},
            ],
            "maskedPaths": masked,
            "readonlyPaths": readonly,
        },
    })
}

/// Docker's default mounts: `/proc`, `/dev` and friends, `/sys`, cgroups and `/dev/shm`.
fn mounts(host: &HostConfig) -> Vec<Value> {
    let mut mounts = vec![
        mount("/proc", "proc", "proc", &["nosuid", "noexec", "nodev"]),
        mount(
            "/dev",
            "tmpfs",
            "tmpfs",
            &["nosuid", "strictatime", "mode=755", "size=65536k"],
        ),
        mount(
            "/dev/pts",
            "devpts",
            "devpts",
            &[
                "nosuid",
                "noexec",
                "newinstance",
                "ptmxmode=0666",
                "mode=0620",
                "gid=5",
            ],
        ),
        mount(
            "/sys",
            "sysfs",
            "sysfs",
            &[
                "nosuid",
                "noexec",
                "nodev",
                if host.privileged { "rw" } else { "ro" },
            ],
        ),
        mount(
            "/sys/fs/cgroup",
            "cgroup",
            "cgroup",
            &[
                "nosuid",
                "noexec",
                "nodev",
                if host.privileged { "rw" } else { "ro" },
            ],
        ),
        mount(
            "/dev/mqueue",
            "mqueue",
            "mqueue",
            &["nosuid", "noexec", "nodev"],
        ),
    ];
    let shm_size = if host.shm_size > 0 {
        host.shm_size
    } else {
        64 << 20
    };
    mounts.push(json!({
        "destination": "/dev/shm",
        "type": "tmpfs",
        "source": "shm",
        "options": ["nosuid", "noexec", "nodev", "mode=1777", format!("size={shm_size}")],
    }));

    mounts
}

fn mount(destination: &str, kind: &str, source: &str, options: &[&str]) -> Value {
    json!({"destination": destination, "type": kind, "source": source, "options": options})
}

/// The process environment as Moby builds it (`CreateDaemonEnvironment`): `PATH`, `HOSTNAME`
/// and (with a TTY) `TERM`, each replaced in place by the config's variable of the same name,
/// then the config's other variables. `HOME` is left to the OCI runtime, which sets it from the
/// user's `/etc/passwd` entry.
fn env(config: &Config, hostname: &str) -> Vec<String> {
    let key = |var: &str| var.split_once('=').map_or(var, |(k, _)| k).to_owned();
    let mut env = vec![DEFAULT_PATH_ENV.to_owned(), format!("HOSTNAME={hostname}")];
    if config.tty {
        env.push("TERM=xterm".to_owned());
    }
    for var in &config.env {
        match env.iter_mut().find(|existing| key(existing) == key(var)) {
            Some(existing) => existing.clone_from(var),
            None => env.push(var.clone()),
        }
    }
    env
}

/// Capabilities after `--privileged`, `--cap-add` and `--cap-drop` (`ALL` allowed in both;
/// names with or without the `CAP_` prefix, any case).
fn capabilities(host: &HostConfig) -> Vec<String> {
    let normalize = |cap: &str| {
        let upper = cap.to_ascii_uppercase();
        if upper == "ALL" || upper.starts_with("CAP_") {
            upper
        } else {
            format!("CAP_{upper}")
        }
    };
    if host.privileged {
        return ALL_CAPABILITIES.iter().map(|&c| c.to_owned()).collect();
    }
    let add: Vec<String> = host.cap_add.iter().map(|c| normalize(c)).collect();
    let drop: Vec<String> = host.cap_drop.iter().map(|c| normalize(c)).collect();
    let mut caps: Vec<String> = if add.iter().any(|c| c == "ALL") {
        ALL_CAPABILITIES.iter().map(|&c| c.to_owned()).collect()
    } else {
        let mut caps: Vec<String> = DEFAULT_CAPABILITIES.iter().map(|&c| c.to_owned()).collect();
        caps.extend(add.into_iter().filter(|c| c != "ALL"));
        caps
    };
    if drop.iter().any(|c| c == "ALL") {
        // `--cap-drop ALL --cap-add X` keeps only the added ones.
        caps.retain(|c| host.cap_add.iter().any(|a| normalize(a) == *c));
    } else {
        caps.retain(|c| !drop.contains(c));
    }
    let mut seen = std::collections::BTreeSet::new();
    caps.retain(|c| seen.insert(c.clone()));
    caps
}

/// `linux.resources`: device access as Docker allows it, plus memory, CPU and PID limits.
fn resources(host: &HostConfig) -> Value {
    let devices = if host.privileged {
        json!([{"allow": true, "access": "rwm"}])
    } else {
        let allow = |kind: &str, major: Option<i64>, minor: Option<i64>, access: &str| json!({"allow": true, "type": kind, "major": major, "minor": minor, "access": access});
        json!([
            {"allow": false, "access": "rwm"},
            allow("c", None, None, "m"),
            allow("b", None, None, "m"),
            allow("c", Some(1), Some(3), "rwm"),
            allow("c", Some(1), Some(8), "rwm"),
            allow("c", Some(1), Some(7), "rwm"),
            allow("c", Some(5), Some(0), "rwm"),
            allow("c", Some(1), Some(5), "rwm"),
            allow("c", Some(1), Some(9), "rwm"),
            allow("c", Some(136), None, "rwm"),
            allow("c", Some(5), Some(2), "rwm"),
            allow("c", Some(10), Some(200), "rwm"),
        ])
    };
    let mut resources = json!({"devices": devices});
    let mut memory = serde_json::Map::new();
    if host.memory > 0 {
        memory.insert("limit".to_owned(), json!(host.memory));
    }
    if host.memory_swap != 0 {
        memory.insert("swap".to_owned(), json!(host.memory_swap));
    }
    if host.memory_reservation > 0 {
        memory.insert("reservation".to_owned(), json!(host.memory_reservation));
    }
    if !memory.is_empty() {
        resources["memory"] = Value::Object(memory);
    }
    let mut cpu = serde_json::Map::new();
    if host.cpu_shares > 0 {
        cpu.insert("shares".to_owned(), json!(host.cpu_shares));
    }
    if host.nano_cpus > 0 {
        cpu.insert("period".to_owned(), json!(CPU_PERIOD_US));
        cpu.insert(
            "quota".to_owned(),
            json!(host.nano_cpus * CPU_PERIOD_US / 1_000_000_000),
        );
    } else {
        if host.cpu_period > 0 {
            cpu.insert("period".to_owned(), json!(host.cpu_period));
        }
        if host.cpu_quota != 0 {
            cpu.insert("quota".to_owned(), json!(host.cpu_quota));
        }
    }
    if !host.cpuset_cpus.is_empty() {
        cpu.insert("cpus".to_owned(), json!(host.cpuset_cpus));
    }
    if !host.cpuset_mems.is_empty() {
        cpu.insert("mems".to_owned(), json!(host.cpuset_mems));
    }
    if !cpu.is_empty() {
        resources["cpu"] = Value::Object(cpu);
    }
    if let Some(limit) = host.pids_limit.filter(|&limit| limit != 0) {
        resources["pids"] = json!({"limit": limit});
    }
    resources
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "4f2c1a3b5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f7081";

    fn spec(config: &Config, host: &HostConfig) -> Value {
        build(&SpecInput {
            id: ID,
            config,
            host_config: host,
            path: "sleep",
            args: &["60".to_owned()],
        })
    }

    #[test]
    fn defaults_match_docker() {
        let config = Config {
            env: vec!["PATH=/bin".to_owned()],
            ..Config::default()
        };
        let spec = spec(&config, &HostConfig::default());
        assert_eq!(spec["hostname"], "4f2c1a3b5d6e");
        assert_eq!(spec["process"]["args"], json!(["sleep", "60"]));
        assert_eq!(spec["process"]["cwd"], "/");
        assert_eq!(spec["process"]["user"], json!({"uid": 0, "gid": 0}));
        assert_eq!(
            spec["process"]["env"],
            json!(["PATH=/bin", "HOSTNAME=4f2c1a3b5d6e"])
        );
        assert_eq!(
            spec["process"]["capabilities"]["bounding"],
            json!(DEFAULT_CAPABILITIES)
        );
        assert_eq!(spec["root"], json!({"path": "rootfs", "readonly": false}));
        assert_eq!(spec["linux"]["cgroupsPath"], format!("/docker/{ID}"));
        assert_eq!(spec["linux"]["maskedPaths"], json!(MASKED_PATHS));
        assert!(spec["linux"]["resources"].get("memory").is_none());
        let destinations: Vec<&str> = spec["mounts"]
            .as_array()
            .expect("mounts")
            .iter()
            .map(|m| m["destination"].as_str().expect("destination"))
            .collect();
        assert_eq!(
            destinations,
            [
                "/proc",
                "/dev",
                "/dev/pts",
                "/sys",
                "/sys/fs/cgroup",
                "/dev/mqueue",
                "/dev/shm"
            ]
        );
    }

    #[test]
    fn adds_path_and_term() {
        let config = Config {
            tty: true,
            hostname: "web".to_owned(),
            user: "1000:1000".to_owned(),
            working_dir: "/srv".to_owned(),
            ..Config::default()
        };
        let spec = spec(&config, &HostConfig::default());
        assert_eq!(
            spec["process"]["env"],
            json!([DEFAULT_PATH_ENV, "HOSTNAME=web", "TERM=xterm"])
        );
        assert_eq!(spec["process"]["terminal"], true);
        assert_eq!(spec["process"]["user"], json!({"uid": 1000, "gid": 1000}));
        assert_eq!(spec["process"]["cwd"], "/srv");
    }

    #[test]
    fn users() {
        assert_eq!(numeric_user(""), Some((0, 0)));
        assert_eq!(numeric_user("1000"), Some((1000, 0)));
        assert_eq!(numeric_user("1000:50"), Some((1000, 50)));
        assert_eq!(numeric_user("node"), None);
        assert_eq!(numeric_user("1000:staff"), None);
    }

    #[test]
    fn capability_changes() {
        let host = HostConfig {
            cap_add: vec!["net_admin".to_owned(), "CAP_SYS_TIME".to_owned()],
            cap_drop: vec!["MKNOD".to_owned()],
            ..HostConfig::default()
        };
        let caps = capabilities(&host);
        assert!(caps.contains(&"CAP_NET_ADMIN".to_owned()));
        assert!(caps.contains(&"CAP_SYS_TIME".to_owned()));
        assert!(!caps.contains(&"CAP_MKNOD".to_owned()));

        let only = HostConfig {
            cap_add: vec!["NET_BIND_SERVICE".to_owned()],
            cap_drop: vec!["ALL".to_owned()],
            ..HostConfig::default()
        };
        assert_eq!(capabilities(&only), ["CAP_NET_BIND_SERVICE"]);

        let all = HostConfig {
            cap_add: vec!["ALL".to_owned()],
            ..HostConfig::default()
        };
        assert_eq!(capabilities(&all).len(), ALL_CAPABILITIES.len());
    }

    #[test]
    fn privileged_unmasks_everything() {
        let host = HostConfig {
            privileged: true,
            ..HostConfig::default()
        };
        let spec = spec(&Config::default(), &host);
        assert_eq!(spec["linux"]["maskedPaths"], json!([]));
        assert_eq!(
            spec["linux"]["resources"]["devices"],
            json!([{"allow": true, "access": "rwm"}])
        );
        assert_eq!(
            spec["process"]["capabilities"]["effective"]
                .as_array()
                .expect("caps")
                .len(),
            ALL_CAPABILITIES.len()
        );
    }

    #[test]
    fn resource_limits() {
        let mut host = HostConfig {
            memory: 64 << 20,
            nano_cpus: 1_500_000_000,
            cpu_shares: 512,
            pids_limit: Some(100),
            readonly_rootfs: true,
            ..HostConfig::default()
        };
        host.validate_and_default().expect("valid");
        let spec = spec(&Config::default(), &host);
        let resources = &spec["linux"]["resources"];
        assert_eq!(
            resources["memory"],
            json!({"limit": 64 << 20, "swap": 128 << 20})
        );
        assert_eq!(
            resources["cpu"],
            json!({"shares": 512, "period": 100_000, "quota": 150_000})
        );
        assert_eq!(resources["pids"], json!({"limit": 100}));
        assert_eq!(spec["root"]["readonly"], true);
    }
}
