//! The Docker Engine API end to end: routing, version negotiation, query strings, filters,
//! container create bodies (validation, image merge, OCI spec), the container lifecycle with
//! user resolution, and the image endpoints (`X-Registry-Auth`, references, pull and tag
//! queries). Up to eight requests run against one daemon, so later ones see earlier state.
//!
//! Input: requests in the format of `hafen_fuzz::parse_request`, separated by `\n=====\n`.

#![no_main]

use std::sync::Arc;

use hafen_api_docker::Api;
use hafen_core::host::Host;
use hafen_fuzz::{
    BODY_TIMEOUT, ContainersDir, FuzzEngine, FuzzImages, FuzzRuntime, MAX_REQUESTS,
    REQUEST_SEPARATOR, parse_request, runtime, split,
};
use http_body_util::BodyExt as _;
use libfuzzer_sys::fuzz_target;

fn host() -> Host {
    Host {
        os: "macos".to_owned(),
        arch: "aarch64".to_owned(),
        macos_version: None,
        model: Some("Mac14,3".to_owned()),
        chip: Some("Apple M2".to_owned()),
        cpus: Some(8),
        memory_bytes: Some(16 << 30),
    }
}

fuzz_target!(|data: &[u8]| {
    // The in-memory runtime has no containerd layer stream for GET /containers/…/changes.
    hafen_api_docker::fuzzing::diff_headers(data);
    let requests: Vec<_> = split(data, REQUEST_SEPARATOR, MAX_REQUESTS)
        .into_iter()
        .filter_map(parse_request)
        .collect();
    if requests.is_empty() {
        return;
    }
    // Remove this input's private log directory
    // once the API and the runtime with its log writers are gone.
    let dir = ContainersDir::new();
    let api = Arc::new(
        Api::new(host(), FuzzEngine, FuzzRuntime::default())
            .with_images(FuzzImages)
            .with_containers_dir(dir.path()),
    );
    let runtime = runtime();
    runtime.block_on(async move {
        for request in requests {
            // Any status is fine (an unknown user fails a start with 500, as in Moby); a panic
            // is not.
            let response = api.handle(request).await;
            // Streamed bodies (pull, load, wait) end on their own or time out on the paused
            // clock; either way their writers ran.
            let _ = tokio::time::timeout(BODY_TIMEOUT, response.into_body().collect()).await;
        }
    });
    drop(runtime);
    drop(dir);
});
