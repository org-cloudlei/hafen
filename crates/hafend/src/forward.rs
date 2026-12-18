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
//!
//! TCP data is copied in one of two ways ([`TcpCopy`]). By default both directions of a
//! connection are copied by one task on the daemon's single-threaded runtime: per direction a
//! read and a write take turns on one thread. With `--forward-threads` each socket of a
//! connection is served by its own thread of a small pool, so a direction's read (on the thread of
//! its source) and write (on the thread of its destination) overlap. `bench/network.md` has the
//! measurements behind both.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr};
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use hafen_api_docker::networks::ports::{PortRequest, Protocol, host_addresses};
use socket2::{Domain, SockRef, Socket, Type};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

/// Copy buffer per direction of a TCP connection. Larger than tokio's 8 KiB default: the
/// forwarder is throughput-bound (`bench/network.md`).
const TCP_BUFFER: usize = 256 * 1024;

/// [`TcpCopy::Threads`]: size of one buffer handed from a socket's reader to the other socket's
/// writer. Larger than [`TCP_BUFFER`]: every chunk costs a wakeup of the other thread; 1 MiB
/// measured best (256 KiB lost most of the gain, `bench/network.md`).
const CHUNK: usize = 1024 * 1024;

/// [`TcpCopy::Threads`]: buffers per direction of a connection, so a reader can fill one while the
/// writer sends another. Allocated on the first data in that direction and kept until the
/// connection closes, at most `CHUNK * CHUNKS` (2 MiB) per direction; this bounds what the
/// forwarder holds back from a slow receiver.
const CHUNKS: usize = 2;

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

/// How the data of forwarded TCP connections is copied.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum TcpCopy {
    /// Both directions in one task on the daemon's runtime (`copy_bidirectional`).
    #[default]
    Inline,
    /// Each socket of a connection on its own thread of a pool of this many threads (at least
    /// two), started with the first published TCP port. Idle threads wait in the kernel without
    /// timers.
    Threads(NonZeroUsize),
}

impl TcpCopy {
    /// `--forward-threads`: 0 copies inline, 1 is raised to 2 (a connection needs two threads to
    /// overlap anything).
    pub(crate) fn from_threads(threads: usize) -> Self {
        NonZeroUsize::new(threads).map_or(Self::Inline, |n| {
            Self::Threads(n.max(NonZeroUsize::MIN.saturating_add(1)))
        })
    }
}

/// The running forwarders, by owner (container).
#[derive(Debug, Default)]
pub(crate) struct Forwarder {
    owners: Mutex<HashMap<String, Vec<JoinHandle<()>>>>,
    copy: TcpCopy,
    /// [`TcpCopy::Threads`]: the pool, started with the first TCP listener.
    pool: OnceLock<Arc<CopyPool>>,
}

impl Forwarder {
    pub(crate) fn new(copy: TcpCopy) -> Self {
        Self {
            copy,
            ..Self::default()
        }
    }

    /// The copy threads for a new TCP listener, `None` to copy inline. A pool that cannot be
    /// started (no threads left) falls back to copying inline.
    fn pool(&self) -> Option<Arc<CopyPool>> {
        let TcpCopy::Threads(threads) = self.copy else {
            return None;
        };
        if let Some(pool) = self.pool.get() {
            return Some(Arc::clone(pool));
        }
        match CopyPool::start(threads) {
            Ok(pool) => Some(Arc::clone(self.pool.get_or_init(|| Arc::new(pool)))),
            Err(error) => {
                tracing::warn!(%error, "cannot start the forwarding threads; copying inline");
                None
            }
        }
    }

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
                    tokio::spawn(serve_tcp(listener, guest, self.pool()))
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
async fn serve_tcp(listener: TcpListener, guest: SocketAddr, pool: Option<Arc<CopyPool>>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((client, _)) => {
                    if let Some(pool) = &pool {
                        let pool = Arc::clone(pool);
                        connections.spawn(proxy_tcp_threads(client, guest, pool));
                    } else {
                        connections.spawn(proxy_tcp(client, guest));
                    }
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

/// Threads that copy TCP data ([`TcpCopy::Threads`]), each running a single-threaded runtime
/// that only waits for socket events.
#[derive(Debug)]
struct CopyPool {
    threads: Vec<Handle>,
    next: AtomicUsize,
    /// Dropping the last owner stops every runtime, including on partial startup failure.
    _lifetime: tokio::sync::watch::Sender<()>,
}

impl CopyPool {
    fn start(threads: NonZeroUsize) -> io::Result<Self> {
        let mut handles = Vec::new();
        handles
            .try_reserve_exact(threads.get())
            .map_err(io::Error::other)?;
        let (lifetime, _) = tokio::sync::watch::channel(());
        for index in 0..threads.get() {
            let mut shutdown = lifetime.subscribe();
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name(format!("hafend-fwd-{index}"))
                .spawn(move || {
                    let runtime = match tokio::runtime::Builder::new_current_thread()
                        .enable_io()
                        .build()
                    {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            let _ = sender.send(Err(error));
                            return;
                        }
                    };
                    if sender.send(Ok(runtime.handle().clone())).is_ok() {
                        // The pool owns the only sender. No polling while idle.
                        let _ = runtime.block_on(shutdown.changed());
                    }
                })?;
            let handle = receiver
                .recv()
                .map_err(|_| io::Error::other("the forwarding thread exited"))??;
            handles.push(handle);
        }
        Ok(Self {
            threads: handles,
            next: AtomicUsize::new(0),
            _lifetime: lifetime,
        })
    }

    /// Two different threads for the two sockets of a new connection, spread round-robin.
    fn pair(&self) -> (&Handle, &Handle) {
        let count = self.threads.len();
        let first = self.next.fetch_add(1, Ordering::Relaxed) % count;
        (&self.threads[first], &self.threads[(first + 1) % count])
    }
}

/// A buffer of [`CHUNK`] bytes and how many of them are data.
type Chunk = (Box<[u8]>, usize);

/// Aborts the task when dropped, so a connection that ends (or is aborted) takes both of its
/// sockets' tasks with it.
struct Side(JoinHandle<io::Result<()>>);

impl Drop for Side {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Future for Side {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|joined| joined.unwrap_or_else(|error| Err(io::Error::other(error))))
    }
}

/// [`TcpCopy::Threads`]: the client's socket on one pool thread, the guest's on another. Ends
/// like `copy_bidirectional`: when both directions reached EOF (each passed on as a write
/// shutdown), or at the first error, which closes both sockets.
async fn proxy_tcp_threads(client: TcpStream, guest: SocketAddr, pool: Arc<CopyPool>) {
    let upstream = match TcpStream::connect(guest).await {
        Ok(stream) => stream,
        Err(error) => {
            tracing::debug!(%guest, %error, "cannot reach the published port in the guest");
            return;
        }
    };
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    let (client, upstream) = match (client.into_std(), upstream.into_std()) {
        (Ok(client), Ok(upstream)) => (client, upstream),
        (Err(error), _) | (_, Err(error)) => {
            tracing::debug!(%error, "cannot hand a forwarded connection to its threads");
            return;
        }
    };
    let (to_guest, from_client) = mpsc::channel(CHUNKS);
    let (to_client, from_guest) = mpsc::channel(CHUNKS);
    let (client_recycle, client_buffers) = mpsc::channel(CHUNKS);
    let (guest_recycle, guest_buffers) = mpsc::channel(CHUNKS);
    let (near, far) = pool.pair();
    let near = Side(near.spawn(copy_socket(
        client,
        to_guest,
        client_buffers,
        from_guest,
        guest_recycle,
    )));
    let far = Side(far.spawn(copy_socket(
        upstream,
        to_client,
        guest_buffers,
        from_client,
        client_recycle,
    )));
    if let Err(error) = tokio::try_join!(near, far) {
        tracing::debug!(%guest, %error, "forwarded connection closed");
    }
}

/// One socket of a forwarded connection: what it receives goes to `out` in chunks (buffers come
/// back through `buffers`), what arrives on `incoming` is written to it (buffers go back through
/// `recycle`). Runs on one pool thread; the socket is registered with that thread's runtime.
async fn copy_socket(
    stream: std::net::TcpStream,
    out: mpsc::Sender<Chunk>,
    buffers: mpsc::Receiver<Box<[u8]>>,
    incoming: mpsc::Receiver<Chunk>,
    recycle: mpsc::Sender<Box<[u8]>>,
) -> io::Result<()> {
    let stream = TcpStream::from_std(stream)?;
    tokio::try_join!(
        receive(&stream, out, buffers),
        send(&stream, incoming, recycle)
    )?;
    Ok(())
}

/// Reads `stream` into chunks for the other socket until EOF, which drops `out`.
async fn receive(
    stream: &TcpStream,
    out: mpsc::Sender<Chunk>,
    mut buffers: mpsc::Receiver<Box<[u8]>>,
) -> io::Result<()> {
    let mut allocated = 0;
    let mut spare: Option<Box<[u8]>> = None;
    loop {
        // No buffer is taken (or allocated) while the connection is idle.
        stream.readable().await?;
        let mut buffer = match spare.take() {
            Some(buffer) => buffer,
            None => match buffers.try_recv() {
                Ok(buffer) => buffer,
                Err(_) if allocated < CHUNKS => {
                    allocated += 1;
                    vec![0; CHUNK].into_boxed_slice()
                }
                // Every buffer is on its way to the other socket: wait for the writer (the
                // backpressure that keeps a slow receiver from filling memory).
                Err(_) => match buffers.recv().await {
                    Some(buffer) => buffer,
                    None => return Ok(()),
                },
            },
        };
        let mut len = 0;
        let mut eof = false;
        // Fill the buffer with what is there, so a chunk is one wakeup for the writer.
        while len < buffer.len() {
            match stream.try_read(&mut buffer[len..]) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(read) => len += read,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
        if len == 0 {
            spare = Some(buffer);
        } else if out.send((buffer, len)).await.is_err() {
            // The other socket's task is gone; the connection ends.
            return Ok(());
        }
        if eof {
            return Ok(());
        }
    }
}

/// Writes the chunks from the other socket to `stream`; at their end (EOF there) shuts down the
/// write half, as `copy_bidirectional` does.
async fn send(
    stream: &TcpStream,
    mut incoming: mpsc::Receiver<Chunk>,
    recycle: mpsc::Sender<Box<[u8]>>,
) -> io::Result<()> {
    while let Some((buffer, len)) = incoming.recv().await {
        let mut written = 0;
        while written < len {
            stream.writable().await?;
            match stream.try_write(&buffer[written..len]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(sent) => written += sent,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        // At most `CHUNKS` buffers exist per direction, so there is always room.
        let _ = recycle.try_send(buffer);
    }
    SockRef::from(stream).shutdown(Shutdown::Write)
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

    const MODES: [TcpCopy; 2] = [
        TcpCopy::Inline,
        TcpCopy::Threads(NonZeroUsize::new(2).expect("two")),
    ];

    /// How long a test waits for something the forwarder should do right away.
    const PROMPT: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn dropping_the_copy_pool_stops_its_runtimes() {
        let pool = CopyPool::start(NonZeroUsize::new(2).expect("two")).expect("start");
        let tasks: Vec<_> = pool
            .threads
            .iter()
            .map(|handle| handle.spawn(std::future::pending::<()>()))
            .collect();
        drop(pool);
        for task in tasks {
            let error = tokio::time::timeout(PROMPT, task)
                .await
                .expect("runtime stopped")
                .expect_err("task cancelled");
            assert!(error.is_cancelled());
        }
    }

    /// Publishes `guest` on an ephemeral loopback port.
    fn publish(copy: TcpCopy, guest: SocketAddr) -> (Forwarder, u16) {
        let bound = bind(&request(Protocol::Tcp, LOOPBACK, None)).expect("bound");
        let port = bound.port;
        let forwarder = Forwarder::new(copy);
        forwarder
            .start("c1", bound.listeners, guest)
            .expect("started");
        (forwarder, port)
    }

    async fn connect(port: u16) -> TcpStream {
        TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect")
    }

    #[tokio::test]
    async fn forwards_tcp_connections() {
        for copy in MODES {
            forwards_tcp_connection(copy).await;
        }
    }

    async fn forwards_tcp_connection(copy: TcpCopy) {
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
        let forwarder = Forwarder::new(copy);
        forwarder
            .start("c1", bound.listeners, guest_addr)
            .expect("started");

        let mut client = connect(port).await;
        client.write_all(b"hello").await.expect("write");
        let mut reply = [0; 10];
        client.read_exact(&mut reply).await.expect("read");
        assert_eq!(&reply, b"pong:hello", "{copy:?}");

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
        panic!("the port stayed taken after stop ({copy:?})");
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

    /// A byte pattern that shows reordered, lost or duplicated chunks.
    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| u8::try_from(i % 251).expect("byte").wrapping_add(seed))
            .collect()
    }

    /// A guest that echoes every connection until EOF, then closes.
    async fn echo_guest() -> SocketAddr {
        let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
        let addr = guest.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((stream, _)) = guest.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = stream.into_split();
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                    let _ = write.shutdown().await;
                });
            }
        });
        addr
    }

    /// Parallel connections each carry their own data, intact and in order, in both directions.
    #[tokio::test]
    async fn parallel_connections_keep_their_data() {
        for copy in MODES {
            let (forwarder, port) = publish(copy, echo_guest().await);
            let mut clients = JoinSet::new();
            for seed in 0..8_u8 {
                clients.spawn(async move {
                    let data = pattern(3 * 1024 * 1024 + usize::from(seed), seed);
                    let (mut read, mut write) = connect(port).await.into_split();
                    let sent = data.clone();
                    let writer = tokio::spawn(async move {
                        write.write_all(&sent).await.expect("write");
                        write.shutdown().await.expect("shutdown");
                    });
                    let mut echoed = Vec::new();
                    read.read_to_end(&mut echoed).await.expect("read");
                    writer.await.expect("writer");
                    assert!(echoed == data, "connection {seed} lost its data");
                });
            }
            tokio::time::timeout(Duration::from_secs(60), async {
                while let Some(done) = clients.join_next().await {
                    done.expect("client");
                }
            })
            .await
            .unwrap_or_else(|_| panic!("parallel connections stalled ({copy:?})"));
            forwarder.stop("c1");
        }
    }

    /// A shutdown of one write side reaches the other end while the other direction stays open,
    /// in both directions.
    #[tokio::test]
    async fn half_close_reaches_the_other_side() {
        for copy in MODES {
            let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
            let guest_addr = guest.local_addr().expect("addr");
            let (received, mut count) = mpsc::channel(1);
            tokio::spawn(async move {
                let (mut stream, _) = guest.accept().await.expect("accept");
                // Guest first: says hello and closes its write side, then reads to EOF.
                stream.write_all(b"hello").await.expect("write");
                stream.shutdown().await.expect("shutdown");
                let mut all = Vec::new();
                stream.read_to_end(&mut all).await.expect("read");
                received.send(all.len()).await.expect("report");
            });
            let (_forwarder, port) = publish(copy, guest_addr);
            let mut client = connect(port).await;
            let mut greeting = Vec::new();
            tokio::time::timeout(PROMPT, client.read_to_end(&mut greeting))
                .await
                .expect("EOF from the guest in time")
                .expect("read");
            assert_eq!(greeting, b"hello", "{copy:?}");
            // The client's direction is still open after the guest's EOF.
            let data = pattern(2 * 1024 * 1024, 7);
            client.write_all(&data).await.expect("write after EOF");
            client.shutdown().await.expect("shutdown");
            let got = tokio::time::timeout(PROMPT, count.recv())
                .await
                .expect("guest saw EOF in time");
            assert_eq!(got, Some(data.len()), "{copy:?}");
        }

        // Client first: the guest answers only after the client's EOF.
        for copy in MODES {
            let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
            let guest_addr = guest.local_addr().expect("addr");
            tokio::spawn(async move {
                let (mut stream, _) = guest.accept().await.expect("accept");
                let mut all = Vec::new();
                stream.read_to_end(&mut all).await.expect("read");
                let reply = format!("got {}", all.len());
                stream.write_all(reply.as_bytes()).await.expect("reply");
            });
            let (_forwarder, port) = publish(copy, guest_addr);
            let mut client = connect(port).await;
            client.write_all(&pattern(100_000, 1)).await.expect("write");
            client.shutdown().await.expect("shutdown");
            let mut reply = String::new();
            tokio::time::timeout(PROMPT, client.read_to_string(&mut reply))
                .await
                .expect("reply in time")
                .expect("read");
            assert_eq!(reply, "got 100000", "{copy:?}");
        }
    }

    /// A reset on one side closes the other side's connection.
    #[tokio::test]
    async fn abort_on_either_side_closes_the_other() {
        for copy in MODES {
            // The guest resets the connection.
            let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
            let guest_addr = guest.local_addr().expect("addr");
            tokio::spawn(async move {
                let (stream, _) = guest.accept().await.expect("accept");
                let mut stream = stream;
                let mut byte = [0; 1];
                stream.read_exact(&mut byte).await.expect("read");
                SockRef::from(&stream)
                    .set_linger(Some(Duration::ZERO))
                    .expect("linger");
                drop(stream);
            });
            let (_forwarder, port) = publish(copy, guest_addr);
            let mut client = connect(port).await;
            client.write_all(b"x").await.expect("write");
            let mut rest = Vec::new();
            let closed = tokio::time::timeout(PROMPT, client.read_to_end(&mut rest))
                .await
                .expect("the client's connection closes in time");
            // EOF or a reset, depending on timing; never data or a hang.
            assert!(rest.is_empty(), "{copy:?}: {closed:?}");

            // The client resets the connection.
            let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
            let guest_addr = guest.local_addr().expect("addr");
            let (accepted, mut closed) = mpsc::channel(1);
            tokio::spawn(async move {
                let (mut stream, _) = guest.accept().await.expect("accept");
                let mut rest = Vec::new();
                let result = stream.read_to_end(&mut rest).await;
                accepted.send(result.map(|_| rest.len()).ok()).await.ok();
            });
            let (_forwarder, port) = publish(copy, guest_addr);
            let client = connect(port).await;
            SockRef::from(&client)
                .set_linger(Some(Duration::ZERO))
                .expect("linger");
            drop(client);
            let seen = tokio::time::timeout(PROMPT, closed.recv())
                .await
                .expect("the guest's connection closes in time");
            assert!(matches!(seen, Some(None | Some(0))), "{copy:?}: {seen:?}");
        }
    }

    /// Stopping the owner closes its open connections, not only its listener.
    #[tokio::test]
    async fn stop_closes_open_connections() {
        for copy in MODES {
            let (forwarder, port) = publish(copy, echo_guest().await);
            let mut client = connect(port).await;
            client.write_all(b"ping").await.expect("write");
            let mut echoed = [0; 4];
            client.read_exact(&mut echoed).await.expect("echo");
            forwarder.stop("c1");
            let mut rest = Vec::new();
            let result = tokio::time::timeout(PROMPT, client.read_to_end(&mut rest))
                .await
                .expect("closed in time");
            assert!(rest.is_empty(), "{copy:?}: {result:?}");
        }
    }

    /// A port whose guest side is not listening accepts and closes the connection.
    #[tokio::test]
    async fn unreachable_guest_closes_the_connection() {
        for copy in MODES {
            // A port that was free a moment ago and has no listener now.
            let free = std::net::TcpListener::bind("127.0.0.1:0").expect("probe");
            let guest_addr = free.local_addr().expect("addr");
            drop(free);
            let (_forwarder, port) = publish(copy, guest_addr);
            let mut client = connect(port).await;
            let mut rest = Vec::new();
            let result = tokio::time::timeout(PROMPT, client.read_to_end(&mut rest))
                .await
                .expect("closed in time");
            assert!(rest.is_empty(), "{copy:?}: {result:?}");
        }
    }

    /// A guest that does not read stalls the client instead of filling the daemon's memory: the
    /// forwarder holds back at most its buffers (plus the kernel's socket buffers).
    #[tokio::test]
    async fn slow_receiver_pushes_back() {
        for copy in MODES {
            let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
            let guest_addr = guest.local_addr().expect("addr");
            let (accepted, mut stream) = mpsc::channel(1);
            tokio::spawn(async move {
                let (stream, _) = guest.accept().await.expect("accept");
                accepted.send(stream).await.ok();
            });
            let (_forwarder, port) = publish(copy, guest_addr);
            let mut client = connect(port).await;
            let mut guest_stream = tokio::time::timeout(PROMPT, stream.recv())
                .await
                .expect("accepted in time")
                .expect("stream");
            let chunk = vec![7; 64 * 1024];
            let mut sent = 0_usize;
            // Write until the path is full: no progress for a while.
            while let Ok(written) =
                tokio::time::timeout(Duration::from_millis(500), client.write(&chunk)).await
            {
                sent += written.expect("write");
                assert!(
                    sent < 256 * 1024 * 1024,
                    "{copy:?}: no backpressure after {sent} bytes"
                );
            }
            // Everything sent arrives once the guest reads.
            client.shutdown().await.expect("shutdown");
            let mut all = Vec::new();
            tokio::time::timeout(PROMPT, guest_stream.read_to_end(&mut all))
                .await
                .expect("drained in time")
                .expect("read");
            assert_eq!(all.len(), sent, "{copy:?}");
        }
    }

    /// Forwarding throughput on this machine's loopback, for `bench/network.md` (#79). Not a
    /// test: `cargo test --release -p hafend -- --ignored --nocapture forward_throughput`.
    ///
    /// A stand-in guest (sink and source on `127.0.0.1`) behind the forwarder on a
    /// single-threaded runtime of its own thread, as in `hafend`; clients on their own threads.
    /// The modes alternate in ABBA order per round. Environment: `FWD_SECONDS` per sample
    /// (default 2), `FWD_ROUNDS` (default 6), `FWD_STREAMS` (default 1), `FWD_BUFFER` client
    /// buffer in bytes (default 1 MiB), `FWD_THREADS` for the threaded mode (default 2).
    #[test]
    #[ignore = "benchmark; run explicitly"]
    fn forward_throughput() {
        bench::run();
    }

    mod bench {
        use std::io::{Read as _, Write as _};
        use std::net::{Shutdown, TcpListener, TcpStream};
        use std::thread;
        use std::time::Instant;

        use super::super::*;

        fn env(name: &str, default: usize) -> usize {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(default)
        }

        /// The stand-in guest: a sink (reads to EOF, then closes), a source (writes zeros) and a
        /// port that only holds its connections open (one thread for all).
        fn guest(buffer: usize) -> [SocketAddr; 3] {
            let sink = TcpListener::bind("127.0.0.1:0").expect("sink");
            let source = TcpListener::bind("127.0.0.1:0").expect("source");
            let idle = TcpListener::bind("127.0.0.1:0").expect("idle");
            let addrs = [
                sink.local_addr().expect("addr"),
                source.local_addr().expect("addr"),
                idle.local_addr().expect("addr"),
            ];
            thread::spawn(move || {
                let held: Vec<_> = idle.incoming().collect();
                drop(held);
            });
            thread::spawn(move || {
                for stream in sink.incoming() {
                    let mut stream = stream.expect("accept");
                    thread::spawn(move || {
                        let mut buf = vec![0; buffer];
                        while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
                    });
                }
            });
            thread::spawn(move || {
                for stream in source.incoming() {
                    let mut stream = stream.expect("accept");
                    thread::spawn(move || {
                        let buf = vec![0; buffer];
                        while stream.write_all(&buf).is_ok() {}
                    });
                }
            });
            addrs
        }

        /// One stream's bytes per second: upload to `port` for `seconds`, waiting until the
        /// sink has everything (its close), or download for `seconds`.
        fn stream(port: u16, upload: bool, buffer: usize, seconds: Duration) -> f64 {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
            let mut buf = vec![0; buffer];
            let mut bytes = 0_u64;
            let start = Instant::now();
            while start.elapsed() < seconds {
                if upload {
                    stream.write_all(&buf).expect("upload");
                    bytes += buf.len() as u64;
                } else {
                    let n = stream.read(&mut buf).expect("download");
                    assert_ne!(n, 0, "source closed");
                    bytes += n as u64;
                }
            }
            if upload {
                stream.shutdown(Shutdown::Write).expect("shutdown");
                assert_eq!(stream.read(&mut buf).expect("sink close"), 0);
            }
            #[expect(clippy::cast_precision_loss, reason = "a rate, far below 2^52 bytes")]
            let bits = bytes as f64 * 8e-9;
            bits / start.elapsed().as_secs_f64()
        }

        fn sample(
            port: u16,
            upload: bool,
            streams: usize,
            buffer: usize,
            seconds: Duration,
        ) -> f64 {
            let runs: Vec<_> = (0..streams)
                .map(|_| thread::spawn(move || stream(port, upload, buffer, seconds)))
                .collect();
            runs.into_iter()
                .map(|run| run.join().expect("stream"))
                .sum()
        }

        /// CPU seconds of this process's threads whose name starts with `prefix` (Linux only).
        fn cpu(prefixes: &[&str]) -> Option<f64> {
            if !cfg!(target_os = "linux") {
                return None;
            }
            let mut ticks = 0_u64;
            // Client threads come and go; the forwarder's stay.
            for task in std::fs::read_dir("/proc/self/task").ok()?.flatten() {
                let path = task.path();
                let Ok(comm) = std::fs::read_to_string(path.join("comm")) else {
                    continue;
                };
                if !prefixes.iter().any(|p| comm.starts_with(p)) {
                    continue;
                }
                let stat = std::fs::read_to_string(path.join("stat")).ok()?;
                // Fields after the command's closing parenthesis; utime and stime are 14 and 15.
                let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
                ticks +=
                    fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
            }
            // USER_HZ is 100 on every Linux this runs on.
            #[expect(clippy::cast_precision_loss, reason = "CPU ticks, far below 2^52")]
            Some(ticks as f64 / 100.0)
        }

        /// Context switches of this process's threads whose name starts with `prefix` (Linux
        /// only): every wakeup of a thread is one.
        fn switches(prefixes: &[&str]) -> Option<u64> {
            if !cfg!(target_os = "linux") {
                return None;
            }
            let mut total = 0;
            for task in std::fs::read_dir("/proc/self/task").ok()?.flatten() {
                let path = task.path();
                let Ok(comm) = std::fs::read_to_string(path.join("comm")) else {
                    continue;
                };
                if !prefixes.iter().any(|p| comm.starts_with(p)) {
                    continue;
                }
                let status = std::fs::read_to_string(path.join("status")).ok()?;
                for line in status.lines() {
                    if let Some(value) = line
                        .strip_prefix("voluntary_ctxt_switches:")
                        .or_else(|| line.strip_prefix("nonvoluntary_ctxt_switches:"))
                    {
                        total += value.trim().parse::<u64>().ok()?;
                    }
                }
            }
            Some(total)
        }

        /// Resident memory of the process in KiB (Linux only).
        fn rss_kib() -> Option<u64> {
            let status = std::fs::read_to_string("/proc/self/status").ok()?;
            let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
            line.split_whitespace().nth(1)?.parse().ok()
        }

        fn median(values: &mut [f64]) -> f64 {
            values.sort_by(f64::total_cmp);
            let mid = values.len() / 2;
            if values.len().is_multiple_of(2) {
                f64::midpoint(values[mid - 1], values[mid])
            } else {
                values[mid]
            }
        }

        const NAMES: [&str; 2] = ["inline", "threads"];
        const FORWARDER_THREADS: [&str; 2] = ["fwd-daemon", "hafend-fwd"];
        /// Connections held open per mode for the idle check.
        const IDLE: usize = 256;

        /// The published ports of one mode: sink, source, idle holder.
        type Ports = [u16; 3];

        /// Publishes `targets` once per mode on the daemon's runtime: one thread, as `hafend`'s
        /// `main`.
        fn daemon(targets: [SocketAddr; 3], threads: usize) -> Vec<Ports> {
            let (ports_tx, ports_rx) = std::sync::mpsc::channel();
            thread::Builder::new()
                .name(FORWARDER_THREADS[0].to_owned())
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("runtime");
                    runtime.block_on(async move {
                        let mut forwarders = Vec::new();
                        let mut ports = Vec::new();
                        for copy in [TcpCopy::Inline, TcpCopy::from_threads(threads)] {
                            let forwarder = Forwarder::new(copy);
                            let mut mode = [0; 3];
                            for (port, guest) in mode.iter_mut().zip(targets) {
                                let bound =
                                    bind(&super::request(Protocol::Tcp, super::LOOPBACK, None))
                                        .expect("bound");
                                *port = bound.port;
                                forwarder
                                    .start("bench", bound.listeners, guest)
                                    .expect("start");
                            }
                            ports.push(mode);
                            forwarders.push(forwarder);
                        }
                        ports_tx.send(ports).expect("ports");
                        std::future::pending::<()>().await;
                    });
                })
                .expect("daemon thread");
            ports_rx.recv().expect("ports")
        }

        struct Load {
            seconds: Duration,
            streams: usize,
            buffer: usize,
        }

        /// Per mode: upload and download Gbit/s, upload and download forwarder CPU s per GB.
        fn throughput(modes: &[Ports], load: &Load, rounds: usize) -> Vec<[Vec<f64>; 4]> {
            let mut results = vec![[Vec::new(), Vec::new(), Vec::new(), Vec::new()]; modes.len()];
            // Warm-up, not counted.
            for &[up, down, _] in modes {
                let warm = Duration::from_millis(500);
                sample(up, true, load.streams, load.buffer, warm);
                sample(down, false, load.streams, load.buffer, warm);
            }
            for round in 0..rounds {
                let order = if round % 2 == 0 { [0, 1] } else { [1, 0] };
                for index in order {
                    let [up, down, _] = modes[index];
                    for (slot, upload, port) in [(0, true, up), (1, false, down)] {
                        let before = cpu(&FORWARDER_THREADS);
                        let start = Instant::now();
                        let gbits = sample(port, upload, load.streams, load.buffer, load.seconds);
                        let gigabytes = gbits / 8.0 * start.elapsed().as_secs_f64();
                        let cpu_per_gb = before
                            .zip(cpu(&FORWARDER_THREADS))
                            .map_or(f64::NAN, |(a, b)| (b - a) / gigabytes);
                        results[index][slot].push(gbits);
                        results[index][slot + 2].push(cpu_per_gb);
                        println!(
                            "round {round} {:>7} {:>8} {gbits:7.2} Gbit/s  {cpu_per_gb:5.3} CPU-s/GB",
                            NAMES[index],
                            if upload { "Mac→ctr" } else { "ctr→Mac" },
                        );
                    }
                }
            }
            results
        }

        /// Open connections without data: memory per connection, and no wakeups.
        fn idle(modes: &[Ports]) {
            // Freed memory is reused by the next mode, so each mode's first measurement in a
            // process is the one to compare: `FWD_IDLE_FIRST=threads` swaps the order.
            let mut order = [0, 1];
            if std::env::var("FWD_IDLE_FIRST").is_ok_and(|first| first == "threads") {
                order.reverse();
            }
            for index in order {
                let [_, _, port] = modes[index];
                let before = rss_kib();
                let held: Vec<_> = (0..IDLE)
                    .map(|_| TcpStream::connect(("127.0.0.1", port)).expect("connect"))
                    .collect();
                thread::sleep(Duration::from_secs(1));
                let grown = before.zip(rss_kib()).map_or("n/a".to_owned(), |(a, b)| {
                    format!("{:+}", i128::from(b) - i128::from(a))
                });
                let woken = switches(&FORWARDER_THREADS);
                thread::sleep(Duration::from_secs(5));
                let woken = woken
                    .zip(switches(&FORWARDER_THREADS))
                    .map_or("n/a".to_owned(), |(a, b)| (b - a).to_string());
                println!(
                    "idle {:>7}: {IDLE} open connections, RSS {grown} KiB, \
                     forwarder wakeups in 5 s: {woken}",
                    NAMES[index],
                );
                drop(held);
            }
        }

        pub(super) fn run() {
            let load = Load {
                seconds: Duration::from_secs(env("FWD_SECONDS", 2) as u64),
                streams: env("FWD_STREAMS", 1),
                buffer: env("FWD_BUFFER", 1 << 20),
            };
            // `FWD_ROUNDS=0` only measures idle connections.
            let rounds = env("FWD_ROUNDS", 6);
            let modes = daemon(guest(load.buffer), env("FWD_THREADS", 2));
            println!(
                "forward_throughput: {} stream(s), {} s per sample, {} KiB client buffer, \
                 {rounds} rounds (ABBA); forwarder CPU in s per GB (Linux only)",
                load.streams,
                load.seconds.as_secs(),
                load.buffer / 1024
            );
            let mut results = throughput(&modes, &load, rounds);
            if rounds > 0 {
                println!("median   mode  Mac→ctr  ctr→Mac (Gbit/s)  CPU-s/GB up / down  min, max");
                for (name, [up, down, cpu_up, cpu_down]) in NAMES.iter().zip(&mut results) {
                    let (low, high) = (
                        |v: &[f64]| v.iter().copied().fold(f64::INFINITY, f64::min),
                        |v: &[f64]| v.iter().copied().fold(0.0, f64::max),
                    );
                    println!(
                        "median {name:>7} {:8.2} {:8.2}          {:5.3} / {:5.3}  \
                         up {:.2}–{:.2}, down {:.2}–{:.2}",
                        median(up),
                        median(down),
                        median(cpu_up),
                        median(cpu_down),
                        low(up),
                        high(up),
                        low(down),
                        high(down),
                    );
                }
            }
            idle(&modes);
        }
    }
}
