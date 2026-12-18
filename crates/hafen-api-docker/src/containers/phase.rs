//! Durations of the steps of a container's lifecycle (start, exit), for profiling the
//! `run` path on a real engine without a profiler.
//!
//! Each [`Timer::mark`] logs one `debug` event with target [`TARGET`]: the container, the
//! operation, the step, its duration and the time since the timer began, in microseconds.
//! Enable it with `hafend --log info,hafen_phase=debug` (see `bench/start-latency.md`). Disabled, a mark
//! costs a clock read and a level check.

use std::time::Instant;

/// The `tracing` target of the events.
pub(crate) const TARGET: &str = "hafen_phase";

/// Times the steps of one operation on one container.
#[derive(Debug)]
pub(crate) struct Timer<'a> {
    container: &'a str,
    operation: &'static str,
    began: Instant,
    last: Instant,
}

impl<'a> Timer<'a> {
    pub(crate) fn new(container: &'a str, operation: &'static str) -> Self {
        let now = Instant::now();
        Self {
            container,
            operation,
            began: now,
            last: now,
        }
    }

    /// Logs the step that ended now.
    pub(crate) fn mark(&mut self, step: &'static str) {
        let now = Instant::now();
        tracing::debug!(
            target: TARGET,
            container = %self.container,
            operation = self.operation,
            step,
            step_us = now.duration_since(self.last).as_micros(),
            total_us = now.duration_since(self.began).as_micros(),
        );
        self.last = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_measure_each_step_and_the_total() {
        let mut timer = Timer::new("c1", "start");
        let began = timer.began;
        timer.mark("one");
        let after_one = timer.last;
        assert!(after_one >= began);
        timer.mark("two");
        assert!(timer.last >= after_one);
        assert_eq!(timer.began, began);
    }
}
