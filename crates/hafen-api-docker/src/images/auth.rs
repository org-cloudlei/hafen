//! Registry credentials from the `X-Registry-Auth` header.
//!
//! The `docker` CLI resolves credentials itself (credential helpers, `credsStore`,
//! `config.json`) and sends the ones for the image's registry with each pull, base64url-encoded
//! JSON (Moby's `registry.AuthConfig`). The daemon never reads the user's Docker config.

use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde::Deserialize;

/// The decoded header. Empty fields mean "not given".
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    pub username: String,
    pub password: String,
    /// `base64(username:password)`, as `config.json` stores it.
    pub auth: String,
    #[serde(rename = "serveraddress")]
    pub server_address: String,
    /// An OAuth refresh token (`docker login` against some registries returns one).
    #[serde(rename = "identitytoken")]
    pub identity_token: String,
    /// A bearer token to send to the registry as is.
    #[serde(rename = "registrytoken")]
    pub registry_token: String,
}

/// What to answer when the registry asks for credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credentials {
    /// Anonymous.
    None,
    /// Exchanged for a token (or sent as Basic auth).
    UsernamePassword { username: String, password: String },
    /// An OAuth refresh token, exchanged for an access token.
    IdentityToken(String),
    /// Sent as `Authorization: Bearer <token>`.
    RegistryToken(String),
}

/// The header is not valid base64-encoded JSON.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid X-Registry-Auth header: {0}")]
pub struct AuthError(String);

/// URL-safe base64 with or without padding; standard base64 is accepted too (some SDKs send it).
const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

fn decode_base64(s: &str) -> Result<Vec<u8>, AuthError> {
    let normalized: String = s
        .trim()
        .chars()
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            c => c,
        })
        .collect();
    LENIENT
        .decode(normalized)
        .map_err(|error| AuthError(error.to_string()))
}

impl AuthConfig {
    /// Decodes the header value; an empty header is anonymous.
    pub fn from_header(value: &str) -> Result<Self, AuthError> {
        if value.trim().is_empty() {
            return Ok(Self::default());
        }
        let json = decode_base64(value)?;
        // Some clients send `{}` or the JSON `null`.
        if json.iter().all(u8::is_ascii_whitespace) || json == b"null" {
            return Ok(Self::default());
        }
        serde_json::from_slice(&json).map_err(|error| AuthError(error.to_string()))
    }

    /// The credentials to use, in Moby's order of precedence.
    #[must_use]
    pub fn credentials(&self) -> Credentials {
        if !self.registry_token.is_empty() {
            return Credentials::RegistryToken(self.registry_token.clone());
        }
        if !self.identity_token.is_empty() {
            return Credentials::IdentityToken(self.identity_token.clone());
        }
        if !self.username.is_empty() {
            return Credentials::UsernamePassword {
                username: self.username.clone(),
                password: self.password.clone(),
            };
        }
        if !self.auth.is_empty()
            && let Ok(decoded) = decode_base64(&self.auth)
            && let Ok(decoded) = String::from_utf8(decoded)
            && let Some((username, password)) = decoded.split_once(':')
        {
            return Credentials::UsernamePassword {
                username: username.to_owned(),
                password: password.to_owned(),
            };
        }
        Credentials::None
    }
}

#[cfg(test)]
mod tests {
    use base64::engine::general_purpose::{STANDARD, URL_SAFE};

    use super::*;

    #[test]
    fn decodes_what_the_docker_cli_sends() {
        let json = r#"{"username":"me","password":"s3cr?t>","serveraddress":"localhost:5000"}"#;
        let auth = AuthConfig::from_header(&URL_SAFE.encode(json)).expect("valid");
        assert_eq!(auth.server_address, "localhost:5000");
        assert_eq!(
            auth.credentials(),
            Credentials::UsernamePassword {
                username: "me".into(),
                password: "s3cr?t>".into()
            }
        );
        // Standard alphabet and missing padding are accepted too.
        let standard = STANDARD.encode(json);
        assert_eq!(AuthConfig::from_header(&standard), Ok(auth.clone()));
        assert_eq!(
            AuthConfig::from_header(standard.trim_end_matches('=')),
            Ok(auth)
        );
    }

    #[test]
    fn precedence_and_the_auth_field() {
        let header = |json: &str| AuthConfig::from_header(&URL_SAFE.encode(json)).expect(json);
        assert_eq!(
            header(r#"{"auth":"bWU6cHc6eA=="}"#).credentials(),
            Credentials::UsernamePassword {
                username: "me".into(),
                password: "pw:x".into()
            }
        );
        assert_eq!(
            header(r#"{"username":"me","identitytoken":"tok"}"#).credentials(),
            Credentials::IdentityToken("tok".into())
        );
        assert_eq!(
            header(r#"{"registrytoken":"bearer","identitytoken":"tok"}"#).credentials(),
            Credentials::RegistryToken("bearer".into())
        );
        assert_eq!(header("{}").credentials(), Credentials::None);
        assert_eq!(header("null").credentials(), Credentials::None);
    }

    #[test]
    fn empty_is_anonymous_and_garbage_an_error() {
        assert_eq!(AuthConfig::from_header(""), Ok(AuthConfig::default()));
        assert!(AuthConfig::from_header("!!!").is_err());
        assert!(AuthConfig::from_header(&URL_SAFE.encode("not json")).is_err());
    }
}
