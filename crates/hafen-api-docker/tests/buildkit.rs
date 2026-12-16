//! Builds end to end without a VM: the Docker API with its image store on a real containerd
//! and its build endpoints on a real `buildkitd`, both reached through Unix sockets, and the
//! build exercise `tests/build/buildx.sh` (the unchanged `docker` CLI and `docker buildx`)
//! against it.
//!
//! Ignored: it needs a containerd and a `buildkitd` with the guest's configuration
//! (`guest/rootfs/files/etc/buildkit/buildkitd.toml`: the containerd worker in namespace `moby`),
//! both running as root on a Linux host, with their sockets owned by the user running the test,
//! and a `docker` CLI with the buildx plugin. Containers are not run (`--no-run`): the API's
//! container runtime here has no guest. On the Mac, the same exercise runs against `hafend`
//! itself.
//!
//! ```sh
//! HAFEN_TEST_CONTAINERD=/path/containerd.sock HAFEN_TEST_BUILDKIT=/path/buildkitd.sock \
//! HAFEN_TEST_BASE_IMAGE=/path/busybox.tar HAFEN_TEST_BASE_NAME=hafen.test/busybox:1 \
//!     cargo test -p hafen-api-docker --test buildkit -- --ignored --nocapture
//! ```
//!
//! `HAFEN_TEST_BASE_IMAGE` is an OCI tar of a static busybox, made by
//! `guest/rootfs/scripts/oci-image.sh <busybox> <name> <tar>`. The Docker API's image store serves
//! linux/arm64 only (the guest's platform), so the exercise's single-platform builds target
//! linux/arm64 (`DOCKER_DEFAULT_PLATFORM`). Nothing is emulated: on an arm64 host the busybox is
//! the arm64 one; on another host it is the host's own busybox in an image labelled linux/arm64,
//! and `buildkitd` lists linux/arm64 next to its native platform (`platforms` in
//! `[worker.containerd]`), so build steps run natively. `DOCKER_CONFIG` and `PATH` are passed on
//! to the script, so a private buildx plugin can be used.

use std::future::Ready;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hafen_api_docker::containerd::images::ContainerdImages;
use hafen_api_docker::containerd::{ContainerdRuntime, Guest, Workdir};
use hafen_api_docker::{Api, Engine, SystemState, server};
use hafen_buildkit::Buildkit;
use hafen_containerd::Containerd;
use hafen_containerd::types::Mount;
use hafen_core::host::Host;
use tokio::net::{UnixListener, UnixStream};

struct Running;

impl Engine for Running {
    fn system(&self) -> SystemState {
        SystemState {
            vm_state: "running".to_owned(),
            ..SystemState::default()
        }
    }
}

/// No guest: containers cannot run here, only images and builds.
struct NoGuest;

const NO_GUEST: &str = "this test has no guest: builds and images only";

fn no_guest<T>() -> Ready<Result<T, String>> {
    std::future::ready(Err(NO_GUEST.to_owned()))
}

impl Guest for NoGuest {
    fn read_rootfs_files(
        &self,
        _: Vec<Mount>,
        _: Vec<String>,
    ) -> impl Future<Output = Result<Vec<Option<Vec<u8>>>, String>> + Send {
        no_guest()
    }

    fn connect_stdio(&self) -> impl Future<Output = Result<UnixStream, String>> + Send {
        no_guest()
    }

    fn copy_up(
        &self,
        _: Vec<Mount>,
        _: String,
        _: String,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        no_guest()
    }

    fn make_workdir(
        &self,
        _: Vec<Mount>,
        _: String,
    ) -> impl Future<Output = Result<Workdir, String>> + Send {
        no_guest()
    }
}

fn env_path(name: &str) -> PathBuf {
    let Some(path) = std::env::var_os(name) else {
        panic!("{name} is not set (see the module documentation)")
    };
    PathBuf::from(path)
}

#[tokio::test]
#[ignore = "needs a root containerd and buildkitd and the docker CLI with buildx (module docs)"]
async fn the_build_exercise_passes_against_containerd_and_buildkitd() {
    let containerd_socket = env_path("HAFEN_TEST_CONTAINERD");
    let buildkit_socket = env_path("HAFEN_TEST_BUILDKIT");
    let base_image = env_path("HAFEN_TEST_BASE_IMAGE");
    let base_name = std::env::var("HAFEN_TEST_BASE_NAME").expect("HAFEN_TEST_BASE_NAME");

    let containerd = Containerd::lazy(move || UnixStream::connect(containerd_socket.clone()));
    let buildkit = Buildkit::lazy(move || UnixStream::connect(buildkit_socket.clone()));

    // Short path: Unix sockets on macOS are limited to 104 bytes.
    let dir = PathBuf::from(format!("/tmp/hafen-bk-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let socket = dir.join("docker.sock");
    let api = Api::new(
        Host::detect(),
        Running,
        ContainerdRuntime::new(containerd.clone(), NoGuest),
    )
    .with_containers_dir(dir.join("containers"))
    .with_images(ContainerdImages::new(containerd, Vec::new()))
    .with_builder(buildkit);
    let listener = UnixListener::bind(&socket).expect("bind the Docker API socket");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(server::serve(listener, Arc::new(api), async move {
        let _ = stopped.await;
    }));

    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/build/buildx.sh");
    let status = tokio::process::Command::new("bash")
        .arg(script)
        .arg("--docker-host")
        .arg(format!("unix://{}", socket.display()))
        .arg("--base-image")
        .arg(&base_image)
        .arg("--base-name")
        .arg(&base_name)
        .arg("--no-run")
        // The engine's image store is linux/arm64 only, as the guest is: builds that name no
        // platform target it, whatever the host's architecture (see the module documentation).
        .env("DOCKER_DEFAULT_PLATFORM", "linux/arm64")
        .status()
        .await
        .expect("run tests/build/buildx.sh");

    let _ = stop.send(());
    let _ = server.await;
    let _ = std::fs::remove_dir_all(&dir);
    assert!(status.success(), "tests/build/buildx.sh failed: {status}");
}
