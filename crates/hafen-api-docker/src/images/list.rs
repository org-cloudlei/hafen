//! `GET /images/json` (`docker images`): the query as Moby's image router reads it, the filters
//! as Moby's containerd image service applies them (`daemon/containerd/image_list.go`), and the
//! response fields that depend on the API version.
//!
//! Pure: filters see one image record at a time ([`Candidate`]), as Moby's do. An image is listed
//! if any of its records matches, and only the names of the matching records are listed, so
//! `docker images alpine:3` shows `alpine:3` but not `alpine:latest` of the same image.
//!
//! - `reference`: Go's `path.Match` patterns against the familiar reference
//!   (`alpine:3`, `ghcr.io/o/a:v1`) or, failing that, the familiar name (`alpine`).
//! - `dangling`: `true`/`1` or `false`/`0`; a dangling record is one without a name.
//! - `label`, `label!`: `key`, `key=value`, `key!=value` on the image configuration's labels.
//! - `before`, `since`: images created before or after the image a name, id or id prefix refers
//!   to; the store resolves those ([`ListOptions::before`], [`ListOptions::since`]).
//! - `until`: records created before a time: a Go duration (`10m`, before now), an RFC 3339
//!   time or date, or Unix seconds (`1700000000.5`). Times without a zone are read as UTC, the
//!   guest's zone (Moby reads them in the daemon's zone).

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{ImageError, ImageSummary, Reference};
use crate::query::Query;
use crate::version::ApiVersion;

/// The filters `GET /images/json` accepts (Moby's `acceptedImageFilterTags`).
const FILTERS: &[&str] = &[
    "before",
    "dangling",
    "label",
    "label!",
    "reference",
    "since",
    "until",
];

/// The API version that added `manifests` to the list.
const MANIFESTS_VERSION: ApiVersion = ApiVersion::new(1, 47);
/// The API version that added `Descriptor` to the list.
const DESCRIPTOR_VERSION: ApiVersion = ApiVersion::new(1, 48);

/// Most bytes of a label's key and value (containerd's `labels.Validate`).
const MAX_LABEL_SIZE: usize = 4096;

/// A Unix time in nanoseconds.
pub type UnixNanos = i128;

/// A validated `GET /images/json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListOptions {
    /// `all`: also intermediate images of the classic builder (Hafen has none).
    pub all: bool,
    /// `manifests` (API 1.47+): list each image's manifests.
    pub manifests: bool,
    /// `shared-size`: requested, not computed (`SharedSize` stays `-1`).
    pub shared_size: bool,
    pub version: ApiVersion,
    pub references: Vec<String>,
    pub dangling: Option<bool>,
    pub labels: Vec<LabelCheck>,
    /// Names whose images listed images must be older than.
    pub before: Vec<String>,
    /// Names whose images listed images must be newer than.
    pub since: Vec<String>,
    /// Records must have been created before each of these.
    pub until: Vec<UnixNanos>,
}

impl Default for ListOptions {
    /// Everything, as the newest API version lists it.
    fn default() -> Self {
        Self {
            all: false,
            manifests: false,
            shared_size: false,
            version: crate::version::MAX_VERSION,
            references: Vec::new(),
            dangling: None,
            labels: Vec::new(),
            before: Vec::new(),
            since: Vec::new(),
            until: Vec::new(),
        }
    }
}

impl ListOptions {
    /// Reads the query of `GET /images/json`. `now` is the reference of relative `until`s.
    pub fn from_query(
        query: &Query,
        version: ApiVersion,
        now: SystemTime,
    ) -> Result<Self, ImageError> {
        let filters = query.filters().map_err(ImageError::InvalidArgument)?;
        if let Some(key) = filters.unknown_key(FILTERS) {
            return Err(ImageError::InvalidArgument(format!(
                "invalid filter '{key}'"
            )));
        }
        let dangling = if filters.contains("dangling") {
            let values = filters.values("dangling");
            let is_false = values.iter().any(|v| v == "0" || v == "false");
            let is_true = values.iter().any(|v| v == "1" || v == "true");
            if is_false == is_true {
                return Err(ImageError::InvalidArgument(format!(
                    "invalid filter 'dangling=[{}]'",
                    values.join(" ")
                )));
            }
            Some(is_true)
        } else {
            None
        };
        let mut labels = Vec::new();
        for (key, negate) in [("label", false), ("label!", true)] {
            for value in filters.values(key) {
                labels.push(LabelCheck::parse(value, negate)?);
            }
        }
        let now = nanos_of(now);
        let until = filters
            .values("until")
            .iter()
            .map(|value| timestamp(value, now))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            all: query.bool("all"),
            manifests: version >= MANIFESTS_VERSION && query.bool("manifests"),
            shared_size: query.bool("shared-size"),
            version,
            references: filters.values("reference").to_vec(),
            dangling,
            labels,
            before: filters.values("before").to_vec(),
            since: filters.values("since").to_vec(),
            until,
        })
    }

    /// Does the record match every filter? `bounds` are the creation times `before` and `since`
    /// resolved to.
    #[must_use]
    pub fn matches(&self, candidate: &Candidate<'_>, bounds: &Bounds) -> bool {
        let created = candidate.image_created;
        if !bounds
            .before
            .iter()
            .all(|limit| created.is_some_and(|c| c < *limit))
            || !bounds
                .since
                .iter()
                .all(|limit| created.is_some_and(|c| c > *limit))
        {
            return false;
        }
        let record_created = candidate.record_created.unwrap_or(0);
        if !self.until.iter().all(|until| record_created < *until) {
            return false;
        }
        if !self
            .labels
            .iter()
            .all(|check| check.matches(candidate.labels))
        {
            return false;
        }
        if self.dangling.is_some_and(|d| d != candidate.dangling) {
            return false;
        }
        self.references.is_empty()
            || self
                .references
                .iter()
                .any(|pattern| reference_matches(pattern, candidate.name))
    }

    /// The summaries as this API version shows them.
    #[must_use]
    pub fn shape(&self, mut images: Vec<ImageSummary>) -> Vec<ImageSummary> {
        for image in &mut images {
            if !self.manifests {
                image.manifests = None;
            }
            if self.version < DESCRIPTOR_VERSION {
                image.descriptor = None;
            }
        }
        images
    }
}

/// The creation times `before` and `since` resolved to: an image must be older than every
/// `before` and newer than every `since`. Names whose image has no creation time impose nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bounds {
    pub before: Vec<UnixNanos>,
    pub since: Vec<UnixNanos>,
}

/// One image record as the filters see it.
#[derive(Debug, Clone, Copy)]
pub struct Candidate<'a> {
    /// The record's full name (`docker.io/library/alpine:3`).
    pub name: &'a str,
    /// A record without a name of its own (`moby-dangling@…`).
    pub dangling: bool,
    /// When the record was created in the store.
    pub record_created: Option<UnixNanos>,
    /// `created` of the image configuration.
    pub image_created: Option<UnixNanos>,
    /// The image configuration's labels.
    pub labels: &'a BTreeMap<String, String>,
}

/// One `label` or `label!` filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelCheck {
    key: String,
    /// `None`: only whether the label exists.
    value: Option<String>,
    negate: bool,
}

impl LabelCheck {
    /// `key`, `key=value` or `key!=value`, negated for `label!`.
    fn parse(filter: &str, negate: bool) -> Result<Self, ImageError> {
        let (key, value) = match filter.split_once('=') {
            Some((key, value)) => (key, Some(value)),
            None => (filter, None),
        };
        let size = key.len() + value.map_or(0, str::len);
        if size > MAX_LABEL_SIZE {
            return Err(ImageError::InvalidArgument(format!(
                "label key and value length ({size} bytes) greater than maximum size ({MAX_LABEL_SIZE} bytes)"
            )));
        }
        let (key, negate) = match key.strip_suffix('!') {
            Some(key) => (key, !negate),
            None => (key, negate),
        };
        Ok(Self {
            key: key.to_owned(),
            value: value.map(str::to_owned),
            negate,
        })
    }

    fn matches(&self, labels: &BTreeMap<String, String>) -> bool {
        let found = labels.get(&self.key);
        match &self.value {
            None => found.is_some() != self.negate,
            // A value check needs the label, negated or not (as in Moby).
            Some(value) => found.is_some_and(|found| (found == value) != self.negate),
        }
    }
}

/// Moby's `reference.FamiliarMatch`: `pattern` against the familiar form of `name`, then against
/// its familiar repository name. Names that are no reference and bad patterns match nothing.
#[must_use]
pub fn reference_matches(pattern: &str, name: &str) -> bool {
    let Ok(reference) = Reference::parse(name) else {
        return false;
    };
    match path_match(pattern, &reference.familiar()) {
        Ok(true) => true,
        Ok(false) => path_match(pattern, &reference.familiar_name()).unwrap_or(false),
        Err(BadPattern) => false,
    }
}

/// A malformed `path.Match` pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadPattern;

/// Go's `path.Match`: `*` matches any run of characters but `/`, `?` one character but `/`,
/// `[…]` a class (`^` negates, `a-z` ranges), `\` escapes. Like Go, a pattern that fails to match
/// is checked to the end for syntax errors.
pub fn path_match(pattern: &str, name: &str) -> Result<bool, BadPattern> {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let mut pattern = pattern.as_slice();
    let mut name = name.as_slice();
    'pattern: while !pattern.is_empty() {
        let (star, chunk, rest) = scan_chunk(pattern);
        pattern = rest;
        if star && chunk.is_empty() {
            // A trailing star matches the rest unless it has a `/`.
            return Ok(!name.contains(&'/'));
        }
        let (t, ok) = match_chunk(chunk, name)?;
        if ok && (t.is_empty() || !pattern.is_empty()) {
            name = t;
            continue;
        }
        if star {
            let mut i = 0;
            while i < name.len() && name[i] != '/' {
                let (t, ok) = match_chunk(chunk, &name[i + 1..])?;
                if ok {
                    if pattern.is_empty() && !t.is_empty() {
                        i += 1;
                        continue;
                    }
                    name = t;
                    continue 'pattern;
                }
                i += 1;
            }
        }
        while !pattern.is_empty() {
            let (_, chunk, rest) = scan_chunk(pattern);
            pattern = rest;
            match_chunk(chunk, &[])?;
        }
        return Ok(false);
    }
    Ok(name.is_empty())
}

/// Leading stars, then the chunk up to the next star outside a class.
fn scan_chunk(pattern: &[char]) -> (bool, &[char], &[char]) {
    let mut pattern = pattern;
    let mut star = false;
    while let Some(('*', rest)) = pattern.split_first() {
        pattern = rest;
        star = true;
    }
    let mut in_range = false;
    let mut i = 0;
    while i < pattern.len() {
        match pattern[i] {
            '\\' if i + 1 < pattern.len() => i += 1,
            '[' => in_range = true,
            ']' => in_range = false,
            '*' if !in_range => break,
            _ => {}
        }
        i += 1;
    }
    (star, &pattern[..i], &pattern[i..])
}

/// Matches `chunk` (no stars) at the start of `s`: the rest of `s` and whether it matched.
fn match_chunk<'a>(chunk: &[char], s: &'a [char]) -> Result<(&'a [char], bool), BadPattern> {
    let mut chunk = chunk;
    let mut s = s;
    // Once the match failed, the rest of the chunk is only checked for syntax.
    let mut failed = false;
    while let Some((&first, rest)) = chunk.split_first() {
        if !failed && s.is_empty() {
            failed = true;
        }
        match first {
            '[' => {
                let mut r = '\0';
                if !failed {
                    r = s[0];
                    s = &s[1..];
                }
                chunk = rest;
                let negated = chunk.first() == Some(&'^');
                if negated {
                    chunk = &chunk[1..];
                }
                let mut matched = false;
                let mut ranges = 0;
                loop {
                    if chunk.first() == Some(&']') && ranges > 0 {
                        chunk = &chunk[1..];
                        break;
                    }
                    let (lo, rest) = escaped(chunk)?;
                    chunk = rest;
                    let mut hi = lo;
                    if chunk.first() == Some(&'-') {
                        let (high, rest) = escaped(&chunk[1..])?;
                        hi = high;
                        chunk = rest;
                    }
                    if lo <= r && r <= hi {
                        matched = true;
                    }
                    ranges += 1;
                }
                if matched == negated {
                    failed = true;
                }
            }
            '?' => {
                if !failed {
                    if s[0] == '/' {
                        failed = true;
                    }
                    s = &s[1..];
                }
                chunk = rest;
            }
            '\\' => {
                let Some((&literal, rest)) = rest.split_first() else {
                    return Err(BadPattern);
                };
                if !failed {
                    if literal != s[0] {
                        failed = true;
                    }
                    s = &s[1..];
                }
                chunk = rest;
            }
            literal => {
                if !failed {
                    if literal != s[0] {
                        failed = true;
                    }
                    s = &s[1..];
                }
                chunk = rest;
            }
        }
    }
    Ok(if failed { (&[], false) } else { (s, true) })
}

/// One character of a class, possibly escaped; a class must go on after it.
fn escaped(chunk: &[char]) -> Result<(char, &[char]), BadPattern> {
    let chunk = match chunk.first() {
        None | Some('-' | ']') => return Err(BadPattern),
        Some('\\') => &chunk[1..],
        Some(_) => chunk,
    };
    let (&c, rest) = chunk.split_first().ok_or(BadPattern)?;
    if rest.is_empty() {
        return Err(BadPattern);
    }
    Ok((c, rest))
}

pub(crate) fn nanos_of(time: SystemTime) -> UnixNanos {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => UnixNanos::try_from(after.as_nanos()).unwrap_or(UnixNanos::MAX),
        Err(before) => -UnixNanos::try_from(before.duration().as_nanos()).unwrap_or(UnixNanos::MAX),
    }
}

/// `until` as Moby's `GetTimestamp` reads it, relative to `now`.
pub(crate) fn timestamp(value: &str, now: UnixNanos) -> Result<UnixNanos, ImageError> {
    let invalid = || {
        ImageError::InvalidArgument(format!(
            "failed to parse value as time or duration: {value:?}"
        ))
    };
    if value != "0"
        && let Some(duration) = go_duration(value)
    {
        // Moby passes whole seconds on.
        return Ok((now - duration).div_euclid(1_000_000_000) * 1_000_000_000);
    }
    if value.contains('-') {
        return rfc3339(value).ok_or_else(|| {
            ImageError::InvalidArgument(format!("cannot parse {value:?} as a time"))
        });
    }
    unix_timestamp(value).ok_or_else(invalid)
}

/// `seconds[.fraction]`.
fn unix_timestamp(value: &str) -> Option<UnixNanos> {
    let (seconds, fraction) = value.split_once('.').unwrap_or((value, ""));
    let seconds: i64 = seconds.parse().ok()?;
    let nanos = fraction_nanos(fraction)?;
    Some(UnixNanos::from(seconds) * 1_000_000_000 + nanos)
}

/// Up to nine fractional digits as nanoseconds; more are cut off.
fn fraction_nanos(fraction: &str) -> Option<UnixNanos> {
    if fraction.is_empty() {
        return Some(0);
    }
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits: String = fraction.chars().take(9).collect();
    format!("{digits:0<9}").parse().ok()
}

/// A Go duration (`1h30m`, `-1.5s`, `300ms`) in nanoseconds.
fn go_duration(value: &str) -> Option<UnixNanos> {
    let (negative, mut rest) = match value.as_bytes().first()? {
        b'-' => (true, &value[1..]),
        b'+' => (false, &value[1..]),
        _ => (false, value),
    };
    if rest == "0" {
        return Some(0);
    }
    if rest.is_empty() {
        return None;
    }
    let mut total: f64 = 0.0;
    while !rest.is_empty() {
        let number_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let number = &rest[..number_end];
        if number.is_empty() || number == "." {
            return None;
        }
        let number: f64 = number.parse().ok()?;
        rest = &rest[number_end..];
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let scale = match &rest[..unit_end] {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            _ => return None,
        };
        rest = &rest[unit_end..];
        total += number * scale;
    }
    if !total.is_finite() || total > 9.3e18 {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "bounded above; Go's durations are int64 nanoseconds"
    )]
    let nanos = total as i64;
    Some(UnixNanos::from(if negative { -nanos } else { nanos }))
}

/// `YYYY-MM-DD`, optionally with `Thh[:mm[:ss[.fraction]]]`, and a zone (`Z`, `±hh:mm`); no zone
/// means UTC.
fn rfc3339(value: &str) -> Option<UnixNanos> {
    if !value.is_ascii() {
        return None;
    }
    let bytes = value.as_bytes();
    let n = bytes.len();
    let (body, offset) = if let Some(body) = value.strip_suffix(['Z', 'z']) {
        (body, 0)
    } else if n > 6
        && matches!(bytes[n - 6], b'+' | b'-')
        && bytes[n - 3] == b':'
        && (value.contains(['T', 't']) || n - 6 == 10)
    {
        let sign = if bytes[n - 6] == b'-' { -1 } else { 1 };
        (&value[..n - 6], sign * zone(&value[n - 5..])?)
    } else {
        (value, 0)
    };
    let (date, time) = match body.split_once(['T', 't']) {
        Some((date, time)) => (date, Some(time)),
        None => (body, None),
    };
    let field = |s: &str, len: usize, max: i64| {
        (s.len() == len && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<i64>().ok())
            .flatten()
            .filter(|n| (0..=max).contains(n))
    };
    let mut parts = date.split('-');
    let year = field(parts.next()?, 4, 9999)?;
    let month = field(parts.next()?, 2, 12).filter(|m| *m > 0)?;
    let day = field(parts.next()?, 2, 31).filter(|d| *d > 0)?;
    if parts.next().is_some() {
        return None;
    }
    let mut seconds = days_from_civil(year, month, day) * 86_400;
    let mut nanos = 0;
    if let Some(time) = time {
        let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
        let mut clock = clock.split(':');
        seconds += field(clock.next()?, 2, 23)? * 3600;
        if let Some(minute) = clock.next() {
            seconds += field(minute, 2, 59)? * 60;
        }
        if let Some(second) = clock.next() {
            seconds += field(second, 2, 60)?;
        }
        if clock.next().is_some() {
            return None;
        }
        nanos = fraction_nanos(fraction)?;
    }
    Some(UnixNanos::from(seconds - offset) * 1_000_000_000 + nanos)
}

/// `hh:mm` of a zone offset, in seconds.
fn zone(value: &str) -> Option<i64> {
    let (hours, minutes) = value.split_once(':')?;
    let hours: i64 = hours.parse().ok().filter(|h| (0..24).contains(h))?;
    let minutes: i64 = minutes.parse().ok().filter(|m| (0..60).contains(m))?;
    Some(hours * 3600 + minutes * 60)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests;
