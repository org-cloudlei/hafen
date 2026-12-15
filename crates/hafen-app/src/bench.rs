//! Frame statistics for the scroll benchmark and the startup probe (PLAN.md 8.3, #28, #30).
//!
//! The benchmark drives the real window: every frame it moves the log view's scroll offset and
//! records when the frame finished (`Window::on_next_frame`). Frames are paced by the display
//! (`CVDisplayLink`), so on a 120 Hz display the ceiling is 120 fps; the result reports the
//! display's refresh interval next to the measured intervals.

use std::fmt::Write as _;
use std::time::Duration;

/// Summary of frame intervals.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FrameStats {
    pub(crate) frames: usize,
    pub(crate) seconds: f64,
    pub(crate) fps: f64,
    pub(crate) mean_ms: f64,
    pub(crate) p50_ms: f64,
    pub(crate) p95_ms: f64,
    pub(crate) p99_ms: f64,
    pub(crate) max_ms: f64,
    /// Frames longer than 1/60 s (+0.5 ms tolerance for timer jitter).
    pub(crate) over_60hz_budget: usize,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "index into a short list"
    )]
    let rank = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

/// Statistics of consecutive frame `intervals`.
#[must_use]
pub(crate) fn frame_stats(intervals: &[Duration]) -> FrameStats {
    let mut ms: Vec<f64> = intervals.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    let total: f64 = ms.iter().sum();
    ms.sort_by(f64::total_cmp);
    let frames = ms.len();
    #[allow(clippy::cast_precision_loss, reason = "frame counts are small")]
    let n = frames as f64;
    FrameStats {
        frames,
        seconds: total / 1000.0,
        fps: if total > 0.0 { n * 1000.0 / total } else { 0.0 },
        mean_ms: if frames > 0 { total / n } else { 0.0 },
        p50_ms: percentile(&ms, 50.0),
        p95_ms: percentile(&ms, 95.0),
        p99_ms: percentile(&ms, 99.0),
        max_ms: ms.last().copied().unwrap_or(0.0),
        over_60hz_budget: ms.iter().filter(|&&m| m > 1000.0 / 60.0 + 0.5).count(),
    }
}

impl FrameStats {
    /// One JSON object (no dependency on a JSON library for a flat record).
    #[must_use]
    pub(crate) fn to_json(&self, phase: &str, extra: &[(&str, String)]) -> String {
        let mut out = format!(
            "{{\"phase\":\"{phase}\",\"frames\":{},\"seconds\":{:.3},\"fps\":{:.1},\"mean_ms\":{:.2},\"p50_ms\":{:.2},\"p95_ms\":{:.2},\"p99_ms\":{:.2},\"max_ms\":{:.2},\"over_60hz_budget\":{}",
            self.frames,
            self.seconds,
            self.fps,
            self.mean_ms,
            self.p50_ms,
            self.p95_ms,
            self.p99_ms,
            self.max_ms,
            self.over_60hz_budget
        );
        for (key, value) in extra {
            write!(out, ",\"{key}\":{value}").ok();
        }
        out.push('}');
        out
    }
}

/// Scroll position for frame time `t` of a back-and-forth sweep at `speed` px/s over `0..=max`.
#[must_use]
pub(crate) fn sweep_offset(t: f64, speed: f64, max: f64) -> f64 {
    if max <= 0.0 {
        return 0.0;
    }
    let travelled = (t * speed) % (2.0 * max);
    if travelled <= max {
        travelled
    } else {
        2.0 * max - travelled
    }
}

/// Deterministic pseudo-random positions for the "jump" phase (every frame shows new rows).
#[derive(Debug, Clone)]
pub(crate) struct Jumps(u64);

impl Default for Jumps {
    fn default() -> Self {
        Self(0x9e37_79b9_7f4a_7c15)
    }
}

impl Jumps {
    /// The next position in `0..=max`.
    pub(crate) fn next(&mut self, max: f64) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        #[allow(clippy::cast_precision_loss, reason = "a fraction in 0..1")]
        let fraction = (self.0 >> 11) as f64 / (1u64 << 53) as f64;
        fraction * max.max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_of_steady_60hz() {
        let intervals = vec![Duration::from_micros(16_667); 120];
        let s = frame_stats(&intervals);
        assert_eq!(s.frames, 120);
        assert!((s.fps - 60.0).abs() < 0.1, "{}", s.fps);
        assert!((s.p99_ms - 16.667).abs() < 0.01);
        assert_eq!(s.over_60hz_budget, 0);
    }

    #[test]
    fn stats_count_long_frames() {
        let mut intervals = vec![Duration::from_millis(8); 98];
        intervals.push(Duration::from_millis(33));
        intervals.push(Duration::from_millis(50));
        let s = frame_stats(&intervals);
        assert_eq!(s.over_60hz_budget, 2);
        assert!((s.max_ms - 50.0).abs() < 1e-9);
        assert!((s.p50_ms - 8.0).abs() < 1e-9);
        let json = s.to_json("smooth", &[("lines", "100000".into())]);
        assert!(
            json.starts_with("{\"phase\":\"smooth\",\"frames\":100,"),
            "{json}"
        );
        assert!(json.ends_with(",\"lines\":100000}"), "{json}");
    }

    #[test]
    fn empty_input_is_all_zero() {
        let s = frame_stats(&[]);
        assert_eq!((s.frames, s.fps, s.max_ms), (0, 0.0, 0.0));
    }

    #[test]
    fn sweep_bounces_between_ends() {
        assert!((sweep_offset(0.0, 100.0, 50.0)).abs() < 1e-9);
        assert!((sweep_offset(0.25, 100.0, 50.0) - 25.0).abs() < 1e-9);
        assert!((sweep_offset(0.75, 100.0, 50.0) - 25.0).abs() < 1e-9);
        assert!((sweep_offset(1.0, 100.0, 50.0)).abs() < 1e-9);
        assert!((sweep_offset(3.0, 100.0, 0.0)).abs() < 1e-9);
    }

    #[test]
    fn jumps_stay_in_range_and_vary() {
        let mut j = Jumps::default();
        let values: Vec<f64> = (0..1000).map(|_| j.next(1_800_000.0)).collect();
        assert!(values.iter().all(|v| (0.0..=1_800_000.0).contains(v)));
        assert!(values.windows(2).all(|w| (w[0] - w[1]).abs() > 1e-6));
    }
}
