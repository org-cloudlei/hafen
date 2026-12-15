//! Two-sample comparison for the statistical regression gate (ADR-010, PLAN.md chapter 12).
//!
//! Compares the raw samples of a scenario on the base revision with those on the head revision
//! (e.g. a pull request):
//!
//! - **Mann-Whitney U test** ([`mann_whitney_u`]): rank-based, no normality assumption, robust
//!   against the long right tail of latency distributions. Ties get average ranks. The p-value
//!   is exact when there are no ties and one sample has at most 8 values, otherwise from the
//!   normal approximation with tie and continuity correction. This is the rule of `SciPy`'s
//!   `scipy.stats.mannwhitneyu(..., method="auto")`, so p-values can be checked against `SciPy`.
//! - **Effect size**: the Hodges–Lehmann shift (median of all pairwise differences head − base),
//!   relative to the base median, is the regression in percent the gate compares with its
//!   threshold. Cliff's delta (`P(head > base) − P(head < base)`, equal to the rank-biserial
//!   correlation) is reported as a scale-free effect size.
//! - **Verdict** ([`decide`]): significant (one-sided `p < alpha`, head slower) **and** larger
//!   than the threshold blocks the merge; only one of the two is a warning a maintainer decides.
//!
//! All values are durations, so larger means slower (schema v1 only has the unit `ns`).
//! Methodology: `bench/methodology.md`, section "Regression gate".

use serde::{Deserialize, Serialize};

use super::stats::percentile_sorted;

/// Significance level of the gate: a regression is significant if `p < 0.01` (ADR-010).
pub const DEFAULT_ALPHA: f64 = 0.01;
/// Relative slowdown above which a regression is large enough to block: 5 % (ADR-010).
pub const DEFAULT_MAX_REGRESSION: f64 = 0.05;
/// Samples per side the gate needs to block a merge (ADR-010: at least 30 runs).
pub const DEFAULT_MIN_SAMPLES: usize = 30;

/// Largest sample size of the smaller sample for which the exact distribution is used. Same as
/// `SciPy`'s `method="auto"`.
const EXACT_MAX_N: usize = 8;

/// Gate parameters.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Thresholds {
    /// Significance level for the one-sided test "head is slower".
    pub alpha: f64,
    /// Relative slowdown (Hodges–Lehmann shift / base median) that counts as a regression,
    /// e.g. `0.05` for 5 %.
    pub max_regression: f64,
    /// Fewer samples on either side cap the verdict at a warning.
    pub min_samples: usize,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            alpha: DEFAULT_ALPHA,
            max_regression: DEFAULT_MAX_REGRESSION,
            min_samples: DEFAULT_MIN_SAMPLES,
        }
    }
}

/// How the p-values were computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// Exact null distribution of U (no ties, smaller sample ≤ 8 values).
    Exact,
    /// Normal approximation with tie and continuity correction.
    Asymptotic,
}

/// Result of a Mann-Whitney U test of `head` against `base`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MannWhitney {
    /// U statistic of `head`: the number of (head, base) pairs in which the head value is
    /// larger, ties counting ½. Same as `SciPy`'s `statistic` for `mannwhitneyu(head, base)`.
    pub u: f64,
    pub method: Method,
    /// One-sided p-value, alternative "head values tend to be larger" (head is slower).
    pub p_greater: f64,
    /// One-sided p-value, alternative "head values tend to be smaller" (head is faster).
    pub p_less: f64,
    /// Two-sided p-value.
    pub p_two_sided: f64,
}

/// Mann-Whitney U test. `None` if either sample is empty.
///
/// If all values are equal, the test has no information and every p-value is 1 (`SciPy` returns
/// NaN for the two-sided case).
#[must_use]
pub fn mann_whitney_u(head: &[f64], base: &[f64]) -> Option<MannWhitney> {
    let (n1, n2) = (head.len(), base.len());
    if n1 == 0 || n2 == 0 {
        return None;
    }
    let (rank_sum_head, tie_term) = rank_sum(head, base);
    let n1f = count(n1);
    let n2f = count(n2);
    let u1 = rank_sum_head - n1f * (n1f + 1.0) / 2.0;
    let u2 = n1f * n2f - u1;

    let exact = tie_term == 0.0 && n1.min(n2) <= EXACT_MAX_N;
    let exact_sf = if exact { exact_sf(n1, n2) } else { None };
    let (method, p_greater, p_less, p_two_sided) = if let Some(sf) = exact_sf {
        // Without ties U is an integer.
        let at_least = |u: f64| {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "U is a non-negative integer ≤ n1·n2 without ties"
            )]
            let k = u.round() as usize;
            sf.get(k).copied().unwrap_or(0.0)
        };
        (
            Method::Exact,
            at_least(u1),
            at_least(u2),
            (2.0 * at_least(u1.max(u2))).min(1.0),
        )
    } else {
        let n = n1f + n2f;
        let mean = n1f * n2f / 2.0;
        let variance = n1f * n2f / 12.0 * ((n + 1.0) - tie_term / (n * (n - 1.0)));
        if variance <= 0.0 {
            (Method::Asymptotic, 1.0, 1.0, 1.0)
        } else {
            let sd = variance.sqrt();
            let p = |u: f64| normal_sf((u - mean - 0.5) / sd);
            (
                Method::Asymptotic,
                p(u1),
                p(u2),
                (2.0 * p(u1.max(u2))).min(1.0),
            )
        }
    };
    Some(MannWhitney {
        u: u1,
        method,
        p_greater,
        p_less,
        p_two_sided,
    })
}

/// Sum of the (average) ranks of `head` in the pooled sample, and the tie term `Σ (t³ − t)` over
/// groups of `t` equal values.
fn rank_sum(head: &[f64], base: &[f64]) -> (f64, f64) {
    let mut pooled: Vec<(f64, bool)> = head
        .iter()
        .map(|&v| (v, true))
        .chain(base.iter().map(|&v| (v, false)))
        .collect();
    pooled.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut rank_sum = 0.0;
    let mut tie_term = 0.0;
    let mut i = 0;
    while i < pooled.len() {
        let mut j = i + 1;
        while j < pooled.len() && pooled[j].0.total_cmp(&pooled[i].0).is_eq() {
            j += 1;
        }
        // Positions i..j (0-based) share the average of the ranks i + 1 ..= j.
        let average = f64::midpoint(count(i + 1), count(j));
        rank_sum += average * count(pooled[i..j].iter().filter(|(_, h)| *h).count());
        let t = count(j - i);
        tie_term += t * t * t - t;
        i = j;
    }
    (rank_sum, tie_term)
}

/// Exact survival function of U under the null hypothesis for sample sizes `m` and `n`:
/// `sf[k] = P(U ≥ k)` for `k` in `0..=m·n`. `None` if the counts would overflow.
///
/// The number of arrangements with `U = u` is the coefficient of `q^u` in the Gaussian binomial
/// `[m + n choose m]_q = Π_{i=1..s} (1 − q^{l+i}) / (1 − q^i)` with `s = min(m, n)` and
/// `l = max(m, n)`. It is computed in exact integer arithmetic; after every factor the
/// polynomial is again a Gaussian binomial, so its coefficients stay non-negative.
fn exact_sf(m: usize, n: usize) -> Option<Vec<f64>> {
    let (small, large) = (m.min(n), m.max(n));
    let degree = small.checked_mul(large)?;
    // Coefficients above `degree` are zero in the result and never influence lower ones, so
    // the polynomial is kept truncated to `degree` throughout.
    let mut poly = vec![0_i128; degree + 1];
    poly[0] = 1;
    for i in 1..=small {
        // Multiply by (1 − q^(large + i)).
        let shift = large + i;
        for k in (shift..=degree).rev() {
            poly[k] = poly[k].checked_sub(poly[k - shift])?;
        }
        // Divide by (1 − q^i): running sum with stride i.
        for k in i..=degree {
            poly[k] = poly[k].checked_add(poly[k - i])?;
        }
    }
    let mut tails = vec![0_i128; degree + 1];
    let mut tail = 0_i128;
    for k in (0..=degree).rev() {
        tail = tail.checked_add(poly[k])?;
        tails[k] = tail;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "probabilities need only f64 precision"
    )]
    let sf = tails.iter().map(|&t| t as f64 / tails[0] as f64).collect();
    Some(sf)
}

/// Survival function of the standard normal distribution, `P(Z > z)`.
fn normal_sf(z: f64) -> f64 {
    0.5 * erfc(z / std::f64::consts::SQRT_2)
}

/// Complementary error function, Chebyshev fit from Numerical Recipes (`erfcc`): relative error
/// below 1.2e-7 everywhere, plenty for comparing a p-value with 0.01.
fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.5 * z);
    let poly = -z * z - 1.265_512_23
        + t * (1.000_023_68
            + t * (0.374_091_96
                + t * (0.096_784_18
                    + t * (-0.186_288_06
                        + t * (0.278_868_07
                            + t * (-1.135_203_98
                                + t * (1.488_515_87 + t * (-0.822_152_23 + t * 0.170_872_77))))))));
    let r = t * poly.exp();
    if x >= 0.0 { r } else { 2.0 - r }
}

/// Hodges–Lehmann estimate of the shift `head − base`: the median of all pairwise differences.
/// `None` if either sample is empty.
#[must_use]
pub fn hodges_lehmann(head: &[f64], base: &[f64]) -> Option<f64> {
    if head.is_empty() || base.is_empty() {
        return None;
    }
    let mut diffs: Vec<f64> = head
        .iter()
        .flat_map(|h| base.iter().map(move |b| h - b))
        .collect();
    diffs.sort_by(f64::total_cmp);
    Some(percentile_sorted(&diffs, 0.5))
}

/// Cliff's delta `P(head > base) − P(head < base)`, in `[-1, 1]`; positive means head is
/// slower. Equal to the rank-biserial correlation `2U / (n1·n2) − 1`.
#[must_use]
pub fn cliffs_delta(test: &MannWhitney, n_head: usize, n_base: usize) -> f64 {
    2.0 * test.u / (count(n_head) * count(n_base)) - 1.0
}

/// Conventional magnitude of Cliff's delta (Romano et al., 2006).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Magnitude {
    /// |d| < 0.147
    Negligible,
    /// |d| < 0.33
    Small,
    /// |d| < 0.474
    Medium,
    Large,
}

impl Magnitude {
    #[must_use]
    pub fn of(delta: f64) -> Self {
        match delta.abs() {
            d if d < 0.147 => Self::Negligible,
            d if d < 0.33 => Self::Small,
            d if d < 0.474 => Self::Medium,
            _ => Self::Large,
        }
    }

    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Negligible => "negligible",
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        }
    }
}

/// Gate verdict for one scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Significant and above the threshold: blocks the merge.
    Regression,
    /// Exactly one criterion holds, or the comparison is incomplete: a maintainer decides.
    Warning,
    /// No regression.
    Pass,
    /// Significantly faster by more than the threshold (informational, never blocks).
    Improvement,
}

impl Verdict {
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Regression => "regression",
            Self::Warning => "warning",
            Self::Pass => "pass",
            Self::Improvement => "improvement",
        }
    }
}

/// The gate rule of ADR-010: blocks if the slowdown is significant **and** above the
/// threshold, warns if only one of the two holds.
#[must_use]
pub fn decide(test: &MannWhitney, relative_change: f64, t: &Thresholds) -> Verdict {
    let significant = test.p_greater < t.alpha;
    let large = relative_change > t.max_regression;
    match (significant, large) {
        (true, true) => Verdict::Regression,
        (true, false) | (false, true) => Verdict::Warning,
        (false, false) if test.p_less < t.alpha && relative_change < -t.max_regression => {
            Verdict::Improvement
        }
        (false, false) => Verdict::Pass,
    }
}

/// Comparison of one scenario: test, effect sizes and verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Comparison {
    pub n_base: usize,
    pub n_head: usize,
    pub median_base: f64,
    pub median_head: f64,
    /// Hodges–Lehmann shift head − base, in the samples' unit. Positive means slower.
    pub shift: f64,
    /// `shift / median_base`, e.g. `0.06` for 6 % slower. 0 if the base median is 0.
    pub relative_change: f64,
    pub cliffs_delta: f64,
    pub magnitude: Magnitude,
    pub test: MannWhitney,
    /// `test.p_greater < alpha`.
    pub significant: bool,
    /// `relative_change > max_regression`.
    pub above_threshold: bool,
    pub verdict: Verdict,
    /// Why the verdict was capped, e.g. too few samples.
    pub note: Option<String>,
}

/// Compares the samples of one scenario. `None` if either side is empty.
#[must_use]
pub fn compare(base: &[u64], head: &[u64], t: &Thresholds) -> Option<Comparison> {
    let base: Vec<f64> = base.iter().map(|&v| as_f64(v)).collect();
    let head: Vec<f64> = head.iter().map(|&v| as_f64(v)).collect();
    let test = mann_whitney_u(&head, &base)?;
    let shift = hodges_lehmann(&head, &base)?;
    let median_base = median(&base);
    let relative_change = if median_base > 0.0 {
        shift / median_base
    } else {
        0.0
    };
    let cliffs_delta = cliffs_delta(&test, head.len(), base.len());
    let mut verdict = decide(&test, relative_change, t);
    let mut note = None;
    if base.len().min(head.len()) < t.min_samples {
        note = Some(format!(
            "fewer than {} samples per side; a regression only warns",
            t.min_samples
        ));
        if verdict == Verdict::Regression {
            verdict = Verdict::Warning;
        }
    }
    Some(Comparison {
        n_base: base.len(),
        n_head: head.len(),
        median_base,
        median_head: median(&head),
        shift,
        relative_change,
        cliffs_delta,
        magnitude: Magnitude::of(cliffs_delta),
        significant: test.p_greater < t.alpha,
        above_threshold: relative_change > t.max_regression,
        test,
        verdict,
        note,
    })
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    percentile_sorted(&sorted, 0.5)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "sample counts stay far below 2^53"
)]
fn count(n: usize) -> f64 {
    n as f64
}

#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond latencies stay far below 2^53"
)]
fn as_f64(v: u64) -> f64 {
    v as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    // Reference values below come from SciPy 1.18.1 / NumPy 2.5.5:
    //
    //   from scipy.stats import mannwhitneyu
    //   mannwhitneyu(head, base, alternative=alt, method="auto")   # alt: greater, less, two-sided
    //   np.median(np.subtract.outer(head, base))                    # Hodges–Lehmann shift
    //   np.sign(np.subtract.outer(head, base)).mean()               # Cliff's delta

    /// Two runs of 30 that overlap: true shift about 2 %, drawn with
    /// `np.random.default_rng(7)`, `normal(100e3, 4e3)` and `normal(102e3, 4e3)`.
    const BASE_OVERLAP: [u64; 30] = [
        100_005, 101_195, 98_903, 96_438, 98_181, 96_033, 100_241, 105_361, 98_031, 97_518,
        101_959, 101_428, 100_422, 96_278, 99_883, 102_781, 94_623, 98_170, 92_395, 94_842, 92_633,
        99_060, 94_930, 101_085, 100_627, 99_252, 89_933, 97_845, 99_806, 100_453,
    ];
    const HEAD_OVERLAP: [u64; 30] = [
        95_879, 100_089, 98_086, 98_765, 106_244, 98_770, 101_870, 105_538, 99_666, 101_553,
        102_442, 102_255, 97_100, 102_305, 107_435, 95_811, 105_438, 102_477, 99_434, 110_002,
        105_049, 97_203, 102_298, 104_307, 101_245, 104_732, 101_734, 104_669, 107_754, 99_297,
    ];

    /// Two runs of 30 that barely overlap: about 5.5 % slower, `np.random.default_rng(42)`,
    /// `normal(150e6, 3e6)` and `normal(158e6, 3e6)`.
    const BASE_SHIFTED: [u64; 30] = [
        150_914_151,
        146_880_048,
        152_251_354,
        152_821_694,
        144_146_894,
        146_093_461,
        150_383_521,
        149_051_272,
        149_949_597,
        147_440_868,
        152_638_194,
        152_333_376,
        150_198_092,
        153_381_724,
        151_402_528,
        147_422_123,
        151_106_252,
        147_123_352,
        152_635_351,
        149_850_222,
        149_445_413,
        147_957_211,
        153_667_624,
        149_536_412,
        148_715_017,
        148_943_599,
        151_596_928,
        151_096_332,
        151_238_198,
        151_292_463,
    ];
    const HEAD_SHIFTED: [u64; 30] = [
        164_424_943,
        156_780_755,
        156_463_272,
        155_558_682,
        159_847_938,
        161_386_917,
        157_658_158,
        155_479_531,
        155_526_556,
        159_951_778,
        160_229_763,
        159_629_463,
        156_003_471,
        158_696_484,
        158_350_057,
        158_656_066,
        160_614_286,
        158_670_787,
        160_036_741,
        158_202_737,
        158_867_358,
        159_893_865,
        153_628_533,
        157_040_986,
        156_588_882,
        156_083_366,
        157_174_573,
        162_484_824,
        155_402_507,
        160_904_835,
    ];

    fn floats(v: &[u64]) -> Vec<f64> {
        v.iter().map(|&x| as_f64(x)).collect()
    }

    /// Relative closeness; the normal approximation uses an erfc accurate to 1.2e-7.
    fn rel_close(actual: f64, expected: f64, tolerance: f64) -> bool {
        if expected == 0.0 {
            return actual.abs() < tolerance;
        }
        ((actual - expected) / expected).abs() < tolerance
    }

    #[track_caller]
    fn assert_p(test: &MannWhitney, greater: f64, less: f64, two_sided: f64, tolerance: f64) {
        for (name, actual, expected) in [
            ("greater", test.p_greater, greater),
            ("less", test.p_less, less),
            ("two-sided", test.p_two_sided, two_sided),
        ] {
            assert!(
                rel_close(actual, expected, tolerance),
                "p {name}: {actual} != {expected}"
            );
        }
    }

    #[test]
    fn exact_small_sample_matches_scipy_docs() {
        // The example of the SciPy documentation: U = 17, two-sided p = 1/9.
        let head = [19.0, 22.0, 16.0, 29.0, 24.0];
        let base = [20.0, 11.0, 17.0, 12.0];
        let test = mann_whitney_u(&head, &base).expect("non-empty");
        assert_eq!(test.method, Method::Exact);
        assert!((test.u - 17.0).abs() < 1e-12);
        assert_p(
            &test,
            0.055_555_555_555_555_55,
            0.968_253_968_253_968_3,
            1.0 / 9.0,
            1e-12,
        );
        assert_eq!(hodges_lehmann(&head, &base), Some(7.0));
        assert!((cliffs_delta(&test, 5, 4) - 0.7).abs() < 1e-12);
    }

    #[test]
    fn ties_use_the_corrected_normal_approximation() {
        let head = [3., 4., 4., 5., 6., 6., 6., 7., 8., 9., 10., 10.];
        let base = [1., 2., 2., 3., 4., 4., 5., 5., 6., 7.];
        let test = mann_whitney_u(&head, &base).expect("non-empty");
        assert_eq!(test.method, Method::Asymptotic);
        assert!((test.u - 95.5).abs() < 1e-12);
        assert_p(
            &test,
            0.010_001_419_838_675_97,
            0.991_638_916_024_039,
            0.020_002_839_677_351_94,
            1e-6,
        );
        assert_eq!(hodges_lehmann(&head, &base), Some(2.5));
        let delta = cliffs_delta(&test, head.len(), base.len());
        assert!((delta - 0.591_666_666_666_666_7).abs() < 1e-12);
    }

    #[test]
    fn thirty_overlapping_samples() {
        let (head, base) = (floats(&HEAD_OVERLAP), floats(&BASE_OVERLAP));
        let test = mann_whitney_u(&head, &base).expect("non-empty");
        assert_eq!(test.method, Method::Asymptotic);
        assert!((test.u - 684.0).abs() < 1e-9);
        assert_p(
            &test,
            0.000_278_055_489_186_200_26,
            0.999_736_797_908_406_1,
            0.000_556_110_978_372_400_5,
            1e-6,
        );
        assert_eq!(hodges_lehmann(&head, &base), Some(3463.0));
        assert!((cliffs_delta(&test, 30, 30) - 0.52).abs() < 1e-12);
    }

    #[test]
    fn exact_when_one_side_has_eight_values() {
        let base = floats(&BASE_OVERLAP);
        // 8 head values against 30 base values.
        let head = floats(&HEAD_OVERLAP[..8]);
        let test = mann_whitney_u(&head, &base).expect("non-empty");
        assert_eq!(test.method, Method::Exact);
        assert!((test.u - 153.0).abs() < 1e-12);
        assert_p(
            &test,
            0.124_983_181_160_151_11,
            0.882_287_035_862_387_9,
            0.249_966_362_320_302_23,
            1e-9,
        );
        assert_eq!(hodges_lehmann(&head, &base), Some(1836.5));
        // 30 head values against 8 base values: the other orientation.
        let base = floats(&BASE_OVERLAP[..8]);
        let head = floats(&HEAD_OVERLAP);
        let test = mann_whitney_u(&head, &base).expect("non-empty");
        assert_eq!(test.method, Method::Exact);
        assert!((test.u - 168.0).abs() < 1e-12);
        assert_p(
            &test,
            0.044_623_091_537_103_33,
            0.958_780_550_885_814,
            0.089_246_183_074_206_66,
            1e-9,
        );
        assert_eq!(hodges_lehmann(&head, &base), Some(2337.0));
    }

    #[test]
    fn clear_shift_is_highly_significant() {
        let (head, base) = (floats(&HEAD_SHIFTED), floats(&BASE_SHIFTED));
        let test = mann_whitney_u(&head, &base).expect("non-empty");
        assert!((test.u - 899.0).abs() < 1e-9);
        assert_p(
            &test,
            1.669_194_410_214_4e-11,
            0.999_999_999_984_900_7,
            3.338_388_820_428_8e-11,
            1e-6,
        );
        let exact = mann_whitney_u(&head[..8], &base).expect("non-empty");
        assert_eq!(exact.method, Method::Exact);
        assert!((exact.u - 240.0).abs() < 1e-12);
        assert_p(
            &exact,
            2.044_843_750_626_233_4e-8,
            1.0,
            4.089_687_501_252_467e-8,
            1e-9,
        );
    }

    #[test]
    fn identical_values_carry_no_evidence() {
        let test = mann_whitney_u(&[5.0, 5.0, 5.0], &[5.0; 4]).expect("non-empty");
        assert!((test.u - 6.0).abs() < 1e-12);
        assert_eq!(
            (test.p_greater, test.p_less, test.p_two_sided),
            (1.0, 1.0, 1.0)
        );
        assert_eq!(mann_whitney_u(&[], &[1.0]), None);
        assert_eq!(hodges_lehmann(&[1.0], &[]), None);
    }

    #[test]
    fn exact_distribution_is_a_distribution() {
        // m = n = 2: arrangements with U = 0, 1, 2, 3, 4 are 1, 1, 2, 1, 1 of 6.
        let sf = exact_sf(2, 2).expect("small");
        let expected = [1.0, 5.0 / 6.0, 4.0 / 6.0, 2.0 / 6.0, 1.0 / 6.0];
        assert_eq!(sf.len(), expected.len());
        for (a, e) in sf.iter().zip(expected) {
            assert!((a - e).abs() < 1e-15, "{sf:?}");
        }
        // Symmetric in the sample sizes, and P(U ≥ 0) = 1.
        assert_eq!(exact_sf(3, 8), exact_sf(8, 3));
        let sf = exact_sf(8, 1000).expect("fits in i128");
        assert!((sf[0] - 1.0).abs() < 1e-12);
        assert!(sf.windows(2).all(|w| w[0] >= w[1]));
    }

    #[test]
    fn erfc_is_accurate() {
        // Values of math.erfc.
        for (x, expected) in [
            (0.0, 1.0),
            (0.5, 0.479_500_122_186_953_5),
            (1.0, 0.157_299_207_050_285_13),
            (2.5, 0.000_406_952_017_444_959),
            (-1.0, 1.842_700_792_949_715),
        ] {
            assert!(rel_close(erfc(x), expected, 1.2e-7), "erfc({x})");
        }
    }

    fn mw(p_greater: f64, p_less: f64) -> MannWhitney {
        MannWhitney {
            u: 0.0,
            method: Method::Asymptotic,
            p_greater,
            p_less,
            p_two_sided: 1.0,
        }
    }

    #[test]
    fn gate_rule() {
        let t = Thresholds::default();
        // Significant and above 5 %: blocks.
        assert_eq!(decide(&mw(0.001, 0.999), 0.06, &t), Verdict::Regression);
        // Only one criterion: warning.
        assert_eq!(decide(&mw(0.001, 0.999), 0.02, &t), Verdict::Warning);
        assert_eq!(decide(&mw(0.2, 0.8), 0.08, &t), Verdict::Warning);
        // Thresholds are strict: p = 0.01 is not significant, exactly 5 % is not above.
        assert_eq!(decide(&mw(0.01, 0.99), 0.06, &t), Verdict::Warning);
        assert_eq!(decide(&mw(0.001, 0.999), 0.05, &t), Verdict::Warning);
        // Neither.
        assert_eq!(decide(&mw(0.3, 0.7), 0.01, &t), Verdict::Pass);
        assert_eq!(decide(&mw(0.999, 0.001), -0.02, &t), Verdict::Pass);
        // Significantly faster by more than 5 %.
        assert_eq!(decide(&mw(0.999, 0.001), -0.06, &t), Verdict::Improvement);
    }

    #[test]
    fn compare_blocks_a_clear_regression() {
        let c = compare(&BASE_SHIFTED, &HEAD_SHIFTED, &Thresholds::default()).expect("data");
        assert_eq!(c.verdict, Verdict::Regression);
        assert!(c.significant && c.above_threshold);
        assert_eq!((c.n_base, c.n_head), (30, 30));
        assert!((c.median_base - 150_290_806.5).abs() < 1e-6);
        assert!((c.median_head - 158_503_061.5).abs() < 1e-6);
        assert!((c.shift - 8_124_728.0).abs() < 1e-6);
        assert!((c.relative_change - 8_124_728.0 / 150_290_806.5).abs() < 1e-12);
        assert_eq!(c.magnitude, Magnitude::Large);
        assert_eq!(c.note, None);

        // The same data the other way round is an improvement.
        let c = compare(&HEAD_SHIFTED, &BASE_SHIFTED, &Thresholds::default()).expect("data");
        assert_eq!(c.verdict, Verdict::Improvement);
    }

    #[test]
    fn compare_warns_on_a_small_significant_slowdown() {
        // About 3.5 % slower and significant: only one criterion holds.
        let c = compare(&BASE_OVERLAP, &HEAD_OVERLAP, &Thresholds::default()).expect("data");
        assert!(c.significant);
        assert!(!c.above_threshold);
        assert!((c.relative_change - 3463.0 / 98_981.5).abs() < 1e-12);
        assert_eq!(c.verdict, Verdict::Warning);
        assert_eq!(c.magnitude, Magnitude::Large);
    }

    #[test]
    fn compare_passes_identical_runs() {
        let c = compare(&BASE_OVERLAP, &BASE_OVERLAP, &Thresholds::default()).expect("data");
        assert_eq!(c.verdict, Verdict::Pass);
        assert!(c.shift.abs() < 1e-12);
        assert!(c.cliffs_delta.abs() < 1e-12);
        assert_eq!(c.magnitude, Magnitude::Negligible);
    }

    #[test]
    fn too_few_samples_only_warn() {
        let c = compare(
            &BASE_SHIFTED[..10],
            &HEAD_SHIFTED[..10],
            &Thresholds::default(),
        )
        .expect("data");
        assert!(c.significant && c.above_threshold);
        assert_eq!(c.verdict, Verdict::Warning);
        assert!(c.note.is_some());
        assert_eq!(compare(&[], &[1], &Thresholds::default()), None);
    }

    #[test]
    fn magnitudes() {
        assert_eq!(Magnitude::of(0.1), Magnitude::Negligible);
        assert_eq!(Magnitude::of(-0.2), Magnitude::Small);
        assert_eq!(Magnitude::of(0.4), Magnitude::Medium);
        assert_eq!(Magnitude::of(-0.9), Magnitude::Large);
    }
}
