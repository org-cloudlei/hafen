//! Registry connections for the host (`REGISTRY_PORT`): one TCP or TLS connection to a registry
//! per vsock connection, whose plaintext is relayed to the host.
//!
//! containerd's API covers pulls, but not every registry call Docker makes: `docker pull
//! --all-tags` first lists the repository's tags (`GET /v2/<name>/tags/list`). `hafend` speaks
//! that HTTP itself, but it has no TLS stack and should use the same network path as containerd's
//! pulls (the guest's uplink, DNS and CA bundle). So the host sends `RegistryDial` (host, port,
//! TLS or not), `hafen-init` connects, verifies the server's certificate against
//! [`CA_BUNDLE`] with rustls, answers `RegistryDialed`, and from then on relays plaintext. It
//! knows nothing about HTTP, registries or credentials: those stay on the host.
//!
//! Each connection runs on its own small thread that sleeps in `poll(2)` over the vsock socket
//! and the TCP socket: no CPU while idle, no timers besides the idle limit. A connection idle for
//! [`IDLE_TIMEOUT`] is closed.

use hafen_guest_api::v1::RegistryDial;

/// The CA bundle of the root file system (Debian's `ca-certificates`), also what containerd uses.
pub const CA_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

/// Longest DNS name.
const MAX_HOST_LEN: usize = 253;

/// Where to connect, checked: `host` without brackets, a port that is not 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub tls: bool,
}

/// Checks a `RegistryDial` from the host.
pub fn target(dial: &RegistryDial) -> Result<Target, String> {
    let host = dial.host.as_str();
    if host.is_empty() || host.len() > MAX_HOST_LEN {
        return Err(format!("invalid registry host {host:?}"));
    }
    // DNS names and IPv4/IPv6 addresses (without brackets) only: nothing a resolver could read
    // as something else.
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'_'))
    {
        return Err(format!("invalid registry host {host:?}"));
    }
    let port = u16::try_from(dial.port)
        .ok()
        .filter(|&port| port != 0)
        .ok_or_else(|| format!("invalid registry port {}", dial.port))?;
    Ok(Target {
        host: host.to_owned(),
        port,
        tls: dial.tls,
    })
}

#[cfg(target_os = "linux")]
pub use self::linux::Sessions;

#[cfg(target_os = "linux")]
mod linux {
    use std::io::{self, ErrorKind, Read, Write};
    use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs as _};
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    use hafen_guest_api::v1::{RegistryDial, RegistryDialed};
    use hafen_guest_api::{FrameDecoder, encode_frame};
    use nix::errno::Errno;
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use rustls::pki_types::pem::PemObject as _;
    use rustls::pki_types::{CertificateDer, ServerName};
    use rustls::{ClientConfig, ClientConnection, RootCertStore};
    use tracing::{debug, warn};

    use super::{CA_BUNDLE, Target, target};

    /// Stack of a connection thread; rustls' state and the buffers live on the heap.
    const STACK_SIZE: usize = 256 * 1024;

    /// How long the host may take to send `RegistryDial`.
    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

    /// How long connecting to one address and the TLS handshake may take.
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

    /// A connection with no traffic in either direction for this long is closed.
    const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

    /// Largest read at a time.
    const READ_LEN: usize = 16 << 10;

    /// The running connections, at most `max` at a time.
    #[derive(Debug, Clone)]
    pub struct Sessions {
        active: Arc<AtomicUsize>,
        max: usize,
    }

    struct Slot(Arc<AtomicUsize>);

    impl Drop for Slot {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl Sessions {
        #[must_use]
        pub fn new(max: usize) -> Self {
            Self {
                active: Arc::new(AtomicUsize::new(0)),
                max,
            }
        }

        /// Serves `socket` (an accepted `REGISTRY_PORT` connection) on a new thread; returns at
        /// once. Fails if `max` connections run already; the socket is closed then.
        pub fn spawn(&self, socket: OwnedFd) -> io::Result<()> {
            let taken = self
                .active
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                    (n < self.max).then_some(n + 1)
                });
            if taken.is_err() {
                return Err(io::Error::other(format!(
                    "{} registry connections already open",
                    self.max
                )));
            }
            let slot = Slot(Arc::clone(&self.active));
            thread::Builder::new()
                .name("registry".to_owned())
                .stack_size(STACK_SIZE)
                .spawn(move || {
                    if let Err(error) = session(UnixStream::from(socket)) {
                        debug!(%error, "registry connection ended with an error");
                    }
                    drop(slot);
                })
                .map(drop)
        }
    }

    /// rustls' client configuration with the roots of [`CA_BUNDLE`], built once.
    fn tls_config() -> Result<Arc<ClientConfig>, String> {
        static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
        CONFIG
            .get_or_init(|| {
                let mut roots = RootCertStore::empty();
                let certificates = CertificateDer::pem_file_iter(CA_BUNDLE)
                    .map_err(|error| format!("cannot read {CA_BUNDLE}: {error}"))?;
                for certificate in certificates {
                    let certificate =
                        certificate.map_err(|error| format!("cannot read {CA_BUNDLE}: {error}"))?;
                    // Moby and Go skip certificates they cannot parse, too.
                    if let Err(error) = roots.add(certificate) {
                        debug!(%error, "skipping a CA certificate");
                    }
                }
                if roots.is_empty() {
                    return Err(format!("{CA_BUNDLE} holds no CA certificates"));
                }
                #[allow(
                    deprecated,
                    reason = "ring offers no post-quantum key exchange; aws-lc-rs would need cmake \
                              in every guest build, and classical X25519/ECDHE is what registries \
                              accept today"
                )]
                let provider = Arc::new(rustls::crypto::ring::default_provider());
                let mut config = ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .map_err(|error| error.to_string())?
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                config.alpn_protocols = vec![b"http/1.1".to_vec()];
                Ok(Arc::new(config))
            })
            .clone()
    }

    /// Reads the `RegistryDial` frame within [`HANDSHAKE_TIMEOUT`].
    fn handshake(socket: &mut UnixStream) -> io::Result<RegistryDial> {
        socket.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        let mut decoder = FrameDecoder::new();
        let mut buf = [0; 512];
        loop {
            if let Some(dial) = decoder
                .next_frame::<RegistryDial>()
                .map_err(io::Error::other)?
            {
                if decoder.buffered() > 0 {
                    return Err(io::Error::other(
                        "data after RegistryDial before the answer",
                    ));
                }
                socket.set_read_timeout(None)?;
                return Ok(dial);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(ErrorKind::TimedOut, "no RegistryDial"));
            }
            match socket.read(&mut buf) {
                Ok(0) => return Err(io::Error::from(ErrorKind::UnexpectedEof)),
                Ok(n) => decoder.push(&buf[..n]),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Connects to the first address of `target` that answers.
    fn connect(target: &Target) -> Result<TcpStream, String> {
        let addresses: Vec<SocketAddr> = match target.host.parse::<IpAddr>() {
            Ok(ip) => vec![SocketAddr::new(ip, target.port)],
            Err(_) => (target.host.as_str(), target.port)
                .to_socket_addrs()
                .map_err(|error| format!("cannot resolve {}: {error}", target.host))?
                .collect(),
        };
        let mut last = format!("{} has no addresses", target.host);
        for address in addresses {
            match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
                Ok(stream) => return Ok(stream),
                Err(error) => last = format!("cannot connect to {address}: {error}"),
            }
        }
        Err(last)
    }

    /// The TLS client of `target`, after a complete handshake on `tcp`.
    fn tls_handshake(target: &Target, tcp: &mut TcpStream) -> Result<ClientConnection, String> {
        let name = ServerName::try_from(target.host.clone())
            .map_err(|error| format!("invalid server name {}: {error}", target.host))?;
        let mut tls = ClientConnection::new(tls_config()?, name)
            .map_err(|error| format!("cannot start TLS: {error}"))?;
        tcp.set_read_timeout(Some(CONNECT_TIMEOUT))
            .and_then(|()| tcp.set_write_timeout(Some(CONNECT_TIMEOUT)))
            .map_err(|error| error.to_string())?;
        while tls.is_handshaking() {
            tls.complete_io(tcp).map_err(|error| {
                format!(
                    "TLS handshake with {}:{} failed: {error}",
                    target.host, target.port
                )
            })?;
        }
        tcp.set_read_timeout(None)
            .and_then(|()| tcp.set_write_timeout(None))
            .map_err(|error| error.to_string())?;
        Ok(tls)
    }

    fn answer(socket: &mut UnixStream, error: String) -> io::Result<()> {
        let frame = encode_frame(&RegistryDialed { error }).map_err(io::Error::other)?;
        socket.write_all(&frame)
    }

    fn session(mut socket: UnixStream) -> io::Result<()> {
        let dial = handshake(&mut socket)?;
        let target = match target(&dial) {
            Ok(target) => target,
            Err(error) => return answer(&mut socket, error),
        };
        let opened = connect(&target).and_then(|mut tcp| {
            let tls = if target.tls {
                Some(tls_handshake(&target, &mut tcp)?)
            } else {
                None
            };
            Ok((tcp, tls))
        });
        let (tcp, tls) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                debug!(host = target.host, port = target.port, %error, "registry dial failed");
                return answer(&mut socket, error);
            }
        };
        answer(&mut socket, String::new())?;
        debug!(
            host = target.host,
            port = target.port,
            tls = target.tls,
            "registry connected"
        );
        relay(socket, tcp, tls)
    }

    /// Copies plaintext between the host (`socket`) and the registry (`tcp`, through `tls` if
    /// set) until the registry closes its side, or the host closed its side and the registry
    /// answered, or nothing happened for [`IDLE_TIMEOUT`].
    fn relay(
        mut socket: UnixStream,
        mut tcp: TcpStream,
        mut tls: Option<ClientConnection>,
    ) -> io::Result<()> {
        let mut buf = vec![0; READ_LEN];
        let mut host_open = true;
        loop {
            if let Some(tls) = &mut tls {
                while tls.wants_write() {
                    tls.write_tls(&mut tcp)?;
                }
            }
            let mut fds = vec![PollFd::new(tcp.as_fd(), PollFlags::POLLIN)];
            if host_open {
                fds.push(PollFd::new(socket.as_fd(), PollFlags::POLLIN));
            }
            let timeout = PollTimeout::try_from(IDLE_TIMEOUT).unwrap_or(PollTimeout::MAX);
            match poll(&mut fds, timeout) {
                Ok(0) => {
                    warn!("closing an idle registry connection");
                    return Ok(());
                }
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(error) => return Err(error.into()),
            }
            let ready = |fd: &PollFd<'_>| fd.revents().is_some_and(|r| !r.is_empty());
            let registry_ready = ready(&fds[0]);
            let host_ready = host_open && ready(&fds[1]);
            drop(fds);

            if host_ready {
                let n = read(&mut socket, &mut buf)?;
                if n == 0 {
                    host_open = false;
                    match &mut tls {
                        Some(tls) => tls.send_close_notify(),
                        None => tcp.shutdown(Shutdown::Write)?,
                    }
                } else {
                    match &mut tls {
                        Some(tls) => tls.writer().write_all(&buf[..n])?,
                        None => tcp.write_all(&buf[..n])?,
                    }
                }
            }
            if registry_ready && !from_registry(&mut tcp, tls.as_mut(), &mut socket, &mut buf)? {
                // The registry is done: so is the host's side.
                let _ = socket.shutdown(Shutdown::Write);
                return Ok(());
            }
        }
    }

    /// Passes what the registry sent on to the host; `false` once the registry closed.
    fn from_registry(
        tcp: &mut TcpStream,
        tls: Option<&mut ClientConnection>,
        socket: &mut UnixStream,
        buf: &mut [u8],
    ) -> io::Result<bool> {
        let Some(tls) = tls else {
            let n = read(tcp, buf)?;
            if n > 0 {
                socket.write_all(&buf[..n])?;
            }
            return Ok(n > 0);
        };
        let n = match tls.read_tls(tcp) {
            Ok(n) => n,
            Err(error) if error.kind() == ErrorKind::Interrupted => return Ok(true),
            Err(error) => return Err(error),
        };
        let state = tls.process_new_packets().map_err(io::Error::other)?;
        let mut left = state.plaintext_bytes_to_read();
        while left > 0 {
            let n = tls.reader().read(buf)?;
            if n == 0 {
                break;
            }
            socket.write_all(&buf[..n])?;
            left = left.saturating_sub(n);
        }
        Ok(n > 0 && !state.peer_has_closed())
    }

    fn read(stream: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match stream.read(buf) {
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                // A reset after the host's request ends the connection like a close.
                Err(error) if error.kind() == ErrorKind::ConnectionReset => return Ok(0),
                result => return result,
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::net::TcpListener;

        use super::*;

        /// Runs a session on one end of a socket pair; the other end plays the host.
        fn host_side() -> UnixStream {
            let (host, guest) = UnixStream::pair().expect("socket pair");
            thread::spawn(move || {
                let _ = session(guest);
            });
            host.set_read_timeout(Some(Duration::from_secs(20)))
                .expect("timeout");
            host
        }

        fn dial(host: &mut UnixStream, target: &str, port: u16, tls: bool) -> RegistryDialed {
            let frame = encode_frame(&RegistryDial {
                host: target.to_owned(),
                port: u32::from(port),
                tls,
            })
            .expect("frame");
            host.write_all(&frame).expect("send RegistryDial");
            let mut header = [0; hafen_guest_api::HEADER_LEN];
            host.read_exact(&mut header).expect("answer header");
            let len = usize::try_from(u32::from_be_bytes(header)).expect("length");
            let mut payload = vec![0; len];
            host.read_exact(&mut payload).expect("answer");
            let mut decoder = FrameDecoder::new();
            decoder.push(&header);
            decoder.push(&payload);
            decoder
                .next_frame::<RegistryDialed>()
                .expect("RegistryDialed")
                .expect("a whole frame")
        }

        #[test]
        fn relays_plain_tcp_until_the_server_closes() {
            let server = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = server.local_addr().expect("address").port();
            let echo = thread::spawn(move || {
                let (mut stream, _) = server.accept().expect("accept");
                let mut request = [0; 4];
                stream.read_exact(&mut request).expect("request");
                assert_eq!(&request, b"ping");
                stream.write_all(b"pong").expect("reply");
            });
            let mut host = host_side();
            assert_eq!(dial(&mut host, "127.0.0.1", port, false).error, "");
            host.write_all(b"ping").expect("send");
            let mut reply = Vec::new();
            host.read_to_end(&mut reply)
                .expect("read until the relay closes");
            assert_eq!(reply, b"pong");
            echo.join().expect("server");
        }

        #[test]
        fn a_failed_tls_handshake_is_reported() {
            // A server that closes at once: no TLS server, whatever the CA bundle holds.
            let server = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = server.local_addr().expect("address").port();
            thread::spawn(move || drop(server.accept()));
            let mut host = host_side();
            let answer = dial(&mut host, "127.0.0.1", port, true);
            assert_ne!(answer.error, "", "a handshake that cannot succeed");
        }

        #[test]
        fn bad_targets_and_closed_ports_are_reported() {
            let mut host = host_side();
            let answer = dial(&mut host, "a b", 443, false);
            assert!(
                answer.error.contains("invalid registry host"),
                "{}",
                answer.error
            );

            let unused = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = unused.local_addr().expect("address").port();
            drop(unused);
            let mut host = host_side();
            let answer = dial(&mut host, "127.0.0.1", port, false);
            assert!(answer.error.contains("cannot connect"), "{}", answer.error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dial(host: &str, port: u32) -> RegistryDial {
        RegistryDial {
            host: host.to_owned(),
            port,
            tls: true,
        }
    }

    #[test]
    fn targets_are_checked() {
        assert_eq!(
            target(&dial("registry-1.docker.io", 443)),
            Ok(Target {
                host: "registry-1.docker.io".into(),
                port: 443,
                tls: true
            })
        );
        assert!(target(&dial("192.168.64.1", 5000)).is_ok());
        assert!(target(&dial("fd00::1", 5000)).is_ok());
        for bad in ["", "a b", "a/b", "[::1]", "a\n", "a@b"] {
            assert!(target(&dial(bad, 443)).is_err(), "{bad:?}");
        }
        assert!(target(&dial(&"a".repeat(254), 443)).is_err());
        assert!(target(&dial("a", 0)).is_err());
        assert!(target(&dial("a", 70_000)).is_err());
    }
}
