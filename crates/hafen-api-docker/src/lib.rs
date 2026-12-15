//! Docker Engine API (Moby-compatible) over a Unix socket.
//!
//! `hafend` serves it next to its gRPC API, so the unchanged `docker` CLI and every Docker SDK
//! can talk to Hafen (`DOCKER_HOST=unix://$HOME/.hafen/run/docker.sock`). So far it answers the
//! system endpoints: `/_ping`, `/version` and `/info`, with API version negotiation
//! ([`version`]). Everything else is a Docker-style `404`.
//!
//! [`Api`] maps a request to a response without any I/O, so routing and JSON shapes are tested
//! directly; [`server::serve`] runs it on a socket with hyper (HTTP/1.1, as the Docker clients
//! speak it). The daemon's state comes in through the [`Engine`] trait.

// The `json!` literal of the full `/info` body in the tests nests deeply.
#![cfg_attr(test, recursion_limit = "256")]

pub mod server;
pub mod types;
pub mod version;

mod time;

use std::collections::BTreeMap;
use std::time::SystemTime;

use hafen_core::host::Host;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Response, StatusCode};
use serde::Serialize;

use crate::types::{
    Commit, ComponentVersion, ErrorResponse, IndexInfo, Info, Platform, PluginsInfo,
    RegistryConfig, SwarmInfo, Version,
};
use crate::version::{MAX_VERSION, MIN_VERSION};

/// Response type of the API: the whole body is known up front.
pub type ApiResponse = Response<Full<Bytes>>;

/// Operating system the containers run on (the guest), as Docker names it.
pub const OS_TYPE: &str = "linux";

/// Architecture of the guest in Go's naming (`/version`'s `Arch`).
pub const GO_ARCH: &str = "arm64";

/// Architecture of the guest as `uname -m` reports it (`/info`'s `Architecture`).
pub const MACHINE_ARCH: &str = "aarch64";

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

/// The Docker Engine API of one daemon.
#[derive(Debug)]
pub struct Api<E> {
    host: Host,
    engine: E,
}

impl<E: Engine> Api<E> {
    #[must_use]
    pub fn new(host: Host, engine: E) -> Self {
        Self { host, engine }
    }

    /// Answers a request. Only the method and the path matter for the endpoints so far.
    pub fn handle(&self, method: &Method, path: &str) -> ApiResponse {
        let mut response = self.route(method, path);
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

    fn route(&self, method: &Method, path: &str) -> ApiResponse {
        let (requested, endpoint) = version::split_path(path);
        if let Some(requested) = requested
            && let Err(error) = version::check(requested)
        {
            return error_response(StatusCode::BAD_REQUEST, error.to_string());
        }
        let allowed: &[Method] = match endpoint {
            "/_ping" => &[Method::GET, Method::HEAD],
            "/version" | "/info" => &[Method::GET],
            _ => return error_response(StatusCode::NOT_FOUND, "page not found".to_owned()),
        };
        if !allowed.contains(method) {
            let mut response = error_response(
                StatusCode::METHOD_NOT_ALLOWED,
                format!("method {method} not allowed for {endpoint}"),
            );
            let allow = allowed.iter().map(Method::as_str).collect::<Vec<_>>();
            response
                .headers_mut()
                .insert(header::ALLOW, header_value(&allow.join(", ")));
            return response;
        }
        match endpoint {
            "/_ping" => ping(method),
            "/version" => json_response(&self.version()),
            _ => json_response(&self.info(SystemTime::now())),
        }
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
        Info {
            id: String::new(),
            // No container runtime yet (Phase 1): nothing to count.
            containers: 0,
            containers_running: 0,
            containers_paused: 0,
            containers_stopped: 0,
            images: 0,
            driver: String::new(),
            driver_status: Vec::new(),
            plugins: PluginsInfo::default(),
            memory_limit: false,
            swap_limit: false,
            cpu_cfs_period: false,
            cpu_cfs_quota: false,
            cpu_shares: false,
            cpu_set: false,
            pids_limit: false,
            ipv4_forwarding: false,
            debug: false,
            n_fd: 0,
            oom_kill_disable: false,
            n_goroutines: 0,
            system_time: time::rfc3339_nanos(now),
            logging_driver: String::new(),
            cgroup_driver: String::new(),
            cgroup_version: String::new(),
            n_events_listener: 0,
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
            runtimes: BTreeMap::new(),
            default_runtime: String::new(),
            swarm: SwarmInfo::inactive(),
            live_restore_enabled: false,
            isolation: String::new(),
            init_binary: String::new(),
            containerd_commit: Commit::default(),
            runc_commit: Commit::default(),
            init_commit: Commit::default(),
            security_options: Vec::new(),
            cdi_spec_dirs: Vec::new(),
            warnings,
        }
    }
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

/// `/_ping`: `OK`, never cached. `HEAD` sends the headers only.
fn ping(method: &Method) -> ApiResponse {
    let body = if method == Method::HEAD {
        Bytes::new()
    } else {
        Bytes::from_static(b"OK")
    };
    let mut response = Response::new(Full::new(body));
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
    if method == Method::HEAD {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    }
    response
}

fn json_response(body: &impl Serialize) -> ApiResponse {
    match serde_json::to_vec(body) {
        Ok(json) => json_bytes(StatusCode::OK, json),
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("cannot encode the response: {error}"),
        ),
    }
}

/// A Docker-style error: `{"message": "..."}` with `status`.
fn error_response(status: StatusCode, message: String) -> ApiResponse {
    let body = serde_json::to_vec(&ErrorResponse { message })
        .unwrap_or_else(|_| br#"{"message":"internal error"}"#.to_vec());
    json_bytes(status, body)
}

fn json_bytes(status: StatusCode, mut json: Vec<u8>) -> ApiResponse {
    // Moby's encoder ends every JSON body with a newline.
    json.push(b'\n');
    let mut response = Response::new(Full::new(Bytes::from(json)));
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
