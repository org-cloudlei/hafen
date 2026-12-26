use hyper::Method;

use super::*;

fn query(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn pull_requests_as_the_cli_sends_them() {
    let pull = PullRequest::from_query(&query(&[("fromImage", "alpine"), ("tag", "latest")]), "")
        .expect("valid");
    assert_eq!(
        pull.reference.to_string(),
        "docker.io/library/alpine:latest"
    );
    assert_eq!(pull.platform, None);
    assert_eq!(pull.auth, AuthConfig::default());

    // SDKs put the tag into fromImage.
    let pull =
        PullRequest::from_query(&query(&[("fromImage", "ghcr.io/o/a:v1")]), "").expect("valid");
    assert_eq!(pull.reference.to_string(), "ghcr.io/o/a:v1");

    let digest = "sha256:4bcff63911fcb4448bd4fdacec207030997caf25e9bea4045fa6c8c44de311d1";
    let pull = PullRequest::from_query(
        &query(&[
            ("fromImage", "alpine"),
            ("tag", digest),
            ("platform", "linux/amd64"),
        ]),
        "",
    )
    .expect("valid");
    assert_eq!(pull.reference.digest(), Some(digest));
    assert_eq!(pull.reference.tag(), None);
    assert_eq!(
        pull.platform,
        Some(Platform {
            os: "linux".into(),
            architecture: "amd64".into(),
            variant: String::new()
        })
    );
}

#[test]
fn a_pull_without_tag_pulls_all_tags() {
    let pull = PullRequest::from_query(&query(&[("fromImage", "ghcr.io/o/a")]), "").expect("valid");
    assert!(pull.all_tags());
    assert_eq!(pull.reference.to_string(), "ghcr.io/o/a");
    let pull = PullRequest::from_query(&query(&[("fromImage", "alpine"), ("tag", "")]), "")
        .expect("valid");
    assert!(pull.all_tags(), "an empty tag is no tag");
    let pull = PullRequest::from_query(&query(&[("fromImage", "alpine"), ("tag", "3")]), "")
        .expect("valid");
    assert!(!pull.all_tags());
}

#[test]
fn invalid_pulls_are_bad_requests() {
    let error =
        |pairs: &[(&str, &str)]| PullRequest::from_query(&query(pairs), "").expect_err("invalid");
    assert!(matches!(error(&[]), ImageError::InvalidArgument(_)));
    assert!(matches!(
        error(&[("fromImage", "Alpine")]),
        ImageError::InvalidArgument(m) if m.contains("lowercase")
    ));
    assert!(matches!(
        error(&[("fromImage", "alpine"), ("tag", "x"), ("platform", "linux/arm64/v8/x")]),
        ImageError::InvalidArgument(m) if m.contains("platform")
    ));
    assert_eq!(
        error(&[("fromImage", "Alpine")]).status(),
        StatusCode::BAD_REQUEST
    );
    assert!(PullRequest::from_query(&query(&[("fromImage", "a:1")]), "!!").is_err());
}

#[test]
fn pull_platforms_parse_as_containerd_does() {
    let pull = |platform: &str| {
        PullRequest::from_query(
            &query(&[("fromImage", "alpine"), ("platform", platform)]),
            "",
        )
    };
    // Moby's `TestImagePullPlatformInvalid`.
    let error = pull("foobar").expect_err("invalid");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert!(matches!(
        error,
        ImageError::InvalidArgument(m)
            if m == "\"foobar\": unknown operating system or architecture: invalid argument"
    ));
    let platform = |s: &str| pull(s).expect("valid").platform.expect("given");
    assert_eq!(platform("linux"), Platform::guest());
    assert_eq!(platform("arm64"), Platform::guest());
    assert_eq!(platform("linux/x86_64").architecture, "amd64");
    assert_eq!(platform("linux/aarch64/v8").architecture, "arm64");
}

#[test]
fn platforms() {
    assert_eq!(Platform::parse("linux").expect("valid"), Platform::guest());
    assert_eq!(
        Platform::parse("linux/aarch64/v8").expect("valid"),
        Platform {
            os: "linux".into(),
            architecture: "arm64".into(),
            variant: "v8".into()
        }
    );
    assert!(Platform::parse("").is_err());
    assert!(Platform::parse("linux/").is_err());
}

#[test]
fn routes() {
    assert_eq!(
        Route::parse(&Method::POST, "/images/create"),
        Some(Route::Create)
    );
    assert_eq!(
        Route::parse(&Method::GET, "/images/json"),
        Some(Route::List)
    );
    assert_eq!(
        Route::parse(&Method::GET, "/images/ghcr.io/o/a:v1/json"),
        Some(Route::Inspect("ghcr.io/o/a:v1"))
    );
    assert_eq!(
        Route::parse(&Method::DELETE, "/images/alpine:latest"),
        Some(Route::Remove("alpine:latest"))
    );
    assert_eq!(
        Route::parse(&Method::POST, "/images/sha256:abc/tag"),
        Some(Route::Tag("sha256:abc"))
    );
    assert_eq!(
        Route::parse(&Method::POST, "/images/load"),
        Some(Route::Load)
    );
    assert!(is_upload(&Method::POST, "/v1.47/images/load"));
    assert!(is_upload(&Method::POST, "/v1.47/images/create"));
    assert!(!is_upload(&Method::GET, "/images/load"));
    assert_eq!(
        Route::parse(&Method::GET, "/images/get"),
        Some(Route::Save(None))
    );
    assert_eq!(
        Route::parse(&Method::GET, "/images/ghcr.io/o/a:v1/get"),
        Some(Route::Save(Some("ghcr.io/o/a:v1")))
    );
    assert_eq!(
        Route::parse(&Method::GET, "/images/ghcr.io/o/a:v1/history"),
        Some(Route::History("ghcr.io/o/a:v1"))
    );
    assert_eq!(Route::parse(&Method::POST, "/images/a/history"), None);
    assert_eq!(Route::parse(&Method::GET, "/images//history"), None);
    assert_eq!(Route::parse(&Method::POST, "/auth"), Some(Route::Auth));
    assert_eq!(Route::parse(&Method::GET, "/auth"), None);
    assert_eq!(Route::parse(&Method::GET, "/images//get"), None);
    assert_eq!(Route::parse(&Method::GET, "/images//json"), None);
    assert_eq!(Route::parse(&Method::PUT, "/images/alpine"), None);
    assert_eq!(Route::parse(&Method::GET, "/containers/json"), None);
}

#[test]
fn tag_targets() {
    let target = tag_target(&query(&[("repo", "me/app"), ("tag", "v2")])).expect("valid");
    assert_eq!(target.to_string(), "docker.io/me/app:v2");
    let target = tag_target(&query(&[("repo", "localhost:5000/app")])).expect("valid");
    assert_eq!(target.to_string(), "localhost:5000/app:latest");
    assert!(tag_target(&query(&[("repo", "app"), ("tag", "-x")])).is_err());
    assert!(tag_target(&query(&[])).is_err());
    // `docker tag busybox sha256:sometag`.
    assert_eq!(
        tag_target(&query(&[("repo", "sha256"), ("tag", "sometag")])),
        Err(ImageError::InvalidArgument(
            "refusing to create an ambiguous tag using digest algorithm as name".into()
        ))
    );
    assert!(tag_target(&query(&[("repo", "ghcr.io/sha256"), ("tag", "x")])).is_ok());
}

#[test]
fn path_names_are_percent_decoded() {
    assert_eq!(path_name("alpine:3"), "alpine:3");
    assert_eq!(path_name("%20"), " ");
    assert_eq!(path_name("ghcr.io%2Fo%2Fa%3Av1"), "ghcr.io/o/a:v1");
    assert_eq!(path_name("bad%zz%4"), "bad%zz%4");
    let route = Route::parse(&Method::DELETE, "/images/%20").expect("route");
    let name = route.name().map(path_name);
    assert_eq!(route.with_name(name.as_deref()), Route::Remove(" "));
    let route = Route::parse(&Method::GET, "/images/get").expect("route");
    assert_eq!(route.name(), None);
    assert_eq!(route.with_name(None), Route::Save(None));
    assert_eq!(Route::List.with_name(None), Route::List);
}
