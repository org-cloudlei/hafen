//! The registry conversation: requests over [`Dialer`] connections, the authentication flow
//! (`Basic`, or a token from the server a `Bearer` challenge names), redirects and tag list
//! pagination, with the credential rules of [`super`].

use std::fmt::Write as _;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, HeaderMap, LINK, LOCATION, USER_AGENT,
    WWW_AUTHENTICATE,
};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Deserialize;

use super::headers::{self, Challenge};
use super::url::{Url, split_host_port};
use super::{Credentials, Dialer, Target};

/// Docker Hub's registry name in references, and the host that serves its API.
const DOCKER_HUB: &str = "docker.io";
const DOCKER_HUB_API: &str = "registry-1.docker.io";

/// Sent with every request.
const USER_AGENT_VALUE: &str = concat!("hafen/", env!("CARGO_PKG_VERSION"));

/// `client_id` in token requests with a refresh token.
const CLIENT_ID: &str = "hafen";

/// One request, from connecting to the last byte of the body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Largest response body read (a page of tags, a token).
const MAX_BODY: usize = 16 << 20;

/// Redirects followed per request.
const MAX_REDIRECTS: usize = 5;

/// Pages of a tag list followed (Docker Hub sends all tags at once; registry:2 pages only on
/// request).
const MAX_PAGES: usize = 10_000;

/// Why a registry call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    /// 401/403 from the registry or its token server.
    #[error("{0}")]
    Unauthorized(String),
    /// 404: no such repository.
    #[error("{0}")]
    NotFound(String),
    /// A credential rule forbade the request (see the module documentation).
    #[error("{0}")]
    Refused(String),
    /// Anything else: connection, TLS, protocol.
    #[error("{0}")]
    Failed(String),
}

/// A response with its whole body.
#[derive(Debug)]
struct Response {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Response {
    fn header(&self, name: &hyper::header::HeaderName) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }
}

/// `{"errors": [{"code": "…", "message": "…"}]}` of the distribution spec.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ErrorBody {
    errors: Vec<ErrorEntry>,
    /// Docker Hub's token server: `{"details": "incorrect username or password"}`.
    details: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ErrorEntry {
    code: String,
    message: String,
}

/// What a response says went wrong: the registry's errors as Docker prints them
/// (`unauthorized: authentication required`), else the status.
fn error_text(response: &Response) -> String {
    let parsed: ErrorBody = serde_json::from_slice(&response.body).unwrap_or_default();
    let texts: Vec<String> = parsed
        .errors
        .iter()
        .map(|e| match (e.code.is_empty(), e.message.is_empty()) {
            (false, false) => format!("{}: {}", e.code.to_ascii_lowercase(), e.message),
            (false, true) => e.code.to_ascii_lowercase(),
            _ => e.message.clone(),
        })
        .filter(|text| !text.is_empty())
        .collect();
    if texts.is_empty() && !parsed.details.is_empty() {
        format!("{}: {}", response.status, parsed.details)
    } else if texts.is_empty() {
        response.status.to_string()
    } else {
        texts.join(", ")
    }
}

#[derive(Debug, Deserialize)]
struct TagList {
    #[serde(default)]
    tags: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TokenResponse {
    token: String,
    access_token: String,
}

/// Percent-encodes a query value (RFC 3986 unreserved characters stay).
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn query(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{key}={}", encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Talks to registries through `dialer`; `insecure` are the `--insecure-registry` entries
/// (`host:port`), reached over plain HTTP.
pub struct Client<'a> {
    dialer: &'a dyn Dialer,
    insecure: &'a [String],
}

impl std::fmt::Debug for Client<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("insecure", &self.insecure)
            .finish_non_exhaustive()
    }
}

impl<'a> Client<'a> {
    #[must_use]
    pub fn new(dialer: &'a dyn Dialer, insecure: &'a [String]) -> Self {
        Self { dialer, insecure }
    }

    /// The API origin of registry `domain` (`docker.io`, `ghcr.io`, `host:port`).
    pub fn endpoint(&self, domain: &str) -> Result<Url, RegistryError> {
        let (host, port) = split_host_port(domain)
            .ok_or_else(|| RegistryError::Failed(format!("invalid registry {domain:?}")))?;
        let host = if domain == DOCKER_HUB {
            DOCKER_HUB_API
        } else {
            host
        };
        let tls = !self.insecure.iter().any(|registry| registry == domain);
        Ok(Url {
            tls,
            host: host.to_ascii_lowercase(),
            port: port.unwrap_or(if tls { 443 } else { 80 }),
            path: "/".to_owned(),
        })
    }

    /// Is `url` an `--insecure-registry` (so plain HTTP to it is what the user configured)?
    fn is_insecure(&self, url: &Url) -> bool {
        !url.tls
            && self.insecure.iter().any(|registry| {
                split_host_port(registry).is_some_and(|(host, port)| {
                    host.eq_ignore_ascii_case(&url.host) && port.unwrap_or(80) == url.port
                })
            })
    }

    /// Every tag of `repository` (`library/alpine`) on registry `domain`, in the registry's
    /// order, following `Link` pagination.
    pub async fn tags(
        &self,
        domain: &str,
        repository: &str,
        credentials: &Credentials,
    ) -> Result<Vec<String>, RegistryError> {
        let origin = self.endpoint(domain)?;
        let mut url = origin.with_path(&format!("/v2/{repository}/tags/list"));
        let mut authorization = match credentials {
            Credentials::RegistryToken(token) => Some(format!("Bearer {token}")),
            _ => None,
        };
        let mut tags = Vec::new();
        let mut challenged = false;
        let mut pages = 0;
        loop {
            let (final_url, response) = self
                .get_following(&url, authorization.as_deref(), &origin)
                .await?;
            if response.status == StatusCode::UNAUTHORIZED && !final_url.same_origin(&origin) {
                // A redirect target is not the registry: its challenge must never get the
                // registry's credentials.
                return Err(RegistryError::Refused(format!(
                    "refusing to authenticate to {final_url}, where the registry {origin} \
                     redirected the tag list of {repository}"
                )));
            }
            if response.status == StatusCode::UNAUTHORIZED && !challenged {
                // Once per page: a token that expired between pages is renewed.
                challenged = true;
                let challenge = pick_challenge(&response).ok_or_else(|| {
                    RegistryError::Unauthorized(format!(
                        "{}: no supported authentication challenge",
                        error_text(&response)
                    ))
                })?;
                authorization = Some(
                    self.authorize(&challenge, &origin, repository, credentials)
                        .await?,
                );
                continue;
            }
            match response.status {
                StatusCode::OK => {}
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    return Err(RegistryError::Unauthorized(error_text(&response)));
                }
                StatusCode::NOT_FOUND => {
                    return Err(RegistryError::NotFound(error_text(&response)));
                }
                _ => {
                    return Err(RegistryError::Failed(format!(
                        "listing the tags of {repository} failed: {}",
                        error_text(&response)
                    )));
                }
            }
            challenged = false;
            let list: TagList = serde_json::from_slice(&response.body).map_err(|error| {
                RegistryError::Failed(format!("invalid tag list from {final_url}: {error}"))
            })?;
            tags.extend(list.tags.unwrap_or_default());
            pages += 1;
            let Some(next) = response.header(&LINK).and_then(headers::next_link) else {
                return Ok(tags);
            };
            if pages >= MAX_PAGES {
                return Err(RegistryError::Failed(format!(
                    "the tag list of {repository} has more than {MAX_PAGES} pages"
                )));
            }
            let next = final_url.join(&next).map_err(RegistryError::Failed)?;
            if !next.same_origin(&origin) {
                return Err(RegistryError::Refused(format!(
                    "refusing to follow the tag list of {repository} to another origin: {next}"
                )));
            }
            url = next;
        }
    }

    /// `GET url`, following redirects. `authorization` goes only to `origin`. Returns the URL
    /// that answered and its response.
    async fn get_following(
        &self,
        url: &Url,
        authorization: Option<&str>,
        origin: &Url,
    ) -> Result<(Url, Response), RegistryError> {
        let mut current = url.clone();
        for _ in 0..=MAX_REDIRECTS {
            let send = authorization.filter(|_| current.same_origin(origin));
            let response = self.request(Method::GET, &current, send, None).await?;
            if response.status.is_redirection()
                && let Some(location) = response.header(&LOCATION)
            {
                let next = current.join(location).map_err(RegistryError::Failed)?;
                if current.tls && !next.tls {
                    return Err(RegistryError::Refused(format!(
                        "refusing a redirect from HTTPS to HTTP: {next}"
                    )));
                }
                current = next;
                continue;
            }
            return Ok((current, response));
        }
        Err(RegistryError::Failed(format!(
            "{url}: more than {MAX_REDIRECTS} redirects"
        )))
    }

    /// The `Authorization` value that answers `challenge`.
    async fn authorize(
        &self,
        challenge: &Challenge,
        origin: &Url,
        repository: &str,
        credentials: &Credentials,
    ) -> Result<String, RegistryError> {
        if challenge.scheme == "basic" {
            return match credentials {
                Credentials::UsernamePassword { username, password } => Ok(format!(
                    "Basic {}",
                    STANDARD.encode(format!("{username}:{password}"))
                )),
                _ => Err(RegistryError::Unauthorized(
                    "no basic auth credentials".to_owned(),
                )),
            };
        }
        if let Credentials::RegistryToken(_) = credentials {
            return Err(RegistryError::Unauthorized(
                "the registry refused the registry token".to_owned(),
            ));
        }
        let realm = challenge
            .param("realm")
            .ok_or_else(|| RegistryError::Failed("Bearer challenge without a realm".to_owned()))?;
        let realm = origin.join(realm).map_err(RegistryError::Failed)?;
        let secret = !matches!(credentials, Credentials::None);
        if secret && !realm.tls && !realm.same_origin(origin) && !self.is_insecure(&realm) {
            return Err(RegistryError::Refused(format!(
                "refusing to send credentials to the token server {} over plain HTTP",
                realm.origin()
            )));
        }
        let default_scope = format!("repository:{repository}:pull");
        let service = challenge.param("service").unwrap_or_default();
        let scope = challenge.param("scope").unwrap_or(&default_scope);
        let token = self
            .fetch_token(&realm, service, scope, credentials)
            .await?;
        Ok(format!("Bearer {token}"))
    }

    /// A token for `scope` from the token server `realm`, with `credentials`.
    async fn fetch_token(
        &self,
        realm: &Url,
        service: &str,
        scope: &str,
        credentials: &Credentials,
    ) -> Result<String, RegistryError> {
        let separator = if realm.path.contains('?') { '&' } else { '?' };
        let response = match credentials {
            Credentials::IdentityToken(token) => {
                let form = query(&[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", token),
                    ("service", service),
                    ("scope", scope),
                    ("client_id", CLIENT_ID),
                ]);
                self.request(Method::POST, realm, None, Some(form)).await?
            }
            Credentials::UsernamePassword { username, password } => {
                let url = realm.with_path(&format!(
                    "{}{separator}{}",
                    realm.path,
                    query(&[
                        ("service", service),
                        ("scope", scope),
                        ("account", username)
                    ])
                ));
                let basic = format!(
                    "Basic {}",
                    STANDARD.encode(format!("{username}:{password}"))
                );
                self.request(Method::GET, &url, Some(&basic), None).await?
            }
            Credentials::None | Credentials::RegistryToken(_) => {
                let url = realm.with_path(&format!(
                    "{}{separator}{}",
                    realm.path,
                    query(&[("service", service), ("scope", scope)])
                ));
                self.request(Method::GET, &url, None, None).await?
            }
        };
        match response.status {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(RegistryError::Unauthorized(format!(
                    "failed to fetch a token from {}: {}",
                    realm.origin(),
                    error_text(&response)
                )));
            }
            _ => {
                return Err(RegistryError::Failed(format!(
                    "failed to fetch a token from {}: {}",
                    realm.origin(),
                    error_text(&response)
                )));
            }
        }
        let token: TokenResponse = serde_json::from_slice(&response.body).map_err(|error| {
            RegistryError::Failed(format!(
                "invalid token response from {}: {error}",
                realm.origin()
            ))
        })?;
        let token = if token.token.is_empty() {
            token.access_token
        } else {
            token.token
        };
        if token.is_empty() {
            return Err(RegistryError::Failed(format!(
                "the token server {} sent no token",
                realm.origin()
            )));
        }
        Ok(token)
    }

    /// One request on a new connection, with its whole body, within [`REQUEST_TIMEOUT`].
    async fn request(
        &self,
        method: Method,
        url: &Url,
        authorization: Option<&str>,
        form: Option<String>,
    ) -> Result<Response, RegistryError> {
        let exchange = async {
            let failed = |what: &str, error: &dyn std::fmt::Display| {
                RegistryError::Failed(format!("{what} {}: {error}", url.origin()))
            };
            let target = Target {
                host: url.host.clone(),
                port: url.port,
                tls: url.tls,
            };
            let connection = self
                .dialer
                .dial(target)
                .await
                .map_err(|error| failed("cannot connect to", &error))?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(connection))
                .await
                .map_err(|error| failed("cannot talk to", &error))?;
            let driver = tokio::spawn(async move {
                let _ = connection.await;
            });
            let mut builder = Request::builder()
                .method(method)
                .uri(url.path.as_str())
                .header(HOST, url.authority())
                .header(USER_AGENT, USER_AGENT_VALUE)
                .header(ACCEPT, "application/json");
            if let Some(authorization) = authorization {
                builder = builder.header(AUTHORIZATION, authorization);
            }
            let body = match form {
                Some(form) => {
                    builder = builder.header(CONTENT_TYPE, "application/x-www-form-urlencoded");
                    Full::new(Bytes::from(form))
                }
                None => Full::new(Bytes::new()),
            };
            let request = builder
                .body(body)
                .map_err(|error| failed("invalid request to", &error))?;
            let response = sender
                .send_request(request)
                .await
                .map_err(|error| failed("request failed:", &error))?;
            let (parts, body) = response.into_parts();
            let body = Limited::new(body, MAX_BODY)
                .collect()
                .await
                .map_err(|error| failed("cannot read the response of", &error))?
                .to_bytes();
            driver.abort();
            Ok(Response {
                status: parts.status,
                headers: parts.headers,
                body,
            })
        };
        tokio::time::timeout(REQUEST_TIMEOUT, exchange)
            .await
            .map_err(|_| RegistryError::Failed(format!("{url}: no answer in time")))?
    }
}

/// The challenge to answer: `Bearer` before `Basic`, as Docker does.
fn pick_challenge(response: &Response) -> Option<Challenge> {
    let all: Vec<Challenge> = response
        .headers
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(headers::challenges)
        .collect();
    all.iter()
        .find(|c| c.scheme == "bearer")
        .or_else(|| all.iter().find(|c| c.scheme == "basic"))
        .cloned()
}

#[cfg(test)]
mod tests;
