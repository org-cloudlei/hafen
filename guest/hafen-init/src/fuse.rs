//! The guest side of the experimental FUSE transport for shares (RFC 0001, issue #43). Off
//! unless the host asks for it (`SHARE_TRANSPORT_HAFEN_FUSE`, `hafend
//! --experimental-fuse-shares`).
//!
//! `MountShares` mounts such a share as `fuse.hafen` on a fresh `/dev/fuse` descriptor and
//! registers it as pending under its tag ([`Pending`]). The host then connects to `FUSE_PORT`
//! and sends the tag and a newline; the connection is handed to the pending mount, whose thread
//! relays FUSE messages between `/dev/fuse` and the connection (`hafen_fuse::relay`). If no
//! connection arrives within [`CONNECT_TIMEOUT`], the thread closes `/dev/fuse`, which aborts the
//! mount: processes get `ENOTCONN` instead of hanging.
//!
//! The mount options are those Linux's virtiofs uses for every mount: `default_permissions`
//! (the guest kernel checks permissions against the attributes) and `allow_other`.
//!
//! Experimental (issue #79): a share with a backing tag also gets a private read-only mount of
//! that virtiofs device (`hafen_fuse::backing::Backing::private_virtiofs`), attached to no
//! path, which the relay offers the host for verified bulk reads. If it cannot be mounted the
//! share works as before, over the stream alone. A read-ahead window is set once the host
//! connected, on a thread of its own: the kernel only accepts it after the `INIT` exchange.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use tracing::{info, warn};

use crate::shares::{MAX_TAG_LEN, Share};

/// How long a FUSE mount waits for the host's connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the host may take to send the tag on a new connection.
pub const TAG_TIMEOUT: Duration = Duration::from_secs(5);

/// FUSE mounts waiting for their host connection, by tag.
#[derive(Debug, Clone, Default)]
pub struct Pending {
    waiting: Arc<Mutex<HashMap<String, SyncSender<UnixStream>>>>,
}

impl Pending {
    /// Registers `tag`; the receiver gets the host's connection. A second registration of
    /// the same tag replaces the first (whose receiver then sees a disconnect).
    #[must_use]
    pub fn register(&self, tag: &str) -> Receiver<UnixStream> {
        let (sender, receiver) = mpsc::sync_channel(1);
        self.lock().insert(tag.to_owned(), sender);
        receiver
    }

    /// Hands `stream` to the mount waiting for `tag`.
    ///
    /// # Errors
    ///
    /// No mount waits for `tag` (or it gave up): the stream is returned.
    pub fn deliver(&self, tag: &str, stream: UnixStream) -> Result<(), UnixStream> {
        let Some(sender) = self.lock().remove(tag) else {
            return Err(stream);
        };
        sender.send(stream).map_err(|e| e.0)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, SyncSender<UnixStream>>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Reads the tag the host sends first: at most [`MAX_TAG_LEN`] bytes and a newline.
///
/// # Errors
///
/// `InvalidData` for a missing newline, a longer or empty tag or one that is not UTF-8; the
/// socket's error (also a timeout) otherwise.
pub fn read_tag(stream: &mut impl io::Read) -> io::Result<String> {
    let mut tag = Vec::with_capacity(MAX_TAG_LEN);
    let mut byte = [0u8; 1];
    loop {
        stream.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            break;
        }
        if tag.len() == MAX_TAG_LEN {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "tag too long"));
        }
        tag.push(byte[0]);
    }
    let tag = String::from_utf8(tag).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    if tag.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "empty tag"));
    }
    Ok(tag)
}

/// Serves one connection to `FUSE_PORT` (on its own thread): reads the tag and hands the
/// connection to its pending mount.
pub fn accept(pending: &Pending, mut stream: UnixStream) {
    if let Err(error) = stream.set_read_timeout(Some(TAG_TIMEOUT)) {
        warn!(%error, "cannot set a timeout on a FUSE connection");
        return;
    }
    let tag = match read_tag(&mut stream) {
        Ok(tag) => tag,
        Err(error) => {
            warn!(%error, "dropping a FUSE connection without a valid tag");
            return;
        }
    };
    if let Err(error) = stream.set_read_timeout(None) {
        warn!(%error, "cannot clear the timeout of a FUSE connection");
        return;
    }
    if pending.deliver(&tag, stream).is_err() {
        warn!(tag, "no FUSE mount waits for this connection");
    }
}

/// Mount options for a FUSE share on descriptor `fd`.
#[must_use]
pub fn mount_options(fd: i32) -> String {
    format!("fd={fd},rootmode=40000,user_id=0,group_id=0,default_permissions,allow_other")
}

/// Mounts `share` (its mount point exists) with the FUSE transport and starts the thread that
/// waits for the host and then relays. `mount` is the `mount(2)` call: source, target,
/// file system type, options.
///
/// # Errors
///
/// `/dev/fuse` cannot be opened, the mount fails or the thread cannot be started.
pub fn mount(
    share: &Share,
    pending: &Pending,
    mount: impl FnOnce(&Share, &str) -> io::Result<()>,
) -> io::Result<()> {
    let dev = File::options().read(true).write(true).open("/dev/fuse")?;
    mount(share, &mount_options(dev.as_raw_fd()))?;
    let backing = backing(share);
    let connection = pending.register(&share.tag);
    let tag = share.tag.clone();
    let read_ahead = share
        .read_ahead_kb
        .map(|kb| (share.mount_point.clone(), kb));
    thread::Builder::new()
        .name(format!("fuse-{tag}"))
        .stack_size(128 * 1024)
        .spawn(move || wait_and_relay(&tag, dev, &connection, backing, read_ahead))?;
    Ok(())
}

#[cfg(target_os = "linux")]
type Backing = hafen_fuse::backing::Backing;
#[cfg(not(target_os = "linux"))]
type Backing = std::convert::Infallible;

/// The share's private backing mount, if it has a backing tag and the device mounts.
fn backing(share: &Share) -> Option<Backing> {
    let tag = share.backing_tag.as_deref()?;
    #[cfg(target_os = "linux")]
    match Backing::private_virtiofs(tag) {
        Ok(root) => {
            info!(
                tag = share.tag,
                backing = tag,
                "private backing mount for the FUSE share"
            );
            Some(Backing::new(root))
        }
        Err(error) => {
            warn!(tag = share.tag, backing = tag, %error, "cannot mount the backing; the share works without it");
            None
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        warn!(tag = share.tag, backing = tag, "backing mounts need Linux");
        None
    }
}

fn wait_and_relay(
    tag: &str,
    dev: File,
    connection: &Receiver<UnixStream>,
    backing: Option<Backing>,
    read_ahead: Option<(PathBuf, u32)>,
) {
    match connection.recv_timeout(CONNECT_TIMEOUT) {
        Ok(stream) => {
            info!(
                tag,
                backed = backing.is_some(),
                "FUSE share connected to the host"
            );
            if let Some((mount_point, kb)) = read_ahead {
                raise_read_ahead(tag, mount_point, kb);
            }
            let relayed = match backing {
                #[cfg(target_os = "linux")]
                Some(backing) => hafen_fuse::relay::relay_backed(dev, stream, backing),
                #[cfg(not(target_os = "linux"))]
                Some(never) => match never {},
                None => hafen_fuse::relay::relay(dev, stream),
            };
            if let Err(error) = relayed {
                warn!(tag, %error, "FUSE relay failed");
            }
            info!(tag, "FUSE share disconnected");
        }
        Err(_) => {
            // Dropping `dev` closes the last descriptor: the kernel aborts the connection.
            warn!(tag, "the host did not connect the FUSE share; aborting it");
        }
    }
}

/// Sets the share's read-ahead window on a short-lived thread, once the relay's `INIT` exchange
/// let `statfs` through. Only speed depends on it: a failure is logged.
fn raise_read_ahead(tag: &str, mount_point: PathBuf, kb: u32) {
    let tag = tag.to_owned();
    let spawned = thread::Builder::new()
        .name(format!("fuse-ra-{tag}"))
        .stack_size(64 * 1024)
        .spawn(move || {
            #[cfg(target_os = "linux")]
            match crate::pid1::read_ahead(&mount_point, kb) {
                Ok(now) => info!(tag, read_ahead_kb = now, "FUSE share read-ahead window"),
                Err(error) => warn!(tag, kb, %error, "cannot raise the share's read-ahead window"),
            }
            #[cfg(not(target_os = "linux"))]
            warn!(tag, kb, mount_point = %mount_point.display(), "read-ahead windows need Linux");
        });
    if let Err(error) = spawned {
        warn!(%error, "cannot start the read-ahead thread");
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};

    use super::*;

    #[test]
    fn reads_tags() {
        assert_eq!(read_tag(&mut &b"hafen0\nrest"[..]).expect("tag"), "hafen0");
        for bad in [&b"\n"[..], b"no newline", &[b'x'; MAX_TAG_LEN + 1]] {
            let mut input = bad.to_vec();
            if input.len() > MAX_TAG_LEN {
                input.push(b'\n');
            }
            assert!(read_tag(&mut &input[..]).is_err(), "{bad:?}");
        }
        assert!(read_tag(&mut &b"\xff\n"[..]).is_err(), "not UTF-8");
    }

    #[test]
    fn delivers_connections_to_waiting_mounts() {
        let pending = Pending::default();
        let receiver = pending.register("hafen0");
        let (mut host, guest) = UnixStream::pair().expect("pair");
        host.write_all(b"hafen0\n").expect("write");
        accept(&pending, guest);
        let mut stream = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("delivered");
        host.write_all(b"x").expect("write");
        let mut byte = [0];
        stream.read_exact(&mut byte).expect("read");
        assert_eq!(&byte, b"x", "the tag is consumed, the rest belongs to FUSE");

        // Nobody waits (any more) for this tag.
        let (_host, guest) = UnixStream::pair().expect("pair");
        assert!(pending.deliver("hafen0", guest).is_err());
        // A mount that gave up.
        drop(pending.register("hafen1"));
        let (_host, guest) = UnixStream::pair().expect("pair");
        assert!(pending.deliver("hafen1", guest).is_err());
    }

    #[test]
    fn options_match_virtiofs() {
        assert_eq!(
            mount_options(7),
            "fd=7,rootmode=40000,user_id=0,group_id=0,default_permissions,allow_other"
        );
    }
}
