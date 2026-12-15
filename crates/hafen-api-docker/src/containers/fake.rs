//! An in-memory [`ContainerRuntime`] for tests: no processes, but the same observable behavior.
//!
//! The command decides what the fake process does:
//! - `sleep …` (or anything else): runs until a signal arrives, then exits with `128 + signal`.
//! - `true`: exits 0 at once; `exit N`: exits with `N` at once.
//! - `ignore-term`: ignores `SIGTERM` (and every signal but `SIGKILL`).
//! - `missing`: cannot start (`executable file not found`).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use tokio::sync::watch;

use super::runtime::{ContainerRuntime, CreateRequest, Exit, Image, ImageConfig, RuntimeError};
use super::signal::SIGKILL;

/// Image ID of every image the fake knows.
pub(crate) const IMAGE_ID: &str =
    "sha256:0a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9";

#[derive(Debug)]
struct Task {
    /// `None` while running.
    exit: watch::Sender<Option<Exit>>,
    ignores_term: bool,
}

#[derive(Debug, Default)]
struct Inner {
    created: HashMap<String, CreateRequest>,
    tasks: HashMap<String, Task>,
    removed: Vec<String>,
    next_pid: u32,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FakeRuntime(Arc<Mutex<Inner>>);

impl FakeRuntime {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().expect("fake runtime lock")
    }

    /// The create request of container `id`.
    pub(crate) fn created(&self, id: &str) -> Option<CreateRequest> {
        self.inner().created.get(id).cloned()
    }

    /// Whether container `id` has a task (running or exited, not deleted).
    pub(crate) fn has_task(&self, id: &str) -> bool {
        self.inner().tasks.contains_key(id)
    }

    /// IDs passed to `remove`, in order.
    pub(crate) fn removed(&self) -> Vec<String> {
        self.inner().removed.clone()
    }

    /// Ends the process of `id` with `code`, as if it exited on its own.
    pub(crate) fn exit(&self, id: &str, code: i64) {
        if let Some(task) = self.inner().tasks.get(id) {
            finish(task, code);
        }
    }
}

fn finish(task: &Task, code: i64) {
    task.exit.send_if_modified(|exit| {
        if exit.is_some() {
            return false;
        }
        *exit = Some(Exit {
            code,
            at: SystemTime::now(),
            oom_killed: false,
        });
        true
    });
}

#[expect(
    clippy::unused_self,
    clippy::unnecessary_wraps,
    reason = "the synchronous halves of the trait methods keep their signatures"
)]
impl FakeRuntime {
    fn image_now(&self, reference: &str) -> Result<Option<Image>, RuntimeError> {
        let known = ["alpine", "alpine:latest", "busybox", "busybox:latest"];
        if !known.contains(&reference) && !IMAGE_ID.starts_with(reference) {
            return Ok(None);
        }
        Ok(Some(Image {
            id: IMAGE_ID.to_owned(),
            config: ImageConfig {
                env: vec![
                    "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned(),
                ],
                cmd: Some(vec!["/bin/sh".to_owned()]),
                labels: [("org.example.image".to_owned(), "fake".to_owned())].into(),
                ..ImageConfig::default()
            },
        }))
    }

    fn create_now(&self, request: CreateRequest) -> Result<(), RuntimeError> {
        self.inner().created.insert(request.id.clone(), request);
        Ok(())
    }

    fn start_now(&self, id: &str) -> Result<u32, RuntimeError> {
        let mut inner = self.inner();
        let request = inner
            .created
            .get(id)
            .ok_or_else(|| RuntimeError::NotFound(format!("container {id} not found")))?;
        let args: Vec<String> = request.spec["process"]["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|arg| arg.as_str().expect("string").to_owned())
            .collect();
        if inner.tasks.contains_key(id) {
            return Err(RuntimeError::Failed(format!("task {id} already exists")));
        }
        let immediate_exit = match args[0].as_str() {
            "missing" => {
                return Err(RuntimeError::Failed(
                    "failed to create task: exec: \"missing\": executable file not found in $PATH"
                        .to_owned(),
                ));
            }
            "true" => Some(0),
            "exit" => Some(args[1].parse().expect("exit code")),
            _ => None,
        };
        let task = Task {
            exit: watch::Sender::new(None),
            ignores_term: args[0] == "ignore-term",
        };
        if let Some(code) = immediate_exit {
            finish(&task, code);
        }
        inner.tasks.insert(id.to_owned(), task);
        inner.next_pid += 1;
        Ok(1000 + inner.next_pid)
    }

    fn kill_now(&self, id: &str, signal: i32) -> Result<(), RuntimeError> {
        let inner = self.inner();
        let task = inner
            .tasks
            .get(id)
            .filter(|task| task.exit.borrow().is_none())
            .ok_or_else(|| RuntimeError::NotFound(format!("no running task for {id}")))?;
        if signal == SIGKILL || !task.ignores_term {
            finish(task, 128 + i64::from(signal));
        }
        Ok(())
    }

    fn delete_task_now(&self, id: &str) -> Result<(), RuntimeError> {
        self.inner()
            .tasks
            .remove(id)
            .map(drop)
            .ok_or_else(|| RuntimeError::NotFound(format!("no task for {id}")))
    }

    fn remove_now(&self, id: &str) -> Result<(), RuntimeError> {
        let mut inner = self.inner();
        assert!(!inner.tasks.contains_key(id), "removed with a task");
        inner.created.remove(id);
        inner.removed.push(id.to_owned());
        Ok(())
    }
}

impl ContainerRuntime for FakeRuntime {
    fn image(
        &self,
        reference: &str,
    ) -> impl Future<Output = Result<Option<Image>, RuntimeError>> + Send {
        std::future::ready(self.image_now(reference))
    }

    fn create(
        &self,
        request: CreateRequest,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(self.create_now(request))
    }

    fn start(&self, id: &str) -> impl Future<Output = Result<u32, RuntimeError>> + Send {
        std::future::ready(self.start_now(id))
    }

    fn kill(&self, id: &str, signal: i32) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(self.kill_now(id, signal))
    }

    async fn wait(&self, id: &str) -> Result<Exit, RuntimeError> {
        let mut exit = self
            .inner()
            .tasks
            .get(id)
            .ok_or_else(|| RuntimeError::NotFound(format!("no task for {id}")))?
            .exit
            .subscribe();
        let exit = exit
            .wait_for(Option::is_some)
            .await
            .map_err(|_| RuntimeError::Failed("task deleted while running".to_owned()))?;
        Ok(exit.expect("waited for an exit"))
    }

    fn delete_task(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(self.delete_task_now(id))
    }

    fn remove(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(self.remove_now(id))
    }
}
