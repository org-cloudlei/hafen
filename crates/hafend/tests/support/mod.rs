//! Setup for the Docker and gRPC tests that launch the real daemon.

use std::path::Path;
use std::time::Duration;

use tokio::process::Child;

/// Bound the whole connection attempt, including the handshake. On a busy Mac several fresh
/// executables can each take seconds to launch. Fail immediately if this daemon exits instead.
pub(super) async fn connect<T, E>(
    child: &mut Child,
    socket: &Path,
    attempt: impl AsyncFn() -> Result<T, E>,
) -> T {
    let pid = child.id().expect("started hafend");
    let ready = async {
        loop {
            if let Ok(connection) = attempt().await {
                return connection;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        result = child.wait() => {
            panic!("hafend {pid} exited before opening {}: {result:?}", socket.display());
        }
        connection = ready => connection,
        () = tokio::time::sleep(Duration::from_secs(10)) => {
            panic!("hafend {pid} did not open {} within 10 s", socket.display());
        }
    }
}
