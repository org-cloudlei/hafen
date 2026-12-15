//! One local development session on the Mac. The terminal owns the daemon, never the UI.
//! Get the guest files from this checkout so a build cannot replace installed VM images.

use std::env;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::FileTypeExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use crate::{Result, cargo, install, kernel, root, rootfs, run, sign};

const APP: &str = "target/Hafen.app";
const PLIST: &str = include_str!("../../crates/hafen-app/Info.plist");

/// Ad-hoc signing is sufficient for a development build. Only hafend needs entitlements.
fn bundle(binary: &Path, app: &Path, notices: &Path) -> Result {
    let contents = app.join("Contents");
    let macos = contents.join("MacOS");
    let resources = contents.join("Resources");
    for dir in [&macos, &resources] {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let info = PLIST.replace("@VERSION@", env!("CARGO_PKG_VERSION"));
    fs::write(contents.join("Info.plist"), info).map_err(|e| format!("writing Info.plist: {e}"))?;
    for (source, name) in [
        (root().join("design/app/Hafen.icns"), "Hafen.icns"),
        (root().join("LICENSE"), "LICENSE"),
        (notices.to_owned(), "THIRD-PARTY-NOTICES.md"),
    ] {
        install::install_atomically(&source, &resources.join(name))?;
    }
    // Replace the binary by rename. A previous instance can still be using the old executable.
    install::install_atomically(binary, &macos.join("Hafen"))?;
    let app = app.to_str().ok_or("app bundle path is not UTF-8")?;
    run("/usr/bin/codesign", &["--force", "--sign", "-", app])?;
    run("/usr/bin/codesign", &["--verify", "--strict", app])
}

fn socket_path(variable: &str, name: &str) -> Result<PathBuf> {
    if let Some(path) = env::var_os(variable).filter(|v| !v.is_empty()) {
        return env::current_dir()
            .map(|dir| dir.join(path))
            .map_err(|e| format!("cannot resolve {variable}: {e}"));
    }
    env::home_dir()
        .map(|home| home.join(".hafen/run").join(name))
        .ok_or_else(|| format!("no home directory, set {variable}"))
}

/// Distinguish stale socket files from live listeners and unrelated files.
fn listening(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_socket() => {
            return Err(format!("{} is not a Unix socket", path.display()));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("cannot inspect {}: {e}", path.display())),
        Ok(_) => {}
    }
    match UnixStream::connect(path) {
        Ok(_) => Ok(true),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            Ok(false)
        }
        Err(e) => Err(format!("cannot connect to {}: {e}", path.display())),
    }
}

fn open(socket: &Path) -> Result {
    let mut command = Command::new("/usr/bin/open");
    if env::var_os("HAFEN_SOCKET").is_some() {
        // A running app connected to another socket must keep its own connection.
        command.arg("-n");
    }
    let status = command
        .arg(root().join(APP))
        .args(["--args", "--socket"])
        .arg(socket)
        .status()
        .map_err(|e| format!("opening Hafen.app: {e}"))?;
    if !status.success() {
        return Err(format!("could not open Hafen.app ({status})"));
    }
    Ok(())
}

fn open_when_ready(daemon: &mut Child, socket: &Path) -> Result {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = daemon.try_wait().map_err(|e| e.to_string())? {
            return Err(format!("hafend exited during startup ({status})"));
        }
        if listening(socket)? {
            return open(socket);
        }
        if Instant::now() >= deadline {
            return Err(format!("hafend did not listen on {}", socket.display()));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub(crate) fn start(args: &[String]) -> Result {
    let profile = match args {
        [] => "debug",
        [arg] if arg == "--release" => "release",
        _ => return Err("usage: cargo xtask dev [--release]".into()),
    };
    let socket = socket_path("HAFEN_SOCKET", "hafend.sock")?;
    let docker = socket_path("HAFEN_DOCKER_SOCKET", "docker.sock")?;
    if socket == docker {
        return Err("HAFEN_SOCKET and HAFEN_DOCKER_SOCKET need separate paths".into());
    }
    let mut build = vec!["build", "--locked", "-p", "hafen-app", "-p", "hafen-cli"];
    if profile == "release" {
        build.push("--release");
    }
    cargo(&build)?;
    let bin = root().join("target").join(profile);
    bundle(
        &bin.join("hafen-app"),
        &root().join(APP),
        &root().join("crates/hafen-app/THIRD-PARTY-NOTICES.md"),
    )?;
    if listening(&socket)? {
        // A live listener alone does not establish that it is Hafen.
        let status = Command::new(bin.join("hafen"))
            .arg("status")
            .env("HAFEN_SOCKET", &socket)
            .status()
            .map_err(|e| format!("checking the existing daemon: {e}"))?;
        if !status.success() {
            return Err(format!(
                "no responding Hafen daemon at {}",
                socket.display()
            ));
        }
        eprintln!(
            "→ connecting to the existing daemon at {}",
            socket.display()
        );
        return open(&socket);
    }
    if listening(&docker)? {
        return Err(format!(
            "Docker socket already in use: {}",
            docker.display()
        ));
    }

    let kernel = root().join("target/kernel/Image");
    let rootfs = root().join("target/rootfs/rootfs.erofs");
    let template = rootfs.with_file_name("data.ext4");
    if !kernel.is_file() {
        kernel::kernel(&[])?;
    }
    if !rootfs.is_file() || !template.is_file() {
        rootfs::rootfs(&[])?;
    }
    sign(profile == "release")?;
    let mut daemon = Command::new(bin.join("hafend"))
        .arg("--kernel")
        .arg(kernel)
        .arg("--rootfs")
        .arg(rootfs)
        .arg("--data-template")
        .arg(template)
        .arg("--socket")
        .arg(&socket)
        .arg("--docker-socket")
        .arg(&docker)
        .spawn()
        .map_err(|e| format!("starting hafend: {e}"))?;
    if let Err(error) = open_when_ready(&mut daemon, &socket) {
        // Request a graceful shutdown of our own child if Launch Services failed.
        if matches!(daemon.try_wait(), Ok(None)) {
            let _ = Command::new("/bin/kill")
                .arg("-TERM")
                .arg(daemon.id().to_string())
                .status();
            let _ = daemon.wait();
        }
        return Err(error);
    }
    eprintln!("→ DOCKER_HOST=unix://{} docker ps", docker.display());
    eprintln!("→ Ctrl-C stops this daemon. Closing the window keeps containers running.");
    let status = daemon
        .wait()
        .map_err(|e| format!("waiting for hafend: {e}"))?;
    if !status.success() {
        return Err(format!("hafend exited with {status}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn detects_live_and_stale_sockets_and_leaves_other_files_alone() {
        let dir = PathBuf::from(format!("/tmp/hafen-dev-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("s");
        assert!(!listening(&path).unwrap());
        let socket = UnixListener::bind(&path).unwrap();
        assert!(listening(&path).unwrap());
        drop(socket);
        assert!(!listening(&path).unwrap());
        fs::remove_file(&path).unwrap();
        fs::write(&path, "keep").unwrap();
        assert!(listening(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn packages_a_signed_app_with_its_icon() {
        let dir = env::temp_dir().join(format!("hafen-bundle-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let app = dir.join("Hafen.app");
        let binary = env::current_exe().unwrap();
        let notices = dir.join("notices.md");
        fs::write(&notices, "license and source").unwrap();
        bundle(&binary, &app, &notices).unwrap();
        bundle(&binary, &app, &notices).unwrap();
        assert!(app.join("Contents/MacOS/Hafen").is_file());
        assert!(app.join("Contents/Resources/Hafen.icns").is_file());
        assert!(app.join("Contents/Resources/LICENSE").is_file());
        assert_eq!(
            fs::read_to_string(app.join("Contents/Resources/THIRD-PARTY-NOTICES.md")).unwrap(),
            "license and source"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
