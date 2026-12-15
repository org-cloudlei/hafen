//! `POST /auth` (`docker login`): the request, the registry it names and Docker's answers.
//!
//! The daemon only checks the credentials; the `docker` CLI stores them (config file or
//! credential helper) and sends them with every pull in `X-Registry-Auth`. The check itself is
//! the image store's ([`ImageStore::login`](super::ImageStore::login)); in `hafend` it runs in
//! the guest, through containerd's registry client.

use serde::Serialize;

use super::{AuthConfig, ImageError};

/// The domain of Docker Hub's images.
pub const DOCKER_HUB: &str = "docker.io";
/// The host that serves Docker Hub's registry API.
pub const DOCKER_HUB_API: &str = "registry-1.docker.io";

/// A validated login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginRequest {
    /// The registry, as image references name it: `docker.io`, `ghcr.io`, `192.168.64.1:5000`.
    pub registry: String,
    pub auth: AuthConfig,
}

impl LoginRequest {
    /// Parses the JSON body (Moby's `registry.AuthConfig`, not base64 here).
    pub fn from_body(body: &[u8]) -> Result<Self, ImageError> {
        let auth: AuthConfig = if body.iter().all(u8::is_ascii_whitespace) {
            AuthConfig::default()
        } else {
            serde_json::from_slice(body).map_err(|error| {
                ImageError::InvalidArgument(format!("invalid login request: {error}"))
            })?
        };
        Ok(Self {
            registry: registry_domain(&auth.server_address),
            auth,
        })
    }
}

/// The registry a server address names, as Moby's `ConvertToHostname` sees it, with Docker
/// Hub's addresses (`https://index.docker.io/v1/`, `registry-1.docker.io`, none) as `docker.io`.
#[must_use]
pub fn registry_domain(server_address: &str) -> String {
    let address = server_address.trim().to_ascii_lowercase();
    let address = address
        .strip_prefix("https://")
        .or_else(|| address.strip_prefix("http://"))
        .unwrap_or(&address);
    let host = address.split('/').next().unwrap_or_default();
    match host {
        ""
        | "docker.io"
        | "index.docker.io"
        | "registry-1.docker.io"
        | "registry.hub.docker.com" => DOCKER_HUB.to_owned(),
        _ => host.to_owned(),
    }
}

/// The host of the registry's API: Docker Hub's lives on its own host.
#[must_use]
pub fn api_host(registry: &str) -> &str {
    if registry == DOCKER_HUB {
        DOCKER_HUB_API
    } else {
        registry
    }
}

/// The answer to a successful login (Moby's `AuthenticateOKBody`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoginResponse {
    #[serde(rename = "Status")]
    pub status: &'static str,
    /// A token to store instead of the password; never issued here.
    #[serde(rename = "IdentityToken")]
    pub identity_token: String,
}

impl LoginResponse {
    #[must_use]
    pub fn succeeded() -> Self {
        Self {
            status: "Login Succeeded",
            identity_token: String::new(),
        }
    }
}

/// How the registry refused the credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The token server (`WWW-Authenticate: Bearer realm=…`) refused them.
    Token,
    /// The registry answered `401` to Basic authentication.
    Basic,
}

/// Docker's message for refused credentials (`401`): Moby's wording for token and Basic
/// authentication.
#[must_use]
pub fn refused(refusal: Refusal, registry: &str, scheme: &str) -> ImageError {
    let host = api_host(registry);
    ImageError::Unauthorized(match refusal {
        Refusal::Token => {
            format!("Get \"{scheme}://{host}/v2/\": unauthorized: incorrect username or password")
        }
        Refusal::Basic => {
            format!("login attempt to {scheme}://{host}/v2/ failed with status: 401 Unauthorized")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_hub_addresses_are_normalized() {
        for address in [
            "",
            "https://index.docker.io/v1/",
            "index.docker.io",
            "docker.io",
            "registry-1.docker.io",
            "https://registry-1.docker.io",
            "HTTPS://INDEX.DOCKER.IO/v1/",
        ] {
            assert_eq!(registry_domain(address), "docker.io", "{address:?}");
        }
        assert_eq!(registry_domain("localhost:5000"), "localhost:5000");
        assert_eq!(
            registry_domain("http://192.168.64.1:5055/"),
            "192.168.64.1:5055"
        );
        assert_eq!(registry_domain("https://ghcr.io/v2/"), "ghcr.io");
        assert_eq!(api_host("docker.io"), "registry-1.docker.io");
        assert_eq!(api_host("ghcr.io"), "ghcr.io");
    }

    #[test]
    fn parses_what_docker_login_sends() {
        let request = LoginRequest::from_body(
            br#"{"username":"me","password":"pw","serveraddress":"https://index.docker.io/v1/"}"#,
        )
        .expect("valid");
        assert_eq!(request.registry, "docker.io");
        assert_eq!(
            request.auth.credentials(),
            super::super::Credentials::UsernamePassword {
                username: "me".into(),
                password: "pw".into()
            }
        );
        assert_eq!(
            LoginRequest::from_body(b"").expect("empty").registry,
            "docker.io"
        );
        assert!(matches!(
            LoginRequest::from_body(b"{nope"),
            Err(ImageError::InvalidArgument(_))
        ));
    }

    #[test]
    fn answers_read_like_docker() {
        assert_eq!(
            serde_json::to_string(&LoginResponse::succeeded()).expect("json"),
            r#"{"Status":"Login Succeeded","IdentityToken":""}"#
        );
        let error = refused(Refusal::Token, "docker.io", "https");
        assert_eq!(error.status(), hyper::StatusCode::UNAUTHORIZED);
        assert_eq!(
            error.to_string(),
            "Get \"https://registry-1.docker.io/v2/\": unauthorized: incorrect username or password"
        );
        assert_eq!(
            refused(Refusal::Basic, "192.168.64.1:5055", "http").to_string(),
            "login attempt to http://192.168.64.1:5055/v2/ failed with status: 401 Unauthorized"
        );
    }
}
