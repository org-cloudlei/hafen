//! `GET /containers/{id}/stats` (`docker stats`), as Moby v28.5.2 serves it.
//!
//! What a sample holds, and where it comes from:
//!
//! | Field | Source |
//! |---|---|
//! | `read`, `cpu_stats.cpu_usage`, `throttling_data`, `memory_stats`, `pids_stats`, `blkio_stats` | the container's cgroup through containerd (`tasks.Metrics`), mapped as Moby's `statsV2` ([`TaskStats`]) |
//! | `cpu_stats.system_cpu_usage`, `online_cpus` | the guest's `/proc/stat`, as Moby reads the host's ([`GuestStats`]) |
//! | `networks` | `/proc/<pid>/net/dev` of the container's network namespace, only the interfaces of its endpoints (as Moby's sandbox statistics), not with `NetworkDisabled` |
//! | `memory_stats.limit` | `memory.max`, at most the VM's memory (`/info`'s `MemTotal`, as Moby clamps to the machine's memory) |
//! | `name`, `id`, `preread`, `precpu_stats` | the container, and the previous sample of the same request |
//!
//! Nothing else is reported: Moby leaves `num_procs`, `storage_stats`, the other `blkio_stats`
//! lists, `percpu_usage` and `max_usage` unset on cgroup v2 Linux, and so does Hafen.
//!
//! Sampling follows Moby's collector: one task samples every container that has a subscriber,
//! then sleeps for a second; it only runs while a subscriber exists, so an idle daemon never
//! samples. All containers of one round share one containerd call and one guest call. Each
//! request gets the samples through a bounded channel (a slow client skips samples) and ends when
//! its client goes away, after its one sample (`stream=false`), or when the container is removed.
//!
//! Requests:
//! - `stream=false` on a container without a running task (created, exited, restarting) answers
//!   at once with an empty sample (only `name` and `id`).
//! - `one-shot=true` (with `stream=false`) samples once, now, without a previous sample.
//! - `stream=false` otherwise waits for two samples and answers with the second, so `precpu_stats`
//!   is set (about one to two seconds).
//! - `stream=true` (the default) sends every sample, from the next one on; a container without a
//!   running task gets empty samples.

mod collector;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use hyper::{Response, StatusCode};
use serde::{Serialize, Serializer};
use serde_json::Value;
use tokio::sync::mpsc;

pub(crate) use self::collector::Collector;
use self::collector::Subscription;
use super::network::Mode;
use super::runtime::ContainerRuntime;
use super::{Container, Containers, Error, Status};
use crate::networks::driver::NetworkDriver;
use crate::query::Query;
use crate::{ApiResponse, body, time};

/// How long the collector waits between two rounds (Moby's collector interval).
pub(crate) const INTERVAL: Duration = Duration::from_secs(1);

/// How long one round may take in the runtime (containerd, then the guest), so a hanging call
/// cannot stop the collector.
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(10);

/// How many `container:` network modes are followed to the namespace's owner.
const MAX_NETWORK_HOPS: usize = 8;

#[expect(
    clippy::ref_option,
    reason = "serde's serialize_with passes a reference to the field"
)]
fn go_time<S: Serializer>(time: &Option<SystemTime>, serializer: S) -> Result<S::Ok, S::Error> {
    match time {
        Some(time) => serializer.serialize_str(&time::rfc3339_nanos(*time)),
        None => serializer.serialize_str(time::GO_ZERO_TIME),
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// `container.StatsResponse`, in Moby's field order. Go's `omitempty` has no effect on structs,
/// so every nested object is always present.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct StatsResponse {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// When the sample was taken; Go's zero time without one.
    #[serde(serialize_with = "go_time")]
    pub read: Option<SystemTime>,
    #[serde(serialize_with = "go_time")]
    pub preread: Option<SystemTime>,
    pub pids_stats: PidsStats,
    pub blkio_stats: BlkioStats,
    /// Windows only.
    pub num_procs: u32,
    /// Windows only.
    pub storage_stats: StorageStats,
    pub cpu_stats: CpuStats,
    pub precpu_stats: CpuStats,
    pub memory_stats: MemoryStats,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub networks: BTreeMap<String, NetworkStats>,
}

/// `container.PidsStats`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct PidsStats {
    #[serde(skip_serializing_if = "is_zero")]
    pub current: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub limit: u64,
}

/// `container.BlkioStatEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlkioStatEntry {
    pub major: u64,
    pub minor: u64,
    pub op: String,
    pub value: u64,
}

/// `container.BlkioStats`; `None` encodes as Go's nil slice, `null`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BlkioStats {
    pub io_service_bytes_recursive: Option<Vec<BlkioStatEntry>>,
    pub io_serviced_recursive: Option<Vec<BlkioStatEntry>>,
    pub io_queue_recursive: Option<Vec<BlkioStatEntry>>,
    pub io_service_time_recursive: Option<Vec<BlkioStatEntry>>,
    pub io_wait_time_recursive: Option<Vec<BlkioStatEntry>>,
    pub io_merged_recursive: Option<Vec<BlkioStatEntry>>,
    pub io_time_recursive: Option<Vec<BlkioStatEntry>>,
    pub sectors_recursive: Option<Vec<BlkioStatEntry>>,
}

/// `container.StorageStats` (Windows only; always `{}` here).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct StorageStats {
    #[serde(skip_serializing_if = "is_zero")]
    pub read_count_normalized: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub read_size_bytes: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub write_count_normalized: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub write_size_bytes: u64,
}

/// `container.CPUUsage`, in nanoseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CpuUsage {
    pub total_usage: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub percpu_usage: Vec<u64>,
    pub usage_in_kernelmode: u64,
    pub usage_in_usermode: u64,
}

/// `container.ThrottlingData`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ThrottlingData {
    pub periods: u64,
    pub throttled_periods: u64,
    pub throttled_time: u64,
}

/// `container.CPUStats`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CpuStats {
    pub cpu_usage: CpuUsage,
    /// The guest's CPU time in nanoseconds.
    #[serde(rename = "system_cpu_usage", skip_serializing_if = "is_zero")]
    pub system_usage: u64,
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub online_cpus: u32,
    pub throttling_data: ThrottlingData,
}

/// `container.MemoryStats`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MemoryStats {
    #[serde(skip_serializing_if = "is_zero")]
    pub usage: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub max_usage: u64,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub stats: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "is_zero")]
    pub failcnt: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub limit: u64,
    #[serde(rename = "commitbytes", skip_serializing_if = "is_zero")]
    pub commit: u64,
    #[serde(rename = "commitpeakbytes", skip_serializing_if = "is_zero")]
    pub commit_peak: u64,
    #[serde(rename = "privateworkingset", skip_serializing_if = "is_zero")]
    pub private_working_set: u64,
}

/// `container.NetworkStats` of one interface.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct NetworkStats {
    pub rx_bytes: u64,
    pub rx_packets: u64,
    pub rx_errors: u64,
    pub rx_dropped: u64,
    pub tx_bytes: u64,
    pub tx_packets: u64,
    pub tx_errors: u64,
    pub tx_dropped: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub endpoint_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub instance_id: String,
}

/// What the runtime reports about a running task's cgroup, already in Docker's terms (see
/// [`ContainerRuntime::task_stats`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStats {
    /// When the runtime read the cgroup.
    pub read: SystemTime,
    pub pids: PidsStats,
    pub blkio: BlkioStats,
    /// CPU usage and throttling; `system_usage` and `online_cpus` stay unset.
    pub cpu: CpuStats,
    /// Usage, `memory.max` (not clamped yet), `memory.stat` and the OOM count.
    pub memory: MemoryStats,
}

impl Default for TaskStats {
    fn default() -> Self {
        Self {
            read: SystemTime::UNIX_EPOCH,
            pids: PidsStats::default(),
            blkio: BlkioStats::default(),
            cpu: CpuStats::default(),
            memory: MemoryStats::default(),
        }
    }
}

/// A container's network namespace, as the guest reads it: through its process `pid`, only the
/// `interfaces` of its endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkTarget {
    pub pid: u32,
    pub interfaces: Vec<String>,
}

/// What the guest reports for one sampling round (see [`ContainerRuntime::guest_stats`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuestStats {
    /// The guest's CPU time in nanoseconds (Moby's `system_cpu_usage`).
    pub system_usage: u64,
    pub online_cpus: u32,
    /// Per target, in order: the interfaces found (none if the process is gone).
    pub networks: Vec<BTreeMap<String, NetworkStats>>,
}

/// One sample of a container, before the request adds its name and previous sample.
pub(crate) type Sample = Arc<StatsResponse>;

/// The sample Moby reports for a container without a running task: everything unset.
fn empty() -> StatsResponse {
    StatsResponse::default()
}

/// A sample from the task's cgroup statistics, the guest's CPU time (`None` from a guest that
/// cannot report it) and the container's interfaces (`None` with `NetworkDisabled`). The memory
/// limit is clamped to `machine_memory` unless that is unknown (0).
pub(crate) fn sample(
    task: TaskStats,
    system: Option<(u64, u32)>,
    networks: Option<BTreeMap<String, NetworkStats>>,
    machine_memory: u64,
) -> StatsResponse {
    let mut cpu_stats = task.cpu;
    if let Some((usage, cpus)) = system {
        cpu_stats.system_usage = usage;
        cpu_stats.online_cpus = cpus;
    }
    let mut memory_stats = task.memory;
    if machine_memory > 0 && memory_stats.limit > machine_memory {
        memory_stats.limit = machine_memory;
    }
    StatsResponse {
        read: Some(task.read),
        pids_stats: task.pids,
        blkio_stats: task.blkio,
        cpu_stats,
        memory_stats,
        networks: networks.unwrap_or_default(),
        ..StatsResponse::default()
    }
}

/// A sample as Moby's `json.Encoder` writes it: compact, ending with a newline.
fn encode(stats: &StatsResponse) -> Bytes {
    let mut json = serde_json::to_vec(stats).unwrap_or_else(|_| b"{}".to_vec());
    json.push(b'\n');
    Bytes::from(json)
}

/// Whether a container has a task to sample: running (Moby's `IsRunning` without
/// `IsRestarting`). A paused container keeps its task and its PID.
fn has_task(status: Status, pid: u32) -> bool {
    pid != 0 && !matches!(status, Status::Restarting | Status::Exited | Status::Dead)
}

/// The previous sample of one request (Moby's `preCPUStats`, `preRead`).
#[derive(Debug, Default)]
struct Previous {
    cpu: CpuStats,
    read: Option<SystemTime>,
}

impl Previous {
    /// `sample` with this request's container name, ID and previous sample; remembers it.
    fn chain(&mut self, sample: &StatsResponse, name: String, id: &str) -> StatsResponse {
        let mut frame = sample.clone();
        frame.name = name;
        id.clone_into(&mut frame.id);
        frame.precpu_stats = std::mem::take(&mut self.cpu);
        frame.preread = self.read.take();
        self.cpu = frame.cpu_stats.clone();
        self.read = frame.read;
        frame
    }
}

impl<R: ContainerRuntime, N: NetworkDriver> Containers<R, N> {
    /// `GET /containers/{id}/stats`. `machine_memory` is the VM's memory (`/info`'s `MemTotal`).
    pub(crate) async fn stats(
        self: &Arc<Self>,
        reference: &str,
        query: &Query,
        machine_memory: u64,
    ) -> Result<ApiResponse, Error> {
        let container = self.get(reference)?;
        // `BoolValueOrDefault`: a missing `stream` streams, an empty one does not. `one-shot` is
        // read from API 1.41 on, below Hafen's minimum.
        let stream = query.get("stream").is_none() || query.bool("stream");
        let one_shot = query.bool("one-shot");
        if stream && one_shot {
            return Err(Error::InvalidParameter(
                "cannot have stream=true and one-shot=true".to_owned(),
            ));
        }
        self.stats.set_machine_memory(machine_memory);
        let state = container.state();
        let id = container.id().to_owned();
        if !stream && !has_task(state.status, state.pid) {
            let frame = Previous::default().chain(&empty(), container.record.name.get(), &id);
            return Ok(stats_response(stream, body::full(encode(&frame))));
        }
        if one_shot {
            let (_, result) = self
                .sample_round(std::slice::from_ref(&id))
                .await
                .pop()
                .unwrap_or_else(|| (id.clone(), Ok(empty())));
            let sample = result.map_err(Error::Internal)?;
            let frame = Previous::default().chain(&sample, container.record.name.get(), &id);
            return Ok(stats_response(stream, body::full(encode(&frame))));
        }
        let (subscription, start) = self.stats.subscribe(&id);
        if start {
            tokio::spawn(Arc::clone(self).collect());
        }
        let (sender, body) = body::stream(1);
        tokio::spawn(forward(container, subscription, sender, stream));
        Ok(stats_response(stream, body))
    }

    /// The collector: samples every subscribed container, publishes, sleeps; until no
    /// subscriber is left.
    async fn collect(self: Arc<Self>) {
        while let Some(ids) = self.stats.round() {
            for (id, result) in self.sample_round(&ids).await {
                let sample = result.unwrap_or_else(|error| {
                    tracing::warn!(container = %id, %error, "collecting stats failed");
                    empty()
                });
                self.stats.publish(&id, Arc::new(sample));
            }
            tokio::time::sleep(INTERVAL).await;
        }
    }

    /// Samples the containers `ids` (Moby's `GetContainerStats` for each): one runtime call for
    /// the cgroups of those with a task, one for the guest. A container without a task gets an
    /// empty sample, a removed one none. Errors are per container (Moby logs them, the
    /// collector publishes an empty sample, `one-shot` fails).
    async fn sample_round(&self, ids: &[String]) -> Vec<(String, Result<StatsResponse, String>)> {
        let mut results = Vec::with_capacity(ids.len());
        let mut live = Vec::new();
        for id in ids {
            let Ok(container) = self.get_by_id(id) else {
                continue;
            };
            let state = container.state();
            if has_task(state.status, state.pid) {
                live.push(container);
            } else {
                results.push((id.clone(), Ok(empty())));
            }
        }
        if live.is_empty() {
            return results;
        }
        let live_ids: Vec<String> = live.iter().map(|c| c.id().to_owned()).collect();
        let mut tasks =
            match tokio::time::timeout(SAMPLE_TIMEOUT, self.runtime.task_stats(&live_ids)).await {
                Ok(Ok(tasks)) => tasks,
                Ok(Err(error)) => return failed(results, &live_ids, &error.to_string()),
                Err(_) => return failed(results, &live_ids, "the runtime did not answer in time"),
            };
        // The tasks that answered, with their network target's index.
        let mut sampled = Vec::new();
        let mut targets = Vec::new();
        for container in live {
            let Some(task) = tasks.remove(container.id()) else {
                // The task is gone (exited meanwhile): Moby's "not found" → an empty sample.
                results.push((container.id().to_owned(), Ok(empty())));
                continue;
            };
            let target = self.network_target(&container).map(|target| {
                targets.push(target);
                targets.len() - 1
            });
            sampled.push((container, task, target));
        }
        if sampled.is_empty() {
            return results;
        }
        let sampled_ids =
            || -> Vec<String> { sampled.iter().map(|(c, ..)| c.id().to_owned()).collect() };
        let guest =
            match tokio::time::timeout(SAMPLE_TIMEOUT, self.runtime.guest_stats(targets)).await {
                Ok(Ok(guest)) => guest,
                Ok(Err(error)) => return failed(results, &sampled_ids(), &error.to_string()),
                Err(_) => {
                    return failed(results, &sampled_ids(), "the guest did not answer in time");
                }
            };
        if guest.is_none() {
            self.stats.warn_old_guest();
        }
        let machine_memory = self.stats.machine_memory();
        for (container, task, target) in sampled {
            let system = guest.as_ref().map(|g| (g.system_usage, g.online_cpus));
            let networks = (!network_disabled(&container)).then(|| {
                target
                    .and_then(|index| guest.as_ref()?.networks.get(index).cloned())
                    .unwrap_or_default()
            });
            results.push((
                container.id().to_owned(),
                Ok(sample(task, system, networks, machine_memory)),
            ));
        }
        results
    }

    /// The network namespace to read for `container`: its own process, and the interfaces of
    /// the container that owns the namespace (itself, or the one its `container:` mode joins,
    /// as Moby's `getNetworkSandboxID` follows it). `None` without an interface to read.
    fn network_target(&self, container: &Arc<Container>) -> Option<NetworkTarget> {
        if network_disabled(container) {
            return None;
        }
        let mut owner = Arc::clone(container);
        for _ in 0..MAX_NETWORK_HOPS {
            let Mode::Container(other) = owner.net_state().mode else {
                break;
            };
            owner = self.get(&other).ok()?;
        }
        let interfaces: Vec<String> = owner
            .net_state()
            .active?
            .interfaces
            .into_iter()
            .map(|interface| interface.name)
            .collect();
        let pid = container.state().pid;
        (!interfaces.is_empty() && pid != 0).then_some(NetworkTarget { pid, interfaces })
    }
}

/// `NetworkDisabled` of the container's config: Moby reports no networks then.
fn network_disabled(container: &Container) -> bool {
    container
        .record
        .config
        .extra
        .get("NetworkDisabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// `results` plus a failure for each of `ids`.
fn failed(
    mut results: Vec<(String, Result<StatsResponse, String>)>,
    ids: &[String],
    error: &str,
) -> Vec<(String, Result<StatsResponse, String>)> {
    results.extend(ids.iter().map(|id| (id.clone(), Err(error.to_owned()))));
    results
}

/// The response's headers as Moby sends them: `application/json` without streaming; a stream
/// gets no type of its own, so Go's server sniffs it from the empty first flush.
fn stats_response(stream: bool, body: crate::ApiBody) -> ApiResponse {
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    let content_type = if stream {
        "text/plain; charset=utf-8"
    } else {
        "application/json"
    };
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

/// Sends one request's samples to its client: every sample (`stream`), or only the second one.
/// Ends when the client goes away, after the one sample, or when the container is removed (as
/// Moby closes its publisher then).
async fn forward(
    container: Arc<Container>,
    mut subscription: Subscription,
    sender: mpsc::Sender<Bytes>,
    stream: bool,
) {
    let mut state = container.state.subscribe();
    let removed = state.wait_for(|state| state.removed);
    tokio::pin!(removed);
    let mut previous = Previous::default();
    // Without streaming, the first sample only primes the CPU deltas.
    let mut skip = !stream;
    loop {
        let sample = tokio::select! {
            sample = subscription.recv() => sample,
            _ = &mut removed => return,
            () = sender.closed() => return,
        };
        let Some(sample) = sample else {
            return;
        };
        let frame = previous.chain(&sample, container.record.name.get(), container.id());
        if std::mem::take(&mut skip) {
            continue;
        }
        if sender.send(encode(&frame)).await.is_err() || !stream {
            return;
        }
    }
}
