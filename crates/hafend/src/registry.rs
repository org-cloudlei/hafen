//! Registry requests wait for the guest's network: a `docker pull` or `docker login` right after
//! `hafend` started would otherwise reach containerd before the guest has its DHCP lease and
//! `/run/resolv.conf`, and fail with a lookup on `[::1]:53` (Go's resolver then keeps that
//! configuration for seconds). Only these two requests wait, and only until the uplink has an
//! address ([`GuestNetwork::wait_for_uplink`], bounded); everything local (`load`, `save`, `tag`,
//! `import`, `commit`, listing, running containers from local images) never does. A `docker import` from a
//! URL does not wait either: `hafend` downloads it on the Mac (`curl`), and only the layer goes
//! into the guest.

use hafen_api_docker::ImageStore;
use hafen_api_docker::images::{
    Archive, CommitRequest, DeleteItem, HistoryItem, ImageError, ImageInspect, ImageSummary,
    ImportRequest, InspectOptions, ListOptions, LoginRequest, Platform, PullRequest, PullStream,
    Reference, SaveRequest, SaveStream,
};
use tokio::sync::mpsc;

use crate::network::GuestNetwork;

/// Waits until the guest can reach registries. An `Err` only describes why it gave up; the
/// request goes on anyway and fails with the registry's own error if the network is not there.
pub(crate) trait Uplink: Clone + Send + Sync + 'static {
    fn ready(&self) -> impl Future<Output = Result<(), String>> + Send;
}

impl Uplink for GuestNetwork {
    async fn ready(&self) -> Result<(), String> {
        self.wait_for_uplink()
            .await
            .map(drop)
            .map_err(|error| error.0)
    }
}

/// An image store whose registry requests wait for [`Uplink::ready`] first.
#[derive(Debug, Clone)]
pub(crate) struct RegistryGate<I, U> {
    images: I,
    uplink: U,
}

impl<I, U> RegistryGate<I, U> {
    pub(crate) fn new(images: I, uplink: U) -> Self {
        Self { images, uplink }
    }
}

impl<I: ImageStore + Clone, U: Uplink> RegistryGate<I, U> {
    async fn wait(&self, what: &'static str) {
        if let Err(error) = self.uplink.ready().await {
            tracing::debug!(%error, request = what, "the guest network is not ready; trying anyway");
        }
    }
}

impl<I: ImageStore + Clone, U: Uplink> ImageStore for RegistryGate<I, U> {
    fn pull(&self, request: PullRequest) -> PullStream {
        // The stream is returned at once; its first message, which decides the HTTP status,
        // comes from the store once the pull resolved, as without the gate.
        let (sender, receiver) = mpsc::channel(16);
        let gate = self.clone();
        tokio::spawn(async move {
            let forward = async {
                gate.wait("pull").await;
                let mut messages = gate.images.pull(request);
                while let Some(message) = messages.recv().await {
                    if sender.send(message).await.is_err() {
                        return;
                    }
                }
            };
            // A disconnected client must not start a pull when the lease arrives.
            tokio::select! {
                biased;
                () = sender.closed() => {}
                () = forward => {}
            }
        });
        receiver
    }

    async fn list(&self, options: ListOptions) -> Result<Vec<ImageSummary>, ImageError> {
        self.images.list(options).await
    }

    async fn inspect(
        &self,
        name: &str,
        options: InspectOptions,
    ) -> Result<ImageInspect, ImageError> {
        self.images.inspect(name, options).await
    }

    async fn remove(&self, name: &str, force: bool) -> Result<Vec<DeleteItem>, ImageError> {
        self.images.remove(name, force).await
    }

    async fn history(
        &self,
        name: &str,
        platform: Option<Platform>,
    ) -> Result<Vec<HistoryItem>, ImageError> {
        self.images.history(name, platform).await
    }

    async fn tag(&self, source: &str, target: Reference) -> Result<(), ImageError> {
        self.images.tag(source, target).await
    }

    fn load(&self, archive: Archive) -> PullStream {
        self.images.load(archive)
    }

    async fn save(&self, request: SaveRequest) -> Result<SaveStream, ImageError> {
        self.images.save(request).await
    }

    fn import(&self, request: ImportRequest) -> PullStream {
        self.images.import(request)
    }

    async fn commit(&self, request: CommitRequest) -> Result<String, ImageError> {
        self.images.commit(request).await
    }

    async fn login(&self, request: LoginRequest) -> Result<(), ImageError> {
        self.wait("login").await;
        self.images.login(request).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use hafen_api_docker::images::JsonMessage;
    use tokio::sync::watch;

    use super::*;

    /// Records the order of events; pull and login answer at once.
    #[derive(Clone, Default)]
    struct Store(Arc<Mutex<Vec<&'static str>>>);

    impl Store {
        fn log(&self, event: &'static str) {
            self.0.lock().expect("log").push(event);
        }
        fn events(&self) -> Vec<&'static str> {
            self.0.lock().expect("log").clone()
        }
    }

    fn answered(event: &'static str) -> PullStream {
        let (sender, receiver) = mpsc::channel(1);
        sender
            .try_send(Ok(JsonMessage {
                status: event.to_owned(),
                ..JsonMessage::default()
            }))
            .expect("send");
        receiver
    }

    #[allow(
        clippy::unused_async_trait_impl,
        reason = "the fake store answers at once"
    )]
    impl ImageStore for Store {
        fn pull(&self, _: PullRequest) -> PullStream {
            self.log("pull");
            answered("pulled")
        }
        async fn list(&self, _: ListOptions) -> Result<Vec<ImageSummary>, ImageError> {
            self.log("list");
            Ok(Vec::new())
        }
        async fn inspect(&self, _: &str, _: InspectOptions) -> Result<ImageInspect, ImageError> {
            Err(ImageError::NotFound(String::new()))
        }
        async fn remove(&self, _: &str, _: bool) -> Result<Vec<DeleteItem>, ImageError> {
            Ok(Vec::new())
        }
        async fn history(
            &self,
            name: &str,
            platform: Option<Platform>,
        ) -> Result<Vec<HistoryItem>, ImageError> {
            assert_eq!(name, "busybox:1.37.0");
            assert_eq!(platform, Some(Platform::guest()));
            self.log("history");
            Ok(Vec::new())
        }
        async fn tag(&self, _: &str, _: Reference) -> Result<(), ImageError> {
            Ok(())
        }
        fn load(&self, _: Archive) -> PullStream {
            self.log("load");
            answered("loaded")
        }
        async fn save(&self, _: SaveRequest) -> Result<SaveStream, ImageError> {
            Err(ImageError::NotFound(String::new()))
        }
        async fn login(&self, _: LoginRequest) -> Result<(), ImageError> {
            self.log("login");
            Ok(())
        }
        fn import(&self, _: ImportRequest) -> PullStream {
            self.log("import");
            answered("imported")
        }
    }

    /// Ready once `true` is sent; `Err` if the sender is dropped first (gave up).
    #[derive(Clone)]
    struct Switch(watch::Receiver<bool>);

    impl Uplink for Switch {
        async fn ready(&self) -> Result<(), String> {
            let mut receiver = self.0.clone();
            receiver
                .wait_for(|ready| *ready)
                .await
                .map(drop)
                .map_err(|_| "gave up".to_owned())
        }
    }

    fn pull_request() -> PullRequest {
        PullRequest {
            reference: Reference::parse("busybox:1.37.0").expect("reference"),
            platform: None,
            auth: hafen_api_docker::images::AuthConfig::default(),
        }
    }

    fn login_request() -> LoginRequest {
        LoginRequest::from_body(br#"{"username":"u","password":"p"}"#).expect("login request")
    }

    #[tokio::test]
    async fn registry_requests_wait_for_the_network() {
        let store = Store::default();
        let (ready, receiver) = watch::channel(false);
        let gate = RegistryGate::new(store.clone(), Switch(receiver));

        let mut pull = gate.pull(pull_request());
        let login = tokio::spawn({
            let gate = gate.clone();
            async move { gate.login(login_request()).await }
        });
        tokio::task::yield_now().await;
        // Local requests do not wait.
        gate.list(ListOptions::default()).await.expect("list");
        gate.history("busybox:1.37.0", Some(Platform::guest()))
            .await
            .expect("history");
        let mut load = gate.load(mpsc::channel(1).1);
        let loaded = load.recv().await.expect("load message").expect("loaded");
        assert_eq!(loaded.status, "loaded");
        // Imports neither, from the request body or from a URL (downloaded on the Mac).
        for source in ["-", "https://example.com/rootfs.tar"] {
            let query = [("fromSrc".to_owned(), source.to_owned())];
            let upload = (source == "-").then(|| mpsc::channel(1).1);
            let request = ImportRequest::from_query(&query, upload).expect("import request");
            let mut import = gate.import(request);
            let imported = import
                .recv()
                .await
                .expect("import message")
                .expect("imported");
            assert_eq!(imported.status, "imported");
        }
        assert_eq!(
            store.events(),
            ["list", "history", "load", "import", "import"]
        );

        ready.send(true).expect("ready");
        let pulled = pull.recv().await.expect("pull message").expect("pulled");
        assert_eq!(pulled.status, "pulled");
        assert!(
            pull.recv().await.is_none(),
            "the stream ends with the store's"
        );
        login.await.expect("join").expect("login");
        let mut events = store.events();
        events.sort_unstable();
        assert_eq!(
            events,
            [
                "history", "import", "import", "list", "load", "login", "pull"
            ]
        );
    }

    #[tokio::test]
    async fn cancelling_before_the_lease_does_not_start_a_pull() {
        let store = Store::default();
        let (ready, receiver) = watch::channel(false);
        let gate = RegistryGate::new(store.clone(), Switch(receiver));
        let pull = gate.pull(pull_request());
        drop(gate);
        tokio::task::yield_now().await;
        drop(pull);
        tokio::time::timeout(std::time::Duration::from_secs(2), ready.closed())
            .await
            .expect("the network wait was cancelled");
        assert_eq!(store.events(), [] as [&str; 0]);
    }

    #[tokio::test]
    async fn a_network_that_never_comes_does_not_block_the_request() {
        let store = Store::default();
        let (ready, receiver) = watch::channel(false);
        drop(ready);
        let gate = RegistryGate::new(store.clone(), Switch(receiver));
        let mut pull = gate.pull(pull_request());
        assert!(pull.recv().await.expect("message").is_ok());
        gate.login(login_request()).await.expect("login");
        assert_eq!(store.events(), ["pull", "login"]);
    }
}
