//! containerd's cgroup statistics (`tasks.Metrics`) as `docker stats` reports them.
//!
//! The runc v2 shim reads the container's cgroup and answers with containerd/cgroups'
//! `io.containerd.cgroups.v2.Metrics` (the guest runs cgroup v2 only). [`task_stats`] maps it
//! exactly as Moby v28.5.2's `statsV2` (`daemon/stats_unix.go`) does: CPU times from µs to ns,
//! `memory.stat` under Docker's names, `memory.events`' `oom` as `failcnt`, and `io.stat` as
//! `io_service_bytes_recursive` read/write pairs. Everything else Docker's JSON has stays unset,
//! as it does in Moby on cgroup v2.

use std::collections::BTreeMap;
use std::time::SystemTime;

use crate::containers::stats::{
    BlkioStatEntry, BlkioStats, CpuStats, CpuUsage, MemoryStats, PidsStats, TaskStats,
    ThrottlingData,
};

/// Type URL of cgroup v2 statistics in `tasks.Metrics`.
pub(crate) const CGROUP_V2_METRICS: &str = "io.containerd.cgroups.v2.Metrics";

/// `io.containerd.cgroups.v2.Metrics` (containerd/cgroups v3 `cgroup2/stats/metrics.proto`),
/// without the parts Docker does not report (RDMA, hugetlb, PSI).
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Metrics {
    #[prost(message, optional, tag = "1")]
    pub pids: Option<PidsStat>,
    #[prost(message, optional, tag = "2")]
    pub cpu: Option<CpuStat>,
    #[prost(message, optional, tag = "4")]
    pub memory: Option<MemoryStat>,
    #[prost(message, optional, tag = "6")]
    pub io: Option<IoStat>,
    #[prost(message, optional, tag = "8")]
    pub memory_events: Option<MemoryEvents>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct PidsStat {
    #[prost(uint64, tag = "1")]
    pub current: u64,
    #[prost(uint64, tag = "2")]
    pub limit: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct CpuStat {
    #[prost(uint64, tag = "1")]
    pub usage_usec: u64,
    #[prost(uint64, tag = "2")]
    pub user_usec: u64,
    #[prost(uint64, tag = "3")]
    pub system_usec: u64,
    #[prost(uint64, tag = "4")]
    pub nr_periods: u64,
    #[prost(uint64, tag = "5")]
    pub nr_throttled: u64,
    #[prost(uint64, tag = "6")]
    pub throttled_usec: u64,
}

/// `memory.stat`, `memory.current` (`usage`) and `memory.max` (`usage_limit`).
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct MemoryStat {
    #[prost(uint64, tag = "1")]
    pub anon: u64,
    #[prost(uint64, tag = "2")]
    pub file: u64,
    #[prost(uint64, tag = "3")]
    pub kernel_stack: u64,
    #[prost(uint64, tag = "4")]
    pub slab: u64,
    #[prost(uint64, tag = "5")]
    pub sock: u64,
    #[prost(uint64, tag = "6")]
    pub shmem: u64,
    #[prost(uint64, tag = "7")]
    pub file_mapped: u64,
    #[prost(uint64, tag = "8")]
    pub file_dirty: u64,
    #[prost(uint64, tag = "9")]
    pub file_writeback: u64,
    #[prost(uint64, tag = "10")]
    pub anon_thp: u64,
    #[prost(uint64, tag = "11")]
    pub inactive_anon: u64,
    #[prost(uint64, tag = "12")]
    pub active_anon: u64,
    #[prost(uint64, tag = "13")]
    pub inactive_file: u64,
    #[prost(uint64, tag = "14")]
    pub active_file: u64,
    #[prost(uint64, tag = "15")]
    pub unevictable: u64,
    #[prost(uint64, tag = "16")]
    pub slab_reclaimable: u64,
    #[prost(uint64, tag = "17")]
    pub slab_unreclaimable: u64,
    #[prost(uint64, tag = "18")]
    pub pgfault: u64,
    #[prost(uint64, tag = "19")]
    pub pgmajfault: u64,
    #[prost(uint64, tag = "20")]
    pub workingset_refault: u64,
    #[prost(uint64, tag = "21")]
    pub workingset_activate: u64,
    #[prost(uint64, tag = "22")]
    pub workingset_nodereclaim: u64,
    #[prost(uint64, tag = "23")]
    pub pgrefill: u64,
    #[prost(uint64, tag = "24")]
    pub pgscan: u64,
    #[prost(uint64, tag = "25")]
    pub pgsteal: u64,
    #[prost(uint64, tag = "26")]
    pub pgactivate: u64,
    #[prost(uint64, tag = "27")]
    pub pgdeactivate: u64,
    #[prost(uint64, tag = "28")]
    pub pglazyfree: u64,
    #[prost(uint64, tag = "29")]
    pub pglazyfreed: u64,
    #[prost(uint64, tag = "30")]
    pub thp_fault_alloc: u64,
    #[prost(uint64, tag = "31")]
    pub thp_collapse_alloc: u64,
    #[prost(uint64, tag = "32")]
    pub usage: u64,
    #[prost(uint64, tag = "33")]
    pub usage_limit: u64,
}

/// `memory.events` of the cgroup.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct MemoryEvents {
    #[prost(uint64, tag = "4")]
    pub oom: u64,
    #[prost(uint64, tag = "5")]
    pub oom_kill: u64,
}

/// `io.stat` of the cgroup.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct IoStat {
    #[prost(message, repeated, tag = "1")]
    pub usage: Vec<IoEntry>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct IoEntry {
    #[prost(uint64, tag = "1")]
    pub major: u64,
    #[prost(uint64, tag = "2")]
    pub minor: u64,
    #[prost(uint64, tag = "3")]
    pub rbytes: u64,
    #[prost(uint64, tag = "4")]
    pub wbytes: u64,
}

/// Whether `type_url` names cgroup v2 statistics (with or without containerd's `/` prefix).
pub(crate) fn is_cgroup_v2(type_url: &str) -> bool {
    type_url
        .trim_start_matches('/')
        .ends_with(CGROUP_V2_METRICS)
}

/// The statistics Docker reports for `metrics`, read at `read` (Moby's `statsV2`).
pub(crate) fn task_stats(metrics: &Metrics, read: SystemTime) -> TaskStats {
    let mut stats = TaskStats {
        read,
        ..TaskStats::default()
    };
    if let Some(io) = &metrics.io {
        let entries: Vec<BlkioStatEntry> = io
            .usage
            .iter()
            .flat_map(|entry| {
                [("read", entry.rbytes), ("write", entry.wbytes)].map(|(op, value)| {
                    BlkioStatEntry {
                        major: entry.major,
                        minor: entry.minor,
                        op: op.to_owned(),
                        value,
                    }
                })
            })
            .collect();
        // Moby appends to a nil slice: no devices encode as `null`.
        stats.blkio = BlkioStats {
            io_service_bytes_recursive: (!entries.is_empty()).then_some(entries),
            ..BlkioStats::default()
        };
    }
    if let Some(cpu) = &metrics.cpu {
        stats.cpu = CpuStats {
            cpu_usage: CpuUsage {
                total_usage: cpu.usage_usec.saturating_mul(1000),
                // Per-CPU usage is not reported on cgroup v2.
                percpu_usage: Vec::new(),
                usage_in_kernelmode: cpu.system_usec.saturating_mul(1000),
                usage_in_usermode: cpu.user_usec.saturating_mul(1000),
            },
            throttling_data: ThrottlingData {
                periods: cpu.nr_periods,
                throttled_periods: cpu.nr_throttled,
                throttled_time: cpu.throttled_usec.saturating_mul(1000),
            },
            ..CpuStats::default()
        };
    }
    if let Some(memory) = &metrics.memory {
        stats.memory = MemoryStats {
            stats: memory_stat(memory),
            usage: memory.usage,
            limit: memory.usage_limit,
            failcnt: metrics
                .memory_events
                .as_ref()
                .map_or(0, |events| events.oom),
            ..MemoryStats::default()
        };
    }
    if let Some(pids) = &metrics.pids {
        stats.pids = PidsStats {
            current: pids.current,
            limit: pids.limit,
        };
    }
    stats
}

/// `memory.stat` under the names Moby gives it on cgroup v2.
fn memory_stat(m: &MemoryStat) -> BTreeMap<String, u64> {
    [
        ("anon", m.anon),
        ("file", m.file),
        ("kernel_stack", m.kernel_stack),
        ("slab", m.slab),
        ("sock", m.sock),
        ("shmem", m.shmem),
        ("file_mapped", m.file_mapped),
        ("file_dirty", m.file_dirty),
        ("file_writeback", m.file_writeback),
        ("anon_thp", m.anon_thp),
        ("inactive_anon", m.inactive_anon),
        ("active_anon", m.active_anon),
        ("inactive_file", m.inactive_file),
        ("active_file", m.active_file),
        ("unevictable", m.unevictable),
        ("slab_reclaimable", m.slab_reclaimable),
        ("slab_unreclaimable", m.slab_unreclaimable),
        ("pgfault", m.pgfault),
        ("pgmajfault", m.pgmajfault),
        ("workingset_refault", m.workingset_refault),
        ("workingset_activate", m.workingset_activate),
        ("workingset_nodereclaim", m.workingset_nodereclaim),
        ("pgrefill", m.pgrefill),
        ("pgscan", m.pgscan),
        ("pgsteal", m.pgsteal),
        ("pgactivate", m.pgactivate),
        ("pgdeactivate", m.pgdeactivate),
        ("pglazyfree", m.pglazyfree),
        ("pglazyfreed", m.pglazyfreed),
        ("thp_fault_alloc", m.thp_fault_alloc),
        ("thp_collapse_alloc", m.thp_collapse_alloc),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use prost::Message as _;
    use serde_json::json;

    use super::*;

    fn read() -> SystemTime {
        UNIX_EPOCH + Duration::from_hours(500_000)
    }

    /// Every field set to a distinct value, as the shim would send it.
    fn full() -> Metrics {
        Metrics {
            pids: Some(PidsStat {
                current: 3,
                limit: 4096,
            }),
            cpu: Some(CpuStat {
                usage_usec: 1_500,
                user_usec: 1_000,
                system_usec: 500,
                nr_periods: 7,
                nr_throttled: 2,
                throttled_usec: 40,
            }),
            memory: Some(MemoryStat {
                anon: 1,
                file: 2,
                inactive_file: 13,
                thp_collapse_alloc: 31,
                usage: 4_194_304,
                usage_limit: u64::MAX,
                ..MemoryStat::default()
            }),
            io: Some(IoStat {
                usage: vec![IoEntry {
                    major: 254,
                    minor: 16,
                    rbytes: 4096,
                    wbytes: 8192,
                }],
            }),
            memory_events: Some(MemoryEvents {
                oom: 5,
                oom_kill: 1,
            }),
        }
    }

    #[test]
    fn decodes_what_containerd_sends() {
        let encoded = full().encode_to_vec();
        assert_eq!(Metrics::decode(encoded.as_slice()).expect("decode"), full());
        assert!(is_cgroup_v2("/io.containerd.cgroups.v2.Metrics"));
        assert!(is_cgroup_v2("io.containerd.cgroups.v2.Metrics"));
        assert!(!is_cgroup_v2("io.containerd.cgroups.v1.Metrics"));
    }

    #[test]
    fn maps_cgroup_v2_like_moby() {
        let stats = task_stats(&full(), read());
        assert_eq!(stats.read, read());
        assert_eq!(
            stats.pids,
            PidsStats {
                current: 3,
                limit: 4096
            }
        );
        let cpu = serde_json::to_value(&stats.cpu).expect("cpu");
        assert_eq!(
            cpu,
            json!({
                "cpu_usage": {
                    "total_usage": 1_500_000,
                    "usage_in_kernelmode": 500_000,
                    "usage_in_usermode": 1_000_000
                },
                "throttling_data": {"periods": 7, "throttled_periods": 2, "throttled_time": 40_000}
            })
        );
        assert_eq!(stats.memory.usage, 4_194_304);
        assert_eq!(
            stats.memory.limit,
            u64::MAX,
            "clamped later, to the VM's memory"
        );
        assert_eq!(stats.memory.failcnt, 5, "memory.events' oom, not oom_kill");
        assert_eq!(stats.memory.stats.len(), 31);
        assert_eq!(stats.memory.stats["inactive_file"], 13);
        assert_eq!(stats.memory.stats["thp_collapse_alloc"], 31);
        assert_eq!(stats.memory.stats["pgfault"], 0);
        assert_eq!(
            serde_json::to_value(&stats.blkio).expect("blkio")["io_service_bytes_recursive"],
            json!([
                {"major": 254, "minor": 16, "op": "read", "value": 4096},
                {"major": 254, "minor": 16, "op": "write", "value": 8192}
            ])
        );
    }

    #[test]
    fn leaves_missing_parts_unset() {
        let stats = task_stats(&Metrics::default(), read());
        assert_eq!(
            stats,
            TaskStats {
                read: read(),
                ..TaskStats::default()
            }
        );
        let no_devices = Metrics {
            io: Some(IoStat::default()),
            ..Metrics::default()
        };
        let blkio = serde_json::to_value(task_stats(&no_devices, read()).blkio).expect("blkio");
        assert_eq!(blkio["io_service_bytes_recursive"], json!(null));
    }
}
