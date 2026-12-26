//! An in-memory [`ContainerRuntime`] for tests: no processes, but the same observable behavior.
//!
//! The command decides what the fake process does:
//! - `sleep …` (or anything else): runs until a signal arrives, then exits with `128 + signal`.
//! - `true`: exits 0 at once; `exit N`: exits with `N` at once.
//! - `ignore-term`: ignores `SIGTERM` (and every signal but `SIGKILL`).
//! - `missing`: cannot start (`executable file not found`).
//! - `oom`: is killed by the OOM killer at once (exit 137, `oom_killed`).
//! - `echo …`: writes its arguments and a newline to stdout, exits 0.
//! - `warn …`: writes its arguments and a newline to stderr, exits 0.
//! - `cat`: copies stdin to stdout until stdin closes, then exits 0.
//! - `flood OUT ERR [CODE]`: writes `OUT` bytes to stdout and `ERR` bytes to stderr ([`flood`]'s
//!   pattern, in pieces, waiting for the reader like a pipe), then exits with `CODE` (0).
//! - `emit CODE TEXT…`: writes the text (no newline) to stdout, exits with `CODE`.
//! - `chatty …`: writes its arguments and a newline to stdout, then runs like `sleep`.
//! - `check NAME` (exec only): what [`FakeRuntime::set_check`] set for `NAME` (default: exit 0
//!   without output), as `emit`. Health check probes use it.
//!
//! `processes` (`docker top`) reports the init process of a running task (its command line as
//! the arguments), or what [`FakeRuntime::set_processes`] set; [`FakeRuntime::hold_processes`]
//! makes it wait until notified.
//!
//! [`FakeRuntime::exit`] ends a process as if it exited on its own, [`FakeRuntime::lose`] as if
//! the VM stopped.
//!
//! A paused task behaves as under the cgroup v2 freezer: `SIGKILL` ends it at once, other signals
//! wait until it is resumed, and nothing can be exec'd in it.
//!
//! Exec'd processes understand the same commands. Image `checked` has a `HEALTHCHECK` running
//! `check image` every 2 s with 2 retries. Every container sees the same root file system
//! files ([`FakeRuntime::set_file`]).
//!
//! Statistics ([`ContainerRuntime::task_stats`], [`ContainerRuntime::guest_stats`]) count up
//! with every round: round `n` reports `n` ms of CPU time for each running task and `n * 10` ms
//! for the guest, 2 CPUs, and `rx_bytes` = the target's PID on each interface asked for.
//! [`FakeRuntime::set_guest_stats`] turns the guest's part off (an older guest) or makes it fail.
//!
//! `docker cp` sees the same files ([`FakeRuntime::copies`] records every operation).
//!
//! Volumes live in memory, each with a directory `/volumes/NAME`; a copy-up copies from a path
//! with files ([`FakeRuntime::set_file`]) into an empty volume and fills it.
//!
//! An export is a tar of those files, sent in 512-byte chunks through a channel of one, so it
//! waits for its reader like the guest's; [`FakeRuntime::exports_open`] counts the unfinished ones
//! and [`FakeRuntime::fail_export`] breaks the next one off after its first chunk.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use hyper::body::Bytes;
use tokio::sync::{mpsc, watch};

use super::platform::Platform;
use super::runtime::{
    Change, ChangeKind, ContainerRuntime, CreateRequest, ExecProcess, Exit, Export, Image,
    ImageConfig, LayerSize, Output, OutputStream, ProcessIo, RuntimeContainer, RuntimeError,
    Started, Stdio, TaskState,
};
use super::signal::SIGKILL;
use super::stats::{
    CpuStats, CpuUsage, GuestStats, MemoryStats, NetworkStats, NetworkTarget, PidsStats, TaskStats,
};
use super::top::ProcessTable;
use super::user::ProcessUser;
use crate::archive::{CopyError, PathStat, PutOptions, Target};
use crate::images::Archive;
use crate::volumes::runtime::{NewVolume, SubpathError, SubpathMount, VolumeInfo, VolumeRuntime};

/// Image ID of every image the fake knows.
/// What [`FakeRuntime`] reports as a container's writable layer and its image's size.
pub(crate) const FAKE_RW_SIZE: i64 = 4096;
pub(crate) const FAKE_IMAGE_SIZE: i64 = 4_404_019;

pub(crate) const IMAGE_ID: &str =
    "sha256:0a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9";

/// A directory for one test's container logs, removed when dropped.
#[derive(Debug)]
pub(crate) struct ScratchDir(PathBuf);

impl ScratchDir {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!("hafen-test-{}-{n}", std::process::id())))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
struct Task {
    /// `None` while running.
    exit: Arc<watch::Sender<Option<Exit>>>,
    ignores_term: bool,
    /// Keeps the output open while a process without output runs.
    output: Option<mpsc::Sender<Output>>,
    /// Frozen (`pause`).
    paused: bool,
    /// Signals that arrived while frozen, delivered at `resume`.
    pending: Vec<i32>,
}

#[derive(Debug, Default)]
struct Inner {
    created: HashMap<String, CreateRequest>,
    tasks: HashMap<String, Task>,
    removed: Vec<String>,
    next_pid: u32,
    files: HashMap<String, Vec<u8>>,
    /// The user of each container's last start.
    users: HashMap<String, ProcessUser>,
    /// The environment each container's last start replaced the spec's with, if it did.
    start_env: HashMap<String, Vec<String>>,
    /// How each container was started last.
    stdio: HashMap<String, Stdio>,
    /// Exec'd processes by exec ID.
    execs: HashMap<String, Task>,
    /// What each exec ran.
    exec_processes: HashMap<String, ExecProcess>,
    /// Terminal resizes: container, exec, width, height.
    resizes: Vec<(String, Option<String>, u32, u32)>,
    /// Successful starts per container.
    starts: HashMap<String, usize>,
    volumes: BTreeMap<String, VolumeInfo>,
    /// Volume directories with content.
    filled: BTreeSet<String>,
    /// `(container, path, target)` of every copy-up that copied.
    copied: Vec<(String, String, String)>,
    /// The error the next start of a container fails with, once.
    fail_start: HashMap<String, String>,
    /// Simulate a runtime signal failure independently of the task's exit.
    fail_signal: HashMap<String, String>,
    /// The error the next removal of a container fails with, once (e.g. the VM is not running).
    fail_remove: HashMap<String, String>,
    /// Results of `check NAME`: exit code and output.
    checks: HashMap<String, (i64, String)>,
    /// Signals sent to exec'd processes: exec ID, signal.
    exec_kills: Vec<(String, i32)>,
    /// `pause` (true) and `resume` (false) calls: container, call.
    freezes: Vec<(String, bool)>,
    /// The error the next `pause` or `resume` of a container fails with, once.
    fail_freeze: HashMap<String, String>,
    /// The init process's PID of each container's last start.
    pids: HashMap<String, u32>,
    /// What `processes` reports instead of the init process.
    processes: HashMap<String, ProcessTable>,
    /// `processes` waits for this before it answers.
    processes_gate: Option<Arc<tokio::sync::Notify>>,
    /// `task_stats` calls so far, with the IDs each asked for.
    stats_rounds: Vec<Vec<String>>,
    /// `guest_stats` calls so far, with their targets.
    guest_rounds: Vec<Vec<NetworkTarget>>,
    /// What `guest_stats` does: report (`Ok(true)`), report nothing (`Ok(false)`), or fail.
    guest_stats: Option<Result<bool, String>>,
    /// Exports whose producer still runs.
    exports_open: Arc<AtomicU32>,
    /// The error the next export breaks off with after its first chunk, once.
    fail_export: Option<String>,
    /// Every `docker cp` operation: what it asked for and what a `PUT` received.
    copies: Vec<Copy>,
    /// Volume subpath calls in order: `mount <id> <index>:<base>:<subpath>…`, `start <id>`,
    /// `unmount <id>`.
    subpath_log: Vec<String>,
    /// What mounting a subpath fails with, by subpath.
    subpath_errors: HashMap<String, SubpathError>,
}

/// A `docker cp` operation the fake ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Copy {
    pub(crate) target: Target,
    /// `PUT` only.
    pub(crate) options: Option<PutOptions>,
    pub(crate) data: Vec<u8>,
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

    /// Puts a file into every container's root file system.
    pub(crate) fn set_file(&self, path: &str, content: &str) {
        self.inner()
            .files
            .insert(path.to_owned(), content.as_bytes().to_vec());
    }

    /// The `docker cp` operations so far.
    pub(crate) fn copies(&self) -> Vec<Copy> {
        self.inner().copies.clone()
    }

    /// `docker cp`'s view of the files ([`FakeRuntime::set_file`]): `/` is a directory, every
    /// file a regular file, anything else missing.
    fn copy_stat(&self, target: &Target) -> Result<PathStat, CopyError> {
        let path = format!("/{}", target.path.trim_start_matches('/'));
        let name = path.rsplit('/').next().unwrap_or_default();
        if path == "/" || path.ends_with("/.") {
            return Ok(PathStat {
                name: if path == "/" {
                    "/".to_owned()
                } else {
                    ".".to_owned()
                },
                size: 4096,
                mode: 0o040_755,
                mtime: SystemTime::UNIX_EPOCH,
                link_target: String::new(),
            });
        }
        let inner = self.inner();
        let content = inner.files.get(&path).ok_or_else(|| {
            CopyError::NotFound(format!("lstat {path}: no such file or directory"))
        })?;
        Ok(PathStat {
            name: name.to_owned(),
            size: i64::try_from(content.len()).unwrap_or(i64::MAX),
            mode: 0o100_644,
            mtime: SystemTime::UNIX_EPOCH,
            link_target: String::new(),
        })
    }

    /// The user container `id` was started as last.
    pub(crate) fn started_as(&self, id: &str) -> Option<ProcessUser> {
        self.inner().users.get(id).cloned()
    }

    /// The environment the container's last start replaced the spec's with, if it did.
    pub(crate) fn start_env(&self, id: &str) -> Option<Vec<String>> {
        self.inner().start_env.get(id).cloned()
    }

    /// IDs passed to `remove`, in order.
    pub(crate) fn removed(&self) -> Vec<String> {
        self.inner().removed.clone()
    }

    /// Drops the task of `id` without an exit status, as when the VM stops.
    pub(crate) fn lose(&self, id: &str) {
        self.inner().tasks.remove(id);
    }

    /// Makes the next start of container `id` fail with `message`, once.
    pub(crate) fn fail_next_start(&self, id: &str, message: &str) {
        self.inner()
            .fail_start
            .insert(id.to_owned(), message.to_owned());
    }

    /// Makes the next removal of container `id` fail with `message`, once.
    pub(crate) fn fail_next_remove(&self, id: &str, message: &str) {
        self.inner()
            .fail_remove
            .insert(id.to_owned(), message.to_owned());
    }

    pub(crate) fn fail_next_signal(&self, id: &str, message: &str) {
        self.inner()
            .fail_signal
            .insert(id.to_owned(), message.to_owned());
    }

    /// Keep a process's output open past its exit, as an inherited pipe can do.
    pub(crate) fn hold_output(&self, id: &str) -> mpsc::Sender<Output> {
        self.inner().tasks[id]
            .output
            .clone()
            .expect("running task with output")
    }

    /// Makes `processes` report `table` for container `id` while it has a running task.
    pub(crate) fn set_processes(&self, id: &str, table: ProcessTable) {
        self.inner().processes.insert(id.to_owned(), table);
    }

    /// Makes every later `processes` call wait until the returned handle is notified.
    pub(crate) fn hold_processes(&self) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        self.inner().processes_gate = Some(Arc::clone(&gate));
        gate
    }

    fn processes_now(&self, id: &str) -> Result<ProcessTable, RuntimeError> {
        let inner = self.inner();
        if !inner
            .tasks
            .get(id)
            .is_some_and(|task| task.exit.borrow().is_none())
        {
            return Err(RuntimeError::NotFound(format!("no running task for {id}")));
        }
        if let Some(table) = inner.processes.get(id) {
            return Ok(table.clone());
        }
        let args: Vec<String> = inner.created[id].spec["process"]["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|arg| arg.as_str().expect("string").to_owned())
            .collect();
        let pid = inner.pids.get(id).copied().unwrap_or(1);
        Ok(ProcessTable {
            processes: vec![hafen_guest_api::v1::GuestProcess {
                pid,
                sid: pid,
                pgid: pid,
                tpgid: -1,
                state: "S".to_owned(),
                threads: 1,
                comm: args.first().cloned().unwrap_or_default(),
                args,
                ..hafen_guest_api::v1::GuestProcess::default()
            }],
            uptime: std::time::Duration::from_secs(60),
            memory_total: 1 << 30,
        })
    }

    /// Exports whose archive has not been read to its end nor dropped.
    pub(crate) fn exports_open(&self) -> u32 {
        self.inner().exports_open.load(Ordering::SeqCst)
    }

    /// Makes the next export break off with `message` after its first chunk.
    pub(crate) fn fail_export(&self, message: &str) {
        self.inner().fail_export = Some(message.to_owned());
    }

    fn export_now(&self, id: &str) -> Result<Export, RuntimeError> {
        let mut inner = self.inner();
        if !inner.created.contains_key(id) {
            return Err(RuntimeError::NotFound(format!("container {id} not found")));
        }
        let mut files: Vec<(&String, &Vec<u8>)> = inner.files.iter().collect();
        files.sort();
        let mut archive = Vec::new();
        for (path, content) in files {
            let entry = crate::images::archive::file(path.trim_start_matches('/'), content)
                .map_err(|error| RuntimeError::Failed(error.to_string()))?;
            archive.extend(entry);
        }
        archive.extend_from_slice(&crate::images::archive::trailer());
        let fail = inner.fail_export.take();
        let open = Arc::clone(&inner.exports_open);
        open.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = mpsc::channel(1);
        tokio::spawn(async move {
            for (i, chunk) in archive.chunks(512).enumerate() {
                if i == 1
                    && let Some(message) = &fail
                {
                    let _ = sender
                        .send(Err(RuntimeError::Failed(message.clone())))
                        .await;
                    break;
                }
                if sender
                    .send(Ok(Bytes::copy_from_slice(chunk)))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            open.fetch_sub(1, Ordering::SeqCst);
        });
        Ok(receiver)
    }

    /// How many times container `id` was started.
    pub(crate) fn starts(&self, id: &str) -> usize {
        self.inner().starts.get(id).copied().unwrap_or(0)
    }

    /// The IDs of every `task_stats` call so far.
    pub(crate) fn stats_rounds(&self) -> Vec<Vec<String>> {
        self.inner().stats_rounds.clone()
    }

    /// The targets of every `guest_stats` call so far.
    pub(crate) fn guest_rounds(&self) -> Vec<Vec<NetworkTarget>> {
        self.inner().guest_rounds.clone()
    }

    /// `Ok(false)`: the guest reports nothing (older than `ReadStats`); `Err`: it fails.
    pub(crate) fn set_guest_stats(&self, behavior: Result<bool, String>) {
        self.inner().guest_stats = Some(behavior);
    }

    /// Whether volume `name` exists.
    pub(crate) fn has_volume(&self, name: &str) -> bool {
        self.inner().volumes.contains_key(name)
    }

    /// Volume subpath mounts, unmounts and the starts between them, in order.
    pub(crate) fn subpath_log(&self) -> Vec<String> {
        self.inner().subpath_log.clone()
    }

    /// Mounting `subpath` fails with `error` from now on.
    pub(crate) fn fail_subpath(&self, subpath: &str, error: SubpathError) {
        self.inner()
            .subpath_errors
            .insert(subpath.to_owned(), error);
    }

    /// The copy-ups that copied: `(container, path, target)`.
    pub(crate) fn copied(&self) -> Vec<(String, String, String)> {
        self.inner().copied.clone()
    }

    /// Adds a container the daemon did not create, with an exited task if `exit` is given.
    pub(crate) fn adopt(&self, request: CreateRequest, exit: Option<i64>) {
        let mut inner = self.inner();
        if let Some(code) = exit {
            let mut task = Task {
                exit: Arc::new(watch::Sender::new(None)),
                ignores_term: false,
                output: None,
                paused: false,
                pending: Vec::new(),
            };
            finish(&mut task, code);
            inner.tasks.insert(request.id.clone(), task);
        }
        inner.created.insert(request.id.clone(), request);
    }

    /// Adds a container the daemon did not start in this runtime, with a task that is alive.
    pub(crate) fn adopt_alive(&self, request: CreateRequest) {
        let mut inner = self.inner();
        inner.tasks.insert(
            request.id.clone(),
            Task {
                exit: Arc::new(watch::Sender::new(None)),
                ignores_term: false,
                output: None,
                paused: false,
                pending: Vec::new(),
            },
        );
        inner.created.insert(request.id.clone(), request);
    }

    /// Ends the process of `id` with `code`, as if it exited on its own.
    pub(crate) fn exit(&self, id: &str, code: i64) {
        if let Some(task) = self.inner().tasks.get_mut(id) {
            finish(task, code);
        }
    }

    /// How container `id` was started last.
    pub(crate) fn stdio(&self, id: &str) -> Option<Stdio> {
        self.inner().stdio.get(id).copied()
    }

    /// What exec `exec_id` ran.
    pub(crate) fn exec_process(&self, exec_id: &str) -> Option<ExecProcess> {
        self.inner().exec_processes.get(exec_id).cloned()
    }

    /// Makes `check NAME` exit with `code` after writing `output`.
    pub(crate) fn set_check(&self, name: &str, code: i64, output: &str) {
        self.inner()
            .checks
            .insert(name.to_owned(), (code, output.to_owned()));
    }

    /// How many processes were exec'd so far (`docker exec` and health check probes).
    pub(crate) fn exec_count(&self) -> usize {
        self.inner().exec_processes.len()
    }

    /// Every exec'd process so far.
    pub(crate) fn exec_processes(&self) -> Vec<ExecProcess> {
        self.inner().exec_processes.values().cloned().collect()
    }

    /// Signals sent to exec'd processes: exec ID, signal.
    pub(crate) fn exec_kills(&self) -> Vec<(String, i32)> {
        self.inner().exec_kills.clone()
    }

    /// Whether the task of `id` is frozen.
    pub(crate) fn is_paused(&self, id: &str) -> bool {
        self.inner().tasks.get(id).is_some_and(|task| task.paused)
    }

    /// `pause` (true) and `resume` (false) calls so far: container, call.
    pub(crate) fn freezes(&self) -> Vec<(String, bool)> {
        self.inner().freezes.clone()
    }

    /// Makes the next `pause` or `resume` of container `id` fail with `message`, once.
    pub(crate) fn fail_next_freeze(&self, id: &str, message: &str) {
        self.inner()
            .fail_freeze
            .insert(id.to_owned(), message.to_owned());
    }

    /// Terminal resizes so far: container, exec, width, height.
    pub(crate) fn resizes(&self) -> Vec<(String, Option<String>, u32, u32)> {
        self.inner().resizes.clone()
    }
}

fn finish(task: &mut Task, code: i64) {
    end(task, code, false);
}

/// Delivers `signal` to a task's process: a frozen one only takes `SIGKILL` at once.
fn deliver(task: &mut Task, signal: i32) {
    if task.paused && signal != SIGKILL {
        task.pending.push(signal);
    } else if signal == SIGKILL || !task.ignores_term {
        finish(task, 128 + i64::from(signal));
    }
}

fn end(task: &mut Task, code: i64, oom_killed: bool) {
    task.output = None;
    set_exit(&task.exit, code, oom_killed);
}

fn set_exit(exit: &watch::Sender<Option<Exit>>, code: i64, oom_killed: bool) {
    exit.send_if_modified(|exit| {
        if exit.is_some() {
            return false;
        }
        *exit = Some(Exit {
            code,
            at: SystemTime::now(),
            oom_killed,
        });
        true
    });
}

/// Largest piece `flood` writes at a time, like a read of the guest's stdio relay.
const FLOOD_PIECE: usize = 32 << 10;

/// `len` bytes of `flood`'s output on stream `seed` (0: stdout, 1: stderr) from byte `offset`:
/// printable ASCII lines, so the `json-file` log holds them unchanged.
pub(crate) fn flood(seed: usize, offset: usize, len: usize) -> Bytes {
    (offset..offset + len)
        .map(|i| {
            let i = i + 13 * seed;
            if i % 61 == 60 {
                b'\n'
            } else {
                b'!' + u8::try_from(i % 90).expect("< 90")
            }
        })
        .collect()
}

/// `flood OUT ERR [CODE]`: writes the output in pieces as the reader takes it, then exits.
fn spawn_flood(args: &[String], stream: OutputStream, task: &mut Task) {
    let size = |index: usize| args.get(index).map_or(0, |n| n.parse().expect("a number"));
    let (out, err) = (size(1), size(2));
    let code = args
        .get(3)
        .map_or(0, |code| code.parse().expect("exit code"));
    let output = task.output.take().expect("just set");
    let exit = Arc::clone(&task.exit);
    tokio::spawn(async move {
        let mut sent = [0; 2];
        let mut turn = 0;
        while sent[0] < out || sent[1] < err {
            let (stream, total, seed) = if (turn % 4 != 3 || sent[1] >= err) && sent[0] < out {
                (OutputStream::Stdout, out, 0)
            } else {
                (stream, err, 1)
            };
            turn += 1;
            let done = &mut sent[seed];
            let piece = (total - *done).min(FLOOD_PIECE);
            let data = flood(seed, *done, piece);
            *done += piece;
            if output.send(Output { stream, data }).await.is_err() {
                break;
            }
        }
        drop(output);
        set_exit(&exit, code, false);
    });
}

/// Runs the fake process `args` with `stdio`: its task and its streams.
fn spawn(args: &[String], stdio: Stdio) -> Result<(Task, ProcessIo), RuntimeError> {
    let immediate_exit = match args[0].as_str() {
        "missing" => {
            return Err(RuntimeError::Failed(
                "failed to create task: exec: \"missing\": executable file not found in $PATH"
                    .to_owned(),
            ));
        }
        "noexec" => {
            return Err(RuntimeError::Failed(
                "failed to create task: exec: \"noexec\": permission denied".to_owned(),
            ));
        }
        "true" | "oom" | "echo" | "warn" => Some(0),
        "exit" | "emit" => Some(args[1].parse().expect("exit code")),
        _ => None,
    };
    let (output, receiver) = mpsc::channel(64);
    let (stdin_sender, input) = if stdio.stdin {
        let (sender, receiver) = mpsc::channel::<Bytes>(16);
        (Some(sender), Some(receiver))
    } else {
        (None, None)
    };
    let line = || Bytes::from(format!("{}\n", args[1..].join(" ")));
    let stream = if stdio.terminal {
        OutputStream::Stdout
    } else {
        OutputStream::Stderr
    };
    match args[0].as_str() {
        "emit" => {
            let text = args[2..].join(" ");
            if !text.is_empty() {
                let _ = output.try_send(Output {
                    stream: OutputStream::Stdout,
                    data: Bytes::from(text),
                });
            }
        }
        "echo" | "chatty" => {
            let _ = output.try_send(Output {
                stream: OutputStream::Stdout,
                data: line(),
            });
        }
        "warn" => {
            let _ = output.try_send(Output {
                stream,
                data: line(),
            });
        }
        _ => {}
    }
    let mut task = Task {
        exit: Arc::new(watch::Sender::new(None)),
        ignores_term: args[0] == "ignore-term",
        output: Some(output),
        paused: false,
        pending: Vec::new(),
    };
    if args[0] == "flood" {
        spawn_flood(args, stream, &mut task);
    }
    if args[0] == "cat" {
        let mut input = input.unwrap_or_else(|| mpsc::channel(1).1);
        let output = task.output.take().expect("just set");
        let exit = Arc::clone(&task.exit);
        let mut exited = exit.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    data = input.recv() => {
                        let Some(data) = data else { break };
                        let chunk = Output { stream: OutputStream::Stdout, data };
                        if output.send(chunk).await.is_err() {
                            break;
                        }
                    }
                    () = async {
                        let _ = exited.wait_for(Option::is_some).await.map(drop);
                    } => return,
                }
            }
            drop(output);
            set_exit(&exit, 0, false);
        });
    }
    match (immediate_exit, args[0].as_str()) {
        (Some(_), "oom") => end(&mut task, 128 + i64::from(SIGKILL), true),
        (Some(code), _) => finish(&mut task, code),
        (None, _) => {}
    }
    Ok((
        task,
        ProcessIo {
            stdin: stdin_sender,
            output: receiver,
        },
    ))
}

#[expect(
    clippy::unused_self,
    clippy::unnecessary_wraps,
    reason = "the synchronous halves of the trait methods keep their signatures"
)]
impl FakeRuntime {
    fn image_now(&self, reference: &str) -> Result<Option<Image>, RuntimeError> {
        let known = ["alpine", "alpine:latest", "busybox", "busybox:latest"];
        // `checked`: an image with a `HEALTHCHECK`.
        let checked = reference == "checked";
        // `amd64-only`: an image for another architecture than the host's.
        let foreign = reference == "amd64-only";
        let reference = if checked || foreign {
            "alpine"
        } else {
            reference
        };
        let id_prefix = reference.strip_prefix("sha256:").unwrap_or(reference);
        let by_id = IMAGE_ID.starts_with(reference)
            || (!id_prefix.is_empty()
                && IMAGE_ID
                    .trim_start_matches("sha256:")
                    .starts_with(id_prefix));
        if !known.contains(&reference) && !by_id {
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
                healthcheck: checked.then(|| {
                    serde_json::json!({
                        "Test": ["CMD", "check", "image"],
                        "Interval": 2_000_000_000_i64,
                        "Retries": 2,
                    })
                }),
                ..ImageConfig::default()
            },
            platform: if foreign {
                Platform::new("linux", "amd64", "")
            } else {
                Platform::new("linux", "arm64", "v8")
            },
            source: None,
        }))
    }

    fn create_now(&self, request: CreateRequest) -> Result<(), RuntimeError> {
        self.inner().created.insert(request.id.clone(), request);
        Ok(())
    }

    fn read_files_now(
        &self,
        id: &str,
        paths: &[&str],
    ) -> Result<Vec<Option<Vec<u8>>>, RuntimeError> {
        let inner = self.inner();
        if !inner.created.contains_key(id) {
            return Err(RuntimeError::NotFound(format!("container {id} not found")));
        }
        Ok(paths
            .iter()
            .map(|path| inner.files.get(*path).cloned())
            .collect())
    }

    fn start_now(
        &self,
        id: &str,
        user: &ProcessUser,
        env: Option<&[String]>,
        stdio: Stdio,
    ) -> Result<Started, RuntimeError> {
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
        if let Some(message) = inner.fail_start.remove(id) {
            return Err(RuntimeError::Failed(message));
        }
        let (task, io) = spawn(&args, stdio)?;
        inner.users.insert(id.to_owned(), user.clone());
        match env {
            Some(env) => inner.start_env.insert(id.to_owned(), env.to_vec()),
            None => inner.start_env.remove(id),
        };
        inner.stdio.insert(id.to_owned(), stdio);
        *inner.starts.entry(id.to_owned()).or_default() += 1;
        inner.tasks.insert(id.to_owned(), task);
        inner.next_pid += 1;
        let pid = 1000 + inner.next_pid;
        inner.pids.insert(id.to_owned(), pid);
        Ok(Started { pid, io })
    }

    fn exec_now(
        &self,
        id: &str,
        exec_id: &str,
        process: ExecProcess,
        stdio: Stdio,
    ) -> Result<Started, RuntimeError> {
        let mut inner = self.inner();
        let Some(task) = inner
            .tasks
            .get(id)
            .filter(|task| task.exit.borrow().is_none())
        else {
            return Err(RuntimeError::NotFound(format!("no running task for {id}")));
        };
        if task.paused {
            return Err(RuntimeError::Failed(format!("task {id} is paused")));
        }
        let args = if process.args.first().is_some_and(|arg| arg == "check") {
            let name = process.args.get(1).cloned().unwrap_or_default();
            let (code, output) = inner.checks.get(&name).cloned().unwrap_or_default();
            vec!["emit".to_owned(), code.to_string(), output]
        } else {
            process.args.clone()
        };
        let (task, io) = spawn(&args, stdio)?;
        inner.execs.insert(exec_id.to_owned(), task);
        inner.exec_processes.insert(exec_id.to_owned(), process);
        inner.next_pid += 1;
        Ok(Started {
            pid: 1000 + inner.next_pid,
            io,
        })
    }

    fn resize_now(
        &self,
        id: &str,
        exec_id: Option<&str>,
        width: u32,
        height: u32,
    ) -> Result<(), RuntimeError> {
        self.inner()
            .resizes
            .push((id.to_owned(), exec_id.map(str::to_owned), width, height));
        Ok(())
    }

    fn kill_now(&self, id: &str, signal: i32) -> Result<(), RuntimeError> {
        let mut inner = self.inner();
        if let Some(message) = inner.fail_signal.remove(id) {
            return Err(RuntimeError::Failed(message));
        }
        let task = inner
            .tasks
            .get_mut(id)
            .filter(|task| task.exit.borrow().is_none())
            .ok_or_else(|| RuntimeError::NotFound(format!("no running task for {id}")))?;
        deliver(task, signal);
        Ok(())
    }

    fn freeze_now(&self, id: &str, pause: bool) -> Result<(), RuntimeError> {
        let mut inner = self.inner();
        inner.freezes.push((id.to_owned(), pause));
        if let Some(message) = inner.fail_freeze.remove(id) {
            return Err(RuntimeError::Failed(message));
        }
        let task = inner
            .tasks
            .get_mut(id)
            .filter(|task| task.exit.borrow().is_none())
            .ok_or_else(|| RuntimeError::NotFound(format!("no running task for {id}")))?;
        task.paused = pause;
        if !pause {
            for signal in std::mem::take(&mut task.pending) {
                deliver(task, signal);
            }
        }
        Ok(())
    }

    fn kill_exec_now(&self, exec_id: &str, signal: i32) -> Result<(), RuntimeError> {
        let mut inner = self.inner();
        inner.exec_kills.push((exec_id.to_owned(), signal));
        let task = inner
            .execs
            .get_mut(exec_id)
            .filter(|task| task.exit.borrow().is_none())
            .ok_or_else(|| RuntimeError::NotFound(format!("no running exec {exec_id}")))?;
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
        if let Some(message) = inner.fail_remove.remove(id) {
            return Err(RuntimeError::Failed(message));
        }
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

    /// A created container's sizes: [`FAKE_RW_SIZE`] over [`FAKE_IMAGE_SIZE`].
    fn layer_size(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<LayerSize>, RuntimeError>> + Send {
        let known = self.inner().created.contains_key(id);
        std::future::ready(Ok(known.then_some(LayerSize {
            rw: FAKE_RW_SIZE,
            root_fs: FAKE_RW_SIZE + FAKE_IMAGE_SIZE,
        })))
    }

    /// A created container added `/foo/bar`.
    fn changes(
        &self,
        id: &str,
        _started: bool,
    ) -> impl Future<Output = Result<Vec<Change>, RuntimeError>> + Send {
        let known = self.inner().created.contains_key(id);
        std::future::ready(if known {
            Ok(vec![
                Change {
                    path: "/foo".to_owned(),
                    kind: ChangeKind::Add,
                },
                Change {
                    path: "/foo/bar".to_owned(),
                    kind: ChangeKind::Add,
                },
            ])
        } else {
            Err(RuntimeError::NotFound(format!("no container {id}")))
        })
    }

    fn read_files(
        &self,
        id: &str,
        paths: &[&str],
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, RuntimeError>> + Send {
        std::future::ready(self.read_files_now(id, paths))
    }

    fn start(
        &self,
        id: &str,
        user: &ProcessUser,
        env: Option<&[String]>,
        stdio: Stdio,
    ) -> impl Future<Output = Result<Started, RuntimeError>> + Send {
        self.inner().subpath_log.push(format!("start {id}"));
        std::future::ready(self.start_now(id, user, env, stdio))
    }

    fn exec(
        &self,
        id: &str,
        exec_id: &str,
        process: ExecProcess,
        stdio: Stdio,
    ) -> impl Future<Output = Result<Started, RuntimeError>> + Send {
        std::future::ready(self.exec_now(id, exec_id, process, stdio))
    }

    async fn wait_exec(&self, _id: &str, exec_id: &str) -> Result<Exit, RuntimeError> {
        let mut exit = self
            .inner()
            .execs
            .get(exec_id)
            .ok_or_else(|| RuntimeError::NotFound(format!("no exec {exec_id}")))?
            .exit
            .subscribe();
        let exit = exit
            .wait_for(Option::is_some)
            .await
            .map_err(|_| RuntimeError::Failed("exec deleted while running".to_owned()))?;
        Ok(exit.expect("waited for an exit"))
    }

    fn resize(
        &self,
        id: &str,
        exec_id: Option<&str>,
        width: u32,
        height: u32,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(self.resize_now(id, exec_id, width, height))
    }

    fn kill(&self, id: &str, signal: i32) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(self.kill_now(id, signal))
    }

    async fn processes(&self, id: &str) -> Result<ProcessTable, RuntimeError> {
        let gate = self.inner().processes_gate.clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        self.processes_now(id)
    }

    fn kill_exec(
        &self,
        _id: &str,
        exec_id: &str,
        signal: i32,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(self.kill_exec_now(exec_id, signal))
    }

    fn pause(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(self.freeze_now(id, true))
    }

    fn resume(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        std::future::ready(self.freeze_now(id, false))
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

    fn task_stats(
        &self,
        ids: &[String],
    ) -> impl Future<Output = Result<HashMap<String, TaskStats>, RuntimeError>> + Send {
        let mut inner = self.inner();
        inner.stats_rounds.push(ids.to_vec());
        let round = inner.stats_rounds.len() as u64;
        let stats = ids
            .iter()
            .filter(|id| {
                inner
                    .tasks
                    .get(*id)
                    .is_some_and(|task| task.exit.borrow().is_none())
            })
            .map(|id| {
                let stats = TaskStats {
                    read: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + round),
                    pids: PidsStats {
                        current: 1,
                        limit: 0,
                    },
                    cpu: CpuStats {
                        cpu_usage: CpuUsage {
                            total_usage: round * 1_000_000,
                            ..CpuUsage::default()
                        },
                        ..CpuStats::default()
                    },
                    memory: MemoryStats {
                        usage: 4096,
                        limit: u64::MAX,
                        stats: BTreeMap::from([("inactive_file".to_owned(), 1024)]),
                        ..MemoryStats::default()
                    },
                    ..TaskStats::default()
                };
                (id.clone(), stats)
            })
            .collect();
        std::future::ready(Ok(stats))
    }

    fn guest_stats(
        &self,
        targets: Vec<NetworkTarget>,
    ) -> impl Future<Output = Result<Option<GuestStats>, RuntimeError>> + Send {
        let mut inner = self.inner();
        inner.guest_rounds.push(targets.clone());
        let round = inner.guest_rounds.len() as u64;
        let result = match inner.guest_stats.clone().unwrap_or(Ok(true)) {
            Err(message) => Err(RuntimeError::Failed(message)),
            Ok(false) => Ok(None),
            Ok(true) => Ok(Some(GuestStats {
                system_usage: round * 10_000_000,
                online_cpus: 2,
                networks: targets
                    .iter()
                    .map(|target| {
                        target
                            .interfaces
                            .iter()
                            .map(|name| {
                                let stats = NetworkStats {
                                    rx_bytes: u64::from(target.pid),
                                    ..NetworkStats::default()
                                };
                                (name.clone(), stats)
                            })
                            .collect()
                    })
                    .collect(),
            })),
        };
        std::future::ready(result)
    }

    fn export(&self, id: &str) -> impl Future<Output = Result<Export, RuntimeError>> + Send {
        std::future::ready(self.export_now(id))
    }

    fn stat_path(
        &self,
        target: Target,
    ) -> impl Future<Output = Result<PathStat, CopyError>> + Send {
        let stat = self.copy_stat(&target);
        self.inner().copies.push(Copy {
            target,
            options: None,
            data: Vec::new(),
        });
        std::future::ready(stat)
    }

    /// The "archive" is the file's content (or nothing for a directory).
    fn archive_path(
        &self,
        target: Target,
    ) -> impl Future<Output = Result<(PathStat, Archive), CopyError>> + Send {
        std::future::ready(self.copy_stat(&target).map(|stat| {
            let path = format!("/{}", target.path.trim_start_matches('/'));
            let content = self.inner().files.get(&path).cloned().unwrap_or_default();
            self.inner().copies.push(Copy {
                target,
                options: None,
                data: Vec::new(),
            });
            let (sender, receiver) = mpsc::channel(1);
            sender
                .try_send(Ok(Bytes::from(content)))
                .expect("room for one chunk");
            (stat, receiver)
        }))
    }

    /// Extracts into `/` or a `.` path only (the directories the fake has); a file is not a
    /// directory.
    async fn extract_to_dir(
        &self,
        target: Target,
        options: PutOptions,
        mut archive: Archive,
    ) -> Result<(), CopyError> {
        let stat = self.copy_stat(&target)?;
        let mut data = Vec::new();
        while let Some(chunk) = archive.recv().await {
            data.extend_from_slice(&chunk.map_err(CopyError::Failed)?);
        }
        self.inner().copies.push(Copy {
            target,
            options: Some(options),
            data,
        });
        if stat.mode & 0o170_000 != 0o040_000 {
            return Err(CopyError::InvalidParameter(
                "extraction point is not a directory".to_owned(),
            ));
        }
        Ok(())
    }

    fn list(&self) -> impl Future<Output = Result<Vec<RuntimeContainer>, RuntimeError>> + Send {
        let inner = self.inner();
        let mut listed: Vec<RuntimeContainer> = inner
            .created
            .keys()
            .map(|id| RuntimeContainer {
                id: id.clone(),
                task: inner.tasks.get(id).map(|task| match *task.exit.borrow() {
                    None => TaskState::Alive,
                    Some(exit) => TaskState::Exited {
                        code: exit.code,
                        at: exit.at,
                    },
                }),
            })
            .collect();
        listed.sort_by(|a, b| a.id.cmp(&b.id));
        std::future::ready(Ok(listed))
    }
}

impl VolumeRuntime for FakeRuntime {
    fn create_volume(
        &self,
        volume: NewVolume,
    ) -> impl Future<Output = Result<VolumeInfo, RuntimeError>> + Send {
        let mut inner = self.inner();
        let info = inner
            .volumes
            .entry(volume.name.clone())
            .or_insert_with(|| VolumeInfo {
                mountpoint: format!("/volumes/{}", volume.name),
                name: volume.name,
                driver: volume.driver,
                options: volume.options,
                labels: volume.labels,
                created: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_765_000_000),
            })
            .clone();
        std::future::ready(Ok(info))
    }

    fn volume(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<VolumeInfo>, RuntimeError>> + Send {
        std::future::ready(Ok(self.inner().volumes.get(name).cloned()))
    }

    fn volumes(&self) -> impl Future<Output = Result<Vec<VolumeInfo>, RuntimeError>> + Send {
        std::future::ready(Ok(self.inner().volumes.values().cloned().collect()))
    }

    fn remove_volume(&self, name: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        let mut inner = self.inner();
        let result = match inner.volumes.remove(name) {
            Some(volume) => {
                inner.filled.remove(&volume.mountpoint);
                Ok(())
            }
            None => Err(RuntimeError::NotFound(format!("volume {name} not found"))),
        };
        std::future::ready(result)
    }

    fn copy_up(
        &self,
        id: &str,
        path: &str,
        target: &str,
    ) -> impl Future<Output = Result<bool, RuntimeError>> + Send {
        let mut inner = self.inner();
        let prefix = format!("{path}/");
        let has_content = inner.files.keys().any(|file| file.starts_with(&prefix));
        let copied = has_content && !inner.filled.contains(target);
        if copied {
            inner.filled.insert(target.to_owned());
            inner
                .copied
                .push((id.to_owned(), path.to_owned(), target.to_owned()));
        }
        std::future::ready(Ok(copied))
    }

    fn mount_subpaths(
        &self,
        id: &str,
        mounts: Vec<SubpathMount>,
    ) -> impl Future<Output = Result<(), SubpathError>> + Send {
        let mut inner = self.inner();
        let entries: Vec<String> = mounts
            .iter()
            .map(|m| format!("{}:{}:{}", m.index, m.base, m.subpath))
            .collect();
        inner
            .subpath_log
            .push(format!("mount {id} {}", entries.join(" ")));
        let failed = mounts
            .iter()
            .find_map(|m| inner.subpath_errors.get(&m.subpath).cloned());
        std::future::ready(failed.map_or(Ok(()), Err))
    }

    fn unmount_subpaths(&self, id: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        self.inner().subpath_log.push(format!("unmount {id}"));
        std::future::ready(Ok(()))
    }

    fn unmount_all_subpaths(&self) -> impl Future<Output = Result<(), RuntimeError>> + Send {
        self.inner().subpath_log.push("unmount all".to_owned());
        std::future::ready(Ok(()))
    }
}
