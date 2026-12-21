//! What Docker knows about a container for `docker cp` ([`crate::archive`]): which mounts make
//! up its view, `--read-only`, the user `copyUIDGID` applies, the lock and the events.
//!
//! As Moby's `container.Lock` does, every operation holds the container's lifecycle lock until
//! it is over, for a `GET` until the archive is sent: a container is not started, stopped or
//! removed while its files are copied.

use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};

use super::network::spec_network;
use super::runtime::ContainerRuntime;
use super::spec::SpecNetwork;
use super::{Container, Containers};
use crate::archive::{CopyError, Error, Mount, PathStat, PutOptions, Target};
use crate::images::Archive;
use crate::networks::driver::NetworkDriver;
use crate::volumes::mounts::{Backing, MountType};

/// Chunks buffered between the runtime and the client of a `GET`.
const BUFFERED_CHUNKS: usize = 4;

impl<R: ContainerRuntime, N: NetworkDriver> Containers<R, N> {
    /// `HEAD /containers/{name}/archive?path=…`.
    pub(crate) async fn stat_path(&self, name: &str, path: &str) -> Result<PathStat, Error> {
        let container = self.get(name)?;
        let _ops = container.ops.lock().await;
        let target = self.archive_target(&container, path);
        self.runtime
            .stat_path(target)
            .await
            .map_err(|error| Error::copy(error, path, name))
    }

    /// `GET /containers/{name}/archive?path=…`: the stat and the archive. The container stays
    /// locked until the archive is sent or the client is gone. Publishes `archive-path`.
    pub(crate) async fn archive_path(
        self: &Arc<Self>,
        name: &str,
        path: &str,
    ) -> Result<(PathStat, Archive), Error> {
        let container = self.get(name)?;
        let (opened, result) = oneshot::channel();
        let containers = Arc::clone(self);
        let task_container = Arc::clone(&container);
        let task_path = path.to_owned();
        tokio::spawn(async move {
            let container = task_container;
            let _ops = container.ops.lock().await;
            let target = containers.archive_target(&container, &task_path);
            let (stat, mut archive) = match containers.runtime.archive_path(target).await {
                Ok(started) => started,
                Err(error) => {
                    let _ = opened.send(Err(error));
                    return;
                }
            };
            let (sender, receiver) = mpsc::channel(BUFFERED_CHUNKS);
            if opened.send(Ok((stat, receiver))).is_err() {
                return;
            }
            while let Some(chunk) = archive.recv().await {
                if sender.send(chunk).await.is_err() {
                    tracing::debug!(container = %container.id(), "archive client gone");
                    return;
                }
            }
        });
        let opened: Result<_, CopyError> = result
            .await
            .unwrap_or_else(|_| Err(CopyError::Failed("the archive task ended".to_owned())));
        let (stat, archive) = opened.map_err(|error| Error::copy(error, path, name))?;
        self.emit(&container.record, "archive-path", &[]);
        Ok((stat, archive))
    }

    /// `PUT /containers/{name}/archive?path=…`: extracts `archive` into the directory `path`;
    /// with `copy_uid_gid`, owned by the container's `Config.User`. Publishes `extract-to-dir`.
    pub(crate) async fn extract_to_dir(
        &self,
        name: &str,
        path: &str,
        mut options: PutOptions,
        copy_uid_gid: bool,
        archive: Archive,
    ) -> Result<(), Error> {
        let container = self.get(name)?;
        let _ops = container.ops.lock().await;
        let user = &container.record.config.user;
        if copy_uid_gid && !user.is_empty() {
            options.user = Some(user.clone());
        }
        let target = self.archive_target(&container, path);
        self.runtime
            .extract_to_dir(target, options, archive)
            .await
            .map_err(|error| Error::copy(error, path, name))?;
        self.emit(&container.record, "extract-to-dir", &[]);
        Ok(())
    }

    /// The container's view as its OCI spec mounts it: its volumes and bind mounts, and the
    /// network files unless a mount covers them. Tmpfs mounts and volumes with a file system of
    /// their own are left out: Moby's `docker cp` does not see them either (the former), or they
    /// exist only while the container runs (the latter).
    fn archive_target(&self, container: &Container, path: &str) -> Target {
        let record = &container.record;
        let readonly_rootfs = record.host_config.readonly_rootfs;
        let mut mounts: Vec<Mount> = record
            .mounts
            .iter()
            .filter_map(|point| {
                let (source, recursive) = match &point.backing {
                    _ if point.kind == MountType::Tmpfs => return None,
                    Backing::Mount {
                        kind,
                        device,
                        options,
                    } => {
                        if kind != "bind" {
                            tracing::debug!(
                                destination = point.destination,
                                "docker cp does not see a volume with its own file system"
                            );
                            return None;
                        }
                        (device.clone(), options.iter().any(|o| o == "rbind"))
                    }
                    Backing::Path(path) => (path.clone(), !point.non_recursive),
                    Backing::Unresolved => (point.source.clone(), !point.non_recursive),
                };
                Some(Mount {
                    source,
                    destination: point.destination.clone(),
                    read_only: !point.rw,
                    recursive,
                    mount_point: true,
                    optional: false,
                    subpath: if point.subpath_base().is_some() {
                        point.subpath.clone()
                    } else {
                        String::new()
                    },
                })
            })
            .collect();
        let net = container.net_state();
        let paths = self.sandbox_paths(container.id(), &net);
        if let SpecNetwork::Namespace(files) | SpecNetwork::Host(files) =
            spec_network(paths.as_ref(), &net)
        {
            for (destination, source) in [
                ("/etc/resolv.conf", &files.resolv_conf),
                ("/etc/hostname", &files.hostname),
                ("/etc/hosts", &files.hosts),
            ] {
                if mounts.iter().any(|mount| mount.destination == destination) {
                    continue;
                }
                mounts.push(Mount {
                    source: source.clone(),
                    destination: destination.to_owned(),
                    read_only: readonly_rootfs,
                    recursive: true,
                    mount_point: false,
                    optional: true,
                    subpath: String::new(),
                });
            }
        }
        Target {
            id: container.id().to_owned(),
            path: path.to_owned(),
            mounts,
            readonly_rootfs,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Write as _;

    use base64::Engine as _;
    use hafen_core::events::{EventFilter, Window};
    use http_body_util::BodyExt as _;
    use hyper::body::Bytes;
    use hyper::{Method, StatusCode};
    use serde_json::{Value, json};

    use super::super::fake::{FakeRuntime, ScratchDir};
    use crate::archive::PATH_STAT_HEADER;
    use crate::{Api, ApiRequest, ApiResponse, Engine, SystemState};

    struct Running;

    impl Engine for Running {
        fn system(&self) -> SystemState {
            SystemState {
                vm_state: "running".to_owned(),
                ..SystemState::default()
            }
        }
    }

    struct Harness {
        api: Api<Running, FakeRuntime>,
        runtime: FakeRuntime,
        _dir: ScratchDir,
    }

    fn harness() -> Harness {
        let runtime = FakeRuntime::default();
        let dir = ScratchDir::new();
        Harness {
            api: Api::new(hafen_core::host::Host::detect(), Running, runtime.clone())
                .with_containers_dir(dir.path().to_owned()),
            runtime,
            _dir: dir,
        }
    }

    async fn bytes(response: ApiResponse) -> Bytes {
        response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes()
    }

    async fn message(response: ApiResponse) -> String {
        let body: Value = serde_json::from_slice(&bytes(response).await).expect("JSON error");
        body["message"].as_str().expect("message").to_owned()
    }

    fn stat(response: &ApiResponse) -> Value {
        let header = response
            .headers()
            .get(PATH_STAT_HEADER)
            .expect("stat header")
            .to_str()
            .expect("ASCII");
        let json = base64::engine::general_purpose::STANDARD
            .decode(header)
            .expect("base64");
        serde_json::from_slice(&json).expect("JSON")
    }

    impl Harness {
        async fn create(&self, name: &str, body: &Value) -> String {
            let request = ApiRequest::new(
                Method::POST,
                &format!("/v1.47/containers/create?name={name}"),
            )
            .json(body);
            let response = self.api.handle(request).await;
            assert_eq!(response.status(), StatusCode::CREATED);
            let created: Value = serde_json::from_slice(&bytes(response).await).expect("JSON");
            created["Id"].as_str().expect("Id").to_owned()
        }

        async fn call(&self, method: Method, target: &str) -> ApiResponse {
            self.api.handle(ApiRequest::new(method, target)).await
        }

        fn actions(&self) -> Vec<String> {
            let filter = EventFilter::new(BTreeMap::new());
            let (events, _) = self.api.events().subscribe(
                filter,
                Window {
                    since: Some(0),
                    until: None,
                },
            );
            events.into_iter().map(|event| event.action).collect()
        }
    }

    #[tokio::test]
    async fn parameters_and_containers_are_checked_first() {
        let h = harness();
        let response = h.call(Method::HEAD, "/v1.47/containers/web/archive").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            message(response).await,
            "bad parameter: pathcannot be empty"
        );
        let response = h
            .call(Method::GET, "/v1.47/containers/nope/archive?path=/")
            .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(message(response).await, "No such container: nope");
    }

    #[tokio::test]
    async fn head_and_get_report_the_path_and_stream_it() {
        let h = harness();
        h.runtime.set_file("/etc/motd", "hello");
        h.create("web", &json!({"Image": "alpine", "Cmd": ["sleep", "1"]}))
            .await;
        let response = h
            .call(Method::HEAD, "/v1.47/containers/web/archive?path=/etc/motd")
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let head = stat(&response);
        assert_eq!(head["name"], "motd");
        assert_eq!(head["size"], 5);
        assert_eq!(head["mode"], 0o644);
        assert_eq!(head["mtime"], "1970-01-01T00:00:00Z");
        assert_eq!(head["linkTarget"], "");

        let response = h
            .call(Method::GET, "/v1.47/containers/web/archive?path=/etc/motd")
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"].to_str().expect("type"),
            "application/x-tar"
        );
        assert_eq!(stat(&response)["name"], "motd");
        assert_eq!(bytes(response).await.as_ref(), b"hello");

        let response = h
            .call(Method::HEAD, "/v1.47/containers/web/archive?path=/missing")
            .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = h
            .call(Method::GET, "/v1.47/containers/web/archive?path=/missing")
            .await;
        assert_eq!(
            message(response).await,
            "Could not find the file /missing in container web"
        );
        // Only the successful GET is an event; HEAD never is.
        let actions = h.actions();
        assert_eq!(
            actions
                .iter()
                .filter(|action| *action == "archive-path")
                .count(),
            1,
            "{actions:?}"
        );
    }

    #[tokio::test]
    async fn put_extracts_the_decompressed_body_with_the_container_s_user() {
        let h = harness();
        let id = h
            .create(
                "app",
                &json!({
                    "Image": "alpine",
                    "Cmd": ["sleep", "1"],
                    "User": "1000:1000",
                    "HostConfig": {
                        "Binds": ["data:/data:ro"],
                        "Tmpfs": {"/run": ""},
                        "ReadonlyRootfs": true,
                    },
                }),
            )
            .await;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(b"the tar").expect("gzip");
        let mut request = ApiRequest::new(
            Method::PUT,
            "/v1.47/containers/app/archive?path=/&copyUIDGID=1&noOverwriteDirNonDir=true",
        );
        request.body = Bytes::from(gzip.finish().expect("gzip"));
        let response = h.api.handle(request).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(bytes(response).await.is_empty());

        let copies = h.runtime.copies();
        let put = copies.last().expect("a copy");
        assert_eq!(put.data, b"the tar");
        let options = put.options.clone().expect("PUT options");
        assert!(options.no_overwrite_dir_non_dir);
        assert_eq!(options.user.as_deref(), Some("1000:1000"));
        assert_eq!(put.target.id, id);
        assert!(put.target.readonly_rootfs);
        // The volume is in the view, read-only; the tmpfs is not.
        assert_eq!(put.target.mounts.len(), 1, "{:?}", put.target.mounts);
        let volume = &put.target.mounts[0];
        assert_eq!(volume.destination, "/data");
        assert!(volume.read_only && volume.mount_point && !volume.optional);
        assert!(h.actions().contains(&"extract-to-dir".to_owned()));

        // Without copyUIDGID the archive's owners stay; a file is no extraction point.
        h.runtime.set_file("/etc/hosts", "127.0.0.1 localhost");
        let response = h
            .call(Method::PUT, "/v1.47/containers/app/archive?path=/etc/hosts")
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            message(response).await,
            "extraction point is not a directory"
        );
        let copies = h.runtime.copies();
        let options = copies.last().and_then(|copy| copy.options.clone());
        assert_eq!(options.expect("options").user, None);
    }
}
