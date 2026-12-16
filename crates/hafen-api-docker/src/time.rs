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

/// Formats `time` like [`rfc3339_nanos`], but always with nine digits of fraction (Moby's
/// `RFC3339NanoFixed`, the timestamps of `docker logs -t`).
pub(crate) fn rfc3339_nanos_fixed(time: SystemTime) -> String {
    let nanos = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let whole = rfc3339_nanos(time - std::time::Duration::from_nanos(u64::from(nanos)));
    let seconds = whole.strip_suffix('Z').unwrap_or(&whole);
    format!("{seconds}.{nanos:09}Z")
}

/// Parses a UTC timestamp as [`rfc3339_nanos`] writes it (`2026-12-15T09:30:00.5Z`).
pub(crate) fn parse_rfc3339_utc(text: &str) -> Option<SystemTime> {
    let text = text.strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let mut date = date.splitn(3, '-').map(str::parse::<u64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
    let mut clock = clock.splitn(3, ':').map(str::parse::<u64>);
    let (hour, minute, second) = (
        clock.next()?.ok()?,
        clock.next()?.ok()?,
        clock.next()?.ok()?,
    );
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    let nanos = if fraction.is_empty() {
        0
    } else if fraction.len() <= 9 && fraction.bytes().all(|b| b.is_ascii_digit()) {
        format!("{fraction:0<9}").parse::<u32>().ok()?
    } else {
        return None;
    };
    let days = days_from_civil(year, month, day)?;
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second.min(60);
    Some(UNIX_EPOCH + std::time::Duration::new(secs, nanos))
}

/// `(year, month, day)` to days since 1970-01-01 (Howard Hinnant's `days_from_civil`); `None`
/// before 1970.
fn days_from_civil(year: u64, month: u64, day: u64) -> Option<u64> {
    let year = if month <= 2 {
        year.checked_sub(1)?
    } else {
        year
    };
    let era = year / 400;
    let yoe = year - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146_097 + doe).checked_sub(719_468)
}

/// Days since 1970-01-01 to `(year, month, day)` in the proleptic Gregorian calendar (Howard
/// Hinnant's `civil_from_days`).
pub(crate) fn civil_from_days(days: u64) -> (u64, u64, u64) {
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

    #[test]
    fn fixed_format_keeps_nine_digits() {
        let time = UNIX_EPOCH + Duration::new(1_797_327_001, 500_000_000);
        assert_eq!(rfc3339_nanos_fixed(time), "2026-12-15T09:30:01.500000000Z");
        let time = UNIX_EPOCH + Duration::from_secs(1_797_327_001);
        assert_eq!(rfc3339_nanos_fixed(time), "2026-12-15T09:30:01.000000000Z");
    }

    #[test]
    fn parses_what_it_formats() {
        for (secs, nanos) in [
            (0, 0),
            (951_782_400, 0),
            (1_797_327_000, 123_456_789),
            (1_797_327_000, 500_000_000),
            (4_107_542_399, 1),
        ] {
            let time = UNIX_EPOCH + Duration::new(secs, nanos);
            assert_eq!(parse_rfc3339_utc(&rfc3339_nanos(time)), Some(time));
        }
        assert_eq!(parse_rfc3339_utc("2026-12-15T09:30:00"), None);
        assert_eq!(parse_rfc3339_utc("2026-13-15T09:30:00Z"), None);
        assert_eq!(parse_rfc3339_utc("2026-12-15T09:30:00.1234567891Z"), None);
    }
}
