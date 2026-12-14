//! A connected vsock stream to the guest.

use std::io::{self, IoSlice, IoSliceMut, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// A connected, blocking byte stream to a vsock port in the guest.
///
/// Backends hand over a stream socket file descriptor (on macOS, Virtualization.framework
/// bridges vsock to a local socket), so this works like any socket: `Read`, `Write`, timeouts,
/// non-blocking mode and conversion into an [`OwnedFd`] for an async runtime.
#[derive(Debug)]
pub struct VsockStream {
    socket: UnixStream,
}

impl VsockStream {
    /// Wraps a connected stream socket.
    #[must_use]
    pub fn from_fd(fd: OwnedFd) -> Self {
        Self {
            socket: UnixStream::from(fd),
        }
    }

    /// Read timeout; `None` blocks forever.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket.set_read_timeout(timeout)
    }

    /// Write timeout; `None` blocks forever.
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket.set_write_timeout(timeout)
    }

    /// Switches non-blocking mode on or off.
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.socket.set_nonblocking(nonblocking)
    }

    /// A second handle to the same stream (for a separate reader and writer).
    pub fn try_clone(&self) -> io::Result<Self> {
        self.socket.try_clone().map(|socket| Self { socket })
    }
}

impl Read for VsockStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.socket.read(buf)
    }

    fn read_vectored(&mut self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        self.socket.read_vectored(bufs)
    }
}

impl Write for VsockStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.socket.write(buf)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.socket.write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

impl AsFd for VsockStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

impl AsRawFd for VsockStream {
    fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}

impl From<VsockStream> for OwnedFd {
    fn from(stream: VsockStream) -> Self {
        stream.socket.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carries_bytes_both_ways() {
        let (a, b) = UnixStream::pair().expect("socketpair");
        let mut host = VsockStream::from_fd(a.into());
        let mut guest = VsockStream::from_fd(b.into());
        host.write_all(b"ping").expect("write");
        let mut buf = [0; 4];
        guest.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"ping");
        guest.write_all(b"pong").expect("write");
        host.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"pong");
    }

    #[test]
    fn read_timeout_applies() {
        let (a, _b) = UnixStream::pair().expect("socketpair");
        let mut stream = VsockStream::from_fd(a.into());
        stream
            .set_read_timeout(Some(Duration::from_millis(10)))
            .expect("timeout");
        let error = stream.read(&mut [0; 1]).expect_err("nothing to read");
        assert!(matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
    }
}
