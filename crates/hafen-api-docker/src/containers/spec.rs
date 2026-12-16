//! The OCI runtime spec of a container, built from its Docker configuration with Moby's defaults
//! (`oci/defaults.go`, `daemon/oci_linux.go`).
//!
//! The network namespace and the files `/etc/hostname`, `/etc/hosts` and `/etc/resolv.conf`
//! come from the container's sandbox in the guest ([`SpecNetwork`]). Not yet part of it: bind
//! mounts and volumes (#41) and `--init`.

use serde_json::{Value, json};

use super::config::{Config, HostConfig};
use super::seccomp::SeccompError;
use super::security::{SecurityOptError, SecurityOptions};

/// Why a configuration has no spec: what Moby rejects at create or start, with its messages.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpecError {
    #[error(transparent)]
    SecurityOpt(#[from] SecurityOptError),
    #[error(transparent)]
    Seccomp(#[from] SeccompError),
}
use crate::networks::driver::SandboxPaths;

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

/// The network a container's spec refers to.
#[derive(Debug, Clone, Copy)]
pub enum SpecNetwork<'a> {
    /// A new, empty network namespace and the image's own files (no networking).
    Isolated,
    /// The network namespace and files of a sandbox (the container's own, or another
    /// container's with `container:<id>`).
    Namespace(&'a SandboxPaths),
    /// The guest's network namespace, with the sandbox's files (`--network host`).
    Host(&'a SandboxPaths),
}

/// What [`build`] needs besides the configuration.
#[derive(Debug, Clone, Copy)]
pub struct SpecInput<'a> {
    pub id: &'a str,
    pub config: &'a Config,
    pub host_config: &'a HostConfig,
    pub path: &'a str,
    pub args: &'a [String],
    /// The guest kernel's release (`uname -r`), if it has reported it; seccomp profiles can
    /// depend on it.
    pub kernel: Option<&'a str>,
    pub network: SpecNetwork<'a>,
}

/// `HostConfig.ConsoleSize` (`[height, width]`), if set.
#[must_use]
pub fn console_size(host: &HostConfig) -> Option<[u32; 2]> {
    let size: [u32; 2] = serde_json::from_value(host.extra.get("ConsoleSize")?.clone()).ok()?;
    (size != [0, 0]).then_some(size)
}

/// The OCI `process.consoleSize` of `[height, width]`.
#[must_use]
pub fn console_size_spec([height, width]: [u32; 2]) -> Value {
    json!({"height": height, "width": width})
}

/// The container's OCI runtime spec.
pub fn build(input: &SpecInput<'_>) -> Result<Value, SpecError> {
    let SpecInput {
        id,
        config,
        host_config: host,
        path,
        args,
        kernel,
        network,
    } = *input;
    let hostname = if config.hostname.is_empty() {
        &id[..super::names::SHORT_ID_LEN.min(id.len())]
    } else {
        &config.hostname
    };

    let argv: Vec<&str> = std::iter::once(path)
        .chain(args.iter().map(String::as_str))
        .collect();
    let capabilities = capabilities(host);
    let security = SecurityOptions::parse(host.security_opt.as_deref().unwrap_or_default())?;
    let seccomp = security.seccomp(host.privileged, &capabilities, kernel)?;
    // Moby: writable unless asked otherwise for `--privileged`, read-only otherwise.
    let writable_cgroups = security.writable_cgroups.unwrap_or(host.privileged);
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

    let (namespaces, mounts, sysctl) = network_parts(network, host, mounts(host, writable_cgroups));

    let mut spec = json!({
        "ociVersion": "1.2.0",
        "process": {
            "terminal": config.tty,
            // Resolved from the container's own files at every start (`user::resolve`).
            "user": {"uid": 0, "gid": 0},
            "args": argv,
            "env": env(config, hostname, config.tty, &[]),
            "cwd": cwd,
            "capabilities": {
                "bounding": capabilities,
                "effective": capabilities,
                "permitted": capabilities,
            },
            "noNewPrivileges": security.no_new_privileges,
            // Moby's `WithOOMScore`: always set, 0 unless `--oom-score-adj` asks otherwise
            // (validated to [-1000, 1000] at create).
            "oomScoreAdj": host.extra.get("OomScoreAdj").and_then(Value::as_i64).unwrap_or(0),
        },
        "root": {"path": "rootfs", "readonly": host.readonly_rootfs},
        "hostname": hostname,
        "domainname": config.domainname,
        "mounts": mounts,
        "linux": {
            "sysctl": sysctl,
            "resources": resources(host),
            // Docker's cgroupfs layout; the container sees its own cgroup namespace as `/`.
            "cgroupsPath": format!("/docker/{id}"),
            "namespaces": namespaces,
            "maskedPaths": masked,
            "readonlyPaths": readonly,
        },
    });
    // The terminal's size from the start, as Moby sets it, so the first output fits.
    if config.tty
        && let Some(size) = console_size(host)
    {
        spec["process"]["consoleSize"] = console_size_spec(size);
    }
    if let Some(seccomp) = seccomp {
        spec["linux"]["seccomp"] = serde_json::to_value(seccomp).expect("serializable");
    }
    Ok(spec)
}

/// Docker's default mounts: `/proc`, `/dev` and friends, `/sys`, cgroups and `/dev/shm`.
/// The namespaces, mounts (`base` plus the network files) and sysctls for `network`.
fn network_parts(
    network: SpecNetwork<'_>,
    host: &HostConfig,
    mut mounts: Vec<Value>,
) -> (Vec<Value>, Vec<Value>, Value) {
    let mut namespaces = vec![
        json!({"type": "pid"}),
        json!({"type": "ipc"}),
        json!({"type": "uts"}),
        json!({"type": "mount"}),
    ];
    let files = match network {
        SpecNetwork::Isolated => {
            namespaces.push(json!({"type": "network"}));
            None
        }
        SpecNetwork::Namespace(paths) => {
            namespaces.push(json!({"type": "network", "path": paths.netns}));
            Some(paths)
        }
        SpecNetwork::Host(paths) => Some(paths),
    };
    namespaces.push(json!({"type": "cgroup"}));
    if let Some(paths) = files {
        // Docker mounts them read-only when the root file system is.
        let mode = if host.readonly_rootfs { "ro" } else { "rw" };
        for (destination, source) in [
            ("/etc/resolv.conf", &paths.resolv_conf),
            ("/etc/hostname", &paths.hostname),
            ("/etc/hosts", &paths.hosts),
        ] {
            mounts.push(json!({
                "destination": destination,
                "type": "bind",
                "source": source,
                "options": ["rbind", "rprivate", mode],
            }));
        }
    }
    // Moby's defaults for containers with their own network namespace; with the guest's they
    // would change the guest.
    let sysctl = if matches!(network, SpecNetwork::Host(_)) {
        json!({})
    } else {
        json!({
            "net.ipv4.ip_unprivileged_port_start": "0",
            "net.ipv4.ping_group_range": "0 2147483647",
        })
    };
    (namespaces, mounts, sysctl)
}

fn mounts(host: &HostConfig, writable_cgroups: bool) -> Vec<Value> {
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
                if writable_cgroups { "rw" } else { "ro" },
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
fn env(config: &Config, hostname: &str, tty: bool, extra: &[String]) -> Vec<String> {
    let key = |var: &str| var.split_once('=').map_or(var, |(k, _)| k).to_owned();
    let mut env = vec![DEFAULT_PATH_ENV.to_owned(), format!("HOSTNAME={hostname}")];
    if tty {
        env.push("TERM=xterm".to_owned());
    }
    for var in config.env.iter().chain(extra) {
        match env.iter_mut().find(|existing| key(existing) == key(var)) {
            Some(existing) => existing.clone_from(var),
            None => env.push(var.clone()),
        }
    }
    env
}

/// The environment of a process `docker exec` starts in a container with `config` (Moby's
/// `CreateDaemonEnvironment` for the exec's terminal, then the container's variables, then the
/// exec's own).
#[must_use]
pub fn process_env(config: &Config, tty: bool, extra: &[String]) -> Vec<String> {
    env(config, &config.hostname, tty, extra)
}

/// Every capability, for `docker exec --privileged`.
#[must_use]
pub fn all_capabilities() -> Vec<String> {
    ALL_CAPABILITIES.iter().map(|&cap| cap.to_owned()).collect()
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
            // `nano_cpus * period / 1e9` without the overflow (the period divides 1e9).
            json!(host.nano_cpus / (1_000_000_000 / CPU_PERIOD_US)),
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
            kernel: Some("6.18.68-hafen"),
            network: SpecNetwork::Isolated,
        })
        .expect("valid spec")
    }

    #[test]
    fn the_oom_score_adjustment_reaches_the_process() {
        let mut host = HostConfig::default();
        host.extra.insert("OomScoreAdj".to_owned(), json!(642));
        assert_eq!(
            spec(&Config::default(), &host)["process"]["oomScoreAdj"],
            642
        );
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
        assert_eq!(spec["process"]["oomScoreAdj"], 0);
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
        assert_eq!(spec["process"]["cwd"], "/srv");
        assert_eq!(spec["process"]["consoleSize"], Value::Null);

        let mut host = HostConfig::default();
        host.extra
            .insert("ConsoleSize".to_owned(), json!([33, 101]));
        let sized = self::spec(&config, &host);
        assert_eq!(
            sized["process"]["consoleSize"],
            json!({"height": 33, "width": 101})
        );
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
    fn seccomp_and_security_options() {
        // Docker's default profile for the container's capabilities.
        let default = spec(&Config::default(), &HostConfig::default());
        let seccomp = &default["linux"]["seccomp"];
        assert_eq!(seccomp["defaultAction"], "SCMP_ACT_ERRNO");
        assert_eq!(seccomp["defaultErrnoRet"], 1);
        assert_eq!(default["process"]["noNewPrivileges"], false);

        let host = |options: &[&str], privileged: bool| HostConfig {
            security_opt: Some(options.iter().map(|&o| o.to_owned()).collect()),
            privileged,
            ..HostConfig::default()
        };
        let unconfined = spec(&Config::default(), &host(&["seccomp=unconfined"], false));
        assert!(unconfined["linux"].get("seccomp").is_none());
        let privileged = spec(&Config::default(), &host(&[], true));
        assert!(privileged["linux"].get("seccomp").is_none());

        let custom = spec(
            &Config::default(),
            &host(
                &[
                    r#"seccomp={"defaultAction":"SCMP_ACT_ALLOW"}"#,
                    "no-new-privileges",
                ],
                false,
            ),
        );
        assert_eq!(
            custom["linux"]["seccomp"],
            json!({"defaultAction": "SCMP_ACT_ALLOW"})
        );
        assert_eq!(custom["process"]["noNewPrivileges"], true);

        // Writable cgroups: `--privileged` by default, `writable-cgroups` explicitly.
        let cgroup_options = |spec: &Value| {
            spec["mounts"]
                .as_array()
                .expect("mounts")
                .iter()
                .find(|m| m["type"] == "cgroup")
                .expect("cgroup mount")["options"]
                .clone()
        };
        let options = |rw: &str| json!(["nosuid", "noexec", "nodev", rw]);
        assert_eq!(cgroup_options(&default), options("ro"));
        assert_eq!(cgroup_options(&privileged), options("rw"));
        let writable = spec(&Config::default(), &host(&["writable-cgroups"], false));
        assert_eq!(cgroup_options(&writable), options("rw"));
        let read_only = spec(&Config::default(), &host(&["writable-cgroups=false"], true));
        assert_eq!(cgroup_options(&read_only), options("ro"));

        let error = build(&SpecInput {
            id: ID,
            config: &Config::default(),
            host_config: &host(&["seccomp=nope"], false),
            path: "true",
            args: &[],
            kernel: None,
            network: SpecNetwork::Isolated,
        })
        .expect_err("invalid profile");
        assert!(matches!(error, SpecError::Seccomp(_)));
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

    #[test]
    fn huge_nano_cpus_do_not_overflow() {
        // Found by the `container_config` fuzz target: `NanoCpus * 100000` overflowed.
        let host = HostConfig {
            nano_cpus: i64::MAX,
            ..HostConfig::default()
        };
        assert_eq!(
            spec(&Config::default(), &host)["linux"]["resources"]["cpu"]["quota"],
            json!(i64::MAX / 10_000)
        );
        let host = HostConfig {
            nano_cpus: 1,
            ..HostConfig::default()
        };
        assert_eq!(
            spec(&Config::default(), &host)["linux"]["resources"]["cpu"]["quota"],
            json!(0)
        );
    }
}
