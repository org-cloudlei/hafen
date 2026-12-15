//! Own the two API socket paths for the daemon's lifetime. Only replace a refused
//! socket, and leave the path alone at shutdown if someone else has taken it over.

use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use anyhow::{Context as _, bail};
use hafen_core::paths;
use tokio::net::{UnixListener, UnixStream};

#[derive(Debug, PartialEq, Eq)]
struct Identity(u64, u64);

fn identity(path: &Path) -> io::Result<Option<Identity>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => Ok(Some(Identity(meta.dev(), meta.ino()))),
        Ok(_) => Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "not a Unix socket",
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

impl Identity {
    fn remove(&self, path: &Path) -> io::Result<()> {
        if identity(path)?.as_ref() == Some(self) {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}

/// Keep this guard until the server has stopped, even if the listener moves into a task.
#[derive(Debug)]
pub(crate) struct SocketPath<'a> {
    path: &'a Path,
    id: Identity,
}

impl Drop for SocketPath<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.id.remove(self.path) {
            tracing::warn!(%error, socket = %self.path.display(), "could not remove socket");
        }
    }
}

/// New directories are private (0700). Existing ones such as /tmp are left untouched.
pub(crate) async fn bind(path: &Path) -> anyhow::Result<(UnixListener, SocketPath<'_>)> {
    if path.as_os_str().len() >= paths::MAX_SOCKET_PATH {
        bail!(
            "socket path is longer than {} bytes: {}",
            paths::MAX_SOCKET_PATH - 1,
            path.display()
        );
    }
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        tokio::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .await
            .with_context(|| format!("could not create {}", dir.display()))?;
    }
    if let Some(id) = identity(path).with_context(|| format!("cannot use {}", path.display()))? {
        match UnixStream::connect(path).await {
            Ok(_) => bail!("hafend is already running ({})", path.display()),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                tracing::debug!(socket = %path.display(), "removing stale socket");
                id.remove(path)?;
            }
            Err(e) => return Err(e).with_context(|| format!("cannot probe {}", path.display())),
        }
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("could not bind {}", path.display()))?;
    let id = identity(path)?.context("socket disappeared after bind")?;
    let guard = SocketPath { path, id };
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .context("could not restrict socket permissions")?;
    Ok((listener, guard))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        PathBuf::from(format!("/tmp/hafend-bind-{}-{name}", std::process::id()))
    }

    #[tokio::test]
    async fn refuses_files_and_symlinks() {
        let path = scratch("regular");
        let link = scratch("link");
        fs::write(&path, "keep").unwrap();
        symlink(&path, &link).unwrap();
        assert!(bind(&path).await.is_err());
        assert!(bind(&link).await.is_err());
        assert_eq!(fs::read_link(&link).unwrap(), path);
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep");
        fs::remove_file(&path).unwrap();
        assert!(bind(&link).await.is_err(), "dangling symlink");
        fs::remove_file(link).unwrap();
    }

    #[tokio::test]
    async fn replaces_only_stale_sockets_and_cleans_up_its_own_path() {
        let path = scratch("stale");
        drop(UnixListener::bind(&path).unwrap());
        let (listener, guard) = bind(&path).await.unwrap();
        assert!(bind(&path).await.is_err(), "still listening");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(listener);
        drop(guard);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn leaves_replacements_alone() {
        let path = scratch("replaced");
        let (_listener, guard) = bind(&path).await.unwrap();
        fs::remove_file(&path).unwrap();
        let (_other, other_guard) = bind(&path).await.unwrap();
        drop(guard);
        assert!(UnixStream::connect(&path).await.is_ok());
        fs::remove_file(&path).unwrap();
        fs::write(&path, "keep").unwrap();
        drop(other_guard);
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep");
        fs::remove_file(path).unwrap();
    }
}
