//! Pair each Docker socket client with a stream opened by hafend. Only the host can
//! supply the server end. With no client, PID 1 holds one spare stream and sleeps in poll.

use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};

use hafen_guest_api::{DOCKER_CONNECTED, DOCKER_PORT, DOCKER_SOCKET};
use nix::libc::VMADDR_CID_HOST;
use nix::sys::socket::{SockFlag, VsockAddr, accept4, getpeername};

use crate::relay::Relays;

pub(super) struct DockerSocket {
    clients: UnixListener,
    servers: OwnedFd,
    spare: Option<UnixStream>,
    relays: Relays,
}

impl DockerSocket {
    pub(super) fn bind() -> io::Result<Self> {
        let servers = super::listen_vsock(DOCKER_PORT)?;
        let clients = UnixListener::bind(DOCKER_SOCKET)?;
        std::fs::set_permissions(DOCKER_SOCKET, std::fs::Permissions::from_mode(0o660))?;
        clients.set_nonblocking(true)?;
        Ok(Self {
            clients,
            servers,
            spare: None,
            relays: Relays::new("docker", 128),
        })
    }

    /// Leave clients queued in the kernel until hafend has supplied a stream.
    pub(super) fn listener(&self) -> BorrowedFd<'_> {
        if self.spare.is_some() {
            self.clients.as_fd()
        } else {
            self.servers.as_fd()
        }
    }

    pub(super) fn accept(&mut self) -> io::Result<()> {
        if self.spare.is_none() {
            let fd = accept4(self.servers.as_fd(), SockFlag::SOCK_CLOEXEC)?;
            if getpeername::<VsockAddr>(fd.as_raw_fd())?.cid() == VMADDR_CID_HOST {
                self.spare = Some(UnixStream::from(fd));
            }
            return Ok(());
        }
        let (client, _) = self.clients.accept()?;
        let mut server = self.spare.take().expect("checked above");
        self.relays.spawn(client, move || {
            // Request a replacement even if this client sends no bytes.
            server.write_all(&[DOCKER_CONNECTED])?;
            Ok(server)
        })
    }
}
