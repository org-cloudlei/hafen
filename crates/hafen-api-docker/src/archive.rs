//! `docker cp`: `HEAD`, `GET` and `PUT /containers/{id}/archive`, as Moby's
//! `api/server/router/container/copy.go` and `daemon/archive_unix.go` answer them.
//!
//! - `HEAD` reports a path's metadata in the `X-Docker-Container-Path-Stat` header (base64 of
//!   the `PathStat` JSON).
//! - `GET` sends the path as a tar (`application/x-tar`) with the same header. The archive
//!   streams from the guest as it is read; it is never held whole.
//! - `PUT` extracts a tar (plain, or gzip, bzip2 or xz compressed, decompressed here as Moby's
//!   `archive.Untar` does) into a directory of the container; the body streams to the guest.
//!
//! The container's files exist only in the guest, which does the work (`hafen-init`'s
//! archive port, see `hafen_guest_api::v1::ArchiveRequest`): it builds the container's view of
//! its root file system, volumes, bind mounts and network files and resolves every path inside
//! it. Here are the routes, the parameters, the JSON and the errors;
//! [`Containers`](crate::containers::Containers) adds what Docker knows about the container
//! (its mounts, `--read-only`, `Config.User`, the lock, the events), the
//! [`ContainerRuntime`](crate::ContainerRuntime) carries it to the guest.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Response, StatusCode};
use serde_json::json;

use crate::body::{self, BodyError};
use crate::containers::{self, Containers};
use crate::images::{self, Archive};
use crate::query::Query;
use crate::{ApiRequest, ApiResponse, ContainerRuntime, NetworkDriver};

/// The header that carries a [`PathStat`].
pub const PATH_STAT_HEADER: &str = "X-Docker-Container-Path-Stat";

/// Chunks buffered between the guest and the client of a `GET`.
const BUFFERED_CHUNKS: usize = 4;

/// A path in a container, as `HEAD` and `GET` report it (Moby's `container.PathStat`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathStat {
    /// The last element of the requested path.
    pub name: String,
    pub size: i64,
    /// Linux `st_mode` (type and permission bits).
    pub mode: u32,
    pub mtime: SystemTime,
    /// For a symbolic link: its target with every link resolved inside the container.
    pub link_target: String,
}

impl PathStat {
    /// The JSON Docker clients decode: `mode` as Go's `os.FileMode`, `mtime` in RFC 3339.
    #[must_use]
    pub fn json(&self) -> serde_json::Value {
        json!({
            "name": self.name,
            "size": self.size,
            "mode": go_file_mode(self.mode),
            "mtime": crate::time::rfc3339_nanos(self.mtime),
            "linkTarget": self.link_target,
        })
    }

    /// The value of [`PATH_STAT_HEADER`].
    #[must_use]
    pub fn header(&self) -> String {
        STANDARD.encode(self.json().to_string())
    }

    /// The time `seconds` and `nanos` after the epoch (the epoch for earlier times).
    #[must_use]
    pub fn time(seconds: i64, nanos: u32) -> SystemTime {
        u64::try_from(seconds).map_or(UNIX_EPOCH, |seconds| {
            UNIX_EPOCH + Duration::new(seconds, nanos.min(999_999_999))
        })
    }
}

/// Go's `os.FileMode` of a Linux `st_mode` (`fs.fillFileStatFromSys`).
#[must_use]
pub fn go_file_mode(mode: u32) -> u32 {
    const DIR: u32 = 1 << 31;
    const SYMLINK: u32 = 1 << 27;
    const DEVICE: u32 = 1 << 26;
    const NAMED_PIPE: u32 = 1 << 25;
    const SOCKET: u32 = 1 << 24;
    const SETUID: u32 = 1 << 23;
    const SETGID: u32 = 1 << 22;
    const CHAR_DEVICE: u32 = 1 << 21;
    const STICKY: u32 = 1 << 20;
    let mut go = mode & 0o777;
    go |= match mode & 0o170_000 {
        0o060_000 => DEVICE,
        0o020_000 => DEVICE | CHAR_DEVICE,
        0o040_000 => DIR,
        0o010_000 => NAMED_PIPE,
        0o120_000 => SYMLINK,
        0o140_000 => SOCKET,
        _ => 0,
    };
    if mode & 0o4000 != 0 {
        go |= SETUID;
    }
    if mode & 0o2000 != 0 {
        go |= SETGID;
    }
    if mode & 0o1000 != 0 {
        go |= STICKY;
    }
    go
}

/// What the runtime needs to reach a path of a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The container's ID.
    pub id: String,
    /// The path as the client sent it.
    pub path: String,
    /// What is mounted into the container's root file system, as the guest sees it.
    pub mounts: Vec<Mount>,
    /// `--read-only`.
    pub readonly_rootfs: bool,
}

/// A mount of the container's view.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent mount options, as in the guest protocol"
)]
pub struct Mount {
    /// The guest path mounted.
    pub source: String,
    pub destination: String,
    pub read_only: bool,
    /// `rbind` rather than `bind`.
    pub recursive: bool,
    /// A Docker mount point (volume or bind), which decides whether `PUT` may write below it;
    /// not the network files.
    pub mount_point: bool,
    /// Skipped if the source is missing (the network files of a container that never ran).
    pub optional: bool,
    /// A volume's subpath, resolved by the guest inside `source` (the volume's directory) as when
    /// the container starts; empty for `source` itself.
    pub subpath: String,
}

/// How `PUT` extracts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PutOptions {
    /// `noOverwriteDirNonDir`.
    pub no_overwrite_dir_non_dir: bool,
    /// With `copyUIDGID`: the container's `Config.User`, whose IDs own every extracted file.
    pub user: Option<String>,
}

/// A failed copy, as the guest reports it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CopyError {
    /// The path does not exist (Moby's `os.IsNotExist`).
    #[error("{0}")]
    NotFound(String),
    /// Moby's invalid parameters (`extraction point is not a directory`, read-only targets,
    /// unknown `copyUIDGID` users).
    #[error("{0}")]
    InvalidParameter(String),
    /// Anything else.
    #[error("{0}")]
    Failed(String),
}

impl From<containers::runtime::RuntimeError> for CopyError {
    fn from(error: containers::runtime::RuntimeError) -> Self {
        Self::Failed(error.to_string())
    }
}

/// A failed archive request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The container (`No such container`) or a lifecycle error.
    Container(containers::Error),
    /// `Could not find the file {path} in container {name}`.
    FileNotFound {
        path: String,
        container: String,
    },
    InvalidParameter(String),
    Internal(String),
}

impl From<containers::Error> for Error {
    fn from(error: containers::Error) -> Self {
        Self::Container(error)
    }
}

impl Error {
    /// `error` of the copy of `path` in the container the client named `container`.
    #[must_use]
    pub fn copy(error: CopyError, path: &str, container: &str) -> Self {
        match error {
            CopyError::NotFound(_) => Self::FileNotFound {
                path: path.to_owned(),
                container: container.to_owned(),
            },
            CopyError::InvalidParameter(message) => Self::InvalidParameter(message),
            CopyError::Failed(message) => Self::Internal(message),
        }
    }

    fn response(&self) -> ApiResponse {
        match self {
            Self::Container(error) => crate::container_error(error),
            Self::FileNotFound { path, container } => crate::error_response(
                StatusCode::NOT_FOUND,
                format!("Could not find the file {path} in container {container}"),
            ),
            Self::InvalidParameter(message) => {
                crate::error_response(StatusCode::BAD_REQUEST, message.clone())
            }
            Self::Internal(message) => {
                crate::error_response(StatusCode::INTERNAL_SERVER_ERROR, message.clone())
            }
        }
    }
}

/// An archive endpoint, from method and path (after the version prefix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route<'a> {
    /// `HEAD /containers/{id}/archive`.
    Stat(&'a str),
    /// `GET /containers/{id}/archive`.
    Get(&'a str),
    /// `PUT /containers/{id}/archive`.
    Put(&'a str),
}

impl<'a> Route<'a> {
    #[must_use]
    pub fn parse(method: &Method, path: &'a str) -> Option<Self> {
        let id = path
            .strip_prefix("/containers/")?
            .strip_suffix("/archive")
            .filter(|id| !id.is_empty() && !id.contains('/'))?;
        match *method {
            Method::HEAD => Some(Self::Stat(id)),
            Method::GET => Some(Self::Get(id)),
            Method::PUT => Some(Self::Put(id)),
            _ => None,
        }
    }
}

/// Is `method` + `path` (with or without the version prefix) a `PUT` of an archive, whose body
/// is streamed instead of read into memory?
#[must_use]
pub fn is_upload(method: &Method, path: &str) -> bool {
    let (_, endpoint) = crate::version::split_path(path);
    matches!(Route::parse(method, endpoint), Some(Route::Put(_)))
}

/// Answers an archive request.
pub(crate) async fn handle<R: ContainerRuntime, N: NetworkDriver>(
    containers: &std::sync::Arc<Containers<R, N>>,
    route: Route<'_>,
    request: &ApiRequest,
) -> ApiResponse {
    let query = Query::parse(request.query.as_deref());
    // Moby's `ArchiveFormValues` (its message lacks the space).
    let Some(path) = query.get("path").filter(|path| !path.is_empty()) else {
        return crate::error_response(
            StatusCode::BAD_REQUEST,
            "bad parameter: pathcannot be empty".to_owned(),
        );
    };
    let result = match route {
        Route::Stat(name) => containers
            .stat_path(name, path)
            .await
            .map(|stat| stat_response(&stat, body::full(Bytes::new()))),
        Route::Get(name) => containers
            .archive_path(name, path)
            .await
            .map(|(stat, archive)| {
                let mut response = stat_response(&stat, stream(archive));
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/x-tar"),
                );
                response
            }),
        Route::Put(name) => {
            let options = PutOptions {
                no_overwrite_dir_non_dir: query.bool("noOverwriteDirNonDir"),
                user: None,
            };
            let copy_uid_gid = query.bool("copyUIDGID");
            match upload(request).await {
                Ok(archive) => containers
                    .extract_to_dir(name, path, options, copy_uid_gid, archive)
                    .await
                    .map(|()| ok()),
                Err(error) => Err(error),
            }
        }
    };
    result.unwrap_or_else(|error| error.response())
}

/// `200 OK` with the stat header.
fn stat_response(stat: &PathStat, body: crate::ApiBody) -> ApiResponse {
    let mut response = Response::new(body);
    if let Ok(value) = HeaderValue::from_str(&stat.header()) {
        response.headers_mut().insert(PATH_STAT_HEADER, value);
    }
    response
}

fn ok() -> ApiResponse {
    Response::new(body::full(Bytes::new()))
}

/// The archive as the response body; a guest failure cuts the response off, so the client
/// notices instead of keeping a truncated archive.
fn stream(mut archive: Archive) -> crate::ApiBody {
    let (sender, body) = body::fallible_stream(BUFFERED_CHUNKS);
    tokio::spawn(async move {
        while let Some(chunk) = archive.recv().await {
            let chunk = chunk.map_err(BodyError::from);
            let failed = chunk.is_err();
            if sender.send(chunk).await.is_err() || failed {
                return;
            }
        }
    });
    body
}

/// The uploaded tar of a `PUT`, decompressed.
async fn upload(request: &ApiRequest) -> Result<Archive, Error> {
    let archive = request
        .upload
        .as_ref()
        .and_then(crate::Upload::take)
        .unwrap_or_else(|| {
            // A request that did not come through the server (tests): its body.
            let (sender, receiver) = tokio::sync::mpsc::channel(1);
            if !request.body.is_empty() {
                let _ = sender.try_send(Ok(request.body.clone()));
            }
            receiver
        });
    images::import::compression::decompressed(archive)
        .await
        .map_err(Error::Internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_are_head_get_and_put_on_the_archive() {
        assert_eq!(
            Route::parse(&Method::HEAD, "/containers/abc/archive"),
            Some(Route::Stat("abc"))
        );
        assert_eq!(
            Route::parse(&Method::GET, "/containers/abc/archive"),
            Some(Route::Get("abc"))
        );
        assert_eq!(
            Route::parse(&Method::PUT, "/containers/abc/archive"),
            Some(Route::Put("abc"))
        );
        assert_eq!(Route::parse(&Method::POST, "/containers/abc/archive"), None);
        assert_eq!(Route::parse(&Method::GET, "/containers//archive"), None);
        assert_eq!(Route::parse(&Method::GET, "/containers/a/b/archive"), None);
        assert!(is_upload(&Method::PUT, "/v1.44/containers/abc/archive"));
        assert!(!is_upload(&Method::GET, "/v1.44/containers/abc/archive"));
        assert!(!is_upload(&Method::PUT, "/containers/abc/start"));
    }

    #[test]
    fn modes_convert_like_go() {
        assert_eq!(go_file_mode(0o100_644), 0o644);
        assert_eq!(go_file_mode(0o040_755), (1 << 31) | 0o755);
        assert_eq!(go_file_mode(0o120_777), (1 << 27) | 0o777);
        assert_eq!(go_file_mode(0o020_666), (1 << 26) | (1 << 21) | 0o666);
        assert_eq!(go_file_mode(0o060_660), (1 << 26) | 0o660);
        assert_eq!(go_file_mode(0o010_600), (1 << 25) | 0o600);
        assert_eq!(go_file_mode(0o140_755), (1 << 24) | 0o755);
        assert_eq!(go_file_mode(0o104_755), (1 << 23) | 0o755);
        assert_eq!(go_file_mode(0o102_755), (1 << 22) | 0o755);
        assert_eq!(go_file_mode(0o041_777), (1 << 31) | (1 << 20) | 0o777);
    }

    #[test]
    fn the_header_is_base64_of_moby_s_json() {
        let stat = PathStat {
            name: "passwd".to_owned(),
            size: 1234,
            mode: 0o100_644,
            mtime: PathStat::time(1_700_000_000, 500_000_000),
            link_target: String::new(),
        };
        let decoded = STANDARD.decode(stat.header()).expect("base64");
        let value: serde_json::Value = serde_json::from_slice(&decoded).expect("json");
        assert_eq!(
            value,
            json!({
                "name": "passwd",
                "size": 1234,
                "mode": 420,
                "mtime": "2023-11-14T22:13:20.5Z",
                "linkTarget": "",
            })
        );
        assert_eq!(PathStat::time(-5, 0), UNIX_EPOCH);
    }

    #[test]
    fn copy_errors_become_moby_s() {
        let missing = Error::copy(
            CopyError::NotFound("lstat /x: no such file".into()),
            "/x",
            "web",
        );
        let response = missing.response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            Error::copy(CopyError::InvalidParameter("read-only".into()), "/", "web")
                .response()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            Error::copy(CopyError::Failed("boom".into()), "/", "web")
                .response()
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
