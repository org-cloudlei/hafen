//! Docker Engine API (Moby-compatible) over a Unix socket.
//!
//! `hafend` serves it next to its gRPC API, so the unchanged `docker` CLI and every Docker SDK
//! can talk to Hafen (`DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock`). It answers the system
//! endpoints (`/_ping`, `/version`, `/info`, with API version negotiation, [`version`]), the
//! container lifecycle ([`containers`]: create, start, stop, kill, restart, wait, inspect, list,
//! remove, update of the restart policy, which it applies: [`containers::restart`]), the standard
//! streams of containers (attach, logs, exec, resize; [`hijack`], [`stdcopy`]), their statistics
//! (`docker stats`, [`containers::stats`]), file copies ([`archive`]), images ([`images`],
//! including [`images::commit`]), volumes ([`volumes`]: named, anonymous, bind mounts of shared Mac paths,
//! tmpfs), builds on `BuildKit` in the guest ([`builds`]: `/grpc` for buildx, `/session`,
//! `/build`, `/build/prune`, `/build/cancel` with [`Api::with_builder`]) and the event stream (`/events`, [`events`]). Everything else is a Docker-style `404`.
//!
//! Containers are kept in a [`ContainerStore`] (in `hafend` the SQLite database of
//! [`hafen_core::state`]) and every change is published on an [`EventBus`].
//!
//! [`Api`] maps a request to a response; only the container operations reach out, through the
//! [`ContainerRuntime`] trait, so routing and JSON shapes are tested with a fake runtime.
//! [`server::serve`] runs it on a socket with hyper (HTTP/1.1, as the Docker clients speak it).
//! The daemon's system state comes in through the [`Engine`] trait.

// The `json!` literal of the full `/info` body in the tests nests deeply.
#![cfg_attr(test, recursion_limit = "256")]

pub mod archive;
pub mod body;
pub mod builds;
pub mod containerd;
pub mod containers;
pub mod events;
pub mod hijack;
pub mod images;
mod json_body;
pub mod networks;
pub mod query;
pub mod registry;
pub mod server;
pub mod stdcopy;
mod streaming;
pub mod types;
pub mod version;
pub mod volumes;

mod serde_util;
mod time;

#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzzing;

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use hafen_core::events::EventBus;
use hafen_core::host::Host;
use hyper::body::Bytes;
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Method, Response, StatusCode};
use serde::Serialize;
use serde_json::{Value, json};

pub use crate::body::ApiBody;
use crate::containers::config::CreateBody;
pub use crate::containers::runtime::ContainerRuntime;
pub use crate::containers::store::{ContainerStore, MemoryStore, Stores};
use crate::containers::{Containers, Reconciled, WaitCondition};
pub use crate::images::{ImageStore, NoImageStore, Upload};
pub use crate::networks::driver::{NetworkDriver, NoNetwork};
use crate::query::Query;
use crate::types::{
    Commit, ComponentVersion, ErrorResponse, IndexInfo, Info, Platform, PluginsInfo,
    RegistryConfig, Runtime, SwarmInfo, Version,
};
use crate::version::{MAX_VERSION, MIN_VERSION};
use crate::volumes::host::{SharedDir, Shares};

/// Response type of the API.
pub type ApiResponse = Response<ApiBody>;

/// Operating system the containers run on (the guest), as Docker names it.
pub const OS_TYPE: &str = "linux";

/// Architecture of the guest in Go's naming (`/version`'s `Arch`).
pub const GO_ARCH: &str = "arm64";

/// Architecture of the guest as `uname -m` reports it (`/info`'s `Architecture`).
pub const MACHINE_ARCH: &str = "aarch64";

/// The name of the default OCI runtime (`Info.DefaultRuntime`), as in Moby.
pub const DEFAULT_RUNTIME: &str = "runc";

/// Registry used when an image reference names none.
pub const INDEX_SERVER_ADDRESS: &str = "https://index.docker.io/v1/";

/// What the daemon reports about its current state. Read on every request; must be cheap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemState {
    /// Lifecycle state of the guest VM (`running`, `starting`, `disabled`, ...).
    pub vm_state: String,
    /// Why the VM failed, if it did.
    pub vm_error: Option<String>,
    /// Guest kernel release (`uname -r`), once the guest has reported it.
    pub kernel_version: Option<String>,
    /// CPUs of the VM (0 without a VM).
    pub cpus: u32,
    /// Memory of the VM in bytes (0 without a VM).
    pub memory_bytes: u64,
}

impl SystemState {
    fn vm_running(&self) -> bool {
        self.vm_state == "running"
    }
}

/// The daemon behind the API.
pub trait Engine: Send + Sync + 'static {
    /// The current state.
    fn system(&self) -> SystemState;
}

/// One HTTP request, its body read completely (except for uploads, see [`Upload`]).
#[derive(Debug, Clone)]
pub struct ApiRequest {
    pub method: Method,
    /// The path, without the query.
    pub path: String,
    /// The raw query string, without `?`.
    pub query: Option<String>,
    pub content_type: Option<String>,
    /// All request headers (e.g. `X-Registry-Auth`).
    pub headers: HeaderMap,
    pub body: Bytes,
    /// The body as a stream, for endpoints that take large uploads ([`is_upload`]); `body` is
    /// empty then.
    pub upload: Option<Upload>,
    /// The connection, if the client asked to take it over (`Connection: Upgrade`; attach and
    /// exec start, [`hijack`]).
    pub upgrade: Option<hijack::Upgrade>,
}

impl ApiRequest {
    /// A request without a body; `target` may carry a query (`/containers/json?all=1`).
    #[must_use]
    pub fn new(method: Method, target: &str) -> Self {
        let (path, query) = target
            .split_once('?')
            .map_or((target, None), |(path, query)| {
                (path, Some(query.to_owned()))
            });
        Self {
            method,
            path: path.to_owned(),
            query,
            content_type: None,
            headers: HeaderMap::new(),
            body: Bytes::new(),
            upload: None,
            upgrade: None,
        }
    }

    /// The same request with a JSON body.
    #[must_use]
    pub fn json(mut self, body: &serde_json::Value) -> Self {
        self.content_type = Some("application/json".to_owned());
        self.body = Bytes::from(body.to_string());
        self
    }
}

/// The Docker Engine API of one daemon.
#[derive(Debug)]
pub struct Api<E, R, I = NoImageStore, N = NoNetwork> {
    host: Host,
    engine: E,
    containers: Arc<Containers<R, N>>,
    images: I,
    /// The build endpoints, if the daemon has a builder ([`Api::with_builder`]).
    builder: Option<Arc<builds::Builder>>,
    /// `Info.ID`: random per process unless the daemon keeps one ([`Api::with_engine_id`]).
    engine_id: String,
}

/// The endpoints, by path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Endpoint<'a> {
    Ping,
    Version,
    Info,
    Events,
    ContainerCreate,
    ContainerList,
    /// `POST /containers/prune`.
    ContainerPrune,
    Container(&'a str),
    ContainerInspect(&'a str),
    ContainerAction(&'a str, &'a str),
    /// `GET /containers/{id}/stats` ([`containers::stats`]).
    ContainerStats(&'a str),
    /// `logs` (`GET`), `attach`, `resize` and `exec` (`POST`): [`streaming`].
    ContainerStream(&'a str, &'a str),
    /// `/exec/{id}/start`, `/exec/{id}/resize`, `/exec/{id}/json`.
    Exec(&'a str, &'a str),
    /// `GET /containers/{id}/export`.
    ContainerExport(&'a str),
    /// `GET /containers/{id}/changes` (`docker diff`).
    ContainerChanges(&'a str),
    NetworkList,
    NetworkCreate,
    NetworkPrune,
    Network(&'a str),
    NetworkAction(&'a str, &'a str),
    /// `POST /commit?container=…` (`docker commit`).
    Commit,
}

impl<'a> Endpoint<'a> {
    fn parse(path: &'a str) -> Option<Self> {
        let mut segments: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
        // A legacy link's name `parent/alias` in place of a container's (Moby's routes take any
        // path as the name).
        if let ["containers", parent, alias, _] = segments.as_slice()
            && !parent.is_empty()
            && !alias.is_empty()
        {
            let start = "/containers/".len();
            let name = &path[start..start + parent.len() + 1 + alias.len()];
            segments.splice(1..3, [name]);
        }
        Some(match segments.as_slice() {
            ["_ping"] => Self::Ping,
            ["version"] => Self::Version,
            ["info"] => Self::Info,
            ["events"] => Self::Events,
            ["commit"] => Self::Commit,
            ["containers", "create"] => Self::ContainerCreate,
            ["containers", "json"] => Self::ContainerList,
            ["containers", "prune"] => Self::ContainerPrune,
            ["containers", id] if !id.is_empty() => Self::Container(id),
            ["containers", id, "json"] if !id.is_empty() => Self::ContainerInspect(id),
            [
                "containers",
                id,
                action @ ("start" | "stop" | "restart" | "kill" | "wait" | "update" | "rename"
                | "pause" | "unpause"),
            ] if !id.is_empty() => Self::ContainerAction(id, action),
            ["containers", id, "stats"] if !id.is_empty() => Self::ContainerStats(id),
            [
                "containers",
                id,
                action @ ("attach" | "logs" | "resize" | "exec"),
            ] if !id.is_empty() => Self::ContainerStream(id, action),
            ["containers", id, "export"] if !id.is_empty() => Self::ContainerExport(id),
            ["containers", id, "changes"] if !id.is_empty() => Self::ContainerChanges(id),
            ["exec", id, action @ ("start" | "resize" | "json")] if !id.is_empty() => {
                Self::Exec(id, action)
            }
            ["networks"] => Self::NetworkList,
            ["networks", "create"] => Self::NetworkCreate,
            ["networks", "prune"] => Self::NetworkPrune,
            ["networks", id] if !id.is_empty() => Self::Network(id),
            ["networks", id, action @ ("connect" | "disconnect")] if !id.is_empty() => {
                Self::NetworkAction(id, action)
            }
            _ => return None,
        })
    }

    /// `DELETE /containers/{parent}/{alias}`: a legacy link's name (`docker rm --link`), which
    /// Moby's delete route takes like any other container name.
    fn link(method: &Method, path: &'a str) -> Option<Self> {
        let name = path.strip_prefix("/containers/")?;
        let (parent, alias) = name.split_once('/')?;
        (method == Method::DELETE
            && !parent.is_empty()
            && !alias.is_empty()
            && !alias.contains('/'))
        .then_some(Self::Container(name))
    }

    fn allowed(self) -> &'static [Method] {
        match self {
            Self::Ping => &[Method::GET, Method::HEAD],
            Self::Version
            | Self::Info
            | Self::Events
            | Self::ContainerList
            | Self::ContainerInspect(_)
            | Self::ContainerStats(_)
            | Self::NetworkList
            | Self::ContainerStream(_, "logs")
            | Self::ContainerExport(_)
            | Self::ContainerChanges(_)
            | Self::Exec(_, "json") => &[Method::GET],
            Self::ContainerCreate
            | Self::ContainerPrune
            | Self::ContainerAction(..)
            | Self::ContainerStream(..)
            | Self::Exec(..)
            | Self::NetworkCreate
            | Self::NetworkPrune
            | Self::NetworkAction(..)
            | Self::Commit => &[Method::POST],
            Self::Container(_) => &[Method::DELETE],
            Self::Network(_) => &[Method::GET, Method::DELETE],
        }
    }
}

impl<E: Engine, R: ContainerRuntime> Api<E, R> {
    /// The API without an image store: the image endpoints fail (see [`Api::with_images`]).
    /// Container logs go to a directory of this process under the system's temporary directory
    /// until [`Api::with_containers_dir`] names another one. Containers are kept in memory only,
    /// and events go to a bus of their own.
    #[must_use]
    pub fn new(host: Host, engine: E, runtime: R) -> Self {
        Self::with_network(host, engine, runtime, NoNetwork)
    }
}

impl<E: Engine, R: ContainerRuntime, N: NetworkDriver> Api<E, R, NoImageStore, N> {
    /// The API with container networking through `driver`, without an image store; container
    /// logs as with [`Api::new`].
    #[must_use]
    pub fn with_network(host: Host, engine: E, runtime: R, driver: N) -> Self {
        let dir = std::env::temp_dir().join(format!("hafen-containers-{}", std::process::id()));
        Self {
            host,
            engine,
            containers: Containers::with_network(runtime, driver, dir),
            images: NoImageStore,
            builder: None,
            engine_id: new_engine_id(),
        }
    }

    /// The API with the containers and networks of `stores` (loaded now, see
    /// [`Containers::load`]), kept there, networking through `driver`, container directories
    /// (logs) in `dir`, and its events published on `events`.
    pub fn with_state(
        host: Host,
        engine: E,
        runtime: R,
        driver: N,
        dir: PathBuf,
        stores: Stores,
        events: EventBus,
    ) -> Result<Self, String> {
        Ok(Self {
            host,
            engine,
            containers: Containers::load(runtime, driver, dir, stores, events)?,
            images: NoImageStore,
            builder: None,
            engine_id: new_engine_id(),
        })
    }
}

impl<E: Engine, R: ContainerRuntime, I: ImageStore, N: NetworkDriver> Api<E, R, I, N> {
    /// The same API with the image endpoints served by `images`.
    #[must_use]
    pub fn with_images<J: ImageStore>(self, images: J) -> Api<E, R, J, N> {
        Api {
            host: self.host,
            engine: self.engine,
            containers: self.containers,
            images,
            builder: self.builder,
            engine_id: self.engine_id,
        }
    }

    /// The same API with `id` as the engine's ID (`docker info`), which the daemon keeps
    /// across restarts, as Moby keeps its `engine-id`.
    #[must_use]
    pub fn with_engine_id(mut self, id: String) -> Self {
        self.engine_id = id;
        self
    }

    /// The same API with the build endpoints (`/grpc`, `/session`, `/build`, …) served by
    /// `buildkit` ([`builds`]). Without it they answer `404`, as before.
    #[must_use]
    pub fn with_builder(mut self, buildkit: hafen_buildkit::Buildkit) -> Self {
        let events = self.events().clone();
        self.builder = Some(Arc::new(builds::Builder::new(buildkit, events)));
        self
    }

    /// The same API with each container's directory (its `json-file` log) in `dir`.
    ///
    /// # Panics
    ///
    /// If the API has served requests already.
    #[must_use]
    pub fn with_containers_dir(mut self, dir: PathBuf) -> Self {
        Arc::get_mut(&mut self.containers)
            .expect("the containers directory is set before the API serves requests")
            .set_dir(dir);
        self
    }

    /// Bind mounts may use the Mac paths in `shares`, the directories shared with the VM (none
    /// by default).
    #[must_use]
    pub fn with_shares(self, shares: impl IntoIterator<Item = SharedDir>) -> Self {
        self.containers.set_shares(Shares::new(shares));
        self
    }

    /// The bus the API publishes its events on.
    #[must_use]
    pub fn events(&self) -> &EventBus {
        self.containers.events()
    }

    /// The containers as `docker ps` lists them (with `all`, `docker ps -a`), typed for
    /// Hafen's own API; newest first.
    #[must_use]
    pub fn container_summaries(&self, all: bool) -> Vec<containers::Summary> {
        self.containers.summaries(all)
    }

    /// `docker start` for Hafen's own API: `id` is a container's ID, a unique prefix of it or
    /// its name. [`containers::Error::NotModified`] if it is running already.
    pub async fn start_container(&self, id: &str) -> Result<(), containers::Error> {
        self.containers.start(id).await
    }

    /// `docker stop` with the container's own stop signal and timeout (Docker's defaults).
    /// [`containers::Error::NotModified`] if it is not running.
    pub async fn stop_container(&self, id: &str) -> Result<(), containers::Error> {
        self.containers.stop(id, None, None).await
    }

    /// `docker restart` with the container's own stop signal and timeout; starts a container
    /// that is not running.
    pub async fn restart_container(&self, id: &str) -> Result<(), containers::Error> {
        self.containers.restart(id, None, None).await
    }

    /// Reconciles the containers with the runtime, e.g. once the VM is up after a start of the
    /// daemon (see [`Containers::reconcile`]).
    pub async fn reconcile(&self) -> Result<Reconciled, containers::Error> {
        self.containers.reconcile().await
    }

    /// Starts the containers whose restart policy brings them back after a daemon or VM start
    /// (see [`Containers::start_at_boot`]); call it after [`Self::reconcile`]. Returns their IDs.
    pub async fn start_at_boot(&self) -> Vec<String> {
        self.containers.start_at_boot().await
    }

    /// Answers a request.
    pub async fn handle(&self, request: ApiRequest) -> ApiResponse {
        let mut response = self.route(&request).await;
        let headers = response.headers_mut();
        headers.insert("Api-Version", header_value(&MAX_VERSION.to_string()));
        headers.insert("Docker-Experimental", HeaderValue::from_static("false"));
        headers.insert("Ostype", HeaderValue::from_static(OS_TYPE));
        headers.insert(
            header::SERVER,
            header_value(&format!("Hafen/{} ({OS_TYPE})", hafen_core::VERSION)),
        );
        response
    }

    async fn route(&self, request: &ApiRequest) -> ApiResponse {
        let (requested, path) = version::split_path(&request.path);
        if let Some(requested) = requested
            && let Err(error) = version::check(requested)
        {
            return error_response(StatusCode::BAD_REQUEST, error.to_string());
        }
        // Moby's `optionsHandler` answers OPTIONS on any path (CORS preflight).
        if request.method == Method::OPTIONS {
            let mut response = Response::new(body::full(Bytes::new()));
            *response.status_mut() = StatusCode::OK;
            return response;
        }
        if let Some(builder) = &self.builder
            && let Some(route) = builds::Route::parse(&request.method, path)
        {
            let version = requested.unwrap_or(MAX_VERSION);
            return builds::handle(builder, route, request, version).await;
        }
        if let Some(route) = images::Route::parse(&request.method, path) {
            return images::api::handle(&self.images, route, request, self.events()).await;
        }
        if let Some(route) = archive::Route::parse(&request.method, path) {
            return archive::handle(&self.containers, route, request).await;
        }
        if let Some(route) = volumes::api::Route::parse(&request.method, path) {
            return volumes::api::handle(self.containers.volumes(), route, request).await;
        }
        if let Some(id) = containers::top::route(&request.method, path) {
            let query = Query::parse(request.query.as_deref());
            return self
                .containers
                .top(id, query.get("ps_args"))
                .await
                .map_or_else(
                    |error| container_error(&error),
                    |top| json_response(StatusCode::OK, &top),
                );
        }
        let method = &request.method;
        let Some(endpoint) = Endpoint::parse(path).or_else(|| Endpoint::link(method, path)) else {
            return error_response(StatusCode::NOT_FOUND, "page not found".to_owned());
        };
        let allowed = endpoint.allowed();
        if !allowed.contains(method) {
            let mut response = error_response(
                StatusCode::METHOD_NOT_ALLOWED,
                format!("method {method} not allowed for {path}"),
            );
            let allow = allowed.iter().map(Method::as_str).collect::<Vec<_>>();
            response
                .headers_mut()
                .insert(header::ALLOW, header_value(&allow.join(", ")));
            return response;
        }
        self.dispatch(request, endpoint, requested.unwrap_or(MAX_VERSION))
            .await
    }

    /// The method and API version have already been checked by `route`.
    async fn dispatch(
        &self,
        request: &ApiRequest,
        endpoint: Endpoint<'_>,
        version: version::ApiVersion,
    ) -> ApiResponse {
        let method = &request.method;
        let query = Query::parse(request.query.as_deref());
        let result = match endpoint {
            Endpoint::Ping => return ping(method, self.builder.is_some()),
            Endpoint::Version => return json_response(StatusCode::OK, &self.version()),
            Endpoint::Info => {
                let info = self.info(SystemTime::now());
                return json_response(StatusCode::OK, &info_for_version(&info, version));
            }
            Endpoint::Events => return events::handle(self.events(), &query),
            Endpoint::Commit => return self.commit(request, &query).await,
            Endpoint::ContainerCreate => self.create_container(request, &query).await,
            Endpoint::ContainerList => self
                .containers
                .list(&query, version)
                .await
                .map(|list| json_response(StatusCode::OK, &list)),
            Endpoint::ContainerPrune => match query.filters() {
                Ok(filters) => self
                    .containers
                    .prune(&filters)
                    .await
                    .map(|report| json_response(StatusCode::OK, &report)),
                Err(error) => Err(containers::Error::InvalidParameter(error)),
            },
            Endpoint::ContainerInspect(id) => self
                .containers
                .inspect(id, query.bool("size"))
                .await
                .map(|body| json_response(StatusCode::OK, &body)),
            Endpoint::Container(id) => {
                let containers = Arc::clone(&self.containers);
                let (id, force, volumes) = (id.to_owned(), query.bool("force"), query.bool("v"));
                let link = query.bool("link");
                to_completion(async move {
                    if link {
                        containers.remove_link(&id).await
                    } else {
                        containers.remove(&id, force, volumes).await
                    }
                })
                .await
                .map(|()| no_content())
            }
            Endpoint::ContainerAction(id, action) => {
                self.container_action(id, action, &query, request).await
            }
            Endpoint::ContainerStats(id) => {
                let memory = self.engine.system().memory_bytes;
                self.containers.stats(id, &query, memory).await
            }
            Endpoint::ContainerStream(id, "attach") => self.attach(request, id, &query),
            Endpoint::ContainerStream(id, "logs") => self.logs(id, &query),
            Endpoint::ContainerStream(id, "resize") => self.resize(id, &query).await,
            Endpoint::ContainerStream(id, _) => self.exec_create(request, id),
            Endpoint::Exec(id, action) => self.exec_action(request, id, action, &query).await,
            Endpoint::ContainerExport(id) => self.containers.export(id).await.map(|body| {
                let mut response = Response::new(body);
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/x-tar"),
                );
                response
            }),
            Endpoint::ContainerChanges(id) => self
                .containers
                .changes(id)
                .await
                .map(|changes| json_response(StatusCode::OK, &changes)),
            Endpoint::NetworkList => query
                .filters()
                .map_err(containers::Error::InvalidParameter)
                .and_then(|filters| self.containers.networks().list(&filters))
                .map(|list| json_response(StatusCode::OK, &list)),
            Endpoint::Network(id) if method == Method::GET => self
                .containers
                .networks()
                .inspect(id)
                .map(|body| json_response(StatusCode::OK, &body)),
            Endpoint::Network(id) => self
                .containers
                .remove_network(id)
                .await
                .map(|()| no_content()),
            Endpoint::NetworkCreate => json_body(request)
                .and_then(|body| self.containers.create_network(body))
                .map(|id| json_response(StatusCode::CREATED, &json!({"Id": id, "Warning": ""}))),
            Endpoint::NetworkPrune => query
                .filters()
                .map_err(containers::Error::InvalidParameter)
                .and_then(|filters| self.containers.prune_networks(&filters))
                .map(|names| json_response(StatusCode::OK, &json!({"NetworksDeleted": names}))),
            Endpoint::NetworkAction(id, action) => self.network_action(id, action, request).await,
        };
        result.unwrap_or_else(|error| container_error(&error))
    }

    async fn create_container(
        &self,
        request: &ApiRequest,
        query: &Query,
    ) -> Result<ApiResponse, containers::Error> {
        let body: CreateBody = json_body(request)?;
        if let Ok(raw) = serde_json::from_slice::<Value>(&request.body)
            && containers::config::has_config(&raw) == Some(false)
        {
            return Err(containers::Error::InvalidParameter(
                "config cannot be empty in order to create a container".to_owned(),
            ));
        }
        let platform = query
            .get("platform")
            .filter(|p| !p.is_empty())
            .map(containers::platform::Platform::parse)
            .transpose()
            .map_err(containers::Error::InvalidParameter)?;
        let kernel = self.engine.system().kernel_version;
        let (id, warnings) = self
            .containers
            .create(
                query.get("name"),
                body,
                kernel.as_deref(),
                platform.as_ref(),
            )
            .await?;
        Ok(json_response(
            StatusCode::CREATED,
            &json!({"Id": id, "Warnings": warnings}),
        ))
    }

    /// `POST /commit`: the container's changes as a new image (`docker commit`, see
    /// [`images::commit`]).
    async fn commit(&self, request: &ApiRequest, query: &Query) -> ApiResponse {
        let image_error =
            |error: &images::ImageError| error_response(error.status(), error.to_string());
        let options = match images::CommitOptions::parse(
            query.pairs(),
            request.content_type.as_deref(),
            &request.body,
        ) {
            Ok(options) => options,
            Err(error) => return image_error(&error),
        };
        let committed = self
            .containers
            .commit(
                &options.container,
                &options.comment,
                &options.image_ref(),
                |source| async {
                    let request = options.request(source)?;
                    let id = self.images.commit(request.clone()).await?;
                    for event in images::commit::events(&id, &request) {
                        self.events().publish(event);
                    }
                    Ok::<_, images::ImageError>(id)
                },
            )
            .await;
        match committed {
            Ok(id) => json_response(StatusCode::CREATED, &json!({"Id": id})),
            Err(containers::CommitError::Container(error)) => container_error(&error),
            Err(containers::CommitError::Image(error)) => image_error(&error),
        }
    }

    async fn network_action(
        &self,
        network: &str,
        action: &str,
        request: &ApiRequest,
    ) -> Result<ApiResponse, containers::Error> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Body {
            #[serde(default)]
            container: String,
            #[serde(default)]
            endpoint_config: Option<serde_json::Value>,
        }
        let body: Body = json_body(request)?;
        if body.container.is_empty() {
            return Err(containers::Error::InvalidParameter(
                "no container specified".to_owned(),
            ));
        }
        if action == "connect" {
            let settings = body.endpoint_config.unwrap_or(serde_json::Value::Null);
            self.containers
                .connect(network, &body.container, &settings)
                .await?;
        } else {
            self.containers.disconnect(network, &body.container).await?;
        }
        // Moby answers `200 OK` without a body.
        Ok(Response::new(body::full(Bytes::new())))
    }

    async fn container_action(
        &self,
        id: &str,
        action: &str,
        query: &Query,
        request: &ApiRequest,
    ) -> Result<ApiResponse, containers::Error> {
        let timeout = || query.int("t").map_err(containers::Error::InvalidParameter);
        let signal = query
            .get("signal")
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let containers = Arc::clone(&self.containers);
        let id = id.to_owned();
        match action {
            "start" => to_completion(async move { containers.start(&id).await }).await?,
            "stop" => {
                let timeout = timeout()?;
                to_completion(
                    async move { containers.stop(&id, timeout, signal.as_deref()).await },
                )
                .await?;
            }
            "restart" => {
                let timeout = timeout()?;
                to_completion(
                    async move { containers.restart(&id, timeout, signal.as_deref()).await },
                )
                .await?;
            }
            "kill" => {
                to_completion(async move { containers.kill(&id, signal.as_deref()).await }).await?;
            }
            "pause" => to_completion(async move { containers.pause(&id).await }).await?,
            "unpause" => to_completion(async move { containers.unpause(&id).await }).await?,
            "rename" => {
                // The old name stays reserved during the guest DNS update.
                let name = query.get("name").unwrap_or_default().to_owned();
                to_completion(async move { containers.rename(&id, &name).await }).await?;
            }
            "update" => {
                let body: containers::config::UpdateBody = read_json(request)?.unwrap_or_default();
                let warnings =
                    to_completion(async move { containers.update(&id, body).await }).await?;
                return Ok(json_response(
                    StatusCode::OK,
                    &json!({"Warnings": warnings}),
                ));
            }
            _ => {
                let condition = WaitCondition::parse(query.get("condition"))?;
                let wait = self.containers.wait(&id, condition)?;
                let (mut sender, body) = body::deferred();
                tokio::spawn(async move {
                    let result = tokio::select! {
                        result = wait => result,
                        () = sender.closed() => return,
                    };
                    let mut response = json!({"StatusCode": result.status_code});
                    if let Some(message) = result.error {
                        response["Error"] = json!({"Message": message});
                    }
                    let mut bytes = response.to_string().into_bytes();
                    bytes.push(b'\n');
                    let _ = sender.send(Bytes::from(bytes));
                });
                let mut response = Response::new(body);
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                return Ok(response);
            }
        }
        Ok(no_content())
    }

    /// The body of `GET /version`.
    #[must_use]
    pub fn version(&self) -> Version {
        let state = self.engine.system();
        let kernel_version = state.kernel_version.unwrap_or_default();
        let details = [
            ("ApiVersion", MAX_VERSION.to_string()),
            ("Arch", GO_ARCH.to_owned()),
            ("BuildTime", String::new()),
            ("Experimental", "false".to_owned()),
            ("GitCommit", String::new()),
            ("GoVersion", String::new()),
            ("KernelVersion", kernel_version.clone()),
            ("MinAPIVersion", MIN_VERSION.to_string()),
            ("Os", OS_TYPE.to_owned()),
        ];
        Version {
            platform: Platform {
                name: format!("Hafen {}", hafen_core::VERSION),
            },
            components: vec![ComponentVersion {
                name: "Engine".to_owned(),
                version: hafen_core::VERSION.to_owned(),
                details: details
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v))
                    .collect(),
            }],
            version: hafen_core::VERSION.to_owned(),
            api_version: MAX_VERSION.to_string(),
            min_api_version: MIN_VERSION.to_string(),
            git_commit: String::new(),
            // Hafen is not written in Go; Docker clients only display this field.
            go_version: String::new(),
            os: OS_TYPE.to_owned(),
            arch: GO_ARCH.to_owned(),
            kernel_version,
            experimental: false,
            build_time: String::new(),
        }
    }

    /// The body of `GET /info` at time `now`.
    #[must_use]
    pub fn info(&self, now: SystemTime) -> Info {
        let state = self.engine.system();
        let mut labels = vec![format!("com.hafen.vm.state={}", state.vm_state)];
        if let Some(macos) = &self.host.macos_version {
            labels.push(format!("com.hafen.host.macos={macos}"));
        }
        if let Some(chip) = &self.host.chip {
            labels.push(format!("com.hafen.host.chip={chip}"));
        }
        let mut warnings = Vec::new();
        if !state.vm_running() {
            let mut warning = format!(
                "WARNING: the Hafen VM is {}; containers cannot run",
                state.vm_state
            );
            if let Some(error) = &state.vm_error {
                warning = format!("{warning} ({error})");
            }
            warnings.push(warning);
        }
        let counts = self.containers.counts();
        Info {
            id: self.engine_id.clone(),
            containers: counts.total,
            containers_running: counts.running,
            containers_paused: counts.paused,
            containers_stopped: counts.stopped,
            images: 0,
            // Moby with the containerd image store names the snapshotter.
            driver: containerd::image::SNAPSHOTTER.to_owned(),
            // Images live in containerd's image store, as in Moby with the containerd snapshotter;
            // buildx reads this pair to load multi-platform images and attestations (#52).
            driver_status: vec![[
                "driver-type".to_owned(),
                "io.containerd.snapshotter.v1".to_owned(),
            ]],
            plugins: PluginsInfo::default(),
            memory_limit: false,
            swap_limit: false,
            cpu_cfs_period: false,
            cpu_cfs_quota: false,
            cpu_shares: false,
            cpu_set: false,
            pids_limit: false,
            ipv4_forwarding: true,
            debug: false,
            n_fd: 0,
            oom_kill_disable: false,
            n_goroutines: 0,
            system_time: time::rfc3339_nanos(now),
            logging_driver: containers::logs::JSON_FILE.to_owned(),
            cgroup_driver: String::new(),
            cgroup_version: String::new(),
            n_events_listener: u64::try_from(self.events().subscribers()).unwrap_or(u64::MAX),
            kernel_version: state.kernel_version.clone().unwrap_or_default(),
            operating_system: "Hafen".to_owned(),
            os_version: hafen_core::VERSION.to_owned(),
            os_type: OS_TYPE.to_owned(),
            architecture: MACHINE_ARCH.to_owned(),
            index_server_address: INDEX_SERVER_ADDRESS.to_owned(),
            registry_config: default_registry_config(),
            ncpu: state.cpus,
            mem_total: state.memory_bytes,
            generic_resources: None,
            docker_root_dir: String::new(),
            http_proxy: String::new(),
            https_proxy: String::new(),
            no_proxy: String::new(),
            name: "hafen".to_owned(),
            labels,
            experimental_build: false,
            server_version: hafen_core::VERSION.to_owned(),
            // Moby's name for the default runtime, which clients pass as `--runtime`: containerd's
            // runc v2 shim, which runs youki in the guest.
            runtimes: BTreeMap::from([(
                DEFAULT_RUNTIME.to_owned(),
                Runtime {
                    path: "youki".to_owned(),
                },
            )]),
            default_runtime: DEFAULT_RUNTIME.to_owned(),
            swarm: SwarmInfo::inactive(),
            live_restore_enabled: false,
            isolation: String::new(),
            init_binary: String::new(),
            containerd_commit: Commit::default(),
            runc_commit: Commit::default(),
            init_commit: Commit::default(),
            // Every container gets Docker's default seccomp profile and its own cgroup namespace.
            security_options: vec![
                "name=seccomp,profile=builtin".to_owned(),
                "name=cgroupns".to_owned(),
            ],
            cdi_spec_dirs: Vec::new(),
            warnings,
        }
    }
}

/// A new engine ID; empty only if the system has no randomness to give.
fn new_engine_id() -> String {
    containers::names::random_uuid().unwrap_or_else(|error| {
        tracing::warn!(%error, "cannot make an engine ID");
        String::new()
    })
}

/// `GET /info` at API `version`: the fields Moby's `getInfo` adds for older versions.
fn info_for_version(info: &Info, version: version::ApiVersion) -> Value {
    let mut body = serde_json::to_value(info).unwrap_or(Value::Null);
    let Some(object) = body.as_object_mut() else {
        return body;
    };
    let older = |minor| version < version::ApiVersion::new(1, minor);
    if older(47)
        && let Some(registry) = object
            .get_mut("RegistryConfig")
            .and_then(Value::as_object_mut)
    {
        registry.insert(
            "AllowNondistributableArtifactsCIDRs".to_owned(),
            Value::Null,
        );
        registry.insert(
            "AllowNondistributableArtifactsHostnames".to_owned(),
            Value::Null,
        );
    }
    if older(49) {
        for commit in ["ContainerdCommit", "RuncCommit", "InitCommit"] {
            if let Some(commit) = object.get_mut(commit).and_then(Value::as_object_mut) {
                let id = commit.get("ID").cloned().unwrap_or(Value::Null);
                commit.insert("Expected".to_owned(), id);
            }
        }
    }
    if older(50) {
        object.insert("BridgeNfIptables".to_owned(), Value::Bool(false));
        object.insert("BridgeNfIp6tables".to_owned(), Value::Bool(false));
    }
    body
}

/// Docker Hub as the only index; loopback registries are insecure, as in Moby.
fn default_registry_config() -> RegistryConfig {
    RegistryConfig {
        insecure_registry_cidrs: vec!["::1/128".to_owned(), "127.0.0.0/8".to_owned()],
        index_configs: BTreeMap::from([(
            "docker.io".to_owned(),
            IndexInfo {
                name: "docker.io".to_owned(),
                mirrors: Vec::new(),
                secure: true,
                official: true,
            },
        )]),
        mirrors: Vec::new(),
    }
}

/// `/_ping`: `OK`, never cached. `HEAD` sends the headers only. With a builder, the
/// `Builder-Version: 2` header tells clients to build with `BuildKit`, as Moby does.
fn ping(method: &Method, buildkit: bool) -> ApiResponse {
    let body = if method == Method::HEAD {
        Bytes::new()
    } else {
        Bytes::from_static(b"OK")
    };
    let mut response = Response::new(body::full(body));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, must-revalidate"),
    );
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert("Swarm", HeaderValue::from_static("inactive"));
    if buildkit {
        headers.insert("Builder-Version", HeaderValue::from_static("2"));
    }
    if method == Method::HEAD {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    }
    response
}

/// Runs a container operation to its end even if the client disconnects meanwhile. hyper
/// drops a request's future when its connection closes; Moby finishes a lifecycle change that
/// has begun (a stop past its timeout kills, a restart starts again, a rename or its rollback
/// completes), so the operation runs in its own task.
async fn to_completion<T: Send + 'static>(
    operation: impl Future<Output = Result<T, containers::Error>> + Send + 'static,
) -> Result<T, containers::Error> {
    tokio::spawn(operation)
        .await
        .map_err(|error| containers::Error::Internal(format!("the operation failed: {error}")))?
}

/// A JSON request body that must be there (`Content-Type: application/json` or none).
fn json_body<T: serde::de::DeserializeOwned>(request: &ApiRequest) -> Result<T, containers::Error> {
    read_json(request)?
        .ok_or_else(|| containers::Error::InvalidParameter(json_body::BodyError::Eof.to_string()))
}

/// A JSON request body as Moby's `httputils.ReadJSON` reads it: the `Content-Type` checked
/// first, `None` for an empty body, Go's error texts for invalid JSON.
pub(crate) fn read_json<T: serde::de::DeserializeOwned>(
    request: &ApiRequest,
) -> Result<Option<T>, containers::Error> {
    let invalid = containers::Error::InvalidParameter;
    // `CheckForJSON`: no Content-Type is fine for an empty body; Hafen also accepts a body
    // without one, as it always did.
    if let Some(content_type) = &request.content_type
        && !(request.body.is_empty() && content_type.is_empty())
        && !is_json(content_type)
    {
        return Err(invalid(format!(
            "unsupported Content-Type header ({content_type}): must be 'application/json'"
        )));
    }
    if request.body.is_empty() {
        return Ok(None);
    }
    json_body::decode(&request.body)
        .map(Some)
        .map_err(|error| invalid(error.to_string()))
}

/// Whether a `Content-Type` is JSON (`application/json`, parameters allowed).
pub(crate) fn is_json(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

pub(crate) fn json_response(status: StatusCode, body: &impl Serialize) -> ApiResponse {
    match serde_json::to_vec(body) {
        Ok(json) => json_bytes(status, json),
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("cannot encode the response: {error}"),
        ),
    }
}

pub(crate) fn no_content() -> ApiResponse {
    let mut response = Response::new(body::full(Bytes::new()));
    *response.status_mut() = StatusCode::NO_CONTENT;
    response
}

/// A failed container operation as Moby answers it.
fn container_error(error: &containers::Error) -> ApiResponse {
    use containers::Error;
    let status = match error {
        Error::NotModified => {
            let mut response = Response::new(body::full(Bytes::new()));
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            return response;
        }
        Error::NoSuchContainer(_)
        | Error::NoSuchImage(_)
        | Error::NoSuchExec(_)
        | Error::NoSuchNetwork(_)
        | Error::NotFound(_) => StatusCode::NOT_FOUND,
        Error::NotImplemented(_) => StatusCode::NOT_IMPLEMENTED,
        Error::Forbidden(_) => StatusCode::FORBIDDEN,
        Error::Conflict(_) => StatusCode::CONFLICT,
        Error::InvalidParameter(_) => StatusCode::BAD_REQUEST,
        Error::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_response(status, error.to_string())
}

/// A Docker-style error: `{"message": "..."}` with `status`.
pub(crate) fn error_response(status: StatusCode, message: String) -> ApiResponse {
    let body = serde_json::to_vec(&ErrorResponse { message })
        .unwrap_or_else(|_| br#"{"message":"internal error"}"#.to_vec());
    json_bytes(status, body)
}

fn json_bytes(status: StatusCode, mut json: Vec<u8>) -> ApiResponse {
    // Moby's encoder ends every JSON body with a newline.
    json.push(b'\n');
    let mut response = Response::new(body::full(json));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// A header value from text the API generates itself; unprintable bytes would be a bug.
fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).unwrap_or_else(|_| HeaderValue::from_static(""))
}

#[cfg(test)]
mod tests;
