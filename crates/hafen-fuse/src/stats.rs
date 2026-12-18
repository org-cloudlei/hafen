//! Request counters per opcode: the measure that carries over from Linux to the Mac.
//!
//! On the Mac every synchronous request is a round trip between the guest and the host; how
//! many a workload needs depends only on the guest kernel and on what the server negotiates,
//! not on the host. Counting them on Linux therefore predicts the Mac's request count, not its
//! time (`bench/fs.md`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::abi::opcode_name;

/// Opcodes are below 64 (`FUSE_STATX` is 52).
const SLOTS: usize = 64;

/// Counters, updated without locks.
#[derive(Debug)]
pub struct Stats {
    count: [AtomicU64; SLOTS],
    failed: [AtomicU64; SLOTS],
    nanos: [AtomicU64; SLOTS],
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            count: std::array::from_fn(|_| AtomicU64::new(0)),
            failed: std::array::from_fn(|_| AtomicU64::new(0)),
            nanos: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

/// One opcode's numbers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpStats {
    /// Requests answered (or, for `FORGET`, received).
    pub count: u64,
    /// Requests answered with an error.
    pub failed: u64,
    /// Time spent in the server, in nanoseconds (not the round trip).
    pub nanos: u64,
}

impl Stats {
    /// Records one request.
    pub fn record(&self, opcode: u32, took: Duration, failed: bool) {
        let slot = (opcode as usize).min(SLOTS - 1);
        self.count[slot].fetch_add(1, Ordering::Relaxed);
        if failed {
            self.failed[slot].fetch_add(1, Ordering::Relaxed);
        }
        let nanos = u64::try_from(took.as_nanos()).unwrap_or(u64::MAX);
        self.nanos[slot].fetch_add(nanos, Ordering::Relaxed);
    }

    /// The counters by opcode name (opcodes without requests left out).
    #[must_use]
    pub fn snapshot(&self) -> BTreeMap<&'static str, OpStats> {
        let mut out = BTreeMap::new();
        for slot in 0..SLOTS {
            let count = self.count[slot].load(Ordering::Relaxed);
            if count == 0 {
                continue;
            }
            let entry: &mut OpStats = out
                .entry(opcode_name(u32::try_from(slot).unwrap_or(u32::MAX)))
                .or_default();
            entry.count += count;
            entry.failed += self.failed[slot].load(Ordering::Relaxed);
            entry.nanos += self.nanos[slot].load(Ordering::Relaxed);
        }
        out
    }

    /// Sets every counter to zero.
    pub fn reset(&self) {
        for slot in 0..SLOTS {
            self.count[slot].store(0, Ordering::Relaxed);
            self.failed[slot].store(0, Ordering::Relaxed);
            self.nanos[slot].store(0, Ordering::Relaxed);
        }
    }

    /// The counters as one line of JSON: `{"LOOKUP":{"count":..,"failed":..,"us":..},..}`.
    #[must_use]
    pub fn to_json(&self) -> String {
        let fields: Vec<String> = self
            .snapshot()
            .into_iter()
            .map(|(name, s)| {
                format!(
                    "\"{name}\":{{\"count\":{},\"failed\":{},\"us\":{}}}",
                    s.count,
                    s.failed,
                    s.nanos / 1000
                )
            })
            .collect();
        format!("{{{}}}", fields.join(","))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::opcode;

    #[test]
    fn counts_by_opcode() {
        let stats = Stats::default();
        stats.record(opcode::LOOKUP, Duration::from_micros(3), true);
        stats.record(opcode::LOOKUP, Duration::from_micros(1), false);
        stats.record(opcode::WRITE, Duration::ZERO, false);
        let snap = stats.snapshot();
        assert_eq!(
            snap["LOOKUP"],
            OpStats {
                count: 2,
                failed: 1,
                nanos: 4000
            }
        );
        assert_eq!(snap["WRITE"].count, 1);
        assert_eq!(
            stats.to_json(),
            "{\"LOOKUP\":{\"count\":2,\"failed\":1,\"us\":4},\"WRITE\":{\"count\":1,\"failed\":0,\"us\":0}}"
        );
        stats.reset();
        assert!(stats.snapshot().is_empty());
    }
}
