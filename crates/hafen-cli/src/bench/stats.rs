//! Descriptive statistics over latency samples.
//!
//! Percentiles use linear interpolation between closest ranks, i.e. Hyndman & Fan type 7
//! (the default of R, `NumPy` and Excel's `PERCENTILE.INC`). For a sorted sample `x[0..n]` and
//! `p` in `[0, 1]`: `h = (n - 1) · p`, result `x[⌊h⌋] + (h - ⌊h⌋) · (x[⌊h⌋ + 1] - x[⌊h⌋])`.
//! See `bench/methodology.md`.

use serde::{Deserialize, Serialize};

/// Summary of one sample, all values in nanoseconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Summary {
    pub(crate) n: usize,
    pub(crate) min: f64,
    pub(crate) max: f64,
    pub(crate) mean: f64,
    /// Sample standard deviation (Bessel-corrected, `n - 1`); 0 for a single value.
    pub(crate) stddev: f64,
    pub(crate) p50: f64,
    pub(crate) p99: f64,
}

impl Summary {
    /// Summarizes `samples` (in nanoseconds). `None` for an empty sample.
    #[must_use]
    pub(crate) fn of(samples: &[u64]) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<f64> = samples.iter().map(|&s| as_f64(s)).collect();
        sorted.sort_by(f64::total_cmp);
        let n = sorted.len();
        let mean = sorted.iter().sum::<f64>() / as_f64(n as u64);
        let stddev = if n > 1 {
            let ss: f64 = sorted.iter().map(|x| (x - mean).powi(2)).sum();
            (ss / as_f64(n as u64 - 1)).sqrt()
        } else {
            0.0
        };
        Some(Self {
            n,
            min: sorted[0],
            max: sorted[n - 1],
            mean,
            stddev,
            p50: percentile_sorted(&sorted, 0.50),
            p99: percentile_sorted(&sorted, 0.99),
        })
    }
}

/// Percentile `p` (in `[0, 1]`) of an ascending, non-empty slice; Hyndman & Fan type 7.
#[must_use]
pub(crate) fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    debug_assert!(!sorted.is_empty(), "percentile of an empty sample");
    debug_assert!((0.0..=1.0).contains(&p), "percentile out of range");
    let h = as_f64(sorted.len() as u64 - 1) * p;
    let lower = h.floor();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "h is in [0, n - 1], so floor(h) is a valid index"
    )]
    let i = lower as usize;
    match sorted.get(i + 1) {
        Some(next) => sorted[i] + (h - lower) * (next - sorted[i]),
        None => sorted[i],
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond latencies and sample counts stay far below 2^53"
)]
fn as_f64(v: u64) -> f64 {
    v as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn empty_sample_has_no_summary() {
        assert_eq!(Summary::of(&[]), None);
    }

    #[test]
    fn single_value() {
        let s = Summary::of(&[7]).expect("non-empty");
        assert_eq!((s.n, s.min, s.max, s.p50, s.p99), (1, 7.0, 7.0, 7.0, 7.0));
        assert!(close(s.stddev, 0.0));
    }

    #[test]
    fn type_7_percentiles_match_numpy() {
        // numpy.percentile([1, 2, 3, 4], [50, 99]) == [2.5, 3.97]
        let s = Summary::of(&[4, 1, 3, 2]).expect("non-empty");
        assert!(close(s.p50, 2.5));
        assert!(close(s.p99, 3.97));
        // numpy.percentile(range(1, 31), [50, 99]) == [15.5, 29.71]
        let thirty: Vec<u64> = (1..=30).collect();
        let s = Summary::of(&thirty).expect("non-empty");
        assert!(close(s.p50, 15.5));
        assert!(close(s.p99, 29.71));
        assert!(close(percentile_sorted(&[1.0, 2.0, 3.0], 0.0), 1.0));
        assert!(close(percentile_sorted(&[1.0, 2.0, 3.0], 1.0), 3.0));
    }

    #[test]
    fn mean_and_sample_stddev() {
        // Sample standard deviation of 2, 4, 4, 4, 5, 5, 7, 9 is sqrt(32 / 7).
        let s = Summary::of(&[2, 4, 4, 4, 5, 5, 7, 9]).expect("non-empty");
        assert!(close(s.mean, 5.0));
        assert!(close(s.stddev, (32.0_f64 / 7.0).sqrt()));
        assert!(close(s.min, 2.0));
        assert!(close(s.max, 9.0));
    }

    #[test]
    fn order_does_not_matter() {
        let a = Summary::of(&[5, 1, 9, 3, 7]).expect("non-empty");
        let b = Summary::of(&[1, 3, 5, 7, 9]).expect("non-empty");
        assert_eq!(a, b);
    }
}
