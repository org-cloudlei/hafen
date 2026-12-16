//! Byte relays between the host and a local socket: how `hafend` reaches containerd's gRPC API.
//!
//! `pid1` accepts connections on the vsock port `CONTAINERD_PORT` and hands each one to
//! [`Relays::spawn`], which connects to containerd's socket and copies bytes in both directions
//! until both sides are done. The protocol (gRPC over HTTP/2) passes through untouched, so
//! `hafen-init` needs no knowledge of it and no async runtime.
//!
//! Each relay runs on two small threads, one per direction, that block in `read(2)`: no CPU
//! while idle, and PID 1's event loop never waits for a relay (connecting to the target happens
//! on the relay's thread, too). A clean end of one direction is passed on as a half-close
//! (`shutdown(SHUT_WR)`); an error ends both directions. `hafend` keeps a single HTTP/2
//! connection, so there are normally one or two relays; [`Relays`] caps them anyway.
//!
//! Threads spawned from PID 1 inherit its blocked signal mask, so signals still only reach the
//! signalfd. Sockets are [`UnixStream`]s: the vsock socket is wrapped as one, which is fine for
//! `read`, `write` and `shutdown`, the only calls made on it.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use tracing::{debug, warn};

/// Stack of a relay thread. The copy loop needs little more than its 8 KiB buffer.
const STACK_SIZE: usize = 64 * 1024;

/// The running relays, at most `max` at a time.
#[derive(Debug, Clone)]
pub struct Relays {
    name: &'static str,
    active: Arc<AtomicUsize>,
    max: usize,
}

/// Counts a relay as active until dropped (when its last thread ends).
#[derive(Debug)]
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Relays {
    /// Relays named `name` in the log, at most `max` at a time.
    #[must_use]
    pub fn new(name: &'static str, max: usize) -> Self {
        Self {
            name,
            active: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    /// Number of relays that have not ended yet.
    #[must_use]
    pub fn active(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    /// Relays `client` to the stream `connect` opens; returns at once. `connect` runs on the
    /// relay's thread; if it fails, `client` is closed. Fails if `max` relays run already or
    /// no thread can be started; `client` is closed then, too.
    pub fn spawn<C>(&self, client: UnixStream, connect: C) -> io::Result<()>
    where
        C: FnOnce() -> io::Result<UnixStream> + Send + 'static,
    {
        let taken = self
            .active
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < self.max).then_some(n + 1)
            });
        if taken.is_err() {
            return Err(io::Error::other(format!(
                "{} relays already running",
                self.max
            )));
        }
        let slot = Arc::new(Slot(Arc::clone(&self.active)));
        let name = self.name;
        thread::Builder::new()
            .name(format!("relay-{name}"))
            .stack_size(STACK_SIZE)
            .spawn(move || {
                let target = match connect() {
                    Ok(target) => target,
                    Err(error) => {
                        debug!(relay = name, %error, "cannot connect; closing the connection");
                        return;
                    }
                };
                debug!(relay = name, "connected");
                let (client_out, target_in) = match (client.try_clone(), target.try_clone()) {
                    (Ok(c), Ok(t)) => (c, t),
                    (Err(error), _) | (_, Err(error)) => {
                        warn!(relay = name, %error, "cannot clone a socket");
                        return;
                    }
                };
                let reverse = Arc::clone(&slot);
                let spawned = thread::Builder::new()
                    .name(format!("relay-{name}"))
                    .stack_size(STACK_SIZE)
                    .spawn(move || {
                        pipe(name, target_in, client_out);
                        drop(reverse);
                    });
                if let Err(error) = spawned {
                    warn!(relay = name, %error, "cannot start a relay thread");
                    return;
                }
                pipe(name, client, target);
                drop(slot);
            })
            .map(drop)
    }
}

/// Connects to the Unix socket `path` of a service that may still be starting: while the socket
/// does not exist or refuses connections, tries again every `interval` until `timeout` passes.
/// Runs on a relay's thread only, and only while the service starts (`buildkitd` on demand).
pub fn connect_when_ready(
    path: &std::path::Path,
    timeout: std::time::Duration,
    interval: std::time::Duration,
) -> io::Result<UnixStream> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match UnixStream::connect(path) {
            Ok(stream) => return Ok(stream),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) && std::time::Instant::now() < deadline =>
            {
                thread::sleep(interval);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Copies `from` → `to` until `from` ends, then half-closes `to`. On an error both sockets are
/// shut down completely, which also ends the opposite direction.
fn pipe(name: &str, mut from: UnixStream, mut to: UnixStream) {
    match copy(&mut from, &mut to) {
        Ok(bytes) => {
            debug!(relay = name, bytes, "direction finished");
            // The peer may already be gone; nothing to do about it then.
            let _ = to.shutdown(Shutdown::Write);
        }
        Err(error) => {
            debug!(relay = name, %error, "relay ended with an error");
            let _ = from.shutdown(Shutdown::Both);
            let _ = to.shutdown(Shutdown::Both);
        }
    }
}

/// `io::copy`, without its specializations: both ends are plain sockets.
fn copy(from: &mut impl Read, to: &mut impl Write) -> io::Result<u64> {
    let mut buf = [0; 8192];
    let mut total = 0;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        to.write_all(&buf[..n])?;
        total += n as u64;
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// A relay between a "host" socket and a "containerd" socket; returns the far ends.
    fn relay(relays: &Relays) -> (UnixStream, UnixStream) {
        let (host, client) = UnixStream::pair().expect("pair");
        let (target, service) = UnixStream::pair().expect("pair");
        relays.spawn(client, move || Ok(target)).expect("spawn");
        (host, service)
    }

    fn wait_for_idle(relays: &Relays) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while relays.active() > 0 {
            assert!(Instant::now() < deadline, "relay did not end");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn copies_both_ways_and_passes_on_the_end() {
        let relays = Relays::new("test", 4);
        let (mut host, mut service) = relay(&relays);
        host.write_all(b"request").expect("write");
        let mut buf = [0; 7];
        service.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"request");
        service.write_all(b"reply").expect("write");
        let mut buf = [0; 5];
        host.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"reply");

        // The host closes: the service sees the end, answers and closes, the host gets it all.
        host.shutdown(Shutdown::Write).expect("shutdown");
        let mut rest = Vec::new();
        service.read_to_end(&mut rest).expect("read to end");
        assert_eq!(rest, b"");
        service.write_all(b"bye").expect("write after half-close");
        drop(service);
        let mut rest = Vec::new();
        host.read_to_end(&mut rest).expect("read to end");
        assert_eq!(rest, b"bye");
        wait_for_idle(&relays);
    }

    #[test]
    fn a_failed_connect_closes_the_client() {
        let relays = Relays::new("test", 4);
        let (mut host, client) = UnixStream::pair().expect("pair");
        relays
            .spawn(client, || Err(io::Error::from(io::ErrorKind::NotFound)))
            .expect("spawn");
        let mut rest = Vec::new();
        host.read_to_end(&mut rest).expect("EOF");
        assert_eq!(rest, b"");
        wait_for_idle(&relays);
    }

    #[test]
    fn waits_for_a_starting_service() {
        let dir = std::env::temp_dir().join(format!("hafen-relay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("s.sock");
        let _ = std::fs::remove_file(&path);
        let missing = connect_when_ready(&path, Duration::ZERO, Duration::from_millis(1));
        assert_eq!(missing.unwrap_err().kind(), io::ErrorKind::NotFound);

        let listen_at = path.clone();
        let server = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            let listener = std::os::unix::net::UnixListener::bind(&listen_at).expect("bind");
            let (mut stream, _) = listener.accept().expect("accept");
            stream.write_all(b"up").expect("write");
        });
        let mut stream =
            connect_when_ready(&path, Duration::from_secs(5), Duration::from_millis(5))
                .expect("connects once the service listens");
        let mut buf = [0; 2];
        stream.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"up");
        server.join().expect("server");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn limits_concurrent_relays() {
        let relays = Relays::new("test", 1);
        let (host, service) = relay(&relays);
        let (_, client) = UnixStream::pair().expect("pair");
        let (target, _) = UnixStream::pair().expect("pair");
        assert!(relays.spawn(client, move || Ok(target)).is_err());
        assert_eq!(relays.active(), 1);
        drop(host);
        drop(service);
        wait_for_idle(&relays);
        let _second = relay(&relays);
    }
}
