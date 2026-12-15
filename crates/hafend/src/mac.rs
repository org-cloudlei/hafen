//! The guest's MAC address, generated once per installation and kept in a file
//! (`~/.hafen/vm/mac-address` by default).
//!
//! Virtualization.framework picks a random MAC address for every VM. macOS's DHCP server behind
//! VZ's NAT keys its leases by MAC address, so every boot would take a new lease until the pool
//! is full. With the stored address the guest gets the same lease, and so the same address, on
//! every boot.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::Path;

use anyhow::Context as _;
use hafen_vmm::MacAddress;

/// What the MAC address file holds.
#[derive(Debug, PartialEq, Eq)]
enum Stored {
    /// A valid address: use it.
    Valid(MacAddress),
    /// No file yet: generate an address and store it.
    Missing,
    /// Not a valid address: report it, then generate a new one and replace the file.
    Corrupt(String),
}

/// What the result of reading the file means. Other read errors than a missing file are
/// returned: the file may be fine and only unreadable right now, so it is not replaced.
fn classify(contents: io::Result<Vec<u8>>) -> io::Result<Stored> {
    let bytes = match contents {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Stored::Missing),
        Err(error) => return Err(error),
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(Stored::Corrupt(format!("{} bytes, not UTF-8", bytes.len())));
    };
    Ok(match text.trim_ascii().parse() {
        Ok(mac) => Stored::Valid(mac),
        Err(_) => Stored::Corrupt(format!("{:?}", text.chars().take(64).collect::<String>())),
    })
}

/// The stored MAC address at `path`; generates and stores one if the file is missing or
/// corrupt (with a log line). Blocking.
pub(crate) fn load_or_create(path: &Path) -> anyhow::Result<MacAddress> {
    let stored = classify(fs::read(path))
        .with_context(|| format!("could not read the MAC address from {}", path.display()))?;
    match stored {
        Stored::Valid(mac) => return Ok(mac),
        Stored::Missing => {}
        Stored::Corrupt(contents) => tracing::warn!(
            path = %path.display(),
            contents,
            "the stored MAC address is invalid; generating a new one (the guest gets a new address)"
        ),
    }
    let mac = MacAddress::from_random(random_bytes().context("could not generate a MAC address")?);
    store(path, mac)
        .with_context(|| format!("could not store the MAC address in {}", path.display()))?;
    tracing::info!(path = %path.display(), %mac, "generated the guest's MAC address");
    Ok(mac)
}

/// Six bytes from the OS random number generator.
fn random_bytes() -> io::Result<[u8; 6]> {
    let mut bytes = [0; 6];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Writes `mac` to `path` atomically (temporary file in the same directory, then rename), with
/// permissions 0600; creates the directory (0700) if needed.
fn store(path: &Path, mac: MacAddress) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = dir.join(name);
    let written = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        writeln!(file, "{mac}")?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;

    use super::*;

    /// A fresh directory under the system's temporary directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("hafend-mac-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn mac(text: &str) -> MacAddress {
        text.parse().expect("valid MAC address")
    }

    #[test]
    fn classifies_the_file_contents() {
        let not_found = || Err(io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(classify(not_found()).ok(), Some(Stored::Missing));
        assert_eq!(
            classify(Ok(b"02:00:00:ab:cd:ef\n".to_vec())).ok(),
            Some(Stored::Valid(mac("02:00:00:ab:cd:ef")))
        );
        for corrupt in [
            &b""[..],
            b"\n",
            b"02:00:00:ab:cd",
            b"00:1c:42:00:00:01\n", // vendor address
            b"03:00:00:00:00:01\n", // multicast
            b"02:00:00:ab:cd:ef\n02:00:00:ab:cd:ef\n",
            b"\xff\xfe",
        ] {
            assert!(
                matches!(classify(Ok(corrupt.to_vec())), Ok(Stored::Corrupt(_))),
                "{corrupt:?}"
            );
        }
        let denied = Err(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(
            classify(denied).is_err(),
            "other errors are not a missing file"
        );
    }

    #[test]
    fn generates_once_and_reuses_the_address() {
        let dir = TempDir::new("reuse");
        let path = dir.0.join("vm").join("mac-address");
        let first = load_or_create(&path).expect("generate");
        assert_eq!(MacAddress::new(first.octets()), Ok(first), "valid address");
        assert_eq!(
            fs::read_to_string(&path).expect("stored"),
            format!("{first}\n")
        );
        let mode = fs::metadata(&path).expect("metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let dir_mode = fs::metadata(path.parent().expect("parent"))
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        assert_eq!(load_or_create(&path).expect("load"), first);
        // No temporary file is left behind.
        let entries = fs::read_dir(path.parent().expect("parent"))
            .expect("read dir")
            .count();
        assert_eq!(entries, 1);
    }

    #[test]
    fn keeps_a_valid_file_as_it_is() {
        let dir = TempDir::new("keep");
        let path = dir.0.join("mac-address");
        fs::write(&path, "06:AB:CD:EF:01:23").expect("write");
        assert_eq!(
            load_or_create(&path).expect("load"),
            mac("06:ab:cd:ef:01:23")
        );
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "06:AB:CD:EF:01:23"
        );
    }

    #[test]
    fn replaces_a_corrupt_file() {
        let dir = TempDir::new("corrupt");
        let path = dir.0.join("mac-address");
        fs::write(&path, "not a MAC address\n").expect("write");
        let mac = load_or_create(&path).expect("regenerate");
        assert_eq!(fs::read_to_string(&path).expect("read"), format!("{mac}\n"));
        assert_eq!(load_or_create(&path).expect("load"), mac);
    }

    #[test]
    fn an_unreadable_file_is_an_error() {
        let dir = TempDir::new("unreadable");
        // A directory in place of the file cannot be read (and must not be replaced).
        let path = dir.0.join("mac-address");
        fs::create_dir(&path).expect("create dir");
        assert!(load_or_create(&path).is_err());
        assert!(path.is_dir());
    }

    #[test]
    fn random_addresses_differ() {
        let a = random_bytes().expect("random");
        let b = random_bytes().expect("random");
        assert_ne!(a, b, "48 random bits repeated");
    }
}
