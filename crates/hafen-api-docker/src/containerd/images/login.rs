//! `docker login` in the guest: the credentials are checked by containerd's registry client,
//! so the host needs no HTTP or TLS client of its own (and uses the guest's network, CA bundle
//! and `--insecure-registry` settings, exactly as pulls do).
//!
//! containerd has no login call. The check is a transfer that resolves a probe reference on
//! the registry with the credentials on an auth stream: containerd answers the registry's `401`
//! challenge with them (a token request for `Bearer`, the header itself for `Basic`), so how
//! the resolution ends says whether the registry took them. The destination is a platform no
//! image has, so a probe that resolves fetches at most the index and unpacks nothing; any image
//! record it leaves is removed.
//!
//! | Outcome | Meaning |
//! |---|---|
//! | resolved (`Pulling from …`) | accepted |
//! | `… not found` (404), `authorization failed` (`insufficient_scope`), `403` | accepted: the registry let the client in, the probe repository is just not there for it |
//! | `failed to fetch oauth token: … 401/403` | refused by the token server |
//! | `… 401 Unauthorized` from the registry | refused (`Basic`) |
//! | anything else (DNS, TLS, connection) | an error, as Moby reports it |

use crate::images::login::{self, DOCKER_HUB, Refusal};
use crate::images::{Credentials, ImageError, LoginRequest};
use hafen_containerd::services::transfer::v1::{TransferOptions, TransferRequest};
use hafen_containerd::types::Platform;
use hafen_containerd::types::transfer::{ImageStore, OciRegistry, Progress, RegistryResolver};
use hafen_containerd::{from_any, stream_id, to_any};
use tonic::Status;

use super::{ContainerdImages, image_error, pull};

/// A public image that always exists on Docker Hub: resolving it succeeds with good credentials.
const DOCKER_HUB_PROBE: &str = "docker.io/library/hello-world:latest";
/// Repository resolved on other registries; it need not exist.
const PROBE_REPOSITORY: &str = "hafen/login-check:latest";

/// How a probe ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    Accepted,
    Refused(Refusal),
    Failed(String),
}

/// The reference resolved to check credentials for `registry`.
fn probe_reference(registry: &str) -> String {
    if registry == DOCKER_HUB {
        DOCKER_HUB_PROBE.to_owned()
    } else {
        format!("{registry}/{PROBE_REPOSITORY}")
    }
}

/// Reads the end of a probe: whether it resolved, else containerd's error.
fn verdict(resolved: bool, error: Option<&str>) -> Verdict {
    let Some(message) = error else {
        return Verdict::Accepted;
    };
    if resolved {
        return Verdict::Accepted;
    }
    let lower = message.to_ascii_lowercase();
    let token = lower.contains("failed to fetch oauth token")
        || lower.contains("failed to fetch anonymous token");
    let refused = lower.contains("401 unauthorized") || lower.contains("403 forbidden");
    if token && refused {
        return Verdict::Refused(Refusal::Token);
    }
    if (!token && lower.contains("401 unauthorized")) || lower.contains("no basic auth credentials")
    {
        return Verdict::Refused(Refusal::Basic);
    }
    if !token
        && (lower.contains("not found")
            || lower.contains("authorization failed")
            || lower.contains("403 forbidden"))
    {
        return Verdict::Accepted;
    }
    Verdict::Failed(message.to_owned())
}

/// Checks the credentials of `request` with its registry.
pub(super) async fn check(
    images: &ContainerdImages,
    request: &LoginRequest,
) -> Result<(), ImageError> {
    let registry = request.registry.as_str();
    let insecure = images.insecure_registries.iter().any(|r| r == registry);
    let scheme = if insecure { "http" } else { "https" };
    let containerd = &images.containerd;

    let credentials = request.auth.credentials();
    let auth_stream = if credentials == Credentials::None {
        String::new()
    } else {
        let id = stream_id("auth");
        let stream = containerd
            .open_stream(&id)
            .await
            .map_err(|s| image_error(&s))?;
        tokio::spawn(pull::serve_auth(stream, credentials));
        id
    };
    let progress_id = stream_id("progress");
    let mut progress = containerd
        .open_stream(&progress_id)
        .await
        .map_err(|s| image_error(&s))?;

    // A name of its own, so the probe never touches a real image's record.
    let destination = format!("hafen.internal/login-check:{}", stream_id("probe"));
    let transfer = TransferRequest {
        source: Some(to_any(&OciRegistry {
            reference: probe_reference(registry),
            resolver: Some(RegistryResolver {
                auth_stream,
                default_scheme: if insecure { "http" } else { "" }.to_owned(),
                ..Default::default()
            }),
        })),
        destination: Some(to_any(&ImageStore {
            name: destination.clone(),
            platforms: vec![Platform {
                os: "hafen-login-check".to_owned(),
                architecture: "none".to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        })),
        options: Some(TransferOptions {
            progress_stream: progress_id,
        }),
    };
    tracing::info!(registry, "checking registry credentials");
    let mut client = containerd.transfer();
    let call = client.transfer(transfer);
    tokio::pin!(call);
    let mut resolved = false;
    let result: Result<_, Status> = loop {
        tokio::select! {
            result = &mut call => break result,
            event = progress.receiver.message() => match event {
                Ok(Some(any)) => {
                    if let Some(event) = from_any::<Progress>(&any)
                        && event.event.starts_with("Pulling from")
                    {
                        resolved = true;
                    }
                }
                _ => break (&mut call).await,
            },
        }
    };
    drop(progress);
    if let Err(status) = images.delete(&destination, false).await
        && status.code() != tonic::Code::NotFound
    {
        tracing::debug!(%status, "cannot remove the login probe's image");
    }

    let error = result.as_ref().err().map(Status::message);
    match verdict(resolved, error) {
        Verdict::Accepted => {
            tracing::info!(registry, "login succeeded");
            Ok(())
        }
        Verdict::Refused(refusal) => {
            tracing::info!(registry, ?refusal, "login refused");
            Err(login::refused(refusal, registry, scheme))
        }
        Verdict::Failed(message) => {
            let status = result.err().unwrap_or_else(|| Status::unknown(message));
            tracing::info!(registry, %status, "login failed");
            Err(match image_error(&status) {
                // A registry that cannot be reached is the daemon's failure, not the client's.
                ImageError::NotFound(m) | ImageError::InvalidArgument(m) => ImageError::Internal(m),
                other => other,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes() {
        assert_eq!(probe_reference("docker.io"), DOCKER_HUB_PROBE);
        assert_eq!(
            probe_reference("192.168.64.1:5055"),
            "192.168.64.1:5055/hafen/login-check:latest"
        );
    }

    #[test]
    fn verdicts_from_containerd_errors() {
        assert_eq!(verdict(false, None), Verdict::Accepted);
        // Resolved, then failed on the platform: the credentials were good.
        assert_eq!(
            verdict(true, Some("no match for platform in manifest: not found")),
            Verdict::Accepted
        );
        // Docker Hub with a wrong password.
        assert_eq!(
            verdict(
                false,
                Some(
                    "failed to resolve image: failed to authorize: failed to fetch oauth token: unexpected status from GET request to https://auth.docker.io/token?scope=repository%3Alibrary%2Fhello-world%3Apull&service=registry.docker.io: 401 Unauthorized"
                )
            ),
            Verdict::Refused(Refusal::Token)
        );
        // registry:2 with htpasswd: Basic, wrong password.
        assert_eq!(
            verdict(
                false,
                Some(
                    "failed to resolve image: unexpected status from HEAD request to http://192.168.64.1:5055/v2/hafen/login-check/manifests/latest: 401 Unauthorized"
                )
            ),
            Verdict::Refused(Refusal::Basic)
        );
        // Good credentials, the probe repository does not exist.
        assert_eq!(
            verdict(
                false,
                Some(
                    "failed to resolve image: 192.168.64.1:5055/hafen/login-check:latest: not found"
                )
            ),
            Verdict::Accepted
        );
        assert_eq!(
            verdict(
                false,
                Some(
                    "failed to resolve image: pull access denied, repository does not exist or may require authorization: server message: insufficient_scope: authorization failed"
                )
            ),
            Verdict::Accepted
        );
        assert!(matches!(
            verdict(
                false,
                Some("failed to resolve image: dial tcp: lookup nope.example: no such host")
            ),
            Verdict::Failed(_)
        ));
        // A token server that is down is no refusal.
        assert!(matches!(
            verdict(
                false,
                Some(
                    "failed to fetch oauth token: unexpected status from GET request to https://t/token: 503 Service Unavailable"
                )
            ),
            Verdict::Failed(_)
        ));
    }

    /// The rows of the module's table that the cases above leave out, each on its own, so a
    /// change of containerd's wording shows which outcome it breaks.
    #[test]
    fn every_row_of_the_verdict_table() {
        // The token server refuses with 403 (e.g. a disabled account or a scoped token).
        assert_eq!(
            verdict(
                false,
                Some(
                    "failed to authorize: failed to fetch oauth token: unexpected status from POST request to https://ghcr.io/token: 403 Forbidden"
                )
            ),
            Verdict::Refused(Refusal::Token)
        );
        // Without credentials containerd asks for an anonymous token; a 401 is still a refusal.
        assert_eq!(
            verdict(
                false,
                Some(
                    "failed to authorize: failed to fetch anonymous token: unexpected status from GET request to https://r.example/token: 401 Unauthorized"
                )
            ),
            Verdict::Refused(Refusal::Token)
        );
        // A Basic registry, and no credentials for it.
        assert_eq!(
            verdict(
                false,
                Some("failed to resolve image: no basic auth credentials")
            ),
            Verdict::Refused(Refusal::Basic)
        );
        // The registry let the client in but forbids the probe repository.
        assert_eq!(
            verdict(
                false,
                Some(
                    "failed to resolve image: unexpected status from HEAD request to https://r.example/v2/hafen/login-check/manifests/latest: 403 Forbidden"
                )
            ),
            Verdict::Accepted
        );
        // Once the probe resolved, a later error says nothing about the credentials.
        assert_eq!(
            verdict(true, Some("unexpected status: 401 Unauthorized")),
            Verdict::Accepted
        );
        // A token server that cannot find its endpoint is an error, not a refusal or success.
        assert!(matches!(
            verdict(
                false,
                Some(
                    "failed to fetch oauth token: unexpected status from GET request to https://t/token: 404 Not Found"
                )
            ),
            Verdict::Failed(_)
        ));
    }

    /// The messages the refusals become, for Docker Hub and a plain HTTP registry.
    #[test]
    fn refusals_read_like_mobys() {
        assert_eq!(
            login::refused(Refusal::Token, DOCKER_HUB, "https"),
            ImageError::Unauthorized(
                "Get \"https://registry-1.docker.io/v2/\": unauthorized: incorrect username or password"
                    .to_owned()
            )
        );
        assert_eq!(
            login::refused(Refusal::Basic, "192.168.64.1:5055", "http"),
            ImageError::Unauthorized(
                "login attempt to http://192.168.64.1:5055/v2/ failed with status: 401 Unauthorized"
                    .to_owned()
            )
        );
    }
}
