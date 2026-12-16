//! `BuildKit`'s status stream as plain text, for `POST /build` clients that ask for the classic
//! builder's output (`version=1`, the legacy `docker build` without buildx).
//!
//! Hafen has no classic builder: every build runs in `BuildKit`. A classic client prints the
//! `stream` field of each message as it comes, so the progress is rendered the way `BuildKit`'s
//! own `--progress=plain` printer does: `#N name` when a step starts, its log lines, then
//! `#N DONE 1.2s`, `#N CACHED` or `#N ERROR: …`.

use std::collections::HashMap;
use std::fmt::Write as _;

use hafen_buildkit::control::StatusResponse;
use prost_types::Timestamp;

/// Turns status updates into text.
#[derive(Debug, Default)]
pub(crate) struct PlainProgress {
    /// Step number by vertex digest, in the order the steps started.
    numbers: HashMap<String, usize>,
    /// Steps whose end was printed.
    done: std::collections::HashSet<String>,
}

impl PlainProgress {
    /// The text of one update (may be empty).
    pub(crate) fn render(&mut self, status: &StatusResponse) -> String {
        let mut out = String::new();
        for vertex in &status.vertexes {
            if vertex.started.is_none() && !vertex.cached {
                continue;
            }
            let number = self.number(&vertex.digest, &vertex.name, &mut out);
            if self.done.contains(&vertex.digest) {
                continue;
            }
            if vertex.cached {
                let _ = writeln!(out, "#{number} CACHED\n");
                self.done.insert(vertex.digest.clone());
            } else if !vertex.error.is_empty() {
                let _ = writeln!(out, "#{number} ERROR: {}\n", vertex.error);
                self.done.insert(vertex.digest.clone());
            } else if let Some(completed) = &vertex.completed {
                let seconds = vertex
                    .started
                    .as_ref()
                    .map_or(0.0, |started| elapsed(started, completed));
                let _ = writeln!(out, "#{number} DONE {seconds:.1}s\n");
                self.done.insert(vertex.digest.clone());
            }
        }
        for item in &status.statuses {
            if item.completed.is_none() {
                continue;
            }
            if let Some(number) = self.numbers.get(&item.vertex) {
                let _ = write!(out, "#{number} {}", item.name);
                if item.total > 0 {
                    let _ = write!(out, " {}/{}", item.current, item.total);
                } else if item.current > 0 {
                    let _ = write!(out, " {}", item.current);
                }
                out.push_str(" done\n");
            }
        }
        for log in &status.logs {
            let number = self.numbers.get(&log.vertex).copied().unwrap_or_default();
            let text = String::from_utf8_lossy(&log.msg);
            for line in text.lines() {
                let _ = writeln!(out, "#{number} {line}");
            }
        }
        for warning in &status.warnings {
            let _ = writeln!(
                out,
                "WARNING: {}",
                String::from_utf8_lossy(&warning.short).trim_end()
            );
        }
        out
    }

    /// The number of a step, announcing it (`#N name`) the first time.
    fn number(&mut self, digest: &str, name: &str, out: &mut String) -> usize {
        if let Some(number) = self.numbers.get(digest) {
            return *number;
        }
        let number = self.numbers.len() + 1;
        self.numbers.insert(digest.to_owned(), number);
        let _ = writeln!(out, "#{number} {name}");
        number
    }
}

/// Seconds from `start` to `end`.
#[expect(
    clippy::cast_precision_loss,
    reason = "a step's duration in seconds, shown with one decimal"
)]
fn elapsed(start: &Timestamp, end: &Timestamp) -> f64 {
    let nanos = (i128::from(end.seconds) - i128::from(start.seconds)) * 1_000_000_000
        + i128::from(end.nanos)
        - i128::from(start.nanos);
    (nanos.max(0) as f64) / 1e9
}
