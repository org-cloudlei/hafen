//! Synthetic data for the spike's stress test only (PLAN.md 8.3: "log view with 100,000 lines").
//!
//! Nothing here is engine data: the log stress page and the scroll benchmark label it as a fixture,
//! and no other view uses it. The generator is deterministic (same lines on every run), so frame
//! benchmarks are comparable.

use hafen_ui::gpui::SharedString;
use hafen_ui::log_view::{Level, Line};

/// Number of lines of the stress fixture.
pub(crate) const STRESS_LINES: usize = 100_000;

/// A small deterministic PRNG (xorshift64*), enough to vary fixture lines.
#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        let len = u64::try_from(items.len()).unwrap_or(1);
        items[usize::try_from(self.next() % len).unwrap_or(0)]
    }
}

const ROUTES: &[&str] = &[
    "/api/v1/orders",
    "/api/v1/orders/8812",
    "/api/v1/users/me",
    "/healthz",
    "/static/app.3f9c1.js",
    "/api/v1/search?q=harbor",
    "/metrics",
];
const METHODS: &[&str] = &["GET", "GET", "GET", "POST", "PUT", "DELETE"];
const WORKERS: &[&str] = &["worker-1", "worker-2", "worker-3", "scheduler", "db-pool"];
const WARNINGS: &[&str] = &[
    "slow query on orders (412 ms), consider an index on customer_id",
    "retrying upstream payment-gateway (attempt 2/5)",
    "cache miss rate above 35% for session store",
    "deprecated header X-Forwarded-Host used by client 10.0.4.17",
];
const ERRORS: &[&str] = &[
    "connection reset by peer while reading from redis:6379",
    "upstream returned 503 Service Unavailable after 2.0 s",
    "failed to decode request body: expected value at line 1 column 1",
    "deadline exceeded waiting for lock orders:8812",
];
const UNICODE: &[&str] = &[
    "user 山田太郎 signed in from Tōkyō",
    "Größe der Warteschlange: 128 Einträge",
    "processed emoji payload 🚢⚓🌊 for tenant hafen-demo",
    "café menu synced (é, ñ, ø, ß)",
];

/// The 100,000-line fixture: web server and worker style lines with all levels, varied lengths
/// and some non-ASCII text (CJK, accents, emoji) to exercise shaping.
#[must_use]
pub(crate) fn stress_log() -> Vec<Line> {
    stress_log_with(STRESS_LINES)
}

/// Like [`stress_log`], with `count` lines.
#[must_use]
pub(crate) fn stress_log_with(count: usize) -> Vec<Line> {
    let mut rng = Rng(0x4841_4645_4e21);
    let mut millis: u64 = 9 * 3_600_000; // 09:00:00.000
    (0..count)
        .map(|i| {
            millis += rng.next() % 40;
            let time = SharedString::from(format!(
                "{:02}:{:02}:{:02}.{:03}",
                (millis / 3_600_000) % 24,
                (millis / 60_000) % 60,
                (millis / 1000) % 60,
                millis % 1000
            ));
            let roll = rng.next() % 100;
            let (level, text) = match roll {
                0..=2 => (Level::Error, rng.pick(ERRORS).to_owned()),
                3..=9 => (Level::Warn, rng.pick(WARNINGS).to_owned()),
                10..=13 => (Level::Info, rng.pick(UNICODE).to_owned()),
                14..=29 => (
                    Level::Debug,
                    format!(
                        "{} picked job #{} from queue default ({} pending)",
                        rng.pick(WORKERS),
                        100_000 + i,
                        rng.next() % 64
                    ),
                ),
                _ => {
                    let status = match rng.next() % 20 {
                        0 => 404,
                        1 => 500,
                        2 | 3 => 201,
                        _ => 200,
                    };
                    let text = format!(
                        "{} {} {} {} B in {} ms (req {:08x})",
                        rng.pick(METHODS),
                        rng.pick(ROUTES),
                        status,
                        200 + rng.next() % 48_000,
                        1 + rng.next() % 250,
                        rng.next() & 0xffff_ffff
                    );
                    (Level::Info, text)
                }
            };
            Line {
                time,
                level,
                text: text.into(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stress_log_has_100k_varied_deterministic_lines() {
        let log = stress_log();
        assert_eq!(log.len(), 100_000);
        assert_eq!(log, stress_log(), "deterministic");
        for level in [Level::Debug, Level::Info, Level::Warn, Level::Error] {
            assert!(log.iter().any(|l| l.level == level), "{level:?} present");
        }
        assert!(
            log.iter().any(|l| !l.text.is_ascii()),
            "non-ASCII lines present"
        );
        assert!(
            log.windows(2).all(|w| w[0].time <= w[1].time),
            "time is monotonic"
        );
    }
}
