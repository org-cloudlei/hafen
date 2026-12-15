//! The client against fake registries and token servers, connected in memory: every dial gets a
//! fresh hyper server on the other end of a duplex pipe, so the whole HTTP exchange is real.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1 as server;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;

use super::*;
use crate::registry::Connection;

/// One request a fake server saw.
#[derive(Debug, Clone)]
struct Seen {
    /// The dialed host and whether TLS was asked for.
    host: String,
    tls: bool,
    method: String,
    path: String,
    host_header: String,
    authorization: Option<String>,
    body: String,
}

/// Status, headers, body.
type Reply = (u16, Vec<(&'static str, String)>, String);
type Handler = Arc<dyn Fn(&Seen) -> Reply + Send + Sync>;

#[derive(Default, Clone)]
struct Fake {
    hosts: HashMap<String, Handler>,
    log: Arc<Mutex<Vec<Seen>>>,
}

impl Fake {
    fn host(
        mut self,
        host: &str,
        handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static,
    ) -> Self {
        self.hosts.insert(host.to_owned(), Arc::new(handler));
        self
    }

    fn seen(&self) -> Vec<Seen> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Dialer for Fake {
    fn dial(
        &self,
        target: Target,
    ) -> Pin<Box<dyn Future<Output = Result<Connection, String>> + Send + '_>> {
        Box::pin(async move {
            let handler = self
                .hosts
                .get(&target.host)
                .cloned()
                .ok_or_else(|| format!("cannot resolve {}", target.host))?;
            let (client, server_side) = tokio::io::duplex(1 << 16);
            let log = Arc::clone(&self.log);
            tokio::spawn(async move {
                let service = service_fn(move |request: hyper::Request<Incoming>| {
                    let handler = Arc::clone(&handler);
                    let log = Arc::clone(&log);
                    let target = target.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body
                            .collect()
                            .await
                            .map_or_default(http_body_util::Collected::to_bytes);
                        let header = |name| {
                            parts
                                .headers
                                .get(name)
                                .and_then(|v: &hyper::header::HeaderValue| v.to_str().ok())
                                .map(str::to_owned)
                        };
                        let seen = Seen {
                            host: target.host.clone(),
                            tls: target.tls,
                            method: parts.method.to_string(),
                            path: parts.uri.to_string(),
                            host_header: header(HOST).unwrap_or_default(),
                            authorization: header(AUTHORIZATION),
                            body: String::from_utf8_lossy(&body).into_owned(),
                        };
                        log.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(seen.clone());
                        let (status, headers, body) = handler(&seen);
                        let mut response = hyper::Response::new(Full::new(Bytes::from(body)));
                        *response.status_mut() = StatusCode::from_u16(status).expect("status");
                        for (name, value) in headers {
                            response
                                .headers_mut()
                                .append(name, value.parse().expect("header value"));
                        }
                        Ok::<_, Infallible>(response)
                    }
                });
                let _ = server::Builder::new()
                    .serve_connection(TokioIo::new(server_side), service)
                    .await;
            });
            Ok(Box::new(client) as Connection)
        })
    }
}

fn basic(user: &str, password: &str) -> String {
    format!("Basic {}", STANDARD.encode(format!("{user}:{password}")))
}

fn ok_json(body: &str) -> Reply {
    (
        200,
        vec![("content-type", "application/json".into())],
        body.to_owned(),
    )
}

fn unauthorized(challenge: &str) -> Reply {
    (
        401,
        vec![("www-authenticate", challenge.to_owned())],
        r#"{"errors":[{"code":"UNAUTHORIZED","message":"authentication required"}]}"#.to_owned(),
    )
}

fn user_password() -> Credentials {
    Credentials::UsernamePassword {
        username: "me".into(),
        password: "s3cret".into(),
    }
}

/// Docker Hub's shape: a Bearer challenge, a token server on another host that takes Basic
/// credentials, and (here) three pages of tags linked relatively.
fn hub() -> Fake {
    Fake::default()
        .host("registry-1.docker.io", |seen| {
            if seen.authorization.as_deref() != Some("Bearer t0k") {
                return unauthorized(
                    r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:me/app:pull""#,
                );
            }
            match seen.path.as_str() {
                "/v2/me/app/tags/list" => (
                    200,
                    vec![("link", r#"</v2/me/app/tags/list?last=b&n=2>; rel="next""#.into())],
                    r#"{"name":"me/app","tags":["a","b"]}"#.into(),
                ),
                "/v2/me/app/tags/list?last=b&n=2" => (
                    200,
                    vec![(
                        "link",
                        r#"<https://registry-1.docker.io/v2/me/app/tags/list?last=d&n=2>; rel="next""#.into(),
                    )],
                    r#"{"name":"me/app","tags":["c","d"]}"#.into(),
                ),
                "/v2/me/app/tags/list?last=d&n=2" => ok_json(r#"{"name":"me/app","tags":["e"]}"#),
                _ => (404, vec![], String::new()),
            }
        })
        .host("auth.docker.io", |seen| {
            let anonymous = seen.authorization.is_none();
            if !anonymous && seen.authorization.as_deref() != Some(basic("me", "s3cret").as_str()) {
                return (401, vec![], r#"{"details":"incorrect username or password"}"#.into());
            }
            if seen.path
                != "/token?service=registry.docker.io&scope=repository%3Ame%2Fapp%3Apull&account=me"
                && !anonymous
            {
                return (400, vec![], format!("unexpected {}", seen.path));
            }
            ok_json(r#"{"token":"t0k","expires_in":300}"#)
        })
}

#[tokio::test]
async fn bearer_tokens_and_pagination() {
    let fake = hub();
    let client = Client::new(&fake, &[]);
    let tags = client
        .tags("docker.io", "me/app", &user_password())
        .await
        .expect("tags");
    assert_eq!(tags, ["a", "b", "c", "d", "e"]);

    let seen = fake.seen();
    assert!(seen.iter().all(|s| s.tls), "HTTPS everywhere: {seen:?}");
    for s in &seen {
        match s.host.as_str() {
            // The password only ever goes to the token server.
            "auth.docker.io" => {
                assert_eq!(
                    s.authorization.as_deref(),
                    Some(basic("me", "s3cret").as_str())
                );
                assert_eq!(s.host_header, "auth.docker.io");
            }
            "registry-1.docker.io" => {
                assert_ne!(
                    s.authorization.as_deref(),
                    Some(basic("me", "s3cret").as_str())
                );
                assert_eq!(s.host_header, "registry-1.docker.io");
            }
            other => panic!("unexpected host {other}"),
        }
    }
    // Unauthenticated try, token, three pages.
    assert_eq!(seen.len(), 5, "{seen:?}");
}

#[tokio::test]
async fn anonymous_tokens() {
    let fake = hub();
    let client = Client::new(&fake, &[]);
    let tags = client
        .tags("docker.io", "me/app", &Credentials::None)
        .await
        .expect("tags");
    assert_eq!(tags.len(), 5);
    let token_requests: Vec<_> = fake
        .seen()
        .into_iter()
        .filter(|s| s.host == "auth.docker.io")
        .collect();
    assert_eq!(token_requests.len(), 1);
    assert_eq!(token_requests[0].authorization, None);
    assert_eq!(
        token_requests[0].path,
        "/token?service=registry.docker.io&scope=repository%3Ame%2Fapp%3Apull"
    );
}

#[tokio::test]
async fn a_wrong_password_is_unauthorized() {
    let fake = hub();
    let client = Client::new(&fake, &[]);
    let error = client
        .tags(
            "docker.io",
            "me/app",
            &Credentials::UsernamePassword {
                username: "me".into(),
                password: "wrong".into(),
            },
        )
        .await
        .expect_err("refused");
    assert!(
        matches!(&error, RegistryError::Unauthorized(m)
            if m.contains("auth.docker.io") && m.contains("incorrect username or password")),
        "{error:?}"
    );
}

#[tokio::test]
async fn identity_tokens_are_exchanged_with_a_post() {
    // The token server is the registry's own host here.
    let fake = Fake::default().host("ghcr.io", |seen| {
        if seen.path.starts_with("/token") {
            assert_eq!(seen.method, "POST");
            assert!(seen.body.contains("grant_type=refresh_token"));
            assert!(seen.body.contains("refresh_token=r3fresh"));
            assert!(seen.body.contains("scope=repository%3Ao%2Fa%3Apull"));
            assert!(seen.body.contains("client_id=hafen"));
            ok_json(r#"{"access_token":"acc3ss"}"#)
        } else if seen.authorization.as_deref() == Some("Bearer acc3ss") {
            ok_json(r#"{"tags":["v1"]}"#)
        } else {
            unauthorized(r#"Bearer realm="https://ghcr.io/token",service="ghcr.io""#)
        }
    });
    let client = Client::new(&fake, &[]);
    let tags = client
        .tags(
            "ghcr.io",
            "o/a",
            &Credentials::IdentityToken("r3fresh".into()),
        )
        .await
        .expect("tags");
    assert_eq!(tags, ["v1"]);
}

/// registry:2 with htpasswd, as an `--insecure-registry`: plain HTTP and Basic auth.
fn basic_registry() -> Fake {
    Fake::default().host("192.168.64.1", |seen| {
        if seen.authorization.as_deref() != Some(basic("me", "s3cret").as_str()) {
            return unauthorized(r#"Basic realm="Registry Realm""#);
        }
        if seen.path == "/v2/o/a/tags/list" {
            ok_json(r#"{"name":"o/a","tags":["1","2"]}"#)
        } else {
            (404, vec![], r#"{"errors":[{"code":"NAME_UNKNOWN","message":"repository name not known to registry"}]}"#.into())
        }
    })
}

#[tokio::test]
async fn basic_auth_on_an_insecure_registry() {
    let fake = basic_registry();
    let insecure = ["192.168.64.1:5000".to_owned()];
    let client = Client::new(&fake, &insecure);
    let tags = client
        .tags("192.168.64.1:5000", "o/a", &user_password())
        .await
        .expect("tags");
    assert_eq!(tags, ["1", "2"]);
    let seen = fake.seen();
    assert!(seen.iter().all(|s| !s.tls), "plain HTTP: {seen:?}");
    assert_eq!(seen[0].host_header, "192.168.64.1:5000");

    let error = client
        .tags("192.168.64.1:5000", "o/a", &Credentials::None)
        .await
        .expect_err("no credentials");
    assert_eq!(
        error,
        RegistryError::Unauthorized("no basic auth credentials".into())
    );

    let error = client
        .tags("192.168.64.1:5000", "o/nope", &user_password())
        .await
        .expect_err("missing");
    assert_eq!(
        error,
        RegistryError::NotFound("name_unknown: repository name not known to registry".into())
    );
}

#[tokio::test]
async fn registries_default_to_https() {
    let fake = basic_registry();
    let client = Client::new(&fake, &[]);
    let _ = client
        .tags("192.168.64.1:5000", "o/a", &user_password())
        .await;
    assert!(fake.seen().iter().all(|s| s.tls));
}

#[tokio::test]
async fn links_to_another_origin_are_refused() {
    let fake = Fake::default()
        .host("r.example", |_| {
            (
                200,
                vec![(
                    "link",
                    r#"<https://evil.example/v2/a/tags/list?last=x>; rel="next""#.into(),
                )],
                r#"{"tags":["x"]}"#.into(),
            )
        })
        .host("evil.example", |_| ok_json(r#"{"tags":["y"]}"#));
    let client = Client::new(&fake, &[]);
    let error = client
        .tags("r.example", "a", &Credentials::RegistryToken("tok".into()))
        .await
        .expect_err("refused");
    assert!(matches!(error, RegistryError::Refused(_)), "{error:?}");
    assert!(fake.seen().iter().all(|s| s.host == "r.example"));
}

#[tokio::test]
async fn credentials_never_go_to_a_plain_http_token_server() {
    let fake = Fake::default()
        .host("r.example", |_| {
            unauthorized(r#"Bearer realm="http://auth.example/token",service="r""#)
        })
        .host("auth.example", |_| ok_json(r#"{"token":"t"}"#));
    let client = Client::new(&fake, &[]);
    let error = client
        .tags("r.example", "a", &user_password())
        .await
        .expect_err("refused");
    assert!(matches!(error, RegistryError::Refused(_)), "{error:?}");
    assert!(fake.seen().iter().all(|s| s.host == "r.example"));
}

#[tokio::test]
async fn redirects_to_another_origin_drop_credentials() {
    let fake = Fake::default()
        .host("r.example", |_| {
            (
                307,
                vec![("location", "https://cdn.example/tags?sig=1".into())],
                String::new(),
            )
        })
        .host("cdn.example", |seen| {
            assert_eq!(
                seen.authorization, None,
                "credentials leaked to the redirect target"
            );
            ok_json(r#"{"tags":["z"]}"#)
        });
    let client = Client::new(&fake, &[]);
    let tags = client
        .tags("r.example", "a", &Credentials::RegistryToken("tok".into()))
        .await
        .expect("tags");
    assert_eq!(tags, ["z"]);
    let seen = fake.seen();
    assert_eq!(seen[0].authorization.as_deref(), Some("Bearer tok"));

    let fake = Fake::default().host("r.example", |_| {
        (
            302,
            vec![("location", "http://r.example/x".into())],
            String::new(),
        )
    });
    let client = Client::new(&fake, &[]);
    let error = client
        .tags("r.example", "a", &Credentials::None)
        .await
        .expect_err("downgrade");
    assert!(matches!(error, RegistryError::Refused(_)), "{error:?}");
}

#[tokio::test]
async fn challenges_after_a_redirect_to_another_origin_get_no_credentials() {
    // Whatever the redirect target asks for, even a token from the registry's own origin, the
    // registry's credentials are not used to answer it.
    for challenge in [
        r#"Basic realm="cdn""#,
        r#"Bearer realm="https://cdn.example/token",service="cdn""#,
        r#"Bearer realm="https://r.example/token",service="r.example""#,
    ] {
        let fake = Fake::default()
            .host("r.example", |seen| {
                assert!(
                    !seen.path.starts_with("/token"),
                    "a token was fetched for the redirect target's challenge"
                );
                (
                    307,
                    vec![("location", "https://cdn.example/v2/a/tags/list".into())],
                    String::new(),
                )
            })
            .host("cdn.example", move |seen| {
                assert_eq!(
                    seen.authorization, None,
                    "credentials leaked to the redirect target"
                );
                (
                    401,
                    vec![("www-authenticate", challenge.into())],
                    String::new(),
                )
            });
        let client = Client::new(&fake, &[]);
        let error = client
            .tags("r.example", "a", &user_password())
            .await
            .expect_err("refused");
        assert!(
            matches!(&error, RegistryError::Refused(m) if m.contains("cdn.example")),
            "{challenge}: {error:?}"
        );
        let seen = fake.seen();
        assert_eq!(seen.len(), 2, "{challenge}: {seen:?}");
        assert!(seen.iter().all(|s| s.authorization.is_none()), "{seen:?}");
    }
}

#[tokio::test]
async fn empty_and_null_tag_lists() {
    let fake = Fake::default().host("r.example", |_| ok_json(r#"{"name":"a","tags":null}"#));
    let client = Client::new(&fake, &[]);
    assert_eq!(
        client.tags("r.example", "a", &Credentials::None).await,
        Ok(Vec::new())
    );
}

#[tokio::test]
async fn unreachable_registries_fail() {
    let fake = Fake::default();
    let client = Client::new(&fake, &[]);
    let error = client
        .tags("nope.example", "a", &Credentials::None)
        .await
        .expect_err("unreachable");
    assert!(
        matches!(&error, RegistryError::Failed(m) if m.contains("cannot resolve nope.example")),
        "{error:?}"
    );
}

#[test]
fn endpoints() {
    let fake = Fake::default();
    let insecure = ["localhost:5000".to_owned()];
    let client = Client::new(&fake, &insecure);
    assert_eq!(
        client.endpoint("docker.io").expect("valid").to_string(),
        "https://registry-1.docker.io/"
    );
    assert_eq!(
        client.endpoint("ghcr.io").expect("valid").to_string(),
        "https://ghcr.io/"
    );
    assert_eq!(
        client
            .endpoint("localhost:5000")
            .expect("valid")
            .to_string(),
        "http://localhost:5000/"
    );
    assert_eq!(
        client
            .endpoint("[fd00::1]:5000")
            .expect("valid")
            .to_string(),
        "https://[fd00::1]:5000/"
    );
}

#[test]
fn query_values_are_encoded() {
    assert_eq!(
        query(&[("scope", "repository:a/b:pull"), ("account", "me@x y")]),
        "scope=repository%3Aa%2Fb%3Apull&account=me%40x%20y"
    );
}
