use std::fmt::Write as _;
use std::time::Duration;

use super::*;
use crate::images::types::{ManifestImageData, ManifestSize, OciDescriptor, OciPlatform};
use crate::images::{ManifestSummary, UnpackedSize};

const SECOND: UnixNanos = 1_000_000_000;

fn options(query: &str) -> Result<ListOptions, ImageError> {
    options_at(query, crate::version::MAX_VERSION)
}

fn options_at(query: &str, version: ApiVersion) -> Result<ListOptions, ImageError> {
    ListOptions::from_query(
        &Query::parse(Some(query)),
        version,
        UNIX_EPOCH + Duration::from_secs(1_000_000),
    )
}

/// `filters` as the CLI encodes them.
fn filters(json: &str) -> String {
    let mut out = String::from("filters=");
    for byte in json.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn candidate<'a>(name: &'a str, labels: &'a BTreeMap<String, String>) -> Candidate<'a> {
    Candidate {
        name,
        dangling: name.starts_with("moby-dangling@"),
        record_created: Some(100 * SECOND),
        image_created: Some(50 * SECOND),
        labels,
    }
}

#[test]
fn path_match_as_go_matches() {
    // Go's `path.Match` test table.
    let ok = [
        ("abc", "abc", true),
        ("*", "abc", true),
        ("*c", "abc", true),
        ("a*", "a", true),
        ("a*", "abc", true),
        ("a*", "ab/c", false),
        ("a*/b", "abc/b", true),
        ("a*/b", "a/c/b", false),
        ("a*b*c*d*e*/f", "axbxcxdxe/f", true),
        ("a*b*c*d*e*/f", "axbxcxdxexxx/f", true),
        ("a*b*c*d*e*/f", "axbxcxdxe/xxx/f", false),
        ("a*b*c*d*e*/f", "axbxcxdxexxx/fff", false),
        ("a*b?c*x", "abxbbxdbxebxczzx", true),
        ("a*b?c*x", "abxbbxdbxebxczzy", false),
        ("ab[c]", "abc", true),
        ("ab[b-d]", "abc", true),
        ("ab[e-g]", "abc", false),
        ("ab[^c]", "abc", false),
        ("ab[^b-d]", "abc", false),
        ("ab[^e-g]", "abc", true),
        ("a\\*b", "a*b", true),
        ("a\\*b", "ab", false),
        ("a?b", "a☺b", true),
        ("a[^a]b", "a☺b", true),
        ("a???b", "a☺b", false),
        ("a[^a][^a][^a]b", "a☺b", false),
        ("[a-ζ]*", "α", true),
        ("*[a-ζ]", "A", false),
        ("a?b", "a/b", false),
        ("a*b", "a/b", false),
        ("[\\]a]", "]", true),
        ("[\\-]", "-", true),
        ("[x\\-]", "x", true),
        ("[x\\-]", "-", true),
        ("[x\\-]", "z", false),
        ("[\\-x]", "x", true),
        ("[\\-x]", "-", true),
        ("[\\-x]", "a", false),
        ("*x", "xxx", true),
    ];
    for (pattern, name, matched) in ok {
        assert_eq!(path_match(pattern, name), Ok(matched), "{pattern} {name}");
    }
    let bad = [
        ("[]a]", "]"),
        ("[-]", "-"),
        ("[x-]", "x"),
        ("[x-]", "-"),
        ("[x-]", "z"),
        ("[-x]", "x"),
        ("[-x]", "-"),
        ("[-x]", "a"),
        ("\\", "a"),
        ("[a-b-c]", "a"),
        ("[", "a"),
        ("[^", "a"),
        ("[^bc", "a"),
        ("a[", "a"),
        ("a[", "ab"),
        ("a[", "x"),
        ("a/b[", "x"),
    ];
    for (pattern, name) in bad {
        assert_eq!(
            path_match(pattern, name),
            Err(BadPattern),
            "{pattern} {name}"
        );
    }
}

#[test]
fn references_match_the_familiar_form_or_name() {
    let cases = [
        // `docker images busybox`, `busybox:latest`, `busybox:nonexistent`.
        ("busybox", "docker.io/library/busybox:latest", true),
        ("busybox:latest", "docker.io/library/busybox:latest", true),
        (
            "busybox:nonexistent",
            "docker.io/library/busybox:latest",
            false,
        ),
        ("library/busybox", "docker.io/library/busybox:latest", false),
        // TestImagesEnsureImageWithTagIsListed.
        ("imagewithtag:v1", "docker.io/library/imagewithtag:v1", true),
        (
            "imagewithtag:v1",
            "docker.io/library/imagewithtag:v1v1",
            false,
        ),
        ("imagewithtag", "docker.io/library/imagewithtag:v1v1", true),
        // TestAPIImagesFilters.
        ("utest*/*", "docker.io/library/utest:tag1", false),
        ("utest*/*", "docker.io/utest/docker:tag2", true),
        ("utest*/*", "utest:5000/docker:tag3", true),
        ("utest*", "docker.io/library/utest:tag1", true),
        ("utest*", "docker.io/utest/docker:tag2", false),
        ("utest", "docker.io/library/utest:tag1", true),
        ("*5000*/*", "utest:5000/docker:tag3", true),
        ("*5000*/*", "docker.io/utest/docker:tag2", false),
        // TestImagesFilterNameWithPort.
        ("a.b.c.d:5000/hello", "a.b.c.d:5000/hello:latest", true),
        (
            "a.b.c.d:5000/hello:latest",
            "a.b.c.d:5000/hello:latest",
            true,
        ),
        (
            "a.b.c.d:5000/hello:no-such-tag",
            "a.b.c.d:5000/hello:latest",
            false,
        ),
        // Digested records.
        (
            "alpine@sha256:*",
            "docker.io/library/alpine@sha256:1111111111111111111111111111111111111111111111111111111111111111",
            true,
        ),
        ("ghcr.io/o/*", "ghcr.io/o/app:v1", true),
        // A bad pattern matches nothing.
        ("[", "docker.io/library/busybox:latest", false),
    ];
    for (pattern, name, matched) in cases {
        assert_eq!(
            reference_matches(pattern, name),
            matched,
            "{pattern} {name}"
        );
    }
}

#[test]
fn reads_the_query() {
    let none = options("").expect("valid");
    assert_eq!(
        none,
        ListOptions {
            version: crate::version::MAX_VERSION,
            ..ListOptions::default()
        }
    );

    let all = options(&format!(
        "all=1&manifests=1&shared-size=1&{}",
        filters(r#"{"reference":{"a":true,"b:1":true},"dangling":["false"],"before":["x"],"since":["y"]}"#)
    ))
    .expect("valid");
    assert!(all.all && all.manifests && all.shared_size);
    assert_eq!(all.references, ["a", "b:1"]);
    assert_eq!(all.dangling, Some(false));
    assert_eq!(all.before, ["x"]);
    assert_eq!(all.since, ["y"]);

    // `manifests` arrived with API 1.47.
    let old = options_at("manifests=1", ApiVersion::new(1, 46)).expect("valid");
    assert!(!old.manifests);
}

#[test]
fn refuses_unknown_and_invalid_filters_as_moby() {
    for (query, message) in [
        (r#"{"foo":["123"]}"#, "invalid filter 'foo'"),
        (
            r#"{"dangling":["invalid"]}"#,
            "invalid filter 'dangling=[invalid]'",
        ),
        (
            r#"{"dangling":["true","false"]}"#,
            "invalid filter 'dangling=[true false]'",
        ),
        (r#"{"dangling":[]}"#, "invalid filter 'dangling=[]'"),
        (
            r#"{"until":["yesterday"]}"#,
            "failed to parse value as time or duration: \"yesterday\"",
        ),
    ] {
        let error = options(&filters(query)).expect_err(query);
        assert_eq!(
            error,
            ImageError::InvalidArgument(message.to_owned()),
            "{query}"
        );
    }
    let error = options(&filters(&format!(
        r#"{{"label":["{}"]}}"#,
        "k".repeat(4097)
    )))
    .expect_err("too long");
    assert!(matches!(error, ImageError::InvalidArgument(m) if m.contains("maximum size")));
    assert!(matches!(
        options("filters=%7B"),
        Err(ImageError::InvalidArgument(_))
    ));
}

#[test]
fn every_filter_must_match_the_record() {
    let labels = BTreeMap::from([
        ("team".to_owned(), "infra".to_owned()),
        ("tier".to_owned(), "1".to_owned()),
    ]);
    let none = Bounds::default();
    let matches = |query: &str, name: &str| {
        options(&filters(query))
            .expect(query)
            .matches(&candidate(name, &labels), &none)
    };
    let alpine = "docker.io/library/alpine:3";
    let dangling =
        "moby-dangling@sha256:1111111111111111111111111111111111111111111111111111111111111111";

    assert!(matches("{}", alpine));
    assert!(matches(r#"{"reference":["nginx","alpine"]}"#, alpine));
    assert!(!matches(r#"{"reference":["nginx"]}"#, alpine));
    assert!(!matches(r#"{"reference":["alpine"]}"#, dangling));

    assert!(matches(r#"{"dangling":["true"]}"#, dangling));
    assert!(!matches(r#"{"dangling":["1"]}"#, alpine));
    assert!(matches(r#"{"dangling":["false"]}"#, alpine));
    assert!(!matches(r#"{"dangling":["0"]}"#, dangling));

    assert!(matches(r#"{"label":["team"]}"#, alpine));
    assert!(matches(r#"{"label":["team=infra","tier=1"]}"#, alpine));
    assert!(!matches(r#"{"label":["team=web"]}"#, alpine));
    assert!(!matches(r#"{"label":["owner"]}"#, alpine));
    assert!(matches(r#"{"label":["team!=web"]}"#, alpine));
    assert!(!matches(r#"{"label":["team!=infra"]}"#, alpine));
    // A value check needs the label, negated or not.
    assert!(!matches(r#"{"label!":["owner=x"]}"#, alpine));
    assert!(matches(r#"{"label!":["owner"]}"#, alpine));
    assert!(!matches(r#"{"label!":["team"]}"#, alpine));
    assert!(matches(r#"{"label!":["team=web"]}"#, alpine));
    assert!(!matches(r#"{"label!":["team=infra"]}"#, alpine));

    // The record was created at 100 s.
    assert!(matches(r#"{"until":["101"]}"#, alpine));
    assert!(!matches(r#"{"until":["100"]}"#, alpine));
    assert!(!matches(r#"{"until":["200","50"]}"#, alpine));
    assert!(matches(r#"{"until":["1970-01-01T00:01:41Z"]}"#, alpine));
}

#[test]
fn before_and_since_bound_the_image_creation_time() {
    let labels = BTreeMap::new();
    let alpine = candidate("docker.io/library/alpine:3", &labels);
    let all = ListOptions::default();
    let bounds = |before: &[UnixNanos], since: &[UnixNanos]| Bounds {
        before: before.to_vec(),
        since: since.to_vec(),
    };
    // Created at 50 s; both bounds are strict.
    assert!(all.matches(&alpine, &bounds(&[51 * SECOND], &[49 * SECOND])));
    assert!(!all.matches(&alpine, &bounds(&[50 * SECOND], &[])));
    assert!(!all.matches(&alpine, &bounds(&[], &[50 * SECOND])));
    assert!(!all.matches(&alpine, &bounds(&[60 * SECOND, 40 * SECOND], &[])));
    let unknown = Candidate {
        image_created: None,
        ..alpine
    };
    assert!(!all.matches(&unknown, &bounds(&[60 * SECOND], &[])));
    assert!(all.matches(&unknown, &Bounds::default()));
}

#[test]
fn until_reads_durations_times_and_timestamps() {
    let now = 1_000_000 * SECOND;
    for (value, expected) in [
        ("10m", now - 600 * SECOND),
        ("1h30m", now - 5400 * SECOND),
        ("1.5s", now - 2 * SECOND),
        ("-10s", now + 10 * SECOND),
        ("0", 0),
        ("1700000000", 1_700_000_000 * SECOND),
        ("1700000000.5", 1_700_000_000 * SECOND + 500_000_000),
        ("2023-11-14T22:13:20Z", 1_700_000_000 * SECOND),
        (
            "2023-11-14T22:13:20.123456789Z",
            1_700_000_000 * SECOND + 123_456_789,
        ),
        ("2023-11-15T00:13:20+02:00", 1_700_000_000 * SECOND),
        ("2023-11-14T20:13:20-02:00", 1_700_000_000 * SECOND),
        ("2023-11-14T22:13:20", 1_700_000_000 * SECOND),
        ("2023-11-14T22:13", 1_699_999_980 * SECOND),
        ("2023-11-14T22", 1_699_999_200 * SECOND),
        ("2023-11-14", 1_699_920_000 * SECOND),
        ("2023-11-14+01:00", 1_699_916_400 * SECOND),
    ] {
        assert_eq!(
            timestamp(value, now).map_err(|e| e.to_string()),
            Ok(expected),
            "{value}"
        );
    }
    for value in [
        "",
        "abc",
        "10x",
        "2023-13-01",
        "2023-11-14T25:00:00Z",
        "1.2.3",
        "-",
    ] {
        assert!(timestamp(value, now).is_err(), "{value}");
    }
}

fn summary() -> ImageSummary {
    let platform = OciPlatform {
        architecture: "arm64".into(),
        os: "linux".into(),
        variant: String::new(),
    };
    let descriptor = OciDescriptor {
        media_type: "application/vnd.oci.image.manifest.v1+json".into(),
        digest: "sha256:1".into(),
        size: 1,
        platform: None,
    };
    ImageSummary {
        id: "sha256:1".into(),
        parent_id: String::new(),
        repo_tags: vec!["alpine:3".into()],
        repo_digests: Vec::new(),
        created: 1,
        size: 2,
        shared_size: -1,
        labels: BTreeMap::new(),
        containers: -1,
        descriptor: Some(descriptor.clone()),
        manifests: Some(vec![ManifestSummary {
            id: "sha256:1".into(),
            descriptor,
            available: true,
            size: ManifestSize {
                total: 2,
                content: 1,
            },
            kind: "image".into(),
            attestation_data: None,
            image_data: Some(ManifestImageData {
                platform,
                containers: Vec::new(),
                size: UnpackedSize { unpacked: 1 },
            }),
        }]),
    }
}

#[test]
fn shapes_the_response_by_version_and_request() {
    let json = |options: &ListOptions| {
        serde_json::to_value(options.shape(vec![summary()])).expect("json")[0].clone()
    };
    let plain = json(&options("").expect("valid"));
    assert!(plain.get("Manifests").is_none(), "{plain}");
    assert!(plain.get("Descriptor").is_some());

    let with = json(&options("manifests=1").expect("valid"));
    assert_eq!(with["Manifests"][0]["Kind"], "image");

    let old = json(&options_at("manifests=1", ApiVersion::new(1, 47)).expect("valid"));
    assert!(old.get("Descriptor").is_none(), "{old}");
    assert_eq!(old["Manifests"].as_array().map(Vec::len), Some(1));
}
