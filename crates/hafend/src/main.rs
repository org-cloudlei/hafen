//! `hafend`: the Hafen daemon.
//!
//! Status: scaffold. Checks the host, serves the gRPC API (`hafen.v1`) on a Unix socket and
//! shuts down cleanly on SIGINT/SIGTERM. Docker API and VM control follow in Phase 0/1
//! (see `PLAN.md`).

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use clap::Parser;
use hafen_api::v1::system_service_server::{SystemService, SystemServiceServer};
use hafen_api::v1::{GetInfoRequest, GetInfoResponse};
use hafen_core::host::Host;
use hafen_core::paths;
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Request, Response, Status};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "hafend", version, about = "The Hafen daemon")]
struct Args {
    /// Log filter, e.g. `info` or `hafend=debug,hafen_core=trace`.
    #[arg(long, env = "HAFEN_LOG", default_value = "info")]
    log: String,

    /// Path of the gRPC socket [default: ~/.hafen/run/hafend.sock].
    #[arg(long, env = paths::SOCKET_ENV)]
    socket: Option<PathBuf>,
}

#[derive(Debug)]
struct System;

#[tonic::async_trait]
impl SystemService for System {
    async fn get_info(
        &self,
        _request: Request<GetInfoRequest>,
    ) -> Result<Response<GetInfoResponse>, Status> {
        Ok(Response::new(GetInfoResponse {
            version: hafen_core::VERSION.to_owned(),
            vm_running: false,
        }))
    }
}

// One thread is enough while the daemon only coordinates. Target: ≤ 15 MB RAM when idle.
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_new(&args.log).context("invalid log filter")?)
        .init();

    let host = Host::detect();
    host.check_supported()
        .context("this system is not supported")?;

    let socket = match args.socket {
        Some(path) => path,
        None => paths::socket_path().context("could not determine the home directory")?,
    };
    let listener = bind(&socket).await?;
    tracing::info!(version = hafen_core::VERSION, ?host, socket = %socket.display(), "hafend started");

    let result = tonic::transport::Server::builder()
        .add_service(SystemServiceServer::new(System))
        .serve_with_incoming_shutdown(UnixListenerStream::new(listener), shutdown_signal())
        .await
        .context("gRPC server failed");

    if let Err(e) = std::fs::remove_file(&socket) {
        tracing::warn!(error = %e, "could not remove socket");
    }
    tracing::info!("hafend stopped");
    result
}

/// Binds the socket: directory `0700`, socket `0600`, stale sockets are replaced.
async fn bind(socket: &Path) -> anyhow::Result<UnixListener> {
    if socket.as_os_str().len() >= paths::MAX_SOCKET_PATH {
        bail!(
            "socket path is longer than {} bytes: {}",
            paths::MAX_SOCKET_PATH - 1,
            socket.display()
        );
    }
    // New directories are private (0700); existing ones (e.g. /tmp) are left untouched.
    if let Some(dir) = socket.parent().filter(|d| !d.as_os_str().is_empty()) {
        tokio::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .await
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    if tokio::fs::try_exists(socket).await? {
        if UnixStream::connect(socket).await.is_ok() {
            bail!("hafend is already running ({})", socket.display());
        }
        tracing::debug!(socket = %socket.display(), "removing stale socket");
        tokio::fs::remove_file(socket).await?;
    }
    let listener = UnixListener::bind(socket)
        .with_context(|| format!("could not bind {}", socket.display()))?;
    tokio::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
        .await
        .context("could not restrict socket permissions")?;
    Ok(listener)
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
