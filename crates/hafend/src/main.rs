//! `hafend`: the Hafen daemon.
//!
//! Checks the host, boots the guest VM ([`vm`]), serves the gRPC API (`hafen.v1`) and the Docker
//! Engine API ([`hafen_api_docker`]) on one Unix socket each, and on SIGINT/SIGTERM shuts the VM
//! down in order before it exits. Both APIs keep answering until the VM has stopped. containerd
//! in the guest is reached through [`containerd`].
//!
//! Containers are kept in the state database (`~/.hafen/state/hafen.db`, SQLite in WAL mode,
//! [`hafen_core::state`]), loaded at start and reconciled with containerd whenever the VM comes
//! up. Every change is published on one [`EventBus`], which both APIs stream (`GET /events`,
//! `hafen.v1.EventService`). `hafen.v1.ContainerService` lists, starts, stops and restarts the
//! Docker API's containers and streams their logs ([`containers`]).

mod containerd;
mod containers;
mod data_disk;
mod forward;
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "only the macOS VM backend sets a MAC address")
)]
mod mac;
mod network;
mod registry;
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "the route helper only exists on macOS")
)]
mod routes;
mod socket;
mod vm;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use clap::Parser;
use hafen_api::v1::container_service_server::ContainerServiceServer;
use hafen_api::v1::event_service_server::{EventService, EventServiceServer};
use hafen_api::v1::system_service_server::{SystemService, SystemServiceServer};
use hafen_api::v1::{GetInfoRequest, GetInfoResponse, SubscribeEventsRequest, VmState};
use hafen_api_docker::containerd::ContainerdRuntime;
use hafen_api_docker::containerd::images::ContainerdImages;
use hafen_api_docker::volumes::host::SharedDir;
use hafen_api_docker::{
    Api as DockerApi, Engine as DockerEngine, NoImageStore, Stores, SystemState,
};
use hafen_containerd::Containerd;
use hafen_core::events::{EventBus, EventFilter, Window};
use hafen_core::host::Host;
use hafen_core::paths;
use hafen_core::state::Store;
use hafen_vmm::{
    BootConfig, ConsoleOutput, DiskConfig, GuestRoot, KernelCmdline, Network, SharedDirectory,
    VmConfig,
};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::{ReceiverStream, UnixListenerStream};
use tonic::{Request, Response, Status};
use tracing_subscriber::EnvFilter;

use crate::vm::{Phase, VmStatus};

/// How long the guest may take from `start` until `hafen-init` answers.
const BOOT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long `GetInfo` waits for containerd's version.
const CONTAINERD_INFO_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Parser)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent command line flags"
)]
#[command(name = "hafend", version, about = "The Hafen daemon")]
struct Args {
    /// Log filter, e.g. `info` or `hafend=debug,hafen_core=trace`.
    #[arg(long, env = "HAFEN_LOG", default_value = "info")]
    log: String,

    /// Path of the gRPC socket [default: ~/.hafen/run/hafend.sock].
    #[arg(long, env = paths::SOCKET_ENV)]
    socket: Option<PathBuf>,

    /// Path of the Docker Engine API socket [default: ~/.hafen/run/docker.sock].
    #[arg(long, env = paths::DOCKER_SOCKET_ENV)]
    docker_socket: Option<PathBuf>,

    /// Directory with one subdirectory per container, holding its `json-file` log
    /// [default: ~/.hafen/containers].
    #[arg(long, env = paths::CONTAINERS_DIR_ENV)]
    containers_dir: Option<PathBuf>,
    /// State database (SQLite; `-wal` and `-shm` files go next to it)
    /// [default: ~/.hafen/state/hafen.db].
    #[arg(long, env = paths::STATE_ENV)]
    state: Option<PathBuf>,

    /// Run without a guest VM (only the API; for tests and development).
    #[arg(long)]
    no_vm: bool,

    /// Guest kernel, an uncompressed arm64 `Image` [default: ~/.hafen/vm/Image].
    #[arg(long, env = "HAFEN_KERNEL", conflicts_with = "no_vm")]
    kernel: Option<PathBuf>,

    /// Guest root file system, the read-only erofs image from `cargo xtask rootfs`
    /// [default: ~/.hafen/vm/rootfs.erofs].
    #[arg(long, env = "HAFEN_ROOTFS", conflicts_with = "no_vm")]
    rootfs: Option<PathBuf>,

    /// Boot this initramfs with `hafen-init` as `/init` instead of the root file system (for
    /// development: `cargo xtask initramfs`).
    #[arg(long, env = "HAFEN_INITRAMFS", conflicts_with_all = ["no_vm", "rootfs"])]
    initramfs: Option<PathBuf>,

    /// File the guest console is written to; truncated on every start
    /// [default: ~/.hafen/vm/console.log].
    #[arg(long, env = "HAFEN_CONSOLE_LOG", conflicts_with = "no_vm")]
    console_log: Option<PathBuf>,

    /// File with the guest's MAC address, generated on the first boot and reused after, so the
    /// guest keeps its DHCP lease [default: ~/.hafen/vm/mac-address].
    #[arg(long, env = "HAFEN_MAC_FILE", conflicts_with = "no_vm")]
    mac_file: Option<PathBuf>,

    /// Host directory to share with the VM over virtiofs, mounted at the same path in the guest
    /// so bind mounts need no translation. Append `:ro` for read-only. Repeatable. A directory
    /// below `/Users` can be shared directly without sharing its parent [default: /Users].
    #[arg(long = "share", value_name = "PATH[:ro]", conflicts_with = "no_vm")]
    shares: Vec<String>,

    /// Share nothing with the VM.
    #[arg(long, conflicts_with = "shares")]
    no_share: bool,

    /// Do not forward host file changes in the shares as inotify events (the `FSEvents` bridge).
    #[arg(long)]
    no_file_events: bool,

    /// Read-ahead window of the virtiofs shares in the guest, in KiB: a multiple of 4 up to
    /// 16384. The guest only raises the kernel's window (128 KiB), never lowers it. `0` keeps
    /// the kernel's default. It changes how far the guest reads ahead of a sequential reader,
    /// not what it caches or for how long (bench/fs.md, issue #79).
    #[arg(
        long,
        value_name = "KIB",
        default_value_t = DEFAULT_SHARE_READ_AHEAD_KB,
        value_parser = clap::value_parser!(u32).range(0..=16_384)
    )]
    share_read_ahead_kb: u32,

    /// Memory of the guest VM in MiB. Default: 1024. Checked against what
    /// Virtualization.framework supports on this Mac before anything else starts; reported by
    /// Docker's `/info` and `GetInfo`. More memory lets the guest cache more of the shared
    /// files' data; it is not a performance default (bench/fs.md, issue #79).
    #[arg(
        long,
        value_name = "MIB",
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    memory_mib: Option<u64>,

    /// Virtual CPUs of the guest VM. Default: 2. Checked against what Virtualization.framework
    /// supports on this Mac before anything else starts; reported by Docker's `/info` and
    /// `GetInfo`. For measurements of how the guest scales (bench/methodology.md); not a
    /// performance default.
    #[arg(
        long,
        value_name = "COUNT",
        value_parser = clap::value_parser!(u32).range(1..),
        conflicts_with = "no_vm"
    )]
    cpus: Option<u32>,

    /// EXPERIMENTAL, off by default (RFC 0001, issue #43): serve the shares with Hafen's own
    /// FUSE file server over vsock instead of Virtualization.framework's virtiofs server.
    /// PROFILE is `lean` (default): entries, attributes and failed lookups cached for 1 s like
    /// virtiofs, host changes additionally invalidated through the file change bridge; or
    /// `validated`: no entry or attribute caching, and a file's pages stay cached across opens
    /// while its APFS data generation proves it unchanged (never without one); or
    /// `validated+backing`: `validated`, plus a second, read-only virtiofs device per share
    /// that the guest mounts privately and reads large blocks from, each only after the host
    /// confirmed path, size and times and the guest the digest of the host's bytes, with a
    /// 16 MiB read-ahead window (issue #79). Two more suffixes (issue #43), in this order
    /// and before `+backing`: `validated+names` caches entries, failed lookups and the
    /// attributes of directories for 1 s like `lean`, while a file's own attributes are
    /// still fetched for every use; `+relay` (`lean+relay`, `validated+names+relay`) lets the
    /// guest's relay answer the lookups of a directory entry or of a missing name in a
    /// directory the guest just created, from what the host told it within the same 1 s.
    /// For measurements, not for daily use.
    #[arg(
        long,
        value_name = "PROFILE",
        num_args = 0..=1,
        default_missing_value = "auto",
        conflicts_with = "no_share"
    )]
    experimental_fuse_shares: Option<String>,

    /// Seconds the guest gets to shut down in order before the VM is stopped hard.
    #[arg(long, value_name = "SECONDS", default_value_t = 15)]
    stop_timeout: u64,

    /// A registry reached over plain HTTP instead of HTTPS (`host:port`), as dockerd's
    /// `--insecure-registry`; repeat for several. `localhost` registries always are.
    #[arg(
        long = "insecure-registry",
        value_name = "HOST:PORT",
        env = "HAFEN_INSECURE_REGISTRIES",
        value_delimiter = ','
    )]
    insecure_registries: Vec<String>,

    /// The persistent data disk, the guest's `/var/lib` (images, containers). Created from the
    /// template on the first start, never replaced or reformatted [default: ~/.hafen/vm/data.img].
    #[arg(long, env = "HAFEN_DATA_DISK", conflicts_with = "no_vm")]
    data_disk: Option<PathBuf>,

    /// The empty ext4 template a new data disk is cloned from (`cargo xtask install-vm`)
    /// [default: ~/.hafen/vm/data.ext4].
    #[arg(long, env = "HAFEN_DATA_TEMPLATE", conflicts_with = "no_vm")]
    data_template: Option<PathBuf>,

    /// Size of the data disk, e.g. `64G`; the image is sparse and only takes what the guest
    /// writes. Grows an existing disk, never shrinks one.
    #[arg(long, env = "HAFEN_DATA_SIZE", default_value = "64G", value_parser = data_disk::parse_size)]
    data_size: u64,

    /// Run without a data disk: container data lives in the VM's memory and is lost when it
    /// stops. `--data-disk` and `--data-template` (or their variables) are then ignored.
    #[arg(long)]
    no_data_disk: bool,

    /// Route container networks from the Mac through the privileged route helper
    /// (`hafen-helper`, installed and approved separately), so container IPs are reachable
    /// directly. Off by default; without the helper nothing changes.
    #[arg(long, env = "HAFEN_ROUTE_HELPER", conflicts_with = "no_vm")]
    route_helper: bool,

    /// Copy the data of TCP connections to published ports on `localhost` and the Mac's other
    /// addresses on this many threads (each socket of a connection on its own), started with
    /// the first published TCP port. 0 copies on the daemon's main thread. Experimental: see
    /// `bench/network.md` (#79) for the measurements still missing on a Mac.
    #[arg(
        long,
        value_name = "THREADS",
        env = "HAFEN_FORWARD_THREADS",
        default_value_t = 0
    )]
    forward_threads: usize,

    /// Copy TCP connections to published ports on `localhost` and the Mac's other addresses on
    /// the daemon's main thread, and move a connection to this many threads (as with
    /// `--forward-threads`) once its download (container to Mac) backs up behind that copy:
    /// large downloads get the threads in both directions; uploads, short and interactive
    /// connections stay where they are. The threads start with
    /// the first such connection and stop after the last one. 0 never moves a connection; not
    /// together with a non-zero `--forward-threads`. Experimental: see `bench/network.md` (#79),
    /// also for the tunables `HAFEN_FORWARD_ENGINE`, `HAFEN_FORWARD_CHUNK_KIB`,
    /// `HAFEN_FORWARD_UP_CHUNK_KIB`, `HAFEN_FORWARD_CHUNKS` and `HAFEN_FORWARD_OFFLOAD_AFTER_KIB`.
    #[arg(
        long,
        value_name = "THREADS",
        env = "HAFEN_FORWARD_OFFLOAD",
        default_value_t = 0
    )]
    forward_offload: usize,

    /// Run the guest uplink's receive processing in kernel threads (threaded NAPI) instead of
    /// as softirq on the vCPU that takes its interrupt: the guest boots with
    /// `hafen.uplink_napi=threaded` and logs to the console log whether it took effect.
    /// Experimental and off by default, an A/B switch for `bench/forward-ab.sh --napi-threaded`
    /// (#79, `bench/network.md`).
    #[arg(long, env = "HAFEN_EXPERIMENTAL_THREADED_NAPI")]
    experimental_threaded_napi: bool,
}

/// Files the VM boots from, and the directories it shares.
#[derive(Debug, Clone)]
struct VmFiles {
    kernel: PathBuf,
    root: GuestRoot,
    console_log: PathBuf,
    /// Where the guest's MAC address is kept.
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "only the macOS VM backend sets a MAC address")
    )]
    mac_file: PathBuf,
    shares: Vec<HostShare>,
    /// The experimental FUSE transport for the shares instead of virtiofs; `None`: virtiofs.
    fuse: Option<hafen_fuse::Profile>,
    /// With `fuse`: verified backing reads through a read-only virtiofs device per share.
    fuse_backing: bool,
    /// Read-ahead window of the virtiofs shares in KiB; 0 keeps the guest kernel's default.
    read_ahead_kb: u32,
    /// Guest memory in MiB; `None`: [`VmConfig`]'s default.
    memory_mib: Option<u64>,
    /// Virtual CPUs; `None`: [`VmConfig`]'s default.
    cpus: Option<u32>,
    /// The prepared data disk image ([`data_disk::prepare`]), attached writable after the root.
    data_disk: Option<PathBuf>,
    /// `hafen.uplink_napi=threaded` on the guest's command line (experimental).
    threaded_napi: bool,
}

/// The directory shared by default: where macOS keeps home directories and projects.
const DEFAULT_SHARE: &str = "/Users";

/// A host directory shared with the guest at the same path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HostShare {
    /// Absolute path as given; also the guest's mount point.
    path: PathBuf,
    read_only: bool,
}

impl HostShare {
    /// Parses `PATH[:ro]`.
    fn parse(spec: &str) -> anyhow::Result<Self> {
        let (path, read_only) = match spec.strip_suffix(":ro") {
            Some(path) => (path, true),
            None => (spec, false),
        };
        // `components()` drops a `.` in the middle, so check the text, too.
        let dotted = path.split('/').any(|part| part == "." || part == "..");
        let path = Path::new(path);
        let clean = !dotted
            && path.components().all(|c| {
                matches!(
                    c,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                )
            });
        if !path.is_absolute() || !clean || path == Path::new("/") {
            bail!("--share {spec}: needs an absolute path below / without `.` or `..`");
        }
        Ok(Self {
            path: path.components().collect(),
            read_only,
        })
    }

    /// The virtiofs tag of the `index`-th share.
    fn tag(index: usize) -> String {
        format!("hafen{index}")
    }

    /// The tag of the `index`-th share's read-only backing device (`validated+backing`).
    fn backing_tag(index: usize) -> String {
        format!("hafenb{index}")
    }
}

impl VmFiles {
    /// Paths from the arguments, defaults under `~/.hafen/vm`.
    fn from_args(args: &Args) -> anyhow::Result<Self> {
        let or_default = |path: &Option<PathBuf>, default: fn() -> Option<PathBuf>| {
            path.clone()
                .or_else(default)
                .context("could not determine the home directory")
        };
        let root = match &args.initramfs {
            Some(initramfs) => GuestRoot::Initramfs(initramfs.clone()),
            None => GuestRoot::Erofs(or_default(&args.rootfs, paths::rootfs_path)?),
        };
        let shares = if args.no_share {
            Vec::new()
        } else if args.shares.is_empty() {
            vec![HostShare::parse(DEFAULT_SHARE)?]
        } else {
            args.shares
                .iter()
                .map(|s| HostShare::parse(s))
                .collect::<anyhow::Result<_>>()?
        };
        let fuse = args
            .experimental_fuse_shares
            .as_deref()
            .map(fuse_profile)
            .transpose()?;
        let fuse_backing = fuse.as_ref().is_some_and(|(_, backing)| *backing);
        let fuse = fuse.map(|(profile, _)| profile);
        let read_ahead_kb = args.share_read_ahead_kb;
        if !read_ahead_kb.is_multiple_of(4) {
            bail!("--share-read-ahead-kb: {read_ahead_kb} is not a multiple of 4");
        }
        Ok(Self {
            kernel: or_default(&args.kernel, paths::kernel_path)?,
            root,
            console_log: or_default(&args.console_log, paths::console_log_path)?,
            mac_file: or_default(&args.mac_file, paths::mac_address_path)?,
            shares,
            // The experimental transport reads through its own server, not Apple's; with a
            // backing, the window keeps enough reads in flight for its concurrent reads.
            read_ahead_kb: match (&fuse, fuse_backing) {
                (None, _) => read_ahead_kb,
                (Some(_), false) => 0,
                (Some(_), true) => BACKED_READ_AHEAD_KB,
            },
            fuse,
            fuse_backing,
            memory_mib: args.memory_mib,
            cpus: args.cpus,
            data_disk: None,
            threaded_napi: args.experimental_threaded_napi,
        })
    }

    /// What to mount in the guest once it answers, and the bridge configuration (unless
    /// `file_events` is off).
    fn guest_setup(&self, file_events: bool) -> vm::GuestSetup {
        use hafen_fs::{BridgeConfig, Mapping, ShareMap};
        use hafen_guest_api::v1::{Share, ShareTransport};

        let transport = if self.fuse.is_some() {
            ShareTransport::HafenFuse
        } else {
            ShareTransport::Virtiofs
        };
        let shares = self
            .shares
            .iter()
            .enumerate()
            .map(|(index, share)| Share {
                tag: HostShare::tag(index),
                mount_point: share.path.display().to_string(),
                read_only: share.read_only,
                transport: transport.into(),
                read_ahead_kb: self.read_ahead_kb,
                backing_tag: if self.fuse_backing {
                    HostShare::backing_tag(index)
                } else {
                    String::new()
                },
            })
            .collect();
        let fuse = self.fuse.clone().map(|profile| vm::FuseSetup {
            profile,
            backing: self.fuse_backing,
            shares: self
                .shares
                .iter()
                .enumerate()
                .map(|(index, share)| vm::FuseShare {
                    tag: HostShare::tag(index),
                    // The server and FSEvents both work with canonical paths.
                    root: std::fs::canonicalize(&share.path).unwrap_or_else(|_| share.path.clone()),
                    read_only: share.read_only,
                })
                .collect(),
        });
        // FSEvents reports canonical paths (`/private/tmp`, not `/tmp`).
        let mappings = self
            .shares
            .iter()
            .map(|share| Mapping {
                host: std::fs::canonicalize(&share.path).unwrap_or_else(|_| share.path.clone()),
                guest: share.path.clone(),
            })
            .collect();
        let bridge = (file_events && !self.shares.is_empty())
            .then(|| BridgeConfig::new(ShareMap::new(mappings, noisy_paths())));
        vm::GuestSetup {
            shares,
            bridge,
            fuse,
        }
    }
}

/// Read-ahead window of virtiofs shares in KiB unless `--share-read-ahead-kb` says otherwise.
/// The guest kernel's default is 128 KiB, and virtiofs requests are not pipelined with it.
/// With 512 KiB the guest keeps several reads in flight to Apple's file server. On the Mac
/// (`bench/fs.md`, #79) this change raised a 1 GiB bind-mount read from 4.83 to 7.21 GB/s, and
/// the read after reopening from 4.31 to 6.68 GB/s. 768 KiB and above were slower again.
const DEFAULT_SHARE_READ_AHEAD_KB: u32 = 512;

/// The server profile for `--experimental-fuse-shares[=PROFILE]`: `lean`, whose 1 s timeouts
/// bound staleness like virtiofs even where no invalidation arrives (paths excluded from
/// `FSEvents`, dropped events, `--no-file-events`), or `validated`, which caches no entries
/// or attributes and keeps file pages across opens only as validated by the host file's data
/// generation (`hafen_fuse::cache`); it relies on neither events nor timeouts. `notified`
/// (10 s, coherent only with complete invalidation) and the write-back cache (never coherent
/// with host changes) stay benchmark-only in `hafen-fuse`.
///
/// `validated+names` keeps the validated cache and a file's own attributes uncached, but
/// caches names and the attributes of directories for 1 s like `lean`
/// (`hafen_fuse::Profile::validated_names`). `+relay` after `lean` or `validated+names` lets
/// the guest's relay answer some lookups from what the host told it within those timeouts
/// (`hafen_fuse::names`).
///
/// A final `+backing` on a `validated` profile adds verified backing reads
/// (`hafen_fuse::backing`): returned as `true`.
fn fuse_profile(name: &str) -> anyhow::Result<(hafen_fuse::Profile, bool)> {
    const NAMES: [&str; 5] = [
        "lean",
        "lean+relay",
        "validated",
        "validated+names",
        "validated+names+relay",
    ];
    let name = if name == "auto" { "lean" } else { name };
    let (base, backing) = match name.strip_suffix("+backing") {
        Some(base) if base.starts_with("validated") => (base, true),
        Some(_) => ("", false),
        None => (name, false),
    };
    match NAMES
        .contains(&base)
        .then(|| hafen_fuse::Profile::named(base))
        .flatten()
    {
        Some(profile) => Ok((profile, backing)),
        None => bail!(
            "--experimental-fuse-shares: unknown profile {name:?} (lean, lean+relay, validated, \
             validated+names, validated+names+relay; the validated ones also with +backing)"
        ),
    }
}

/// Read-ahead window of FUSE shares with verified backing reads, in KiB: sixteen 1 MiB
/// `READ`s in flight, as many as the relay reads concurrently from its backing
/// (`hafen_fuse::backing::WORKERS`). Apple's virtiofs server delivered the most with 12 to 16
/// concurrent reads of 0.5 to 1 MiB in the Mac measurements of #79.
const BACKED_READ_AHEAD_KB: u32 = 16_384;

/// Host paths whose changes are not forwarded: macOS and apps write there all the time, and
/// no container watches them. Excluded at the `FSEvents` level, so they do not even wake the
/// daemon.
fn noisy_paths() -> Vec<PathBuf> {
    let Some(home) = std::env::home_dir() else {
        return Vec::new();
    };
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    vec![home.join("Library"), home.join(".Trash")]
}

#[derive(Debug)]
struct System {
    vm: watch::Receiver<VmStatus>,
    docker_socket: String,
    containerd: Containerd,
    /// Asks `hafen-init` for its state (containerd's supervision, the data disk).
    link: containerd::GuestLink,
    data_disk: data_disk::Attachment,
    /// CPUs and memory (bytes) of the VM; zero without one.
    resources: (u32, u64),
}

impl System {
    /// containerd's version, or why it is unknown; both empty while the VM is not running.
    async fn containerd_version(&self) -> (String, String) {
        if self.vm.borrow().phase != Phase::Running {
            return (String::new(), String::new());
        }
        match tokio::time::timeout(CONTAINERD_INFO_TIMEOUT, self.containerd.version()).await {
            Ok(Ok(version)) => (version.version, String::new()),
            Ok(Err(status)) => (String::new(), status.message().to_owned()),
            Err(_) => (
                String::new(),
                format!("no answer within {CONTAINERD_INFO_TIMEOUT:?}"),
            ),
        }
    }

    /// What `hafen-init` reports, while the VM is running and it answers in time.
    async fn guest_info(&self) -> Option<hafen_guest_api::v1::GetInfoResponse> {
        if self.vm.borrow().phase != Phase::Running {
            return None;
        }
        self.link
            .guest_info(CONTAINERD_INFO_TIMEOUT)
            .await
            .inspect_err(|error| tracing::warn!(%error, "no guest state for GetInfo"))
            .ok()
    }
}

/// The API's view of a VM status: `(vm_running, vm_state, vm_error)`.
fn api_vm_state(status: &VmStatus) -> (bool, VmState, String) {
    let state = match status.phase {
        Phase::Disabled => VmState::Disabled,
        Phase::Starting => VmState::Starting,
        Phase::Running => VmState::Running,
        Phase::Stopping => VmState::Stopping,
        Phase::Stopped => VmState::Stopped,
        Phase::Failed => VmState::Failed,
    };
    (
        status.phase == Phase::Running,
        state,
        status.error.clone().unwrap_or_default(),
    )
}

#[tonic::async_trait]
impl SystemService for System {
    async fn get_info(
        &self,
        _request: Request<GetInfoRequest>,
    ) -> Result<Response<GetInfoResponse>, Status> {
        let ((containerd_version, containerd_error), guest) =
            tokio::join!(self.containerd_version(), self.guest_info());
        let (vm_running, vm_state, vm_error) = api_vm_state(&self.vm.borrow());
        let image = match &self.data_disk {
            data_disk::Attachment::Disabled => None,
            data_disk::Attachment::Attached(path) | data_disk::Attachment::Failed { path, .. } => {
                data_disk::usage(path)
            }
        };
        Ok(Response::new(GetInfoResponse {
            version: hafen_core::VERSION.to_owned(),
            docker_socket: self.docker_socket.clone(),
            vm_running,
            vm_state: vm_state.into(),
            vm_error,
            containerd_version,
            containerd_error,
            data_disk: Some(data_disk::api_status(
                &self.data_disk,
                guest.as_ref().and_then(|g| g.data_disk.as_ref()),
                image,
            )),
            containerd: guest
                .as_ref()
                .and_then(|g| g.containerd.as_ref())
                .map(containerd::api_service),
            vm_cpus: self.resources.0,
            vm_memory_bytes: self.resources.1,
        }))
    }
}

/// Events streamed per gRPC subscriber before it misses some.
const EVENT_STREAM_BUFFER: usize = 16;

/// `hafen.v1.EventService`: the daemon's event bus.
#[derive(Debug)]
struct Events {
    bus: EventBus,
    stopped: watch::Receiver<bool>,
}

/// An event as `hafen.v1` sends it.
fn api_event(event: hafen_core::events::Event) -> hafen_api::v1::Event {
    hafen_api::v1::Event {
        r#type: event.kind.as_str().to_owned(),
        action: event.action,
        actor_id: event.actor_id,
        attributes: event.attributes.into_iter().collect(),
        scope: event.scope.to_owned(),
        time_unix_nano: event.time_nano,
    }
}

/// The window of a subscription; zero means unset.
fn event_window(request: &SubscribeEventsRequest) -> Result<Window, Status> {
    let set = |nanos: i64| (nanos != 0).then_some(nanos);
    let window = Window {
        since: set(request.since_unix_nano),
        until: set(request.until_unix_nano),
    };
    if let (Some(since), Some(until)) = (window.since, window.until)
        && since > until
    {
        return Err(Status::invalid_argument(
            "since_unix_nano cannot be after until_unix_nano",
        ));
    }
    Ok(window)
}

#[tonic::async_trait]
impl EventService for Events {
    type SubscribeStream = ReceiverStream<Result<hafen_api::v1::Event, Status>>;

    async fn subscribe(
        &self,
        request: Request<SubscribeEventsRequest>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        let request = request.into_inner();
        let window = event_window(&request)?;
        let mut filter = EventFilter::default();
        for entry in request.filters {
            filter.add(entry.key, entry.value);
        }
        let (replay, mut subscription) = self.bus.subscribe(filter, window);
        let (sender, receiver) = mpsc::channel(EVENT_STREAM_BUFFER);
        let stopped = when_stopped(self.stopped.clone());
        tokio::spawn(async move {
            tokio::pin!(stopped);
            for event in replay {
                if sender.send(Ok(api_event(event))).await.is_err() {
                    return;
                }
            }
            loop {
                let event = tokio::select! {
                    event = subscription.next() => event,
                    () = sender.closed() => None,
                    () = &mut stopped => None,
                };
                let Some(event) = event else { return };
                if sender.send(Ok(api_event(event))).await.is_err() {
                    return;
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(receiver)))
    }
}

/// The daemon as the Docker API sees it.
#[derive(Debug)]
struct Docker {
    vm: watch::Receiver<VmStatus>,
    /// CPUs and memory (bytes) of the VM; zero without one.
    resources: (u32, u64),
}

impl DockerEngine for Docker {
    fn system(&self) -> SystemState {
        let status = self.vm.borrow();
        SystemState {
            vm_state: status.phase.to_string(),
            vm_error: status.error.clone(),
            kernel_version: status.kernel_release.clone(),
            cpus: self.resources.0,
            memory_bytes: self.resources.1,
        }
    }
}

/// Environment variable of the macOS allocator that makes it return freed pages to the system
/// right away instead of keeping them dirty for reuse.
const MALLOC_SPACE_EFFICIENT: &str = "MallocSpaceEfficient";

fn main() -> anyhow::Result<()> {
    let reexec_error = use_space_efficient_malloc();
    // One thread is enough while the daemon only coordinates. Target: ≤ 15 MB RAM when idle.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the tokio runtime")?
        .block_on(run(reexec_error))
}

/// Starts `hafend` again (same process, same arguments) with [`MALLOC_SPACE_EFFICIENT`] set,
/// unless it is set already; the allocator only reads it at process start.
///
/// Creating a Virtualization.framework VM allocates and frees a few MB inside the framework (it
/// reads the disk image to probe its format, among others). The default allocator keeps those
/// pages dirty, so they stay in the daemon's footprint (about 10 MB idle instead of 3.5 MB, see
/// `bench/memory.md`). The daemon allocates little after the boot, so the slower reuse costs
/// nothing measurable. `MallocSpaceEfficient=0` turns it off.
///
/// Returns only if `exec` failed (or was not needed), with the error to log.
fn use_space_efficient_malloc() -> Option<std::io::Error> {
    use std::os::unix::process::CommandExt as _;

    if !cfg!(target_os = "macos") || std::env::var_os(MALLOC_SPACE_EFFICIENT).is_some() {
        return None;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => return Some(error),
    };
    let mut args = std::env::args_os();
    let mut command = std::process::Command::new(exe);
    if let Some(arg0) = args.next() {
        command.arg0(arg0);
    }
    Some(command.args(args).env(MALLOC_SPACE_EFFICIENT, "1").exec())
}

/// Starts the VM supervisor; the VM is linked to `guest_link` while it runs.
fn spawn_vm(
    files: VmFiles,
    args: &Args,
    vm_status: watch::Sender<VmStatus>,
    guest_link: containerd::GuestLink,
) -> vm::Supervisor {
    let timeouts = vm::Timeouts {
        boot: BOOT_TIMEOUT,
        stop: Duration::from_secs(args.stop_timeout),
    };
    let setup = files.guest_setup(!args.no_file_events);
    vm::spawn(
        move || create_vm(&files),
        vm_status,
        guest_link,
        timeouts,
        setup,
    )
}

/// CPUs and memory bytes of the VM, for `docker info`; zero without one.
fn vm_resources(vm_files: Option<&VmFiles>) -> (u32, u64) {
    vm_files.map_or((0, 0), |files| {
        let config = vm_config(files);
        (config.cpus, config.memory_bytes())
    })
}

/// How published TCP ports on the Mac copy their connections (`--forward-threads`,
/// `--forward-offload`).
fn tcp_copy(args: &Args) -> anyhow::Result<forward::TcpCopy> {
    match (args.forward_threads, args.forward_offload) {
        (threads, 0) => Ok(forward::TcpCopy::from_threads(threads)),
        (0, threads) => match forward::TcpCopy::offload(threads) {
            // Experimental tunables for measurements, read from the environment only.
            forward::TcpCopy::Offload(offload) => Ok(forward::TcpCopy::Offload(
                offload
                    .tuned(|name| std::env::var(name).ok())
                    .map_err(anyhow::Error::msg)?,
            )),
            other => Ok(other),
        },
        _ => anyhow::bail!("use either --forward-threads or --forward-offload, not both"),
    }
}

/// Container networking through the guest, with host routes when `--route-helper` asks for them.
fn guest_network(
    args: &Args,
    link: containerd::GuestLink,
) -> anyhow::Result<network::GuestNetwork> {
    let network = network::GuestNetwork::new(link).with_tcp_copy(tcp_copy(args)?);
    if !args.route_helper {
        return Ok(network);
    }
    #[cfg(target_os = "macos")]
    {
        tracing::info!(
            service = hafen_helper::SERVICE_NAME,
            "routing container networks through the route helper"
        );
        Ok(network.with_routes(routes::HostRoutes::xpc()?))
    }
    #[cfg(not(target_os = "macos"))]
    {
        anyhow::bail!("--route-helper needs macOS")
    }
}

/// The directories bind mounts may use: the VM's shares, at the same path in the guest.
fn shared_dirs(vm_files: Option<&VmFiles>) -> Vec<SharedDir> {
    vm_files
        .into_iter()
        .flat_map(|files| &files.shares)
        .map(|share| SharedDir {
            path: share.path.clone(),
            read_only: share.read_only,
        })
        .collect()
}

#[expect(
    clippy::too_many_lines,
    reason = "the daemon's start-up and shutdown sequence, in order"
)]
async fn run(reexec_error: Option<std::io::Error>) -> anyhow::Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_new(&args.log).context("invalid log filter")?)
        .init();
    if let Some(error) = reexec_error {
        tracing::warn!(%error, "could not restart with {MALLOC_SPACE_EFFICIENT}=1; idle memory is higher");
    }

    let host = Host::detect();
    host.check_supported()
        .context("this system is not supported")?;

    let home = || anyhow::anyhow!("could not determine the home directory");
    let socket = args
        .socket
        .clone()
        .or_else(paths::socket_path)
        .ok_or_else(home)?;
    let docker_socket = args
        .docker_socket
        .clone()
        .or_else(paths::docker_socket_path)
        .ok_or_else(home)?;
    let (vm_files, data_attachment) = vm_files(&args)?;
    let resources = vm_resources(vm_files.as_ref());
    let (vm_status, vm_status_rx) = watch::channel(VmStatus::disabled());
    // One containerd connection for the whole daemon; it dials through the VM while it runs.
    let guest_link = containerd::GuestLink::default();
    let containerd = containerd::connect(guest_link.clone());
    let events = EventBus::new();
    // Loaded before the sockets are bound, so a broken database leaves nothing behind.
    let docker = open_docker_api(
        &args,
        host.clone(),
        Docker {
            vm: vm_status_rx.clone(),
            resources,
        },
        ContainerdRuntime::new(containerd.clone(), guest_link.clone()),
        guest_network(&args, guest_link.clone())?,
        events.clone(),
    )?;
    let docker = Arc::new(
        docker
            .with_images(registry::RegistryGate::new(
                ContainerdImages::new(containerd.clone(), args.insecure_registries.clone())
                    .with_registry(guest_link.clone()),
                network::GuestNetwork::new(guest_link.clone()),
            ))
            .with_shares(shared_dirs(vm_files.as_ref()))
            .with_builder(containerd::buildkit(guest_link.clone())),
    );
    let info_link = guest_link.clone();
    let (listener, _grpc_path) = socket::bind(&socket).await?;
    let (docker_listener, _docker_path) = socket::bind(&docker_socket).await?;
    tracing::info!(
        version = hafen_core::VERSION,
        ?host,
        socket = %socket.display(),
        docker_socket = %docker_socket.display(),
        "hafend started"
    );
    start_guest_services(&docker, &vm_status_rx, guest_link.clone());

    let supervisor = vm_files.map(|files| spawn_vm(files, &args, vm_status, guest_link));

    // The APIs keep answering while the VM shuts down, so clients see `stopping`.
    let (stopped, stopped_rx) = watch::channel(false);
    let shutdown = async move {
        shutdown_signal().await;
        tracing::info!("shutting down");
        if let Some(supervisor) = supervisor {
            supervisor.shutdown().await;
        }
        stopped.send_replace(true);
    };
    // Also stops once `shutdown` is dropped, e.g. because the gRPC server failed.
    let docker_server = tokio::spawn(hafen_api_docker::server::serve(
        docker_listener,
        Arc::clone(&docker),
        when_stopped(stopped_rx.clone()),
    ));
    let grpc = tonic::transport::Server::builder()
        .add_service(SystemServiceServer::new(System {
            vm: vm_status_rx,
            docker_socket: std::path::absolute(&docker_socket)
                .ok()
                .and_then(|path| path.into_os_string().into_string().ok())
                .unwrap_or_default(),
            containerd,
            link: info_link,
            data_disk: data_attachment,
            resources,
        }))
        .add_service(EventServiceServer::new(Events {
            bus: events,
            stopped: stopped_rx.clone(),
        }))
        .add_service(ContainerServiceServer::new(containers::Containers {
            api: Arc::clone(&docker),
        }))
        .serve_with_incoming_shutdown(UnixListenerStream::new(listener), shutdown);
    // Tonic drains open streams indefinitely. A blocked reader must not keep hafend
    // alive after the VM has stopped. The VM's own shutdown has a separate deadline.
    let result = tokio::select! {
        result = grpc => result.context("gRPC server failed"),
        () = async {
            when_stopped(stopped_rx).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        } => {
            tracing::warn!("closing remaining gRPC connections after shutdown");
            Ok(())
        }
    };
    if let Err(error) = docker_server.await {
        tracing::error!(%error, "Docker API server failed");
    }

    tracing::info!("hafend stopped");
    result
}

async fn when_stopped(mut stopped: watch::Receiver<bool>) {
    // An error means the sender is gone: shutdown ended without finishing.
    let _ = stopped.wait_for(|stopped| *stopped).await;
}

/// The VM's files (none with `--no-vm`) with the data disk attached, and how it is attached.
fn vm_files(args: &Args) -> anyhow::Result<(Option<VmFiles>, data_disk::Attachment)> {
    if args.no_vm {
        return Ok((None, data_disk::Attachment::Disabled));
    }
    let mut files = VmFiles::from_args(args)?;
    // Reject invalid resource requests before preparing the data disk. On a host without
    // virtualization, keep the supervisor so it can report the boot failure through GetInfo.
    #[cfg(target_os = "macos")]
    {
        use hafen_vmm::Hypervisor as _;
        match hafen_vmm::vz::VzHypervisor::new() {
            Ok(host) => check_vm_config(&files, &host.limits())?,
            Err(hafen_vmm::VmmError::Unsupported(_)) => {
                return Ok((Some(files), data_disk::Attachment::Disabled));
            }
            Err(error) => return Err(error.into()),
        }
    }
    let attachment = attach_data_disk(args, &mut files)?;
    Ok((Some(files), attachment))
}

/// Checks the VM configuration of `files` against the hypervisor's `limits` (CPUs, memory).
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "only the macOS VM backend has limits")
)]
fn check_vm_config(files: &VmFiles, limits: &hafen_vmm::Limits) -> anyhow::Result<()> {
    vm_config(files)
        .validate(limits)
        .context("the VM configuration is not supported (--cpus, --memory-mib)")
}

/// Prepares the data disk ([`data_disk::prepare`]) and adds it to `files`. A disk that cannot
/// be used is reported, and the VM runs without one; never reformatted.
fn attach_data_disk(args: &Args, files: &mut VmFiles) -> anyhow::Result<data_disk::Attachment> {
    if args.no_data_disk {
        return Ok(data_disk::Attachment::Disabled);
    }
    let home = || anyhow::anyhow!("could not determine the home directory");
    let path = args
        .data_disk
        .clone()
        .or_else(paths::data_disk_path)
        .ok_or_else(home)?;
    let template = args
        .data_template
        .clone()
        .or_else(paths::data_template_path)
        .ok_or_else(home)?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    Ok(match data_disk::prepare(&path, &template, args.data_size) {
        Ok(()) => {
            files.data_disk = Some(path.clone());
            data_disk::Attachment::Attached(path)
        }
        Err(error) => {
            let error = error.to_string();
            tracing::error!(%error, "no data disk: container data lives in memory");
            data_disk::Attachment::Failed { path, error }
        }
    })
}

/// The Docker API on the state database: opens it and loads the stored containers, whose
/// directories (logs) are in `--containers-dir`.
fn open_docker_api<R, N>(
    args: &Args,
    host: Host,
    engine: Docker,
    runtime: R,
    driver: N,
    events: EventBus,
) -> anyhow::Result<DockerApi<Docker, R, NoImageStore, N>>
where
    R: hafen_api_docker::ContainerRuntime,
    N: hafen_api_docker::networks::driver::NetworkDriver,
{
    let home = || anyhow::anyhow!("could not determine the home directory");
    let containers_dir = args
        .containers_dir
        .clone()
        .or_else(paths::containers_dir)
        .ok_or_else(home)?;
    let path = args
        .state
        .clone()
        .or_else(paths::state_db_path)
        .ok_or_else(home)?;
    let store = Store::open(&path)
        .with_context(|| format!("cannot open the state database {}", path.display()))?;
    tracing::info!(path = %path.display(), "state database open");
    let engine_id = engine_id(&path)?;
    DockerApi::with_state(
        host,
        engine,
        runtime,
        driver,
        containers_dir,
        Stores::database(Arc::new(store)),
        events,
    )
    .map(|api| api.with_engine_id(engine_id))
    .map_err(|error| anyhow::anyhow!("cannot load the containers and networks: {error}"))
}

/// The engine's ID (`docker info`), kept next to the state database `db` (`<db>.engine-id`)
/// as Moby keeps its `engine-id` file: read, or made once and written.
fn engine_id(db: &std::path::Path) -> anyhow::Result<String> {
    let mut name = db.file_name().unwrap_or_default().to_os_string();
    name.push(".engine-id");
    let path = db.with_file_name(name);
    match std::fs::read_to_string(&path) {
        Ok(id) if !id.trim().is_empty() => return Ok(id.trim().to_owned()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("cannot read {}", path.display()));
        }
    }
    let id =
        hafen_api_docker::containers::names::random_uuid().context("cannot make an engine ID")?;
    std::fs::write(&path, format!("{id}\n"))
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(id)
}

/// Start the tasks that need a running guest and the same API as the Mac listener.
fn start_guest_services<E, R, I, N>(
    api: &Arc<DockerApi<E, R, I, N>>,
    status: &watch::Receiver<VmStatus>,
    relay: containerd::GuestLink,
) where
    E: DockerEngine,
    R: hafen_api_docker::ContainerRuntime,
    I: hafen_api_docker::ImageStore,
    N: hafen_api_docker::networks::driver::NetworkDriver,
{
    tokio::spawn(reconcile_on_boot(Arc::clone(api), status.clone()));
    let mut status = status.clone();
    let api = Arc::clone(api);
    tokio::spawn(async move {
        if status
            .wait_for(|s| s.phase == Phase::Running)
            .await
            .is_err()
        {
            return;
        }
        while status.borrow().phase == Phase::Running {
            match relay.accept_docker().await {
                Ok(stream) => hafen_api_docker::server::spawn_connection(stream, Arc::clone(&api)),
                // PID 1 drops the spare if it cannot start a relay (e.g. at capacity).
                // Replace that stream so the next client can still connect.
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {}
                Err(error) => {
                    if status.borrow().phase == Phase::Running {
                        tracing::warn!(%error, "guest Docker socket relay unavailable");
                    }
                    break;
                }
            }
        }
    });
}

/// How often reconciling is tried after the VM came up (containerd may start a moment later).
const RECONCILE_ATTEMPTS: u32 = 10;

/// Reconciles the stored containers with containerd each time the VM is up.
async fn reconcile_on_boot<E, R, I, N>(
    api: Arc<DockerApi<E, R, I, N>>,
    mut vm: watch::Receiver<VmStatus>,
) where
    E: DockerEngine,
    R: hafen_api_docker::ContainerRuntime,
    I: hafen_api_docker::ImageStore,
    N: hafen_api_docker::networks::driver::NetworkDriver,
{
    loop {
        if vm.wait_for(|s| s.phase == Phase::Running).await.is_err() {
            return;
        }
        for attempt in 1..=RECONCILE_ATTEMPTS {
            match api.reconcile().await {
                Ok(report) => {
                    tracing::info!(
                        missing = report.missing.len(),
                        unknown = report.unknown.len(),
                        tasks_deleted = report.tasks_deleted.len(),
                        stray_tasks = report.stray_tasks.len(),
                        "containers reconciled with containerd"
                    );
                    let started = api.start_at_boot().await;
                    if !started.is_empty() {
                        tracing::info!(containers = ?started, "started by their restart policy");
                    }
                    break;
                }
                Err(error) if attempt < RECONCILE_ATTEMPTS => {
                    tracing::debug!(%error, attempt, "cannot reconcile yet");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(error) => {
                    tracing::warn!(%error, "could not reconcile the containers with containerd");
                }
            }
            if vm.borrow().phase != Phase::Running {
                break;
            }
        }
        if vm.wait_for(|s| s.phase != Phase::Running).await.is_err() {
            return;
        }
    }
}

/// The VM's configuration: the default resources, booting `files`, with a NAT network device
/// (the guest's uplink: `hafen-init` configures it by DHCP).
fn vm_config(files: &VmFiles) -> VmConfig {
    let mut boot = BootConfig::new(&files.kernel);
    // Among others, a kernel panic ends the VM at once (reported as an unexpected stop).
    boot.cmdline = KernelCmdline::guest_defaults();
    // With the experimental FUSE transport, the shares need no virtiofs devices, except the
    // read-only backing devices of `validated+backing`.
    let shares = if files.fuse.is_none() {
        files
            .shares
            .iter()
            .enumerate()
            .map(|(index, share)| SharedDirectory {
                tag: HostShare::tag(index),
                path: share.path.clone(),
                read_only: share.read_only,
            })
            .collect()
    } else if files.fuse_backing {
        files
            .shares
            .iter()
            .enumerate()
            .map(|(index, share)| SharedDirectory {
                tag: HostShare::backing_tag(index),
                path: share.path.clone(),
                read_only: true,
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut config = VmConfig {
        console: ConsoleOutput::File(files.console_log.clone()),
        shares,
        // The stored MAC address is set in `create_vm`.
        network: Network::Nat { mac: None },
        ..VmConfig::new(boot)
    };
    if let Some(memory_mib) = files.memory_mib {
        config.memory_mib = memory_mib;
    }
    if let Some(cpus) = files.cpus {
        config.cpus = cpus;
    }
    if files.threaded_napi
        && let Err(error) = config.boot.cmdline.push("hafen.uplink_napi", "threaded")
    {
        tracing::error!(%error, "cannot ask the guest for threaded NAPI");
    }
    // The erofs image as `/dev/vda` (plus `root=`), or the initramfs.
    files.root.apply(&mut config);
    // The data disk after the root, named for hafen-init on the command line.
    if let Some(path) = &files.data_disk {
        if let Some(device) = data_disk::guest_device(config.disks.len()) {
            config.disks.push(DiskConfig {
                path: path.clone(),
                read_only: false,
            });
            if let Err(error) = config.boot.cmdline.push("hafen.data", &device) {
                tracing::error!(%error, "cannot name the data disk on the command line");
            }
        } else {
            tracing::error!("too many disks; the data disk is not attached");
        }
    }
    config
}

/// Creates the guest VM. Blocking.
#[cfg(target_os = "macos")]
fn create_vm(files: &VmFiles) -> anyhow::Result<hafen_vmm::vz::VzVm> {
    use std::os::unix::fs::DirBuilderExt as _;

    use hafen_vmm::Hypervisor as _;
    use hafen_vmm::vz::VzHypervisor;

    if let Some(dir) = files
        .console_log
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    // One boot per file: the backend appends.
    std::fs::File::create(&files.console_log)
        .with_context(|| format!("could not create {}", files.console_log.display()))?;

    let mut config = vm_config(files);
    let mac = mac::load_or_create(&files.mac_file)?;
    if let Network::Nat { mac: slot } = &mut config.network {
        *slot = Some(mac);
    }
    tracing::info!(
        kernel = %files.kernel.display(),
        root = files.root.kind(),
        root_path = %files.root.path().display(),
        console = %files.console_log.display(),
        cpus = config.cpus,
        memory_mib = config.memory_mib,
        %mac,
        shares = ?files.shares.iter().map(|s| s.path.display()).collect::<Vec<_>>(),
        "creating the VM"
    );
    Ok(VzHypervisor::new()?.create_vm(&config)?)
}

#[cfg(not(target_os = "macos"))]
fn create_vm(_files: &VmFiles) -> anyhow::Result<NoVm> {
    bail!("hafend can only run the guest VM on macOS")
}

/// Stand-in VM type where no hypervisor backend exists; never constructed.
#[cfg(not(target_os = "macos"))]
enum NoVm {}

#[cfg(not(target_os = "macos"))]
impl containerd::VsockConnect for NoVm {
    fn connect_port(&self, _: u32) -> Result<hafen_vmm::VsockStream, hafen_vmm::VmmError> {
        match *self {}
    }
}

#[cfg(not(target_os = "macos"))]
impl vm::GuestVm for NoVm {
    fn start(&self) -> Result<(), hafen_vmm::VmmError> {
        match *self {}
    }
    fn kill(&self) -> Result<(), hafen_vmm::VmmError> {
        match *self {}
    }
    fn wait_for_stop(&self) -> Result<hafen_vmm::StopReason, hafen_vmm::VmmError> {
        match *self {}
    }
    fn wait_for_guest(&self, _: Duration) -> anyhow::Result<vm::GuestInfo> {
        match *self {}
    }
    fn request_shutdown(&self, _: Duration) -> anyhow::Result<()> {
        match *self {}
    }
    fn control(&self) -> anyhow::Result<Box<dyn vm::GuestControl>> {
        match *self {}
    }
}

async fn shutdown_signal() {
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "could not install SIGTERM handler");
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = term.recv() => {},
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_engine_id_is_kept_next_to_the_state_database() {
        let dir = std::env::temp_dir().join(format!("hafend-engine-id-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("state.db");
        let first = super::engine_id(&db).unwrap();
        assert_eq!(first.len(), 36);
        assert_eq!(super::engine_id(&db).unwrap(), first, "kept");
        assert_eq!(
            std::fs::read_to_string(dir.join("state.db.engine-id")).unwrap(),
            format!("{first}\n")
        );
        let other = super::engine_id(&dir.join("other.db")).unwrap();
        assert_ne!(other, first, "one per database");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    use super::*;

    fn files(args: &[&str]) -> anyhow::Result<VmFiles> {
        let args = Args::try_parse_from(std::iter::once("hafend").chain(args.iter().copied()))?;
        VmFiles::from_args(&args)
    }

    #[test]
    fn boots_the_rootfs_by_default() {
        let Some(default) = paths::rootfs_path() else {
            return; // no home directory
        };
        let defaults = files(&[]).expect("valid arguments");
        assert_eq!(defaults.root, GuestRoot::Erofs(default));
        let explicit = files(&["--rootfs", "/vm/root.erofs"]).expect("valid arguments");
        assert_eq!(explicit.root, GuestRoot::Erofs("/vm/root.erofs".into()));
    }

    #[test]
    fn initramfs_replaces_the_rootfs() {
        let files = files(&["--kernel", "/vm/Image", "--initramfs", "/vm/initramfs.cpio"])
            .expect("valid arguments");
        assert_eq!(
            files.root,
            GuestRoot::Initramfs("/vm/initramfs.cpio".into())
        );
        assert_eq!(files.kernel, PathBuf::from("/vm/Image"));
    }

    #[test]
    fn shares_users_by_default() {
        let defaults = files(&["--kernel", "/vm/Image"]).expect("valid arguments");
        assert_eq!(
            defaults.shares,
            [HostShare {
                path: "/Users".into(),
                read_only: false
            }]
        );
        let setup = defaults.guest_setup(true);
        assert_eq!(setup.shares[0].tag, "hafen0");
        assert_eq!(setup.shares[0].mount_point, "/Users");
        assert!(setup.bridge.is_some());
        assert!(defaults.guest_setup(false).bridge.is_none());

        let none = files(&["--kernel", "/vm/Image", "--no-share"]).expect("valid arguments");
        assert_eq!(none.shares, []);
        let setup = none.guest_setup(true);
        assert!(setup.shares.is_empty() && setup.bridge.is_none());
        assert!(files(&["--no-share", "--share", "/Users"]).is_err());
    }

    #[test]
    fn vm_memory_is_1_gib_unless_told_otherwise() {
        let plain = files(&["--kernel", "/vm/Image"]).expect("valid arguments");
        assert_eq!(plain.memory_mib, None);
        let default = VmConfig::new(BootConfig::new("/vm/Image"));
        assert_eq!(vm_config(&plain).memory_mib, default.memory_mib);
        assert_eq!(vm_config(&plain).memory_mib, 1024);
        assert_eq!(vm_resources(Some(&plain)), (default.cpus, 1024 << 20));
        assert_eq!(vm_resources(None), (0, 0), "--no-vm");

        let more = files(&["--kernel", "/vm/Image", "--memory-mib", "2048"]).expect("valid");
        assert_eq!(vm_config(&more).memory_mib, 2048);
        assert_eq!(
            vm_config(&more).cpus,
            default.cpus,
            "only the memory changes"
        );
        assert_eq!(vm_resources(Some(&more)), (default.cpus, 2048 << 20));

        for bad in ["0", "-1", "1.5", "lots"] {
            assert!(
                files(&["--kernel", "/vm/Image", "--memory-mib", bad]).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn vm_cpus_are_2_unless_told_otherwise() {
        let plain = files(&["--kernel", "/vm/Image"]).expect("valid arguments");
        assert_eq!(plain.cpus, None);
        assert_eq!(vm_config(&plain).cpus, 2);

        let more = files(&["--kernel", "/vm/Image", "--cpus", "4"]).expect("valid");
        assert_eq!(vm_config(&more).cpus, 4);
        assert_eq!(vm_config(&more).memory_mib, 1024, "only the CPUs change");
        assert_eq!(vm_resources(Some(&more)), (4, 1024 << 20), "reported");

        for bad in ["0", "-1", "1.5", "many"] {
            assert!(
                files(&["--kernel", "/vm/Image", "--cpus", bad]).is_err(),
                "{bad}"
            );
        }
        assert!(
            files(&["--no-vm", "--cpus", "4"]).is_err(),
            "no VM, no CPUs"
        );
    }

    #[test]
    fn vm_cpus_are_checked_against_the_hypervisor_limits() {
        let limits = hafen_vmm::Limits {
            min_cpus: 1,
            max_cpus: 8,
            min_memory_mib: 128,
            max_memory_mib: 4096,
        };
        for ok in ["1", "4", "8"] {
            let files = files(&["--kernel", "/vm/Image", "--cpus", ok]).expect("valid");
            check_vm_config(&files, &limits).expect("within the limits");
        }
        let files = files(&["--kernel", "/vm/Image", "--cpus", "9"]).expect("parses");
        let error = check_vm_config(&files, &limits).expect_err("too many");
        assert!(format!("{error:#}").contains("CPUs requested"), "{error:#}");
    }

    #[test]
    fn vm_memory_is_checked_against_the_hypervisor_limits() {
        let limits = hafen_vmm::Limits {
            min_cpus: 1,
            max_cpus: 8,
            min_memory_mib: 128,
            max_memory_mib: 4096,
        };
        for ok in [None, Some("128"), Some("2048"), Some("4096")] {
            let mut args = vec!["--kernel", "/vm/Image"];
            args.extend(ok.iter().flat_map(|mib| ["--memory-mib", mib]));
            let files = files(&args).expect("valid arguments");
            check_vm_config(&files, &limits).expect("within the limits");
        }
        for too_much in ["64", "4097", "65536"] {
            let files =
                files(&["--kernel", "/vm/Image", "--memory-mib", too_much]).expect("parses");
            let error = check_vm_config(&files, &limits).expect_err(too_much);
            assert!(
                format!("{error:#}").contains("MiB of memory requested"),
                "{error:#}"
            );
        }
    }

    #[test]
    fn virtiofs_shares_read_ahead_512_kib_unless_told_otherwise() {
        let window = |args: &[&str]| -> anyhow::Result<Vec<u32>> {
            let mut all = vec![
                "--kernel",
                "/vm/Image",
                "--share",
                "/Users",
                "--share",
                "/tmp:ro",
            ];
            all.extend_from_slice(args);
            let setup = files(&all)?.guest_setup(true);
            Ok(setup.shares.iter().map(|s| s.read_ahead_kb).collect())
        };
        assert_eq!(window(&[]).expect("default"), [512, 512]);
        assert_eq!(
            window(&["--share-read-ahead-kb", "0"]).expect("opt-out"),
            [0, 0],
            "0 keeps the kernel's window"
        );
        assert_eq!(
            window(&["--share-read-ahead-kb", "1024"]).expect("explicit"),
            [1024, 1024]
        );
        for bad in ["130", "16388", "-4", "x"] {
            assert!(window(&["--share-read-ahead-kb", bad]).is_err(), "{bad}");
        }
        // The experimental transport is not Apple's server; the guest refuses a window there.
        assert_eq!(
            window(&["--experimental-fuse-shares"]).expect("fuse"),
            [0, 0]
        );
    }

    /// The profiles of #43: cached names, and names answered by the guest's relay.
    #[test]
    fn the_fuse_profiles_with_cached_names_are_parsed_strictly() {
        let profile = |name: &str| {
            let arg = format!("--experimental-fuse-shares={name}");
            let files = files(&["--kernel", "/vm/Image", &arg]).expect("valid arguments");
            (files.fuse.clone().expect("a profile"), files.fuse_backing)
        };
        let (lean_relay, backing) = profile("lean+relay");
        assert!(lean_relay.relay_names && !lean_relay.validated_cache && !backing);
        assert_eq!(
            hafen_fuse::Profile {
                relay_names: false,
                ..lean_relay
            },
            hafen_fuse::Profile::lean()
        );
        assert_eq!(
            profile("validated+names"),
            (hafen_fuse::Profile::validated_names(), false)
        );
        let (names, backing) = profile("validated+names+relay+backing");
        assert!(names.relay_names && names.validated_cache && backing);
        assert_eq!(names.attr_timeout, Duration::ZERO, "a file's attributes");
        assert_eq!(names.entry_timeout, Duration::from_secs(1));
        assert!(profile("validated+names+backing").1);
        for bad in [
            &["--experimental-fuse-shares=validated+relay"][..],
            &["--experimental-fuse-shares=lean+names"],
            &["--experimental-fuse-shares=lean+relay+backing"],
            &["--experimental-fuse-shares=validated+relay+names"],
            &["--experimental-fuse-shares=validated+backing+names"],
            &["--experimental-fuse-shares=validated+names+names"],
            &["--experimental-fuse-shares=lean+relay+writeback"],
            &["--experimental-fuse-shares=notified+relay"],
        ] {
            let args: Vec<&str> = ["--kernel", "/vm/Image"]
                .iter()
                .chain(bad)
                .copied()
                .collect();
            assert!(files(&args).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_fuse_transport_is_experimental_and_off_by_default() {
        let plain = files(&["--kernel", "/vm/Image"]).expect("valid arguments");
        assert!(plain.fuse.is_none());
        assert_eq!(vm_config(&plain).shares.len(), 1, "virtiofs device");

        let fuse = files(&["--kernel", "/vm/Image", "--experimental-fuse-shares"])
            .expect("valid arguments");
        assert_eq!(fuse.fuse, Some(hafen_fuse::Profile::lean()));
        assert!(vm_config(&fuse).shares.is_empty(), "no virtiofs device");
        let setup = fuse.guest_setup(true);
        assert_eq!(
            setup.shares[0].transport,
            i32::from(hafen_guest_api::v1::ShareTransport::HafenFuse)
        );
        let fuse_setup = setup.fuse.expect("fuse setup");
        assert_eq!(fuse_setup.shares[0].tag, "hafen0");

        let lean = files(&[
            "--kernel",
            "/vm/Image",
            "--no-file-events",
            "--experimental-fuse-shares",
        ])
        .expect("valid arguments");
        assert_eq!(lean.fuse, Some(hafen_fuse::Profile::lean()));
        assert!(
            !hafen_fuse::Profile::lean().validated_cache,
            "lean keeps nothing"
        );

        let validated = files(&[
            "--kernel",
            "/vm/Image",
            "--experimental-fuse-shares=validated",
        ])
        .expect("valid arguments");
        assert_eq!(validated.fuse, Some(hafen_fuse::Profile::validated()));
        assert!(!validated.fuse_backing);
        assert!(
            vm_config(&validated).shares.is_empty(),
            "no virtiofs device"
        );
        assert_eq!(validated.guest_setup(true).shares[0].backing_tag, "");

        let backed = files(&[
            "--kernel",
            "/vm/Image",
            "--share",
            "/Users",
            "--share",
            "/tmp/x",
            "--experimental-fuse-shares=validated+backing",
        ])
        .expect("valid arguments");
        assert_eq!(backed.fuse, Some(hafen_fuse::Profile::validated()));
        let devices = vm_config(&backed).shares;
        assert_eq!(
            devices
                .iter()
                .map(|d| (d.tag.as_str(), d.path.as_path(), d.read_only))
                .collect::<Vec<_>>(),
            [
                ("hafenb0", Path::new("/Users"), true),
                ("hafenb1", Path::new("/tmp/x"), true)
            ],
            "read-only backing devices only"
        );
        let setup = backed.guest_setup(true);
        assert_eq!(
            setup
                .shares
                .iter()
                .map(|s| (s.tag.as_str(), s.backing_tag.as_str(), s.read_ahead_kb))
                .collect::<Vec<_>>(),
            [("hafen0", "hafenb0", 16_384), ("hafen1", "hafenb1", 16_384)]
        );
        assert!(setup.fuse.expect("fuse").backing);

        for bad in [
            &["--experimental-fuse-shares=validated+writeback"][..],
            &["--experimental-fuse-shares=notified"],
            &["--experimental-fuse-shares=lean+writeback"],
            &["--experimental-fuse-shares=lean+backing"],
            &["--experimental-fuse-shares=backing"],
            &["--experimental-fuse-shares=apple"],
            &["--no-share", "--experimental-fuse-shares"],
        ] {
            let args: Vec<&str> = ["--kernel", "/vm/Image"]
                .iter()
                .chain(bad)
                .copied()
                .collect();
            assert!(files(&args).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_share_options() {
        let files = files(&[
            "--kernel",
            "/vm/Image",
            "--share",
            "/Users/",
            "--share",
            "/Users/me/data:ro",
        ])
        .expect("valid arguments");
        assert_eq!(
            files.shares,
            [
                HostShare {
                    path: "/Users".into(),
                    read_only: false
                },
                HostShare {
                    path: "/Users/me/data".into(),
                    read_only: true
                }
            ]
        );
        let setup = files.guest_setup(true);
        assert_eq!(setup.shares[1].tag, "hafen1");
        assert!(setup.shares[1].read_only);
        assert_eq!(setup.shares[1].transport, 0, "virtiofs unless asked");
        assert!(setup.fuse.is_none());
        for bad in ["relative", "/", "/Users/../etc", "/Users/./x:ro", ":ro"] {
            assert!(HostShare::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn threaded_napi_is_opt_in() {
        use clap::{CommandFactory as _, FromArgMatches as _};
        // Without the environment binding, so the test's environment cannot switch it on.
        let files = |list: &[&str]| {
            let matches = Args::command()
                .mut_arg("experimental_threaded_napi", |arg| arg.env(None::<&str>))
                .try_get_matches_from(
                    [
                        "hafend",
                        "--kernel",
                        "/vm/Image",
                        "--rootfs",
                        "/vm/root.erofs",
                    ]
                    .into_iter()
                    .chain(list.iter().copied()),
                )
                .expect("valid arguments");
            VmFiles::from_args(&Args::from_arg_matches(&matches).expect("arguments"))
                .expect("files")
        };
        let default = vm_config(&files(&[]));
        assert!(default.boot.cmdline.get("hafen.uplink_napi").is_none());
        let threaded = vm_config(&files(&["--experimental-threaded-napi"]));
        assert_eq!(
            threaded.boot.cmdline.get("hafen.uplink_napi"),
            Some(Some("threaded"))
        );
    }

    #[test]
    fn the_vm_has_a_nat_network() {
        let files = files(&["--kernel", "/vm/Image", "--rootfs", "/vm/root.erofs"])
            .expect("valid arguments");
        assert_eq!(vm_config(&files).network, Network::Nat { mac: None });
    }

    #[test]
    fn the_data_disk_follows_the_root_and_is_named_on_the_command_line() {
        let mut erofs = files(&["--kernel", "/vm/Image", "--rootfs", "/vm/root.erofs"])
            .expect("valid arguments");
        assert!(vm_config(&erofs).boot.cmdline.get("hafen.data").is_none());
        erofs.data_disk = Some("/vm/data.img".into());
        let config = vm_config(&erofs);
        assert_eq!(
            config.disks,
            [
                DiskConfig::read_only("/vm/root.erofs"),
                DiskConfig {
                    path: "/vm/data.img".into(),
                    read_only: false
                }
            ]
        );
        assert_eq!(
            config.boot.cmdline.get("hafen.data"),
            Some(Some("/dev/vdb"))
        );

        // Without a root disk, the data disk is the first one.
        let mut initramfs = files(&["--kernel", "/vm/Image", "--initramfs", "/vm/i.cpio"])
            .expect("valid arguments");
        initramfs.data_disk = Some("/vm/data.img".into());
        let config = vm_config(&initramfs);
        assert_eq!(config.disks.len(), 1);
        assert_eq!(
            config.boot.cmdline.get("hafen.data"),
            Some(Some("/dev/vda"))
        );
    }

    #[test]
    fn forward_copy_options() {
        use clap::{CommandFactory as _, FromArgMatches as _};
        // Without the environment bindings: `HAFEN_FORWARD_*` in the test's environment must
        // not change what the arguments mean.
        let copy = |list: &[&str]| {
            let matches = Args::command()
                .mut_arg("forward_threads", |arg| arg.env(None::<&str>))
                .mut_arg("forward_offload", |arg| arg.env(None::<&str>))
                .try_get_matches_from(std::iter::once("hafend").chain(list.iter().copied()))
                .expect("valid arguments");
            let args = Args::from_arg_matches(&matches).expect("arguments");
            tcp_copy(&args)
        };
        let two = std::num::NonZeroUsize::new(2).expect("two");
        assert_eq!(copy(&[]).expect("default"), forward::TcpCopy::Inline);
        assert_eq!(
            copy(&["--forward-threads", "1"]).expect("threads"),
            forward::TcpCopy::Threads(two)
        );
        assert_eq!(
            copy(&["--forward-offload", "1"]).expect("offload"),
            forward::TcpCopy::offload(2)
        );
        assert!(matches!(
            copy(&["--forward-offload", "2", "--forward-threads", "0"]).expect("offload"),
            forward::TcpCopy::Offload(offload) if offload.threads == two
        ));
        assert!(copy(&["--forward-offload", "2", "--forward-threads", "2"]).is_err());
    }

    #[test]
    fn data_disk_options() {
        let args = |list: &[&str]| {
            Args::try_parse_from(std::iter::once("hafend").chain(list.iter().copied()))
        };
        let defaults = args(&[]).expect("valid arguments");
        assert_eq!(defaults.data_size, 64 << 30);
        assert!(!defaults.no_data_disk);
        let sized = args(&["--data-size", "8G", "--data-disk", "/d.img"]).expect("valid");
        assert_eq!(sized.data_size, 8 << 30);
        assert_eq!(sized.data_disk, Some(PathBuf::from("/d.img")));
        assert!(args(&["--data-size", "1M"]).is_err());
        let off = args(&["--no-data-disk", "--data-disk", "/d.img"]).expect("valid");
        assert!(
            off.no_data_disk,
            "wins over a disk from the environment or the command line"
        );
        assert!(args(&["--no-vm", "--data-disk", "/d.img"]).is_err());
    }

    #[test]
    fn rootfs_and_initramfs_conflict() {
        assert!(files(&["--rootfs", "/a.erofs", "--initramfs", "/b.cpio"]).is_err());
        assert!(files(&["--no-vm", "--rootfs", "/a.erofs"]).is_err());
    }
}
