//! Docker's container configuration (`container.Config`, `container.HostConfig`) as clients send
//! it to `POST /containers/create` and as `GET /containers/{id}/json` returns it.
//!
//! Fields Hafen acts on are typed; every other field is kept as sent (`extra`) and returned by
//! inspect unchanged, so clients see their own configuration again.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::runtime::ImageConfig;
use crate::serde_util::{null_default, str_slice};

/// The body of `POST /containers/create`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CreateBody {
    #[serde(flatten)]
    pub config: Config,
    #[serde(default, deserialize_with = "null_default")]
    pub host_config: HostConfig,
    /// Accepted and ignored until networks exist (#42).
    #[serde(default)]
    pub networking_config: Option<Value>,
}

/// The JSON fields of Moby's `container.Config`, which the create body embeds.
const CONFIG_FIELDS: &[&str] = &[
    "Hostname",
    "Domainname",
    "User",
    "AttachStdin",
    "AttachStdout",
    "AttachStderr",
    "ExposedPorts",
    "Tty",
    "OpenStdin",
    "StdinOnce",
    "Env",
    "Cmd",
    "Healthcheck",
    "ArgsEscaped",
    "Image",
    "Volumes",
    "WorkingDir",
    "Entrypoint",
    "NetworkDisabled",
    "MacAddress",
    "OnBuild",
    "Labels",
    "StopSignal",
    "StopTimeout",
    "Shell",
];

/// Whether a create body (a JSON object) has a configuration: Go allocates the embedded
/// `*container.Config` only for one of its fields, matched without regard to case, and Moby
/// refuses a body without one (`runconfig.ErrEmptyConfig`). `None` if it is no object.
#[must_use]
pub fn has_config(body: &Value) -> Option<bool> {
    let object = body.as_object()?;
    Some(object.keys().any(|key| {
        CONFIG_FIELDS
            .iter()
            .any(|field| field.eq_ignore_ascii_case(key))
    }))
}

/// `container.Config`: the portable part of a container's configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the Moby type, whose flags are separate JSON fields"
)]
pub struct Config {
    #[serde(default, deserialize_with = "null_default")]
    pub hostname: String,
    #[serde(default, deserialize_with = "null_default")]
    pub domainname: String,
    #[serde(default, deserialize_with = "null_default")]
    pub user: String,
    #[serde(default)]
    pub attach_stdin: bool,
    #[serde(default)]
    pub attach_stdout: bool,
    #[serde(default)]
    pub attach_stderr: bool,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub exposed_ports: BTreeMap<String, Value>,
    #[serde(default)]
    pub tty: bool,
    #[serde(default)]
    pub open_stdin: bool,
    #[serde(default)]
    pub stdin_once: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub env: Vec<String>,
    #[serde(default, deserialize_with = "str_slice")]
    pub cmd: Option<Vec<String>>,
    #[serde(default, deserialize_with = "null_default")]
    pub image: String,
    #[serde(default)]
    pub volumes: Option<BTreeMap<String, Value>>,
    #[serde(default, deserialize_with = "null_default")]
    pub working_dir: String,
    #[serde(default, deserialize_with = "str_slice")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_build: Option<Vec<String>>,
    #[serde(default, deserialize_with = "null_default")]
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_timeout: Option<i64>,
    /// `Healthcheck`, `Shell`, `ArgsEscaped`, `MacAddress`, …: kept as sent.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `container.HostConfig`: the non-portable part.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the Moby type, whose flags are separate JSON fields"
)]
pub struct HostConfig {
    #[serde(default, deserialize_with = "null_default")]
    pub network_mode: String,
    #[serde(default, deserialize_with = "null_default")]
    pub restart_policy: RestartPolicy,
    #[serde(default)]
    pub auto_remove: bool,
    #[serde(default)]
    pub privileged: bool,
    #[serde(default)]
    pub readonly_rootfs: bool,
    #[serde(default)]
    pub init: Option<bool>,
    #[serde(default, deserialize_with = "null_default")]
    pub cap_add: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub cap_drop: Vec<String>,
    /// `--security-opt`; `null` when the client sent none, as Moby returns it.
    #[serde(default)]
    pub security_opt: Option<Vec<String>>,
    #[serde(default, deserialize_with = "null_default")]
    pub binds: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub mounts: Vec<Value>,
    #[serde(default, deserialize_with = "null_default")]
    pub port_bindings: BTreeMap<String, Value>,
    #[serde(default)]
    pub publish_all_ports: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub shm_size: i64,
    // Resources (`container.Resources`, embedded in Moby's HostConfig).
    #[serde(default, deserialize_with = "null_default")]
    pub memory: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub memory_swap: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub memory_reservation: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub nano_cpus: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub cpu_shares: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub cpu_period: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub cpu_quota: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub cpuset_cpus: String,
    #[serde(default, deserialize_with = "null_default")]
    pub cpuset_mems: String,
    #[serde(default)]
    pub pids_limit: Option<i64>,
    /// Every other field (`LogConfig`, `Dns`, `Ulimits`, …): kept as sent.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `container.RestartPolicy`; applied by [`restart`](super::restart).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RestartPolicy {
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub maximum_retry_count: i64,
}

impl RestartPolicy {
    /// Checks the policy as Moby's `validateRestartPolicy`; an empty name becomes `no`.
    pub fn validate_and_default(&mut self) -> Result<(), ConfigError> {
        match self.name.as_str() {
            "" | "no" | "always" | "unless-stopped" => {
                if self.name.is_empty() {
                    "no".clone_into(&mut self.name);
                }
                if self.maximum_retry_count != 0 {
                    return Err(ConfigError::RetryCountWithoutOnFailure);
                }
            }
            "on-failure" => {
                if self.maximum_retry_count < 0 {
                    return Err(ConfigError::NegativeRetryCount);
                }
            }
            other => return Err(ConfigError::UnknownRestartPolicy(other.to_owned())),
        }
        Ok(())
    }
}

/// The body of `POST /containers/{id}/update` (`container.UpdateConfig`): resource limits and
/// the restart policy.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UpdateBody {
    /// An empty name keeps the current policy.
    #[serde(default, deserialize_with = "null_default")]
    pub restart_policy: RestartPolicy,
    /// The resource limits (`container.Resources`), as sent.
    #[serde(flatten)]
    pub resources: Map<String, Value>,
}

impl UpdateBody {
    /// The first resource limit the body sets, if any. Clients send every field, unset ones as
    /// zero, empty or `null`.
    #[must_use]
    pub fn resource_change(&self) -> Option<&str> {
        fn is_unset(value: &Value) -> bool {
            match value {
                Value::Null => true,
                Value::Bool(set) => !set,
                Value::Number(number) => number.as_f64() == Some(0.0),
                Value::String(text) => text.is_empty(),
                Value::Array(items) => items.is_empty(),
                Value::Object(fields) => fields.is_empty(),
            }
        }
        self.resources
            .iter()
            .find(|(_, value)| !is_unset(value))
            .map(|(key, _)| key.as_str())
    }
}

/// What `POST /containers/create` rejects before anything is created, with Moby's messages.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error(
        "invalid restart policy: unknown policy '{0}'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'"
    )]
    UnknownRestartPolicy(String),
    #[error("invalid restart policy: maximum retry count can only be used with 'on-failure'")]
    RetryCountWithoutOnFailure,
    #[error("invalid restart policy: maximum retry count cannot be negative")]
    NegativeRetryCount,
    #[error("can't create 'AutoRemove' container with restart policy")]
    AutoRemoveWithRestart,
    #[error("no command specified")]
    NoCommand,
    #[error("invalid environment variable: {0}")]
    InvalidEnv(String),
    #[error("the working directory '{0}' is invalid, it needs to be an absolute path")]
    RelativeWorkingDir(String),
}

impl HostConfig {
    /// Checks the host config and fills in Moby's defaults (restart policy `no`, network mode
    /// `bridge`, swap twice the memory limit).
    pub fn validate_and_default(&mut self) -> Result<(), ConfigError> {
        self.restart_policy.validate_and_default()?;
        if self.auto_remove && self.restart_policy.name != "no" {
            return Err(ConfigError::AutoRemoveWithRestart);
        }
        if self.network_mode.is_empty() {
            "bridge".clone_into(&mut self.network_mode);
        }
        if self.memory > 0 && self.memory_swap == 0 {
            self.memory_swap = self.memory.saturating_mul(2);
        }
        Ok(())
    }
}

/// The process a container runs: `Path` and `Args` in inspect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub path: String,
    pub args: Vec<String>,
}

impl Command {
    /// `path args…`, as `docker ps` shows it.
    #[must_use]
    pub fn display(&self) -> String {
        std::iter::once(self.path.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Absolute `path` cleaned as Go's `filepath.Clean`: no empty or `.` components, `..` removes
/// the component before it and stays at the root.
fn clean_absolute(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    format!("/{}", parts.join("/"))
}

impl Config {
    /// Merges the image's defaults into the client's config as Moby does (`merge` in
    /// `daemon/commit.go`) and returns the command to run.
    ///
    /// - `Env`: the image's variables, overridden by the client's with the same name.
    /// - `Cmd`: the image's only if the client set neither `Cmd` nor `Entrypoint`.
    /// - `Entrypoint`: the image's unless the client sent one; `[""]` clears it.
    /// - `User`, `WorkingDir`, `StopSignal`: the image's if the client left them empty.
    /// - `Labels`, `ExposedPorts`, `Volumes`: union, the client's values win.
    pub fn merge_image(&mut self, image: &ImageConfig) -> Result<Command, ConfigError> {
        // Moby's `translateWorkingDir`: absolute, then cleaned.
        if !self.working_dir.is_empty() {
            if !self.working_dir.starts_with('/') {
                return Err(ConfigError::RelativeWorkingDir(self.working_dir.clone()));
            }
            self.working_dir = clean_absolute(&self.working_dir);
        }
        for var in &self.env {
            if var.is_empty() || var.starts_with('=') {
                return Err(ConfigError::InvalidEnv(var.clone()));
            }
        }
        let mut env = image.env.clone();
        for var in std::mem::take(&mut self.env) {
            let key = env_key(&var);
            match env.iter_mut().find(|existing| env_key(existing) == key) {
                Some(existing) => *existing = var,
                None => env.push(var),
            }
        }
        self.env = env;

        if let Some(entrypoint) = &self.entrypoint
            && entrypoint.len() == 1
            && entrypoint[0].is_empty()
        {
            self.entrypoint = Some(Vec::new());
        }
        if self.entrypoint.as_ref().is_none_or(Vec::is_empty) {
            if self.cmd.as_ref().is_none_or(Vec::is_empty) {
                self.cmd.clone_from(&image.cmd);
            }
            if self.entrypoint.is_none() {
                self.entrypoint.clone_from(&image.entrypoint);
            }
        }
        if self.user.is_empty() {
            self.user.clone_from(&image.user);
        }
        if self.working_dir.is_empty() {
            self.working_dir.clone_from(&image.working_dir);
        }
        if self.stop_signal.is_none() {
            self.stop_signal.clone_from(&image.stop_signal);
        }
        for (key, value) in &image.labels {
            self.labels
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        for (port, value) in &image.exposed_ports {
            self.exposed_ports
                .entry(port.clone())
                .or_insert_with(|| value.clone());
        }
        if !image.volumes.is_empty() {
            let volumes = self.volumes.get_or_insert_with(BTreeMap::new);
            for (path, value) in &image.volumes {
                volumes.entry(path.clone()).or_insert_with(|| value.clone());
            }
        }

        let mut argv = self
            .entrypoint
            .iter()
            .flatten()
            .chain(self.cmd.iter().flatten())
            .cloned();
        let path = argv.next().ok_or(ConfigError::NoCommand)?;
        Ok(Command {
            path,
            args: argv.collect(),
        })
    }
}

/// `KEY` of `KEY=value` (or of a bare `KEY`).
fn env_key(var: &str) -> &str {
    var.split_once('=').map_or(var, |(key, _)| key)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn image() -> ImageConfig {
        ImageConfig {
            env: vec!["PATH=/usr/bin:/bin".to_owned(), "LANG=C".to_owned()],
            cmd: Some(vec!["/bin/sh".to_owned()]),
            working_dir: "/app".to_owned(),
            labels: BTreeMap::from([("from".to_owned(), "image".to_owned())]),
            ..ImageConfig::default()
        }
    }

    fn config(json: serde_json::Value) -> Config {
        serde_json::from_value(json).expect("valid config")
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|&s| s.to_owned()).collect()
    }

    #[test]
    fn parses_what_the_docker_cli_sends() {
        let body: CreateBody = serde_json::from_value(json!({
            "Hostname": "", "Domainname": "", "User": "", "AttachStdin": false,
            "AttachStdout": true, "AttachStderr": true, "Tty": false, "OpenStdin": false,
            "StdinOnce": false, "Env": null, "Cmd": ["sleep", "60"], "Image": "alpine",
            "Volumes": {}, "WorkingDir": "", "Entrypoint": null, "OnBuild": null,
            "Labels": {}, "Healthcheck": {"Test": ["NONE"]},
            "HostConfig": {
                "Binds": null, "ContainerIDFile": "", "LogConfig": {"Type": "", "Config": {}},
                "NetworkMode": "default", "PortBindings": {}, "RestartPolicy": {"Name": "no",
                "MaximumRetryCount": 0}, "AutoRemove": false, "CapAdd": null, "CapDrop": null,
                "Memory": 0, "PidsLimit": null, "Ulimits": null,
            },
            "NetworkingConfig": {"EndpointsConfig": {}},
        }))
        .expect("valid body");
        assert_eq!(body.config.image, "alpine");
        assert_eq!(body.config.cmd, Some(strings(&["sleep", "60"])));
        assert_eq!(body.config.env, Vec::<String>::new());
        assert_eq!(body.config.extra["Healthcheck"], json!({"Test": ["NONE"]}));
        assert!(!body.config.extra.contains_key("HostConfig"));
        assert_eq!(body.host_config.network_mode, "default");
        assert_eq!(body.host_config.restart_policy.name, "no");
        assert_eq!(body.host_config.extra["ContainerIDFile"], "");
        assert!(body.host_config.extra.contains_key("LogConfig"));
    }

    #[test]
    fn unknown_fields_round_trip() {
        let host: HostConfig =
            serde_json::from_value(json!({"Dns": ["1.1.1.1"], "Memory": 1024})).expect("valid");
        let out = serde_json::to_value(&host).expect("JSON");
        assert_eq!(out["Dns"], json!(["1.1.1.1"]));
        assert_eq!(out["Memory"], 1024);
        assert_eq!(out["AutoRemove"], false);
    }

    #[test]
    fn image_command_applies_without_one_of_the_client() {
        let mut config = config(json!({"Image": "alpine"}));
        let command = config.merge_image(&image()).expect("merged");
        assert_eq!(command.path, "/bin/sh");
        assert_eq!(command.args, Vec::<String>::new());
        assert_eq!(config.working_dir, "/app");
    }

    #[test]
    fn client_cmd_replaces_the_image_cmd_but_keeps_its_entrypoint() {
        let mut image = image();
        image.entrypoint = Some(strings(&["/entry.sh"]));
        let mut config = config(json!({"Cmd": ["run", "--fast"]}));
        let command = config.merge_image(&image).expect("merged");
        assert_eq!(command.display(), "/entry.sh run --fast");
    }

    #[test]
    fn client_entrypoint_drops_the_image_cmd() {
        let mut config = config(json!({"Entrypoint": ["/bin/echo"]}));
        let command = config.merge_image(&image()).expect("merged");
        assert_eq!(command.display(), "/bin/echo");
        assert_eq!(config.cmd, None);
    }

    #[test]
    fn empty_entrypoint_clears_the_image_entrypoint() {
        let mut image = image();
        image.entrypoint = Some(strings(&["/entry.sh"]));
        let mut config = config(json!({"Entrypoint": [""], "Cmd": ["ls"]}));
        assert_eq!(config.merge_image(&image).expect("merged").display(), "ls");
        assert_eq!(config.entrypoint, Some(Vec::new()));
    }

    #[test]
    fn no_command_is_an_error() {
        let mut config = config(json!({}));
        assert_eq!(
            config.merge_image(&ImageConfig::default()),
            Err(ConfigError::NoCommand)
        );
    }

    #[test]
    fn env_and_labels_merge_with_the_client_winning() {
        let mut config = config(json!({
            "Cmd": ["true"], "Env": ["LANG=de_DE.UTF-8", "EXTRA=1"],
            "Labels": {"from": "client"},
        }));
        config.merge_image(&image()).expect("merged");
        assert_eq!(
            config.env,
            strings(&["PATH=/usr/bin:/bin", "LANG=de_DE.UTF-8", "EXTRA=1"])
        );
        assert_eq!(config.labels["from"], "client");
    }

    #[test]
    fn invalid_env_is_rejected() {
        let mut config = config(json!({"Cmd": ["true"], "Env": ["=x"]}));
        assert_eq!(
            config.merge_image(&image()),
            Err(ConfigError::InvalidEnv("=x".to_owned()))
        );
    }

    #[test]
    fn working_dir_must_be_absolute_and_is_cleaned() {
        let mut relative = config(json!({"Cmd": ["true"], "WorkingDir": "app"}));
        assert_eq!(
            relative.merge_image(&image()),
            Err(ConfigError::RelativeWorkingDir("app".to_owned()))
        );
        assert_eq!(
            ConfigError::RelativeWorkingDir("app".to_owned()).to_string(),
            "the working directory 'app' is invalid, it needs to be an absolute path"
        );
        for (requested, cleaned) in [
            ("/new/subfolder", "/new/subfolder"),
            ("/new//./subfolder/", "/new/subfolder"),
            ("/../a/b/..", "/a"),
            ("/", "/"),
        ] {
            let mut config = config(json!({"Cmd": ["true"], "WorkingDir": requested}));
            config.merge_image(&image()).expect("merged");
            assert_eq!(config.working_dir, cleaned, "{requested}");
        }
        // Empty: the image's.
        let mut config = config(json!({"Cmd": ["true"]}));
        config.merge_image(&image()).expect("merged");
        assert_eq!(config.working_dir, "/app");
    }

    #[test]
    fn host_config_defaults_like_moby() {
        let mut host = HostConfig {
            memory: 64 << 20,
            ..HostConfig::default()
        };
        host.validate_and_default().expect("valid");
        assert_eq!(host.restart_policy.name, "no");
        assert_eq!(host.network_mode, "bridge");
        assert_eq!(host.memory_swap, 128 << 20);
    }

    #[test]
    fn restart_policies_are_checked() {
        let check = |name: &str, retries: i64, auto_remove: bool| {
            let mut host = HostConfig {
                restart_policy: RestartPolicy {
                    name: name.to_owned(),
                    maximum_retry_count: retries,
                },
                auto_remove,
                ..HostConfig::default()
            };
            host.validate_and_default()
        };
        assert_eq!(check("always", 0, false), Ok(()));
        assert_eq!(check("on-failure", 3, false), Ok(()));
        assert_eq!(
            check("always", 3, false),
            Err(ConfigError::RetryCountWithoutOnFailure)
        );
        assert_eq!(
            check("on-failure", -1, false),
            Err(ConfigError::NegativeRetryCount)
        );
        assert_eq!(
            check("sometimes", 0, false),
            Err(ConfigError::UnknownRestartPolicy("sometimes".to_owned()))
        );
        assert_eq!(
            check("always", 0, true),
            Err(ConfigError::AutoRemoveWithRestart)
        );
        assert_eq!(check("no", 0, true), Ok(()));
    }
}
