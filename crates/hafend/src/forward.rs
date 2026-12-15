//! Published ports on the Mac: listeners on the host's addresses that forward to the guest.
//!
//! Inside the VM, published ports need no proxy: `hafen-init` forwards traffic that reaches the
//! guest's own address to the container with nftables DNAT in the kernel. What reaches the guest
//! address from the Mac, though, is only the VZ NAT subnet (`192.168.64.0/24`): `localhost` and
//! the Mac's LAN addresses need a socket on the host. Without the vmnet entitlement (#19) and a
//! route helper (#20) that cannot be done in the kernel, so `hafend` forwards these ports in user
//! space, one TCP connection or UDP flow at a time, to the guest address, where the DNAT rule
//! takes over. `bench/network.md` has the cost of this hop.
//!
//! Listeners are bound before the guest learns about the port, so a port that is taken on the
//! Mac fails the container start the way Docker's does. Nothing here runs while no port is
//! published; a published port costs one idle task per listener.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use hafen_api_docker::networks::ports::{PortRequest, Protocol, host_addresses};
use socket2::{Domain, Socket, Type};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::task::{JoinHandle, JoinSet};

/// Copy buffer per direction of a TCP connection. Larger than tokio's 8 KiB default: the
/// forwarder is throughput-bound (`bench/network.md`).
const TCP_BUFFER: usize = 256 * 1024;

/// A UDP flow without traffic in either direction for this long is closed (the timeout of
/// Docker's userland proxy).
const UDP_IDLE: Duration = Duration::from_secs(90);

/// At most this many UDP flows per published port; the oldest idle ones go first.
const MAX_UDP_FLOWS: usize = 1024;

/// Attempts at finding an ephemeral port that is free on every address of a request.
const EPHEMERAL_ATTEMPTS: usize = 16;

/// A bound host socket.
#[derive(Debug)]
pub(crate) enum Listener {
    Tcp(std::net::TcpListener),
    Udp(std::net::UdpSocket),
}

impl Listener {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Tcp(listener) => listener.local_addr(),
            Self::Udp(socket) => socket.local_addr(),
        }
    }
}

/// The sockets of one port request, all on the same port.
#[derive(Debug)]
pub(crate) struct Bound {
    pub(crate) listeners: Vec<Listener>,
    pub(crate) port: u16,
}

impl Bound {
    /// The addresses bound, for `NetworkSettings.Ports`.
    pub(crate) fn addresses(&self) -> Vec<IpAddr> {
        self.listeners
            .iter()
            .filter_map(|l| l.local_addr().ok())
            .map(|a| a.ip())
            .collect()
    }
}

fn socket(address: SocketAddr, protocol: Protocol) -> io::Result<Listener> {
    let (kind, number) = match protocol {
        Protocol::Tcp => (Type::STREAM, socket2::Protocol::TCP),
        Protocol::Udp => (Type::DGRAM, socket2::Protocol::UDP),
    };
    let socket = Socket::new(Domain::for_address(address), kind, Some(number))?;
    if address.is_ipv6() {
        // `::` must not take the IPv4 port, which has its own listener.
        socket.set_only_v6(true)?;
    }
    if protocol == Protocol::Tcp {
        // A restarted container gets its port back while old connections are in TIME_WAIT.
        socket.set_reuse_address(true)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    Ok(match protocol {
        Protocol::Tcp => {
            socket.listen(1024)?;
            Listener::Tcp(socket.into())
        }
        Protocol::Udp => Listener::Udp(socket.into()),
    })
}

/// Binds `addresses` on `port` (0: an ephemeral port, the same for every address). With
/// `ipv6_optional`, an IPv6 address the Mac does not have is skipped.
fn bind_all(
    addresses: &[IpAddr],
    mut port: u16,
    protocol: Protocol,
    ipv6_optional: bool,
) -> Result<Bound, (SocketAddr, io::Error)> {
    let mut listeners = Vec::new();
    for &address in addresses {
        let target = SocketAddr::new(address, port);
        match socket(target, protocol) {
            Ok(listener) => {
                if port == 0 {
                    port = listener
                        .local_addr()
                        .map_err(|error| (target, error))?
                        .port();
                }
                listeners.push(listener);
            }
            Err(error)
                if ipv6_optional
                    && address.is_ipv6()
                    && error.kind() == io::ErrorKind::AddrNotAvailable =>
            {
                tracing::debug!(%target, %error, "no IPv6 on the host; IPv4 only");
            }
            Err(error) => return Err((target, error)),
        }
    }
    Ok(Bound { listeners, port })
}

/// Binds the host sockets for `request`: its port range in order, or an ephemeral port.
pub(crate) fn bind(request: &PortRequest) -> Result<Bound, String> {
    let addresses = host_addresses(request);
    let ipv6_optional = request.host_ip.is_none();
    let candidates: Vec<u16> = match request.host_ports {
        Some((first, last)) => (first..=last).collect(),
        None => vec![0; EPHEMERAL_ATTEMPTS],
    };
    let mut last = None;
    for port in candidates {
        match bind_all(&addresses, port, request.port.protocol, ipv6_optional) {
            Ok(bound) => return Ok(bound),
            Err(error) => last = Some(error),
        }
    }
    Err(match last {
        Some((address, error)) if error.kind() == io::ErrorKind::AddrInUse => {
            format!("Bind for {address} failed: port is already allocated")
        }
        Some((address, error)) => format!("cannot listen on {address}: {error}"),
        None => "no host port to publish on".to_owned(),
    })
}

/// The running forwarders, by owner (container).
#[derive(Debug, Default)]
pub(crate) struct Forwarder {
    owners: Mutex<HashMap<String, Vec<JoinHandle<()>>>>,
}

impl Forwarder {
    /// Forwards everything that reaches `listeners` to `guest`. Must be called inside the
    /// runtime.
    pub(crate) fn start(
        &self,
        owner: &str,
        listeners: Vec<Listener>,
        guest: SocketAddr,
    ) -> io::Result<()> {
        let mut tasks = Vec::new();
        for listener in listeners {
            let task = match listener {
                Listener::Tcp(listener) => {
                    let listener = TcpListener::from_std(listener)?;
                    tokio::spawn(serve_tcp(listener, guest))
                }
                Listener::Udp(socket) => {
                    let socket = UdpSocket::from_std(socket)?;
                    tokio::spawn(serve_udp(Arc::new(socket), guest))
                }
            };
            tasks.push(task);
        }
        self.owners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(owner.to_owned())
            .or_default()
            .extend(tasks);
        Ok(())
    }

    /// Closes every listener and connection of `owner`.
    pub(crate) fn stop(&self, owner: &str) {
        let tasks = self
            .owners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(owner);
        for task in tasks.into_iter().flatten() {
            task.abort();
        }
    }
}

/// Accepts connections until aborted; dropping the task drops every connection with it.
async fn serve_tcp(listener: TcpListener, guest: SocketAddr) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((client, _)) => {
                    connections.spawn(proxy_tcp(client, guest));
                }
                Err(error) => {
                    // E.g. out of file descriptors: back off instead of spinning.
                    tracing::warn!(%error, "cannot accept a connection on a published port");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

async fn proxy_tcp(mut client: TcpStream, guest: SocketAddr) {
    let mut upstream = match TcpStream::connect(guest).await {
        Ok(stream) => stream,
        Err(error) => {
            tracing::debug!(%guest, %error, "cannot reach the published port in the guest");
            return;
        }
    };
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let _ = tokio::io::copy_bidirectional_with_sizes(
        &mut client,
        &mut upstream,
        TCP_BUFFER,
        TCP_BUFFER,
    )
    .await;
}

/// One client of a UDP port: its own socket towards the guest, so replies find their way back.
#[derive(Debug)]
struct Flow {
    upstream: Arc<UdpSocket>,
    last_active: Arc<Mutex<Instant>>,
    reply: tokio::task::AbortHandle,
}

impl Flow {
    fn touch(&self) {
        *self
            .last_active
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    fn idle_since(&self) -> Instant {
        *self
            .last_active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Relays datagrams until aborted.
async fn serve_udp(socket: Arc<UdpSocket>, guest: SocketAddr) {
    let mut flows: HashMap<SocketAddr, Flow> = HashMap::new();
    let mut replies = JoinSet::new();
    let mut buffer = vec![0; 65_536];
    loop {
        tokio::select! {
            received = socket.recv_from(&mut buffer) => {
                let (len, client) = match received {
                    Ok(received) => received,
                    Err(error) => {
                        tracing::debug!(%error, "published UDP port");
                        continue;
                    }
                };
                if flows.get(&client).is_some_and(|flow| flow.reply.is_finished()) {
                    flows.remove(&client);
                }
                if !flows.contains_key(&client) {
                    if flows.len() >= MAX_UDP_FLOWS {
                        evict_oldest(&mut flows);
                    }
                    match open_flow(&socket, client, guest, &mut replies).await {
                        Ok(flow) => {
                            flows.insert(client, flow);
                        }
                        Err(error) => {
                            tracing::debug!(%guest, %error, "cannot open a UDP flow to the guest");
                            continue;
                        }
                    }
                }
                if let Some(flow) = flows.get(&client) {
                    flow.touch();
                    let _ = flow.upstream.send(&buffer[..len]).await;
                }
            }
            Some(_) = replies.join_next(), if !replies.is_empty() => {
                flows.retain(|_, flow| !flow.reply.is_finished());
            }
        }
    }
}

fn evict_oldest(flows: &mut HashMap<SocketAddr, Flow>) {
    if let Some(oldest) = flows
        .iter()
        .min_by_key(|(_, flow)| flow.idle_since())
        .map(|(client, _)| *client)
        && let Some(flow) = flows.remove(&oldest)
    {
        flow.reply.abort();
    }
}

async fn open_flow(
    socket: &Arc<UdpSocket>,
    client: SocketAddr,
    guest: SocketAddr,
    replies: &mut JoinSet<()>,
) -> io::Result<Flow> {
    let any = match guest {
        SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    let upstream = UdpSocket::bind(SocketAddr::new(any, 0)).await?;
    upstream.connect(guest).await?;
    let upstream = Arc::new(upstream);
    let last_active = Arc::new(Mutex::new(Instant::now()));
    let reply = replies.spawn(relay_replies(
        Arc::clone(socket),
        Arc::clone(&upstream),
        client,
        Arc::clone(&last_active),
    ));
    Ok(Flow {
        upstream,
        last_active,
        reply,
    })
}

/// Sends the guest's replies back to `client` until the flow is idle.
async fn relay_replies(
    socket: Arc<UdpSocket>,
    upstream: Arc<UdpSocket>,
    client: SocketAddr,
    last_active: Arc<Mutex<Instant>>,
) {
    let mut buffer = vec![0; 65_536];
    loop {
        let since = *last_active.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(remaining) = UDP_IDLE.checked_sub(since.elapsed()) else {
            return;
        };
        match tokio::time::timeout(remaining, upstream.recv(&mut buffer)).await {
            Ok(Ok(len)) => {
                *last_active.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
                let _ = socket.send_to(&buffer[..len], client).await;
            }
            // The timeout is checked again against the last activity of either direction.
            Err(_) => {}
            Ok(Err(error)) => {
                // E.g. ICMP port unreachable: nothing listens in the container (yet).
                tracing::debug!(%client, %error, "UDP flow to the guest");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use hafen_api_docker::networks::ports::Port;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    fn request(
        protocol: Protocol,
        host_ip: Option<IpAddr>,
        ports: Option<(u16, u16)>,
    ) -> PortRequest {
        PortRequest {
            port: Port {
                number: 80,
                protocol,
            },
            host_ip,
            host_ports: ports,
        }
    }

    const LOOPBACK: Option<IpAddr> = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));

    #[tokio::test]
    async fn forwards_tcp_connections() {
        let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
        let guest_addr = guest.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = guest.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0; 5];
                    if stream.read_exact(&mut buf).await.is_ok() {
                        let _ = stream.write_all(b"pong:").await;
                        let _ = stream.write_all(&buf).await;
                    }
                });
            }
        });

        let bound = bind(&request(Protocol::Tcp, LOOPBACK, None)).expect("bound");
        let port = bound.port;
        assert_ne!(port, 0);
        assert_eq!(bound.addresses(), [IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        let forwarder = Forwarder::default();
        forwarder
            .start("c1", bound.listeners, guest_addr)
            .expect("started");

        let mut client = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        client.write_all(b"hello").await.expect("write");
        let mut reply = [0; 10];
        client.read_exact(&mut reply).await.expect("read");
        assert_eq!(&reply, b"pong:hello");

        // The port is taken while published.
        let taken = bind(&request(Protocol::Tcp, LOOPBACK, Some((port, port))));
        assert!(
            taken
                .as_ref()
                .is_err_and(|e| e.contains("port is already allocated")),
            "{taken:?}"
        );
        forwarder.stop("c1");
        // Stopping closes the listener (the abort lands at the task's next poll).
        for _ in 0..100 {
            if bind(&request(Protocol::Tcp, LOOPBACK, Some((port, port)))).is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the port stayed taken after stop");
    }

    #[tokio::test]
    async fn forwards_udp_datagrams_both_ways() {
        let guest = UdpSocket::bind("127.0.0.1:0").await.expect("guest");
        let guest_addr = guest.local_addr().expect("addr");
        tokio::spawn(async move {
            let mut buf = [0; 64];
            while let Ok((len, from)) = guest.recv_from(&mut buf).await {
                let mut reply = b"echo:".to_vec();
                reply.extend_from_slice(&buf[..len]);
                let _ = guest.send_to(&reply, from).await;
            }
        });
        let bound = bind(&request(Protocol::Udp, LOOPBACK, None)).expect("bound");
        let port = bound.port;
        let forwarder = Forwarder::default();
        forwarder
            .start("c1", bound.listeners, guest_addr)
            .expect("started");

        for name in ["a", "b"] {
            let client = UdpSocket::bind("127.0.0.1:0").await.expect("client");
            client.connect(("127.0.0.1", port)).await.expect("connect");
            client.send(name.as_bytes()).await.expect("send");
            let mut buf = [0; 64];
            let len = tokio::time::timeout(Duration::from_secs(5), client.recv(&mut buf))
                .await
                .expect("reply in time")
                .expect("recv");
            assert_eq!(&buf[..len], format!("echo:{name}").as_bytes());
        }
        forwarder.stop("c1");
    }

    #[tokio::test]
    async fn binds_both_families_on_one_port() {
        let bound = bind(&request(Protocol::Tcp, None, None)).expect("bound");
        let addresses = bound.addresses();
        assert_eq!(addresses[0], IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        // The IPv6 listener exists where the host has IPv6 (every Mac has `::1`).
        if addresses.len() == 2 {
            assert_eq!(addresses[1], IpAddr::V6(Ipv6Addr::UNSPECIFIED));
        }
        let ports: Vec<u16> = bound
            .listeners
            .iter()
            .map(|l| l.local_addr().expect("addr").port())
            .collect();
        assert!(ports.iter().all(|&p| p == bound.port), "{ports:?}");

        // A range skips taken ports.
        let first = bind(&request(Protocol::Udp, LOOPBACK, None)).expect("bound");
        let next = first.port.checked_add(1).expect("port");
        let range = bind(&request(Protocol::Udp, LOOPBACK, Some((first.port, next))));
        match range {
            Ok(bound) => assert_eq!(bound.port, next),
            // The next port may be taken by something else on the machine.
            Err(error) => assert!(error.contains("already allocated"), "{error}"),
        }
    }
}
