//! Timestamps in Go's `time.RFC3339Nano` format, as Docker clients parse them.

use std::time::{SystemTime, UNIX_EPOCH};

/// Go's zero `time.Time` in RFC 3339: what Moby reports for a time that has not happened yet.
pub(crate) const GO_ZERO_TIME: &str = "0001-01-01T00:00:00Z";

/// Formats `time` as UTC RFC 3339 with nanoseconds (`2026-12-15T09:30:00.123456789Z`). Trailing
/// zeros of the fraction are dropped, as Go does; times before 1970 are clamped to the epoch.
pub(crate) fn rfc3339_nanos(time: SystemTime) -> String {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since_epoch.as_secs();
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let (year, month, day) = civil_from_days(days);
    let mut out = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    );
    let nanos = since_epoch.subsec_nanos();
    if nanos != 0 {
        let fraction = format!("{nanos:09}");
        out.push('.');
        out.push_str(fraction.trim_end_matches('0'));
    }
    out.push('Z');
    out
}

/// Days since 1970-01-01 to `(year, month, day)` in the proleptic Gregorian calendar (Howard
/// Hinnant's `civil_from_days`).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn at(secs: u64, nanos: u32) -> String {
        rfc3339_nanos(UNIX_EPOCH + Duration::new(secs, nanos))
    }

    #[test]
    fn formats_like_go() {
        assert_eq!(at(0, 0), "1970-01-01T00:00:00Z");
        assert_eq!(at(951_782_400, 0), "2000-02-29T00:00:00Z");
        assert_eq!(
            at(1_797_327_000, 123_456_789),
            "2026-12-15T09:30:00.123456789Z"
        );
        assert_eq!(at(1_797_327_000, 500_000_000), "2026-12-15T09:30:00.5Z");
        assert_eq!(at(4_107_542_399, 0), "2100-02-28T23:59:59Z");
    }
}
