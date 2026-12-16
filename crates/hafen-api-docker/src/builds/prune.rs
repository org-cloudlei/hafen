//! `POST /build/prune` (`docker builder prune`): the query as Moby reads it
//! (`postPrune`, `toBuildkitPruneInfo`) and `BuildKit`'s prune request.

use std::time::{SystemTime, UNIX_EPOCH};

use hafen_buildkit::control::PruneRequest;

use crate::images::import::changes::go_duration;
use crate::query::Query;
use crate::version::ApiVersion;

/// Filters `BuildKit`'s cache records are matched on, with the name Moby takes them by.
const CACHE_FIELDS: [&str; 7] = [
    "id",
    "parent",
    "type",
    "description",
    "inuse",
    "shared",
    "private",
];

/// Filters Moby accepts but does not apply.
const IGNORED_FILTERS: [&str; 2] = ["label", "label!"];

/// The prune `query` asks for at API `version`; `now` resolves an `until` timestamp. Errors are
/// Moby's messages, all `400`s.
pub(crate) fn request(
    query: &Query,
    version: ApiVersion,
    now: SystemTime,
) -> Result<PruneRequest, String> {
    let filters = query.filters()?;
    if let Some(key) = filters.0.keys().find(|key| {
        !matches!(key.as_str(), "until" | "unused-for")
            && !IGNORED_FILTERS.contains(&key.as_str())
            && !CACHE_FIELDS.contains(&key.as_str())
    }) {
        return Err(format!("invalid filter '{key}'"));
    }
    let failed = |message: String| format!("failed to prune build cache: {message}");
    let until = filters.values("until");
    let unused_for = filters.values("unused-for");
    if !until.is_empty() && !unused_for.is_empty() {
        return Err(failed(
            "conflicting filters: \"until\" and \"unused-for\"".to_owned(),
        ));
    }
    let (key, values) = if unused_for.is_empty() {
        ("until", until)
    } else {
        ("unused-for", unused_for)
    };
    let keep_duration = match values {
        [] => 0,
        [value] => keep_duration(value, now).map_err(|error| {
            failed(format!(
                "\"{key}\" filter expects a duration (e.g., '24h') or a timestamp: {error}"
            ))
        })?,
        _ => return Err(failed("filters expect only one value".to_owned())),
    };
    let mut filter = Vec::new();
    for field in CACHE_FIELDS {
        if !filters.contains(field) {
            continue;
        }
        match filters.values(field) {
            [] => filter.push(field.to_owned()),
            [value] if field == "id" => filter.push(format!("{field}~={value}")),
            [value] => filter.push(format!("{field}=={value}")),
            _ => return Err(failed("filters expect only one value".to_owned())),
        }
    }

    let bytes = |name: &str| -> Result<i64, String> {
        match query.get(name) {
            None | Some("") => Ok(0),
            Some(value) => value.parse().map_err(|_| {
                format!(
                    "{name} is in bytes and expects an integer, got {value}: strconv.Atoi: \
                     parsing \"{value}\": invalid syntax"
                )
            }),
        }
    };
    let (reserved_space, max_used_space, min_free_space) = if version >= ApiVersion::new(1, 48) {
        let mut reserved = bytes("reserved-space")?;
        if reserved == 0 {
            reserved = bytes("keep-storage")?;
        }
        (reserved, bytes("max-used-space")?, bytes("min-free-space")?)
    } else {
        (bytes("keep-storage")?, 0, 0)
    };
    Ok(PruneRequest {
        filter: vec![filter.join(",")],
        all: query.bool("all"),
        keep_duration,
        reserved_space,
        max_used_space,
        min_free_space,
    })
}

/// An `until` value in nanoseconds before `now`: a Go duration (`24h`) or a Unix timestamp
/// (`seconds[.fraction]`), as Moby's `GetTimestamp` reads them (RFC 3339 dates are not
/// supported).
fn keep_duration(value: &str, now: SystemTime) -> Result<i64, String> {
    if let Ok(nanos) = go_duration(value) {
        return Ok(nanos.max(0));
    }
    let (seconds, fraction) = value.split_once('.').unwrap_or((value, ""));
    let invalid = || format!("failed to parse value as time or duration: \"{value}\"");
    let seconds: i64 = seconds.parse().map_err(|_| invalid())?;
    if fraction.len() > 9 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    let nanos: i64 = if fraction.is_empty() {
        0
    } else {
        format!("{fraction:0<9}").parse().map_err(|_| invalid())?
    };
    let then = i128::from(seconds) * 1_000_000_000 + i128::from(nanos);
    let now = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX));
    Ok(i64::try_from((now - then).max(0)).unwrap_or(i64::MAX))
}
