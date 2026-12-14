//! Console log parsing of the VM benchmark: pure logic, unit-tested through
//! `tests/bench_vm_parse.rs` (a `harness = false` bench cannot run tests itself).

use std::time::Duration;

/// Boot milestones read from the guest console.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ConsoleTimes {
    /// Kernel clock when the kernel starts `/init` (printk timestamp of `Run /init as init
    /// process`).
    pub(crate) run_init: Option<Duration>,
    /// Time from hafen-init's first log line to `control channel listening` (hafen-init logs
    /// the time since its logger started, which is right after `exec`).
    pub(crate) init_listening: Option<Duration>,
}

/// Extracts [`ConsoleTimes`] from a console log.
pub(crate) fn console_times(log: &str) -> ConsoleTimes {
    let mut times = ConsoleTimes::default();
    for line in log.lines() {
        if times.run_init.is_none() && line.contains("Run /init as init process") {
            times.run_init = printk_time(line);
        }
        if times.init_listening.is_none() && line.contains("control channel listening") {
            times.init_listening = uptime_prefix(line);
        }
    }
    times
}

/// `[    0.062345] text` → 62.345 ms.
fn printk_time(line: &str) -> Option<Duration> {
    let inner = line.trim_start().strip_prefix('[')?.split_once(']')?.0;
    seconds(inner.trim())
}

/// `   0.012345678s  INFO …` (tracing's `Uptime` timer) → 12.345678 ms.
fn uptime_prefix(line: &str) -> Option<Duration> {
    let first = line.split_whitespace().next()?;
    seconds(first.strip_suffix('s')?)
}

fn seconds(text: &str) -> Option<Duration> {
    let value: f64 = text.parse().ok()?;
    Duration::try_from_secs_f64(value).ok()
}
