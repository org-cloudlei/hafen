//! The small parsers of a Docker API request: the path's version prefix, query strings with
//! percent-decoding, booleans, integers and `filters`, signals, wait conditions, container
//! names, and the queries of `POST /images/create` (pull) and `POST /images/{name}/tag`.
//!
//! Input: `path?query`, as it arrives in the request line.

#![no_main]

use hafen_api_docker::containers::{WaitCondition, names, signal};
use hafen_api_docker::images::{Platform, PullRequest, Reference, Route, tag_target};
use hafen_api_docker::query::Query;
use hafen_api_docker::version::{self, ApiVersion};
use hyper::Method;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(target) = std::str::from_utf8(data) else {
        return;
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    let (requested, endpoint) = version::split_path(path);
    if let Some(requested) = requested {
        let _ = version::check(requested);
        assert_eq!(
            ApiVersion::parse(&requested.to_string()),
            Some(requested),
            "a version prints as itself"
        );
    }
    for method in [Method::GET, Method::POST, Method::DELETE, Method::HEAD] {
        let _ = Route::parse(&method, endpoint);
    }

    let query = Query::parse(Some(query));
    for name in ["all", "force", "size", "link", "v"] {
        let _ = query.bool(name);
    }
    let _ = query.int("t");
    let _ = query.int("limit");
    if let Ok(filters) = query.filters() {
        let _ = filters.unknown_key(&["id", "name", "label", "status"]);
        let _ = filters.values("label");
    }
    if let Some(raw) = query.get("signal")
        && let Ok(number) = signal::parse(raw)
    {
        assert!(number > 0, "signal {raw:?} parsed to {number}");
    }
    let _ = WaitCondition::parse(query.get("condition"));
    if let Some(name) = query.get("name") {
        let _ = names::is_valid_name(name.strip_prefix('/').unwrap_or(name));
    }
    if let Some(platform) = query.get("platform") {
        let _ = Platform::parse(platform);
    }
    if let Ok(pull) = PullRequest::from_query(query.pairs(), "") {
        let source = Reference::parse(query.get("fromImage").expect("a pull has an image"))
            .expect("a pull has a valid source");
        assert_eq!(pull.reference.name(), source.name());
        // The CLI supplies latest itself for a single pull. A bare repository without
        // a separate nonempty tag asks the engine for every tag.
        assert_eq!(
            pull.all_tags(),
            source.tag().is_none()
                && source.digest().is_none()
                && query.get("tag").is_none_or(str::is_empty),
            "only a bare repository selects all tags"
        );
    }
    if let Ok(target) = tag_target(query.pairs()) {
        assert!(target.digest().is_none(), "tag targets have no digest");
    }
});
