//! Building blocks shared by every benchmark that writes a `hafen-bench` result document:
//! `hafen bench` (Docker API scenarios) and the VM benchmark of `hafen-vmm`
//! (`cargo xtask bench-vm`), and the regression gate that compares two runs ([`gate`]). The
//! schema and the methodology are in `bench/methodology.md`.

pub mod compare;
pub mod env;
pub mod gate;
pub mod stats;

use std::time::{SystemTime, UNIX_EPOCH};

/// Value of the `format` field: identifies a Hafen benchmark document.
pub const FORMAT: &str = "hafen-bench";
/// Current schema version. Additive changes keep it; renaming, removing or re-typing a field
/// bumps it.
pub const SCHEMA_VERSION: u32 = 1;

/// Formats a time as RFC 3339 in UTC with second precision, e.g. `2026-12-14T21:05:09Z`.
#[must_use]
pub fn rfc3339(time: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = civil(time);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Compact UTC timestamp for file names, e.g. `20261214T210509Z`.
#[must_use]
pub fn file_stamp(time: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = civil(time);
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

/// Splits a time into UTC calendar fields (Howard Hinnant's `civil_from_days`).
fn civil(time: SystemTime) -> (i64, u32, u32, u64, u64, u64) {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let narrow = |v: i64| u32::try_from(v).unwrap_or(0);
    (
        year,
        narrow(month),
        narrow(day),
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn formats_timestamps() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        // 2024-02-29T12:34:56Z, a leap day.
        let t = UNIX_EPOCH + Duration::from_secs(1_709_210_096);
        assert_eq!(rfc3339(t), "2024-02-29T12:34:56Z");
        assert_eq!(file_stamp(t), "20240229T123456Z");
        // 2026-12-31T23:59:59Z
        let t = UNIX_EPOCH + Duration::from_secs(1_798_761_599);
        assert_eq!(rfc3339(t), "2026-12-31T23:59:59Z");
    }
}
