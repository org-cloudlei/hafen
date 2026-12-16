//! `GET /containers/{id}/export` (`docker export`), as Moby's `ContainerExport`: the container's
//! root file system (its snapshot only, never volumes or bind mounts) as an uncompressed tar,
//! for created, running and stopped containers alike.
//!
//! Conflicts are checked before the first byte: a dead container or one being removed cannot be
//! exported (`409`). A failure before the archive starts is a `500` with Moby's `Error exporting
//! container …` text; one in the middle cuts the response off, so the client sees a failed
//! transfer instead of a short archive. The `export` event is published once the whole archive
//! went out, as Moby logs it after the copy.
//!
//! While an archive streams, the container holds an [`ExportGuard`]: its removal (`docker rm`,
//! `--rm` after an exit) waits until the export ended, since removing the snapshot under the
//! guest's walk would silently drop files from the archive.

use std::sync::Arc;

use hyper::body::Bytes;

use super::runtime::{ContainerRuntime, RuntimeError};
use super::{Container, Containers, Error, Status};
use crate::body::{self, ApiBody, BodyError};
use crate::containerd::export::EXPORT_BUFFER;
use crate::networks::driver::NetworkDriver;

/// Marks a running export of a container; dropping it ends the mark.
#[derive(Debug)]
pub(crate) struct ExportGuard(Arc<Container>);

impl ExportGuard {
    fn new(container: Arc<Container>) -> Self {
        container.exports.send_modify(|n| *n += 1);
        Self(container)
    }
}

impl Drop for ExportGuard {
    fn drop(&mut self) {
        self.0.exports.send_modify(|n| *n = n.saturating_sub(1));
    }
}

impl Container {
    /// Waits until no export of the container runs.
    pub(crate) async fn exports_ended(&self) {
        let mut exports = self.exports.subscribe();
        if *exports.borrow() > 0 {
            tracing::info!(container = %self.id(), "waiting for the container's export to end");
        }
        // The sender lives as long as `self`, so the wait cannot fail.
        let _ = exports.wait_for(|n| *n == 0).await;
    }
}

/// Moby's conflicts: a dead container or one being removed is not exported.
fn exportable(container: &Container, reference: &str) -> Result<(), Error> {
    let state = container.state();
    if state.removed {
        return Err(Error::NoSuchContainer(reference.to_owned()));
    }
    match state.status {
        Status::Dead => Err(Error::Conflict(format!(
            "You cannot export container {} which is Dead",
            container.id()
        ))),
        Status::Removing => Err(Error::Conflict(format!(
            "You cannot export container {} which is being removed",
            container.id()
        ))),
        _ => Ok(()),
    }
}

impl<R: ContainerRuntime, N: NetworkDriver> Containers<R, N> {
    /// Starts exporting `reference`'s root file system. The body streams the archive; dropping
    /// it (the client went away) stops the export in the guest.
    pub async fn export(self: &Arc<Self>, reference: &str) -> Result<ApiBody, Error> {
        let container = self.get(reference)?;
        // Before the lock too: a removal holds it while it waits for running exports.
        exportable(&container, reference)?;
        let guard = {
            // Under the lifecycle lock, so a removal either comes first (and is seen here) or
            // waits for the export.
            let _ops = container.ops.lock().await;
            exportable(&container, reference)?;
            ExportGuard::new(Arc::clone(&container))
        };
        let mut chunks = self.runtime.export(container.id()).await.map_err(|error| {
            let error = match error {
                RuntimeError::NotFound(message) | RuntimeError::Failed(message) => message,
            };
            Error::Internal(format!("Error exporting container {reference}: {error}"))
        })?;
        let (sender, response) = body::fallible_stream(EXPORT_BUFFER);
        let containers = Arc::clone(self);
        tokio::spawn(async move {
            let _guard = guard;
            let mut bytes = 0u64;
            while let Some(chunk) = chunks.recv().await {
                let chunk: Result<Bytes, BodyError> = chunk.map_err(|error| {
                    tracing::warn!(container = %container.id(), %error, "export broke off");
                    error.into()
                });
                let failed = chunk.is_err();
                bytes += chunk.as_ref().map_or(0, |data| data.len() as u64);
                if sender.send(chunk).await.is_err() {
                    tracing::debug!(container = %container.id(), bytes, "export client gone");
                    return;
                }
                if failed {
                    return;
                }
            }
            tracing::info!(container = %container.id(), bytes, "exported");
            containers.emit(&container.record, "export", &[]);
        });
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hafen_core::events::{Event, EventFilter, Subscription, Window};
    use http_body_util::BodyExt as _;
    use hyper::{Method, StatusCode};
    use serde_json::{Value, json};

    use super::super::fake::{FakeRuntime, ScratchDir};
    use super::*;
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
        api: Arc<Api<Running, FakeRuntime>>,
        runtime: FakeRuntime,
        _dir: ScratchDir,
    }

    fn harness() -> Harness {
        let runtime = FakeRuntime::default();
        runtime.set_file("/etc/passwd", "root:x:0:0::/root:/bin/sh\n");
        runtime.set_file("/test", "");
        // Large enough for many chunks: more than the buffers between runtime and client hold.
        runtime.set_file("/var/data", &"x".repeat(16 << 10));
        let dir = ScratchDir::new();
        Harness {
            api: Arc::new(
                Api::new(hafen_core::host::Host::detect(), Running, runtime.clone())
                    .with_containers_dir(dir.path().to_owned()),
            ),
            runtime,
            _dir: dir,
        }
    }

    impl Harness {
        async fn call(&self, method: Method, target: &str, body: Option<Value>) -> ApiResponse {
            let mut request = ApiRequest::new(method, target);
            if let Some(body) = body {
                request = request.json(&body);
            }
            self.api.handle(request).await
        }

        async fn run(&self, name: &str, cmd: &[&str]) -> String {
            let response = self
                .call(
                    Method::POST,
                    &format!("/containers/create?name={name}"),
                    Some(json!({"Image": "alpine", "Cmd": cmd, "Labels": {"app": name}})),
                )
                .await;
            assert_eq!(response.status(), StatusCode::CREATED);
            let body = json_of(response).await;
            let id = body["Id"].as_str().expect("Id").to_owned();
            let started = self
                .call(Method::POST, &format!("/containers/{id}/start"), None)
                .await;
            assert_eq!(started.status(), StatusCode::NO_CONTENT);
            id
        }

        async fn export(&self, reference: &str) -> ApiResponse {
            self.call(
                Method::GET,
                &format!("/v1.51/containers/{reference}/export"),
                None,
            )
            .await
        }

        fn subscribe(&self) -> Subscription {
            self.api
                .events()
                .subscribe(EventFilter::default(), Window::default())
                .1
        }

        fn container(&self, reference: &str) -> Arc<Container> {
            self.api.containers.get(reference).expect("container")
        }
    }

    async fn json_of(response: ApiResponse) -> Value {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        serde_json::from_slice(&bytes).expect("JSON")
    }

    /// The names in a tar archive, checking its block structure.
    fn names(archive: &[u8]) -> Vec<String> {
        const BLOCK: usize = 512;
        let mut names = Vec::new();
        let mut at = 0;
        loop {
            let block = &archive[at..at + BLOCK];
            if block.iter().all(|&b| b == 0) {
                assert_eq!(archive.len(), at + 2 * BLOCK, "ends with two zero blocks");
                return names;
            }
            let name = String::from_utf8_lossy(&block[..100])
                .trim_end_matches('\0')
                .to_owned();
            let size = usize::from_str_radix(
                String::from_utf8_lossy(&block[124..135]).trim_end_matches('\0'),
                8,
            )
            .expect("octal size");
            names.push(name);
            at += BLOCK + size.div_ceil(BLOCK) * BLOCK;
        }
    }

    async fn events(subscription: &mut Subscription) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(50), subscription.next()).await
        {
            events.push(event);
        }
        events
    }

    fn exports(events: &[Event]) -> Vec<(&str, &str)> {
        events
            .iter()
            .filter(|e| e.action == "export")
            .map(|e| (e.actor_id.as_str(), e.attributes["name"].as_str()))
            .collect()
    }

    #[tokio::test]
    async fn exports_running_and_stopped_containers_as_tar_with_an_event() {
        let h = harness();
        let running = h.run("web", &["sleep", "60"]).await;
        let stopped = h.run("done", &["true"]).await;
        let mut subscription = h.subscribe();
        for reference in ["web", &stopped[..12]] {
            let response = h.export(reference).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["content-type"], "application/x-tar");
            let archive = response
                .into_body()
                .collect()
                .await
                .expect("archive")
                .to_bytes();
            assert_eq!(names(&archive), ["etc/passwd", "test", "var/data"]);
        }
        let events = events(&mut subscription).await;
        assert_eq!(
            exports(&events),
            [(running.as_str(), "web"), (stopped.as_str(), "done")]
        );
        let export = events.iter().find(|e| e.action == "export").expect("event");
        assert_eq!(export.kind.as_str(), "container");
        assert_eq!(export.attributes["image"], "alpine");
        assert_eq!(export.attributes["app"], "web");
        assert_eq!(h.runtime.exports_open(), 0);
    }

    #[tokio::test]
    async fn errors_match_moby() {
        let h = harness();
        let response = h.export("nope").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            json_of(response).await["message"],
            "No such container: nope"
        );

        let id = h.run("web", &["true"]).await;
        let response = h
            .call(Method::POST, &format!("/containers/{id}/export"), None)
            .await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);

        for (status, text) in [
            (Status::Dead, "which is Dead"),
            (Status::Removing, "which is being removed"),
        ] {
            h.container("web")
                .state
                .send_modify(|state| state.status = status);
            let response = h.export("web").await;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                json_of(response).await["message"],
                format!("You cannot export container {id} {text}")
            );
        }
        h.container("web")
            .state
            .send_modify(|state| state.status = Status::Exited);

        // The runtime lost the container (and its exited task): nothing to export.
        h.runtime.lose(&id);
        h.runtime.remove(&id).await.expect("runtime remove");
        let response = h.export("web").await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let message = json_of(response).await["message"]
            .as_str()
            .expect("message")
            .to_owned();
        assert!(
            message.starts_with("Error exporting container web: "),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_broken_archive_aborts_the_response_without_an_event() {
        let h = harness();
        h.run("web", &["true"]).await;
        let mut subscription = h.subscribe();
        h.runtime.fail_export("cannot read /var");
        let response = h.export("web").await;
        assert_eq!(response.status(), StatusCode::OK);
        let error = response
            .into_body()
            .collect()
            .await
            .expect_err("the body breaks off");
        assert!(error.to_string().contains("cannot read /var"), "{error}");
        assert_eq!(exports(&events(&mut subscription).await), []);
        assert_eq!(h.runtime.exports_open(), 0);
    }

    async fn settle(condition: impl Fn() -> bool) -> bool {
        for _ in 0..200 {
            if condition() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        condition()
    }

    #[tokio::test]
    async fn a_client_that_leaves_stops_the_export() {
        let h = harness();
        h.run("web", &["sleep", "60"]).await;
        let mut subscription = h.subscribe();
        let mut body = h.export("web").await.into_body();
        let first = body.frame().await.expect("a frame").expect("data");
        assert!(first.is_data());
        assert_eq!(h.runtime.exports_open(), 1, "held back by the unread body");
        drop(body);
        assert!(
            settle(|| h.runtime.exports_open() == 0).await,
            "the runtime's export ends with the client"
        );
        assert!(settle(|| *h.container("web").exports.borrow() == 0).await);
        assert_eq!(exports(&events(&mut subscription).await), []);
    }

    #[tokio::test]
    async fn removal_waits_for_a_running_export() {
        let h = harness();
        h.run("web", &["true"]).await;
        let body = h.export("web").await.into_body();
        let api = Arc::clone(&h.api);
        let remove = tokio::spawn(async move {
            api.handle(ApiRequest::new(Method::DELETE, "/containers/web"))
                .await
                .status()
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!remove.is_finished(), "removed under a running export");
        assert_eq!(h.runtime.removed(), Vec::<String>::new());
        // A second export is refused while the removal waits.
        let second = h.export("web").await;
        assert_eq!(second.status(), StatusCode::CONFLICT);
        // The first one still completes, then the removal goes on.
        let archive = body.collect().await.expect("archive").to_bytes();
        assert_eq!(names(&archive), ["etc/passwd", "test", "var/data"]);
        let status = tokio::time::timeout(Duration::from_secs(5), remove)
            .await
            .expect("removed once the export ended")
            .expect("task");
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(h.runtime.removed().len(), 1);
    }
}
