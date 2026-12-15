//! `docker exec`: the configuration clients send to `POST /containers/{id}/exec` and
//! `POST /exec/{id}/start`, the exec instance's state and its `GET /exec/{id}/json` view.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::serde_util::{null_default, str_slice};

/// The body of `POST /containers/{id}/exec` (Moby's `container.ExecOptions`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the Moby type, whose flags are separate JSON fields"
)]
pub struct ExecConfig {
    #[serde(default, deserialize_with = "null_default")]
    pub user: String,
    #[serde(default)]
    pub privileged: bool,
    #[serde(default)]
    pub tty: bool,
    /// `[height, width]` of the terminal to start with.
    #[serde(default)]
    pub console_size: Option<[u32; 2]>,
    #[serde(default)]
    pub attach_stdin: bool,
    #[serde(default)]
    pub attach_stderr: bool,
    #[serde(default)]
    pub attach_stdout: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub detach_keys: String,
    #[serde(default, deserialize_with = "null_default")]
    pub env: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub working_dir: String,
    #[serde(default, deserialize_with = "str_slice")]
    pub cmd: Option<Vec<String>>,
}

/// The body of `POST /exec/{id}/start` (Moby's `container.ExecStartOptions`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExecStart {
    #[serde(default)]
    pub detach: bool,
    #[serde(default)]
    pub tty: bool,
    #[serde(default)]
    pub console_size: Option<[u32; 2]>,
}

/// Where an exec instance is in its life.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecState {
    pub started: bool,
    pub running: bool,
    pub pid: u32,
    /// Set once the process has exited (or could not be started).
    pub exit_code: Option<i64>,
}

/// One exec instance.
#[derive(Debug)]
pub struct Exec {
    pub id: String,
    pub container_id: String,
    pub config: ExecConfig,
    /// The parsed detach keys.
    pub detach_keys: Vec<u8>,
    pub state: watch::Sender<ExecState>,
}

impl Exec {
    /// Marks the instance as started; an instance starts once (Moby's messages otherwise).
    pub fn claim(&self) -> Result<(), String> {
        let mut result = Ok(());
        self.state.send_if_modified(|state| {
            if state.running {
                result = Err(format!(
                    "Error: Exec command {} is already running",
                    self.id
                ));
                return false;
            }
            if state.started {
                result = Err(format!("Error: Exec command {} has already run", self.id));
                return false;
            }
            state.started = true;
            true
        });
        result
    }

    /// Waits until the process has exited (or failed to start); returns the exit code.
    pub async fn exited(&self) -> i64 {
        let mut receiver = self.state.subscribe();
        let state = receiver
            .wait_for(|state| state.exit_code.is_some())
            .await
            .map(|state| *state);
        // The sender lives as long as `self`.
        state.ok().and_then(|state| state.exit_code).unwrap_or(-1)
    }

    /// `GET /exec/{id}/json`.
    #[must_use]
    pub fn inspect(&self) -> Value {
        let state = *self.state.borrow();
        let (entrypoint, arguments) = match self.config.cmd.as_deref() {
            Some([first, rest @ ..]) => (first.as_str(), rest.to_vec()),
            _ => ("", Vec::new()),
        };
        json!({
            "ID": self.id,
            "Running": state.running,
            "ExitCode": state.exit_code,
            "ProcessConfig": {
                "tty": self.config.tty,
                "entrypoint": entrypoint,
                "arguments": arguments,
                "privileged": self.config.privileged,
                "user": self.config.user,
            },
            "OpenStdin": self.config.attach_stdin,
            "OpenStderr": self.config.attach_stderr,
            "OpenStdout": self.config.attach_stdout,
            "CanRemove": false,
            "ContainerID": self.container_id,
            // A byte slice in Moby, so base64 in JSON; the CLI fails on anything else.
            "DetachKeys": STANDARD.encode(&self.detach_keys),
            "Pid": state.pid,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_clis_exec_config() {
        let config: ExecConfig = serde_json::from_value(json!({
            "User": "nobody", "Privileged": false, "Tty": true, "ConsoleSize": [24, 80],
            "AttachStdin": true, "AttachStderr": true, "AttachStdout": true,
            "DetachKeys": "", "Env": ["A=1"], "WorkingDir": "/tmp", "Cmd": ["sh", "-c", "id"]
        }))
        .expect("valid");
        assert_eq!(config.console_size, Some([24, 80]));
        assert_eq!(
            config.cmd,
            Some(vec!["sh".to_owned(), "-c".to_owned(), "id".to_owned()])
        );
        let minimal: ExecConfig =
            serde_json::from_value(json!({"Cmd": "true", "Env": null})).expect("valid");
        assert_eq!(minimal.cmd, Some(vec!["true".to_owned()]));
        assert_eq!(minimal.env, Vec::<String>::new());
    }

    #[test]
    fn starts_once() {
        let exec = Exec {
            id: "e1".to_owned(),
            container_id: "c1".to_owned(),
            config: ExecConfig::default(),
            detach_keys: vec![16, 17],
            state: watch::Sender::new(ExecState::default()),
        };
        assert_eq!(exec.claim(), Ok(()));
        exec.state.send_modify(|state| state.running = true);
        assert_eq!(
            exec.claim(),
            Err("Error: Exec command e1 is already running".to_owned())
        );
        exec.state.send_modify(|state| {
            state.running = false;
            state.exit_code = Some(3);
        });
        assert_eq!(
            exec.claim(),
            Err("Error: Exec command e1 has already run".to_owned())
        );
        assert_eq!(exec.inspect()["ExitCode"], 3);
        // ctrl-p,ctrl-q as Moby's JSON of a byte slice.
        assert_eq!(exec.inspect()["DetachKeys"], "EBE=");
    }
}
