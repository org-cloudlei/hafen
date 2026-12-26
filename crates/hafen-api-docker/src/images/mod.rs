//! The image endpoints: pull and import (`POST /images/create`), load (`POST /images/load`), save
//! (`GET /images/get`, `GET /images/{name}/get`), list (`GET /images/json`), inspect
//! (`GET /images/{name}/json`), remove (`DELETE /images/{name}`) and tag
//! (`POST /images/{name}/tag`), `POST /auth` (`docker login`), and the image side of
//! `POST /commit` (`docker commit`, [`commit`]).
//!
//! The daemon's image store comes in through [`ImageStore`] (in `hafend`: containerd's image,
//! content and transfer services). This module parses requests, normalizes references
//! ([`reference`]), decodes credentials ([`auth`]), lays out saved archives ([`archive`]),
//! prepares imports ([`import`]) and maps results and errors to Docker's shapes. Its only I/O is
//! an import's download from a URL ([`import::fetch`]).

pub(crate) mod api;
pub mod archive;
pub mod auth;
pub mod commit;
pub mod import;
pub mod inspect;
pub mod list;
pub mod login;
pub mod progress;
pub mod reference;
pub mod save;
pub mod types;

use std::sync::{Arc, Mutex, PoisonError};

use http_body_util::BodyExt as _;
use hyper::body::{Bytes, Incoming};
use hyper::{Method, StatusCode};
use tokio::sync::mpsc;

pub use self::auth::{AuthConfig, Credentials};
pub use self::commit::{CommitOptions, CommitRequest, CommitSource};
pub use self::import::{ImportRequest, ImportSource};
pub use self::inspect::InspectOptions;
pub use self::list::ListOptions;
pub use self::login::{LoginRequest, LoginResponse};
pub use self::progress::{JsonMessage, PullProgress, TransferEvent};
pub use self::reference::{Reference, ReferenceError};
pub use self::save::SaveRequest;
pub use self::types::{
    DeleteItem, HistoryItem, ImageInspect, ImageSummary, ManifestImageData, ManifestSize,
    ManifestSummary, OciDescriptor, OciPlatform, UnpackedSize,
};

/// Header with the registry credentials of a pull (base64url JSON).
pub const REGISTRY_AUTH_HEADER: &str = "X-Registry-Auth";

/// Why an image request failed; the HTTP status follows from the kind.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImageError {
    /// 404: no such image, or the registry has no such repository, tag or manifest.
    #[error("{0}")]
    NotFound(String),
    /// 409: e.g. an image a container uses, or one with several names removed by id.
    #[error("{0}")]
    Conflict(String),
    /// 400: an invalid reference, platform or parameter.
    #[error("{0}")]
    InvalidArgument(String),
    /// 401/403 from the registry.
    #[error("{0}")]
    Unauthorized(String),
    /// 500: the engine failed (VM not running, containerd unreachable, ...).
    #[error("{0}")]
    Internal(String),
}

impl ImageError {
    /// The HTTP status Docker answers with.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        match self {
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::InvalidArgument(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Docker's message for a name or id that matches no image.
    #[must_use]
    pub fn no_such_image(name: &str) -> Self {
        Self::NotFound(format!("No such image: {name}"))
    }
}

impl From<ReferenceError> for ImageError {
    fn from(error: ReferenceError) -> Self {
        Self::InvalidArgument(error.to_string())
    }
}

/// An OCI platform (`linux/arm64/v8`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
    pub variant: String,
}

impl Platform {
    /// The platform of the guest, which pulls default to.
    #[must_use]
    pub fn guest() -> Self {
        Self {
            os: "linux".into(),
            architecture: "arm64".into(),
            variant: String::new(),
        }
    }

    /// Parses `os[/arch[/variant]]` as `docker pull --platform` sends it; `arch` defaults to the
    /// guest's. `aarch64` and `x86_64` are accepted as aliases, as containerd does.
    pub fn parse(s: &str) -> Result<Self, ImageError> {
        let invalid = || ImageError::InvalidArgument(format!("invalid platform {s:?}"));
        let mut parts = s.split('/');
        let os = parts
            .next()
            .filter(|os| !os.is_empty())
            .ok_or_else(invalid)?;
        let architecture = match parts.next() {
            None => Self::guest().architecture,
            Some("aarch64") => "arm64".into(),
            Some("x86_64" | "x86-64") => "amd64".into(),
            Some(arch) if !arch.is_empty() => arch.to_owned(),
            Some(_) => return Err(invalid()),
        };
        let variant = parts.next().unwrap_or_default().to_owned();
        if parts.next().is_some() || os != os.to_ascii_lowercase() {
            return Err(invalid());
        }
        Ok(Self {
            os: os.to_owned(),
            architecture,
            variant,
        })
    }
}

/// A validated `POST /images/create?fromImage=…` (pull).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    /// The normalized reference: with a tag or digest, or without both for every tag of the
    /// repository ([`all_tags`](Self::all_tags)).
    pub reference: Reference,
    /// `None`: the guest's platform.
    pub platform: Option<Platform>,
    pub auth: AuthConfig,
}

impl PullRequest {
    /// Pulls every tag of the repository (`docker pull --all-tags`): the reference names
    /// neither a tag nor a digest.
    #[must_use]
    pub fn all_tags(&self) -> bool {
        self.reference.tag().is_none() && self.reference.digest().is_none()
    }

    /// Builds a pull from the query of `POST /images/create` and the `X-Registry-Auth` header.
    /// Imports (`fromSrc` without `fromImage`) are [`ImportRequest`]s.
    pub fn from_query(query: &[(String, String)], auth_header: &str) -> Result<Self, ImageError> {
        let get = |key: &str| {
            query
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
                .filter(|v| !v.is_empty())
        };
        let from_image = get("fromImage").ok_or_else(|| {
            ImageError::InvalidArgument("fromImage or fromSrc must be specified".into())
        })?;
        let mut reference = Reference::parse(from_image)?;
        if let Some(tag) = get("tag") {
            // `tag` may also be a digest (`docker pull alpine@sha256:…` sends it there).
            reference = if reference::is_digest(tag) {
                reference.with_digest(tag)
            } else {
                Reference::parse(&format!("{}:{tag}", reference.name()))?
            };
        }
        // Neither tag nor digest: every tag of the repository (`docker pull --all-tags`; the
        // CLI adds `latest` itself otherwise).
        // As Moby's `postImagesCreate`: containerd's `platforms.Parse`, with its message.
        let platform = get("platform")
            .map(|specifier| {
                crate::containers::platform::Platform::parse(specifier)
                    .map(|parsed| Platform {
                        os: parsed.os,
                        architecture: parsed.architecture,
                        variant: parsed.variant,
                    })
                    .map_err(ImageError::InvalidArgument)
            })
            .transpose()?;
        let auth = AuthConfig::from_header(auth_header)
            .map_err(|error| ImageError::InvalidArgument(error.to_string()))?;
        Ok(Self {
            reference,
            platform,
            auth,
        })
    }
}

/// Messages of a running pull, in order. An `Err` ends the stream; the sender is dropped when
/// the pull is done.
pub type PullStream = mpsc::Receiver<Result<JsonMessage, ImageError>>;

/// The daemon's image store.
///
/// Names are what clients send: a reference (normalized here or by the store), a full image id
/// (`sha256:…`) or a unique id prefix.
pub trait ImageStore: Send + Sync + 'static {
    /// Starts a pull and returns its messages. The store sends the first message only once
    /// the image is resolved, so an `Err` as the first item becomes an HTTP error status (Docker
    /// answers `404` for an unknown repository before streaming anything).
    fn pull(&self, request: PullRequest) -> PullStream;

    /// The images the options' filters select, one entry per image id, newest first, with the
    /// names of the matching records ([`list`]).
    fn list(
        &self,
        options: ListOptions,
    ) -> impl Future<Output = Result<Vec<ImageSummary>, ImageError>> + Send;

    /// One image by name, id or id prefix: for the guest's platform, or the one the options
    /// request (the store answers [`ImageError::NotFound`] if the image does not provide it).
    fn inspect(
        &self,
        name: &str,
        options: InspectOptions,
    ) -> impl Future<Output = Result<ImageInspect, ImageError>> + Send;

    /// Removes a name, or an image by id (with all its names if `force`).
    fn remove(
        &self,
        name: &str,
        force: bool,
    ) -> impl Future<Output = Result<Vec<DeleteItem>, ImageError>> + Send;

    /// The history of image `name` (`docker history`): one entry per step of its configuration,
    /// newest first, for the guest's platform or `platform`.
    fn history(
        &self,
        _name: &str,
        _platform: Option<Platform>,
    ) -> impl Future<Output = Result<Vec<HistoryItem>, ImageError>> + Send {
        std::future::ready(Err(no_images()))
    }

    /// Gives the image `source` the additional name `target` (replacing what had it).
    fn tag(
        &self,
        source: &str,
        target: Reference,
    ) -> impl Future<Output = Result<(), ImageError>> + Send;

    /// Imports the images of a `docker save` (or OCI layout) tar and returns the messages: one
    /// `Loaded image: …` per name. As with [`pull`](Self::pull), the first message waits until
    /// the import succeeded or failed, so an `Err` first becomes an HTTP error.
    fn load(&self, archive: Archive) -> PullStream;

    /// Exports the images the request's names select ([`save`]: references, ids or id
    /// prefixes) as one `docker save` tar ([`archive`]), only the requested platform's manifest
    /// if it names one. Unknown names, a missing platform and missing content fail before the
    /// first byte; an `Err` in the stream means the archive broke off.
    fn save(
        &self,
        request: SaveRequest,
    ) -> impl Future<Output = Result<SaveStream, ImageError>> + Send;

    /// Checks credentials with the registry (`docker login`): `Ok` if it accepts them,
    /// [`ImageError::Unauthorized`] with Docker's message if it refuses them.
    fn login(&self, request: LoginRequest) -> impl Future<Output = Result<(), ImageError>> + Send;

    /// Imports a root file system tarball as a single-layer image (`docker import`) and returns
    /// the messages: for a URL `Downloading from …` and progress, then the image ID as a status.
    /// As with [`pull`](Self::pull), an `Err` before the first message becomes an HTTP error.
    fn import(&self, _request: ImportRequest) -> PullStream {
        failed_stream()
    }

    /// Creates an image from the root file system changes of a container (`docker commit`):
    /// the parent image's layers plus one with the changes, named as the request says, and
    /// returns its ID. Pauses the container's running task while its changes are read if the
    /// request asks for it, and resumes it whatever happens; leaves nothing behind on failure.
    fn commit(
        &self,
        _request: CommitRequest,
    ) -> impl Future<Output = Result<String, ImageError>> + Send {
        std::future::ready(Err(no_images()))
    }
}

/// The chunks of an uploaded body; an `Err` means the upload broke off.
pub type Archive = mpsc::Receiver<Result<Bytes, String>>;

/// The chunks of a saved archive, in order; an `Err` ends it unfinished.
pub type SaveStream = mpsc::Receiver<Result<Bytes, ImageError>>;

/// Store of a daemon without images: every image request fails.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoImageStore;

fn no_images() -> ImageError {
    ImageError::Internal("this daemon has no image store".into())
}

fn failed_stream() -> PullStream {
    let (sender, receiver) = mpsc::channel(1);
    let _ = sender.try_send(Err(no_images()));
    receiver
}

impl ImageStore for NoImageStore {
    fn pull(&self, _request: PullRequest) -> PullStream {
        failed_stream()
    }

    fn list(
        &self,
        _options: ListOptions,
    ) -> impl Future<Output = Result<Vec<ImageSummary>, ImageError>> + Send {
        std::future::ready(Ok(Vec::new()))
    }

    fn inspect(
        &self,
        name: &str,
        _options: InspectOptions,
    ) -> impl Future<Output = Result<ImageInspect, ImageError>> + Send {
        std::future::ready(Err(ImageError::no_such_image(name)))
    }

    fn remove(
        &self,
        name: &str,
        _force: bool,
    ) -> impl Future<Output = Result<Vec<DeleteItem>, ImageError>> + Send {
        std::future::ready(Err(ImageError::no_such_image(name)))
    }

    fn tag(
        &self,
        source: &str,
        _target: Reference,
    ) -> impl Future<Output = Result<(), ImageError>> + Send {
        std::future::ready(Err(ImageError::no_such_image(source)))
    }

    fn load(&self, _archive: Archive) -> PullStream {
        failed_stream()
    }

    fn save(
        &self,
        request: SaveRequest,
    ) -> impl Future<Output = Result<SaveStream, ImageError>> + Send {
        std::future::ready(Err(request
            .names
            .first()
            .map_or_else(no_images, |name| ImageError::no_such_image(name))))
    }

    fn login(&self, _request: LoginRequest) -> impl Future<Output = Result<(), ImageError>> + Send {
        std::future::ready(Err(no_images()))
    }
}

/// Chunks the server reads ahead of a slow import.
const UPLOAD_BUFFER: usize = 8;

/// A request body handed to the endpoint as it arrives (`docker load` sends whole images,
/// `docker import` whole root file systems).
/// Cloning shares it; the first [`take`](Self::take) gets it.
#[derive(Debug, Clone)]
pub struct Upload(Arc<Mutex<Option<Archive>>>);

impl Upload {
    /// The chunks of `archive`.
    #[must_use]
    pub fn new(archive: Archive) -> Self {
        Self(Arc::new(Mutex::new(Some(archive))))
    }

    /// Streams a hyper body: a task reads it as the consumer takes chunks.
    #[must_use]
    pub fn from_body(mut body: Incoming) -> Self {
        let (sender, receiver) = mpsc::channel(UPLOAD_BUFFER);
        tokio::spawn(async move {
            while let Some(frame) = body.frame().await {
                let chunk = match frame {
                    Ok(frame) => match frame.into_data() {
                        Ok(data) => Ok(data),
                        // Trailers.
                        Err(_) => continue,
                    },
                    Err(error) => Err(format!("cannot read the request body: {error}")),
                };
                let failed = chunk.is_err();
                if sender.send(chunk).await.is_err() || failed {
                    return;
                }
            }
        });
        Self::new(receiver)
    }

    /// The chunks, once.
    #[must_use]
    pub fn take(&self) -> Option<Archive> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// Is `method` + `path` (with or without the version prefix) an endpoint whose body is streamed
/// instead of read into memory?
#[must_use]
pub fn is_upload(method: &Method, path: &str) -> bool {
    let (_, endpoint) = crate::version::split_path(path);
    matches!(
        Route::parse(method, endpoint),
        Some(Route::Load | Route::Create)
    )
}

/// An image endpoint, from method and path (after the version prefix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route<'a> {
    /// `POST /auth`.
    Auth,
    Create,
    Load,
    /// `GET /images/get?names=…` (`None`) or `GET /images/{name}/get`.
    Save(Option<&'a str>),
    List,
    Inspect(&'a str),
    /// `GET /images/{name}/history`.
    History(&'a str),
    Remove(&'a str),
    Tag(&'a str),
}

impl<'a> Route<'a> {
    /// The image endpoint `method` + `endpoint` names, if any. Image names may contain `/`
    /// (`ghcr.io/org/app:v1`), so they are taken between prefix and suffix.
    #[must_use]
    pub fn parse(method: &Method, endpoint: &'a str) -> Option<Self> {
        if endpoint == "/auth" && method == Method::POST {
            return Some(Self::Auth);
        }
        let rest = endpoint.strip_prefix("/images/")?;
        match (method, rest) {
            (&Method::POST, "create") => Some(Self::Create),
            (&Method::POST, "load") => Some(Self::Load),
            (&Method::GET, "json") => Some(Self::List),
            (&Method::GET, "get") => Some(Self::Save(None)),
            (&Method::GET, _) => {
                let named = |suffix| rest.strip_suffix(suffix).filter(|name| !name.is_empty());
                named("/json")
                    .map(Self::Inspect)
                    .or_else(|| named("/history").map(Self::History))
                    .or_else(|| named("/get").map(|name| Self::Save(Some(name))))
            }
            (&Method::POST, _) => rest
                .strip_suffix("/tag")
                .filter(|name| !name.is_empty())
                .map(Self::Tag),
            (&Method::DELETE, _) if !rest.is_empty() => Some(Self::Remove(rest)),
            _ => None,
        }
    }
}

impl<'a> Route<'a> {
    /// The image name in the path, if the endpoint has one.
    #[must_use]
    pub fn name(&self) -> Option<&'a str> {
        match *self {
            Self::Save(name) => name,
            Self::Inspect(name) | Self::History(name) | Self::Remove(name) | Self::Tag(name) => {
                Some(name)
            }
            Self::Auth | Self::Create | Self::Load | Self::List => None,
        }
    }

    /// The same endpoint with `name` as its image name (if it has one).
    #[must_use]
    pub fn with_name<'b>(self, name: Option<&'b str>) -> Route<'b>
    where
        'a: 'b,
    {
        match (self, name) {
            (Self::Save(_), name) => Route::Save(name),
            (Self::Inspect(_), Some(name)) => Route::Inspect(name),
            (Self::History(_), Some(name)) => Route::History(name),
            (Self::Remove(_), Some(name)) => Route::Remove(name),
            (Self::Tag(_), Some(name)) => Route::Tag(name),
            (route, _) => route,
        }
    }
}

/// An image name from the request path, percent-decoded as Moby's router decodes path variables
/// (clients escape what is not allowed in a path, `docker rmi " "` sends `%20`). Invalid escapes
/// are kept as they are.
#[must_use]
pub fn path_name(raw: &str) -> std::borrow::Cow<'_, str> {
    if !raw.contains('%') {
        return std::borrow::Cow::Borrowed(raw);
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| char::from(b).to_digit(16);
        match (bytes[i], bytes.get(i + 1), bytes.get(i + 2)) {
            (b'%', Some(&high), Some(&low)) if hex(high).is_some() && hex(low).is_some() => {
                let value = hex(high).unwrap_or(0) << 4 | hex(low).unwrap_or(0);
                out.push(u8::try_from(value).unwrap_or(b'?'));
                i += 3;
            }
            (byte, _, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    std::borrow::Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

/// `POST /images/{name}/tag?repo=…&tag=…`: the new name.
pub fn tag_target(query: &[(String, String)]) -> Result<Reference, ImageError> {
    let get = |key: &str| {
        query
            .iter()
            .find(|(k, _)| k == key)
            .map_or("", |(_, v)| v.as_str())
    };
    let repo = Reference::parse(get("repo"))?;
    if repo.familiar_name() == "sha256" {
        return Err(ImageError::InvalidArgument(
            "refusing to create an ambiguous tag using digest algorithm as name".into(),
        ));
    }
    if repo.digest().is_some() {
        return Err(ImageError::InvalidArgument(
            "refusing to create a tag with a digest reference".into(),
        ));
    }
    Ok(match get("tag") {
        "" => repo.with_default_tag(),
        tag => Reference::parse(&format!("{}:{tag}", repo.name()))?,
    })
}

#[cfg(test)]
mod tests;
