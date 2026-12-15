//! `docker pull` through containerd's transfer service.
//!
//! One transfer per pull: containerd resolves the reference, fetches the content (layers in
//! parallel), verifies it and unpacks it into the snapshotter, then stores the image under its
//! full reference. Its progress events arrive on a progress stream and are turned into Docker's
//! messages by [`PullProgress`]; registry credentials from `X-Registry-Auth` are handed out on
//! an auth stream whenever containerd asks for them, so they never reach containerd's disk.

use std::time::Duration;

use crate::images::{
    Credentials, ImageError, JsonMessage, Platform, PullProgress, PullRequest, PullStream,
    Reference, TransferEvent,
};
use hafen_containerd::services::transfer::v1::{TransferOptions, TransferRequest};
use hafen_containerd::types::transfer::{
    AuthRequest, AuthResponse, AuthType, ImageStore, OciRegistry, Progress, RegistryResolver,
    UnpackConfiguration,
};
use hafen_containerd::{Stream, from_any, stream_id, to_any};
use tokio::sync::mpsc;
use tonic::{Code, Status};

use super::{ContainerdImages, SNAPSHOTTER, image_error, platform_proto};

/// Messages buffered between containerd and a slow client before the pull waits for it.
pub(super) const BUFFER: usize = 64;

/// How long progress events may trail the end of the transfer.
const DRAIN: Duration = Duration::from_millis(500);

/// Starts pulling and returns the messages.
pub(super) fn start(images: ContainerdImages, request: PullRequest) -> PullStream {
    let (sender, receiver) = mpsc::channel(BUFFER);
    tokio::spawn(async move {
        let name = request.reference.to_string();
        if let Err(error) = run(&images, request, &sender).await {
            tracing::info!(image = name, %error, "pull failed");
            // The client may be gone already; nothing to tell then.
            let _ = sender.send(Err(error)).await;
        }
    });
    receiver
}

/// The answer to containerd's request for credentials.
fn auth_response(credentials: &Credentials) -> AuthResponse {
    let (auth_type, username, secret) = match credentials {
        Credentials::None => (AuthType::None, String::new(), String::new()),
        Credentials::UsernamePassword { username, password } => {
            (AuthType::Credentials, username.clone(), password.clone())
        }
        Credentials::IdentityToken(token) => (AuthType::Refresh, String::new(), token.clone()),
        Credentials::RegistryToken(token) => {
            (AuthType::Header, String::new(), format!("Bearer {token}"))
        }
    };
    AuthResponse {
        auth_type: auth_type.into(),
        secret,
        username,
        expire_at: None,
    }
}

/// Answers every credential request on `stream` until containerd closes it.
pub(super) async fn serve_auth(mut stream: Stream, credentials: Credentials) {
    let response = to_any(&auth_response(&credentials));
    loop {
        match stream.receiver.message().await {
            Ok(Some(any)) => {
                if let Some(request) = from_any::<AuthRequest>(&any) {
                    tracing::debug!(host = request.host, "registry credentials requested");
                }
                if stream.sender.send(response.clone()).await.is_err() {
                    return;
                }
            }
            Ok(None) | Err(_) => return,
        }
    }
}

/// A transfer event in the API's terms.
fn transfer_event(progress: Progress) -> TransferEvent {
    let (media_type, digest) = progress
        .desc
        .map_or_else(Default::default, |desc| (desc.media_type, desc.digest));
    TransferEvent {
        event: progress.event,
        media_type,
        digest,
        progress: progress.progress,
        total: progress.total,
    }
}

/// Docker's wording for a failed pull, so `docker pull` prints what users know.
fn pull_error(status: &Status, reference: &Reference) -> ImageError {
    let message = status.message();
    let lower = message.to_ascii_lowercase();
    if lower.contains("401 unauthorized")
        || lower.contains("403 forbidden")
        || lower.contains("authorization failed")
        || (lower.contains("not found") && !lower.contains("platform"))
    {
        let repository = reference.familiar_name();
        return ImageError::NotFound(format!(
            "pull access denied for {repository}, repository does not exist or may require 'docker login': {message}"
        ));
    }
    if lower.contains("no match for platform") {
        return ImageError::NotFound(format!(
            "no matching manifest for {} in the manifest list entries: {message}",
            reference.familiar()
        ));
    }
    image_error(status)
}

/// Sends `message`; `false` once the client has gone.
async fn send(
    sender: &mpsc::Sender<Result<JsonMessage, ImageError>>,
    message: JsonMessage,
) -> bool {
    sender.send(Ok(message)).await.is_ok()
}

/// The transfer of one pull: registry → image store, unpacked for the platform.
fn transfer_request(
    images: &ContainerdImages,
    request: &PullRequest,
    auth_stream: String,
    progress_stream: String,
) -> TransferRequest {
    let name = request.reference.to_string();
    let platform = platform_proto(&request.platform.clone().unwrap_or_else(Platform::guest));
    let insecure = images
        .insecure_registries
        .iter()
        .any(|registry| registry == request.reference.domain());
    TransferRequest {
        source: Some(to_any(&OciRegistry {
            reference: name.clone(),
            resolver: Some(RegistryResolver {
                auth_stream,
                default_scheme: if insecure { "http" } else { "" }.to_owned(),
                ..Default::default()
            }),
        })),
        destination: Some(to_any(&ImageStore {
            name,
            platforms: vec![platform.clone()],
            unpacks: vec![UnpackConfiguration {
                platform: Some(platform),
                snapshotter: SNAPSHOTTER.to_owned(),
            }],
            ..Default::default()
        })),
        options: Some(TransferOptions { progress_stream }),
    }
}

/// Pulls one tag or digest, sending its messages on `sender`. `Ok` also when the client went
/// away ([`mpsc::Sender::is_closed`] tells).
pub(super) async fn run(
    images: &ContainerdImages,
    request: PullRequest,
    sender: &mpsc::Sender<Result<JsonMessage, ImageError>>,
) -> Result<(), ImageError> {
    let name = request.reference.to_string();
    let containerd = &images.containerd;
    let before = images
        .get(&name)
        .await
        .map_err(|s| image_error(&s))?
        .and_then(|image| image.target)
        .map(|target| target.digest);

    let progress_id = stream_id("progress");
    let mut progress = containerd
        .open_stream(&progress_id)
        .await
        .map_err(|s| image_error(&s))?;
    let credentials = request.auth.credentials();
    let auth_id = if credentials == Credentials::None {
        String::new()
    } else {
        let id = stream_id("auth");
        let stream = containerd
            .open_stream(&id)
            .await
            .map_err(|s| image_error(&s))?;
        tokio::spawn(serve_auth(stream, credentials));
        id
    };

    let transfer = transfer_request(images, &request, auth_id, progress_id);
    tracing::info!(image = name, "pulling");

    let mut messages = PullProgress::new(request.reference.clone());
    let mut started = false;
    let mut client = containerd.transfer();
    let transfer = client.transfer(transfer);
    tokio::pin!(transfer);
    let result = loop {
        tokio::select! {
            result = &mut transfer => break result,
            event = progress.receiver.message() => {
                let Ok(Some(any)) = event else {
                    // The progress stream ended early; the transfer's result still counts.
                    break (&mut transfer).await;
                };
                let Some(event) = from_any::<Progress>(&any) else { continue };
                if !forward(event, &mut messages, &mut started, sender).await {
                    // The client is gone: dropping the call cancels the transfer.
                    return Ok(());
                }
            }
        }
    };
    if let Err(status) = result {
        return Err(if status.code() == Code::Cancelled {
            image_error(&status)
        } else {
            pull_error(&status, &request.reference)
        });
    }
    // Events containerd sent just before it answered.
    while let Ok(Ok(Some(any))) = tokio::time::timeout(DRAIN, progress.receiver.message()).await {
        if let Some(event) = from_any::<Progress>(&any)
            && !forward(event, &mut messages, &mut started, sender).await
        {
            return Ok(());
        }
    }
    drop(progress);
    if !started && !send(sender, messages.start()).await {
        return Ok(());
    }
    let after = images
        .get(&name)
        .await
        .map_err(|s| image_error(&s))?
        .and_then(|image| image.target)
        .map(|target| target.digest);
    let up_to_date = before.is_some() && before == after;
    for message in messages.finish(up_to_date) {
        if !send(sender, message).await {
            break;
        }
    }
    tracing::info!(image = name, up_to_date, "pulled");
    Ok(())
}

/// Turns one containerd event into Docker messages and sends them. The first message waits
/// until the reference is resolved (`Pulling from …`), so resolution errors become HTTP errors.
async fn forward(
    event: Progress,
    messages: &mut PullProgress,
    started: &mut bool,
    sender: &mpsc::Sender<Result<JsonMessage, ImageError>>,
) -> bool {
    tracing::trace!(
        event = event.event,
        name = event.name,
        progress = event.progress,
        total = event.total,
        media_type = event.desc.as_ref().map(|d| d.media_type.as_str()),
        "transfer progress"
    );
    if !*started {
        if !event.event.starts_with("Pulling from") && event.desc.is_none() {
            return true;
        }
        *started = true;
        if !send(sender, messages.start()).await {
            return false;
        }
    }
    for message in messages.event(&transfer_event(event)) {
        if !send(sender, message).await {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_become_auth_responses() {
        let response = auth_response(&Credentials::UsernamePassword {
            username: "u".into(),
            password: "p".into(),
        });
        assert_eq!(response.auth_type, i32::from(AuthType::Credentials));
        assert_eq!(
            (response.username.as_str(), response.secret.as_str()),
            ("u", "p")
        );
        let response = auth_response(&Credentials::IdentityToken("t".into()));
        assert_eq!(response.auth_type, i32::from(AuthType::Refresh));
        assert_eq!(response.secret, "t");
        let response = auth_response(&Credentials::RegistryToken("t".into()));
        assert_eq!(response.auth_type, i32::from(AuthType::Header));
        assert_eq!(response.secret, "Bearer t");
    }

    fn reference(s: &str) -> Reference {
        Reference::parse(s).expect("valid")
    }

    #[test]
    fn registry_errors_read_like_docker() {
        let status = Status::unknown(
            "failed to resolve reference \"docker.io/library/nope:latest\": docker.io/library/nope:latest: not found",
        );
        let ImageError::NotFound(message) = pull_error(&status, &reference("nope:latest")) else {
            panic!("not a NotFound");
        };
        assert!(message.starts_with("pull access denied for nope, repository does not exist"));
        let status = Status::unknown("unexpected status from HEAD request: 401 Unauthorized");
        let ImageError::NotFound(message) =
            pull_error(&status, &reference("192.168.64.1:5055/o/a:1"))
        else {
            panic!("not a NotFound");
        };
        assert!(message.starts_with("pull access denied for 192.168.64.1:5055/o/a,"));
        assert!(matches!(
            pull_error(&Status::unavailable("x"), &reference("a:1")),
            ImageError::Internal(_)
        ));
    }

    #[test]
    fn events_carry_their_descriptor() {
        let event = transfer_event(Progress {
            event: "downloading".into(),
            progress: 5,
            total: 10,
            desc: Some(hafen_containerd::types::Descriptor {
                media_type: "m".into(),
                digest: "d".into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(
            (
                event.event.as_str(),
                event.media_type.as_str(),
                event.digest.as_str()
            ),
            ("downloading", "m", "d")
        );
        assert_eq!((event.progress, event.total), (5, 10));
    }
}
