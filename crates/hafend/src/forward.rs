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
//! TCP data is copied in one of three ways ([`TcpCopy`]). By default both directions of a
//! connection are copied by one task on the daemon's single-threaded runtime: per direction a
//! read and a write take turns on one thread. With `--forward-threads` each socket of a
//! connection is served by its own thread of a small pool, so a direction's read (on the thread of
//! its source) and write (on the thread of its destination) overlap. With `--forward-offload` a
//! connection starts inline and moves to such a pool only once its download (guest to client)
//! backs up behind the inline copy ([`Offload`]); the pool runs only while a moved connection
//! does. Experimentally, a moved connection can instead get blocking threads of its own
//! ([`Engine::Blocking`], `bulk.rs`).
//! `bench/network.md` has the measurements behind all three.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::mem::MaybeUninit;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr};
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use hafen_api_docker::networks::ports::{PortRequest, Protocol, host_addresses};
use socket2::{Domain, SockRef, Socket, Type};
use tokio::io::{AsyncRead as _, AsyncWrite as _, ReadBuf};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};

mod bulk;
mod lease;

pub(crate) use bulk::Engine;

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
    /// Both directions in one task on the daemon's runtime, as `copy_bidirectional` with
    /// [`TCP_BUFFER`] per direction, taken on that direction's first data ([`Pump`]).
    #[default]
    Inline,
    /// Each socket of a connection on its own thread of a pool of this many threads (at least
    /// two), started with the first published TCP port. Idle threads wait in the kernel without
    /// timers.
    Threads(NonZeroUsize),
    /// Every connection starts inline on the daemon's runtime. One whose download (guest to
    /// client) backs up behind that copy moves, with both directions, to a pool as in
    /// [`Self::Threads`]; see [`Offload`].
    Offload(Offload),
}

/// [`TcpCopy::Offload`]: when a connection leaves the inline copy, and for which threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Offload {
    /// Size of the pool (at least two). It starts with the first connection that moves and
    /// stops when the last moved connection has closed.
    pub(crate) threads: NonZeroUsize,
    /// A connection moves once its download (guest to client) has read this many bytes in
    /// consecutive reads of at least [`BACKLOG_READ`] each: data was waiting every time, so the
    /// single thread is what limits the transfer. Uploads never move a connection: on the Mac
    /// they gained nothing on the threads (`bench/network.md`). 0 moves a connection at its first
    /// read from the guest of any size (tests).
    pub(crate) after: usize,
    /// How a moved connection is copied: on the pool (default) or on blocking threads of its own.
    pub(crate) engine: Engine,
    /// Buffers of a moved connection.
    pub(crate) chunks: Chunks,
}

/// The buffers a direction of a connection on threads hands from its reader to its writer: at
/// most `count` per direction, of `down` bytes from the guest to the client (the download) and
/// of `up` bytes the other way, allocated on the first data in that direction and kept until
/// the connection closes. This bounds what the forwarder holds back per direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Chunks {
    pub(crate) down: usize,
    pub(crate) up: usize,
    pub(crate) count: usize,
}

impl Chunks {
    const DEFAULT: Self = Self {
        down: CHUNK,
        up: CHUNK,
        count: CHUNKS,
    };

    /// The most both directions can hold at once, the inline copy's handed-over buffer
    /// included ([`lease::Lease`]).
    fn bytes(self) -> usize {
        self.count * (self.down.max(TCP_BUFFER) + self.up.max(TCP_BUFFER))
    }
}

impl Default for Chunks {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Bounds of the experimental offload tunables ([`Offload::tuned`]).
const CHUNK_KIB: std::ops::RangeInclusive<usize> = 64..=8192;
const CHUNK_COUNT: std::ops::RangeInclusive<usize> = 2..=4;
const AFTER_KIB: std::ops::RangeInclusive<usize> = 0..=1024 * 1024;

/// The most one moved connection's chunks may hold, both directions together: what 4 chunks of
/// 4 MiB per direction allowed before chunks of 8 MiB could be set ([`Chunks::bytes`]).
const CONNECTION_BYTES: usize = 2 * 4 * 4096 * 1024;

impl Offload {
    /// Applies the experimental tunables `lookup` finds (the environment in `hafend`), each
    /// checked against its bounds: `HAFEN_FORWARD_ENGINE` (`pool` or `blocking`),
    /// `HAFEN_FORWARD_CHUNK_KIB` (64–8192, both directions), `HAFEN_FORWARD_UP_CHUNK_KIB`
    /// (64–8192, the client-to-guest direction only), `HAFEN_FORWARD_CHUNKS` (2–4) and
    /// `HAFEN_FORWARD_OFFLOAD_AFTER_KIB` (0–1048576). Unset ones keep their defaults. Together,
    /// a connection's chunks may hold at most [`CONNECTION_BYTES`] (32 MiB): 8 MiB chunks
    /// need a count of 2, or a smaller upload chunk.
    pub(crate) fn tuned(mut self, lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let number = |name: &str, bounds: std::ops::RangeInclusive<usize>| {
            lookup(name)
                .map(|value| {
                    value
                        .trim()
                        .parse::<usize>()
                        .ok()
                        .filter(|n| bounds.contains(n))
                        .ok_or_else(|| {
                            format!(
                                "{name}={value}: expected a number from {} to {}",
                                bounds.start(),
                                bounds.end()
                            )
                        })
                })
                .transpose()
        };
        if let Some(engine) = lookup("HAFEN_FORWARD_ENGINE") {
            self.engine = match engine.trim() {
                "pool" => Engine::Pool,
                "blocking" => Engine::Blocking,
                other => {
                    return Err(format!(
                        "HAFEN_FORWARD_ENGINE={other}: expected `pool` or `blocking`"
                    ));
                }
            };
        }
        if let Some(kib) = number("HAFEN_FORWARD_CHUNK_KIB", CHUNK_KIB)? {
            self.chunks.down = kib * 1024;
            self.chunks.up = kib * 1024;
        }
        if let Some(kib) = number("HAFEN_FORWARD_UP_CHUNK_KIB", CHUNK_KIB)? {
            self.chunks.up = kib * 1024;
        }
        if let Some(count) = number("HAFEN_FORWARD_CHUNKS", CHUNK_COUNT)? {
            self.chunks.count = count;
        }
        if self.chunks.bytes() > CONNECTION_BYTES {
            return Err(format!(
                "HAFEN_FORWARD_CHUNKS × (HAFEN_FORWARD_CHUNK_KIB + HAFEN_FORWARD_UP_CHUNK_KIB) is \
                 {} KiB per connection, more than {} KiB",
                self.chunks.bytes() / 1024,
                CONNECTION_BYTES / 1024
            ));
        }
        if let Some(kib) = number("HAFEN_FORWARD_OFFLOAD_AFTER_KIB", AFTER_KIB)? {
            self.after = kib * 1024;
        }
        Ok(self)
    }
}

impl TcpCopy {
    /// `--forward-threads`: 0 copies inline, 1 is raised to 2 (a connection needs two threads to
    /// overlap anything).
    pub(crate) fn from_threads(threads: usize) -> Self {
        NonZeroUsize::new(threads).map_or(Self::Inline, |n| Self::Threads(at_least_two(n)))
    }

    /// `--forward-offload`: 0 copies inline, 1 is raised to 2.
    pub(crate) fn offload(threads: usize) -> Self {
        NonZeroUsize::new(threads).map_or(Self::Inline, |n| {
            Self::Offload(Offload {
                threads: at_least_two(n),
                after: OFFLOAD_AFTER,
                engine: Engine::Pool,
                chunks: Chunks::default(),
            })
        })
    }
}

fn at_least_two(threads: NonZeroUsize) -> NonZeroUsize {
    threads.max(NonZeroUsize::MIN.saturating_add(1))
}

/// The inline copy reads a direction that has no buffer yet into this many bytes on the stack.
/// A message this small that the destination takes at once is passed on without a buffer of
/// [`TCP_BUFFER`] bytes; a read that fills it takes that buffer (bulk data follows). Below
/// [`BACKLOG_READ`].
const SMALL_READ: usize = 16 * 1024;

/// [`TcpCopy::Offload`]: a read of at least this many bytes counts as backed up. Below a
/// typical segment burst, above the messages of interactive protocols.
const BACKLOG_READ: usize = 64 * 1024;

/// [`TcpCopy::Offload`]: default [`Offload::after`]. Large enough that requests, responses and
/// small files stay inline, small against a bulk transfer.
const OFFLOAD_AFTER: usize = 4 * 1024 * 1024;

/// The copy threads of a forwarder: started on first use, shared by every connection that
/// holds them, stopped when the last holder is gone.
#[derive(Debug)]
struct Pool {
    threads: NonZeroUsize,
    running: Mutex<std::sync::Weak<CopyPool>>,
    /// Connections moved from the inline copy ([`TcpCopy::Offload`]).
    moved: AtomicUsize,
    /// What moved connections hold right now, within the bounds of [`lease`].
    holding: Arc<lease::Moved>,
}

impl Pool {
    fn new(threads: NonZeroUsize) -> Self {
        Self {
            threads,
            running: Mutex::new(std::sync::Weak::new()),
            moved: AtomicUsize::new(0),
            holding: Arc::default(),
        }
    }

    /// The running pool, started if there is none. `None` when it cannot be started (no
    /// threads left): the caller copies inline.
    fn get(&self) -> Option<Arc<CopyPool>> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pool) = running.upgrade() {
            return Some(pool);
        }
        match CopyPool::start(self.threads) {
            Ok(pool) => {
                let pool = Arc::new(pool);
                *running = Arc::downgrade(&pool);
                Some(pool)
            }
            Err(error) => {
                tracing::warn!(%error, "cannot start the forwarding threads; copying inline");
                None
            }
        }
    }
}

/// How one listener's connections are copied.
#[derive(Debug, Clone)]
enum Copier {
    Inline,
    /// Holds the pool for as long as the listener runs.
    Threads(Arc<CopyPool>),
    /// Takes the pool (or blocking threads) when a connection moves.
    Offload(Arc<Pool>, Offload),
}

/// The running forwarders, by owner (container).
#[derive(Debug, Default)]
pub(crate) struct Forwarder {
    owners: Mutex<HashMap<String, Vec<JoinHandle<()>>>>,
    copy: TcpCopy,
    /// [`TcpCopy::Threads`] and [`TcpCopy::Offload`]: the copy threads.
    pool: Option<Arc<Pool>>,
}

impl Forwarder {
    pub(crate) fn new(copy: TcpCopy) -> Self {
        let pool = match copy {
            TcpCopy::Inline => None,
            TcpCopy::Threads(threads) | TcpCopy::Offload(Offload { threads, .. }) => {
                Some(Arc::new(Pool::new(threads)))
            }
        };
        Self {
            copy,
            pool,
            ..Self::default()
        }
    }

    /// How a new TCP listener copies. A pool that cannot be started falls back to copying
    /// inline.
    fn copier(&self) -> Copier {
        match (self.copy, &self.pool) {
            (TcpCopy::Threads(_), Some(pool)) => pool.get().map_or(Copier::Inline, Copier::Threads),
            (TcpCopy::Offload(offload), Some(pool)) => Copier::Offload(Arc::clone(pool), offload),
            _ => Copier::Inline,
        }
    }

    /// Connections moved to the copy threads so far ([`TcpCopy::Offload`]).
    #[cfg(test)]
    fn moved(&self) -> usize {
        self.pool
            .as_ref()
            .map_or(0, |pool| pool.moved.load(Ordering::Relaxed))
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
                    tokio::spawn(serve_tcp(listener, guest, self.copier()))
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
async fn serve_tcp(listener: TcpListener, guest: SocketAddr, copier: Copier) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((client, _)) => {
                    match &copier {
                        Copier::Inline => connections.spawn(proxy_tcp(client, guest)),
                        Copier::Threads(pool) => connections
                            .spawn(proxy_tcp_threads(client, guest, Arc::clone(pool))),
                        Copier::Offload(pool, offload) => connections
                            .spawn(proxy_tcp_offload(client, guest, Arc::clone(pool), *offload)),
                    };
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

/// Connects to the published port in the guest for `client`; `None` (logged) if that fails.
async fn connect_guest(client: &TcpStream, guest: SocketAddr) -> Option<TcpStream> {
    let upstream = match TcpStream::connect(guest).await {
        Ok(stream) => stream,
        Err(error) => {
            tracing::debug!(%guest, %error, "cannot reach the published port in the guest");
            return None;
        }
    };
    let _ = client.set_nodelay(true);
    let _ = upstream.set_nodelay(true);
    Some(upstream)
}

/// [`TcpCopy::Inline`]: both directions on this task until both are done or the first error,
/// like `copy_bidirectional`, but a direction takes its buffer only once data arrives
/// ([`Pump`]): a connection that is open without traffic in a direction holds no buffer for it.
async fn proxy_tcp(mut client: TcpStream, guest: SocketAddr) {
    let Some(mut upstream) = connect_guest(&client, guest).await else {
        return;
    };
    if let Err(error) = pump(
        &mut client,
        &mut upstream,
        &mut Pump::default(),
        &mut Pump::default(),
        None,
    )
    .await
    {
        tracing::debug!(%guest, %error, "forwarded connection closed");
    }
}

/// [`TcpCopy::Offload`]: copies inline until the download backs up (or forever, if it does not),
/// then hands both sockets, with what is read but not yet written and where each direction
/// stands, to the copy threads: the pool's, or blocking threads of its own ([`Engine`]).
async fn proxy_tcp_offload(
    mut client: TcpStream,
    guest: SocketAddr,
    pool: Arc<Pool>,
    offload: Offload,
) {
    let Some(mut upstream) = connect_guest(&client, guest).await else {
        return;
    };
    let mut to_guest = Pump::default();
    let mut to_client = Pump::default();
    let (lease, engine) = loop {
        match pump(
            &mut client,
            &mut upstream,
            &mut to_guest,
            &mut to_client,
            Some(offload.after),
        )
        .await
        {
            Ok(Pumped::Done) => return,
            Ok(Pumped::Backlog) => {}
            Err(error) => {
                tracing::debug!(%guest, %error, "forwarded connection closed");
                return;
            }
        }
        if let Some(taken) = take_lease(&pool.holding, offload) {
            break taken;
        }
        // The moved connections hold all they may: go on inline, ask again after the next
        // backlog.
        to_client.backlog = 0;
        tracing::debug!(%guest, "the forwarding threads are full; copying inline for now");
    };
    let threads = match engine {
        Engine::Blocking => None,
        Engine::Pool => {
            let Some(threads) = pool.get() else {
                // No threads to be had: go on here.
                drop(lease);
                if let Err(error) = pump(
                    &mut client,
                    &mut upstream,
                    &mut to_guest,
                    &mut to_client,
                    None,
                )
                .await
                {
                    tracing::debug!(%guest, %error, "forwarded connection closed");
                }
                return;
            };
            Some(threads)
        }
    };
    let (client, upstream) = match (client.into_std(), upstream.into_std()) {
        (Ok(client), Ok(upstream)) => (client, upstream),
        (Err(error), _) | (_, Err(error)) => {
            tracing::debug!(%error, "cannot hand a forwarded connection to its threads");
            return;
        }
    };
    pool.moved.fetch_add(1, Ordering::Relaxed);
    if let Some(threads) = threads {
        tracing::debug!(%guest, "moving a bulk connection to the forwarding threads");
        copy_on_threads(
            client,
            upstream,
            &threads,
            guest,
            (to_guest.handover(), to_client.handover()),
            offload.chunks,
            Some(Arc::new(lease)),
        )
        .await;
    } else {
        tracing::debug!(%guest, "moving a bulk connection to blocking forwarding threads");
        let copied = bulk::copy(
            client,
            upstream,
            to_guest.handover(),
            to_client.handover(),
            offload.chunks,
            lease,
        )
        .await;
        if let Err(error) = copied {
            tracing::debug!(%guest, %error, "forwarded connection closed");
        }
    }
}

/// Room for a connection that moves ([`lease`]), and the engine it gets: blocking threads if
/// asked for and a place is free, else the pool. `None` when its chunks do not fit the budget.
fn take_lease(holding: &Arc<lease::Moved>, offload: Offload) -> Option<(lease::Lease, Engine)> {
    let bytes = offload.chunks.bytes();
    match offload.engine {
        Engine::Blocking => {
            lease::Lease::take(holding, bytes, true).map(|lease| (lease, Engine::Blocking))
        }
        Engine::Pool => None,
    }
    .or_else(|| lease::Lease::take(holding, bytes, false).map(|lease| (lease, Engine::Pool)))
}

/// One direction of the inline copy ([`TcpCopy::Inline`], and [`TcpCopy::Offload`] until a
/// connection moves): like `copy_bidirectional`'s, but its buffer is taken on the first data
/// only, and its state can be handed to the copy threads between two system calls.
#[derive(Debug, Default)]
struct Pump {
    /// [`TCP_BUFFER`] bytes, allocated on the first read that fills [`SMALL_READ`] or that the
    /// destination does not take at once.
    buffer: Option<Box<[u8]>>,
    /// `buffer[written..read]` is read from the source and not yet written to the destination.
    written: usize,
    read: usize,
    /// The source reached EOF.
    eof: bool,
    /// The destination's write half is shut down (after EOF and everything written).
    shut: bool,
    /// Bytes of the current run of reads of at least [`BACKLOG_READ`].
    backlog: usize,
}

/// A socket call that did nothing and can be tried again once the socket is ready.
fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

/// Why [`pump`] returned.
#[derive(Debug, PartialEq, Eq)]
enum Pumped {
    /// Both directions reached EOF, passed on as write shutdowns.
    Done,
    /// The direction polled with `after` backed up.
    Backlog,
}

impl Pump {
    /// Copies from `from` to `to` until EOF has been passed on (`Done`), until this direction
    /// backs up (`Backlog`, only with `after`), or until a socket would block (`Pending`).
    ///
    /// Reads and writes go through `poll_read` and `poll_write` as in `copy_bidirectional`: a
    /// short read or write marks the socket as not ready, without another system call that
    /// would only fail with `EWOULDBLOCK`.
    fn poll(
        &mut self,
        cx: &mut Context<'_>,
        from: &mut TcpStream,
        to: &mut TcpStream,
        after: Option<usize>,
    ) -> Poll<io::Result<Pumped>> {
        loop {
            if let Some(buffer) = &mut self.buffer
                && self.written < self.read
            {
                match Pin::new(&mut *to).poll_write(cx, &buffer[self.written..self.read]) {
                    Poll::Ready(Ok(0)) => {
                        return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
                    }
                    Poll::Ready(Ok(sent)) => self.written += sent,
                    Poll::Ready(Err(error)) if retry(&error) => {}
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Pending => {
                        // While the destination is full, top the buffer up (as
                        // `copy_bidirectional` does), so that the next write is larger.
                        if self.eof || self.read == buffer.len() {
                            return Poll::Pending;
                        }
                        let mut tail = ReadBuf::new(&mut buffer[self.read..]);
                        let Some(read) =
                            std::task::ready!(Self::read(cx, from, &mut tail, &mut self.eof))?
                        else {
                            continue;
                        };
                        self.read += read;
                        if self.backed_up(read, after) {
                            return Poll::Ready(Ok(Pumped::Backlog));
                        }
                    }
                }
                continue;
            }
            if self.eof {
                if !self.shut {
                    SockRef::from(&*to).shutdown(Shutdown::Write)?;
                    self.shut = true;
                }
                return Poll::Ready(Ok(Pumped::Done));
            }
            if let Some(buffer) = &mut self.buffer {
                let mut whole = ReadBuf::new(buffer);
                let Some(read) =
                    std::task::ready!(Self::read(cx, from, &mut whole, &mut self.eof))?
                else {
                    continue;
                };
                self.written = 0;
                self.read = read;
                if self.backed_up(read, after) {
                    return Poll::Ready(Ok(Pumped::Backlog));
                }
                continue;
            }
            // No buffer yet (no data so far, or only small messages): read onto the stack.
            // Readiness can be reported without data (right after the socket is registered),
            // and a small message that the destination takes at once needs no buffer of its own.
            let mut small = [MaybeUninit::uninit(); SMALL_READ];
            let mut small = ReadBuf::uninit(&mut small);
            let Some(read) = std::task::ready!(Self::read(cx, from, &mut small, &mut self.eof))?
            else {
                continue;
            };
            let small = small.filled();
            let backlog = self.backed_up(read, after);
            let mut sent = 0;
            if read < SMALL_READ && !backlog {
                match Pin::new(&mut *to).poll_write(cx, small) {
                    Poll::Ready(Ok(0)) => {
                        return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
                    }
                    Poll::Ready(Ok(written)) => sent = written,
                    Poll::Ready(Err(error)) if retry(&error) => {}
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    // Waits for the destination below, with the rest in a buffer.
                    Poll::Pending => {}
                }
            }
            if sent < read {
                // A large read (likely more to come), or a destination that does not take it
                // all: from here on this direction has its buffer.
                let mut buffer = vec![0; TCP_BUFFER].into_boxed_slice();
                buffer[..read - sent].copy_from_slice(&small[sent..]);
                self.buffer = Some(buffer);
                self.written = 0;
                self.read = read - sent;
            }
            if backlog {
                return Poll::Ready(Ok(Pumped::Backlog));
            }
        }
    }

    /// One read from `from` into `buffer`: `Some(bytes)`, or `None` at EOF (noted in `eof`) and
    /// when it can be tried again at once.
    fn read(
        cx: &mut Context<'_>,
        from: &mut TcpStream,
        buffer: &mut ReadBuf<'_>,
        eof: &mut bool,
    ) -> Poll<io::Result<Option<usize>>> {
        match std::task::ready!(Pin::new(from).poll_read(cx, buffer)) {
            Ok(()) if buffer.filled().is_empty() => {
                *eof = true;
                Poll::Ready(Ok(None))
            }
            Ok(()) => Poll::Ready(Ok(Some(buffer.filled().len()))),
            Err(error) if retry(&error) => Poll::Ready(Ok(None)),
            Err(error) => Poll::Ready(Err(error)),
        }
    }

    /// Counts a read of `read` bytes towards [`Offload::after`]: whether the direction backed up.
    fn backed_up(&mut self, read: usize, after: Option<usize>) -> bool {
        let Some(after) = after else {
            return false;
        };
        self.backlog = if read >= BACKLOG_READ.min(after.max(1)) {
            self.backlog + read
        } else {
            0
        };
        self.backlog >= after
    }

    /// Where this direction stands, for the copy threads.
    fn handover(self) -> Handover {
        let pending = match self.buffer {
            Some(mut buffer) if self.written < self.read => {
                buffer.copy_within(self.written..self.read, 0);
                Some((buffer, self.read - self.written))
            }
            _ => None,
        };
        Handover {
            pending,
            eof: self.eof,
            shut: self.shut,
        }
    }
}

/// Copies both directions of a connection on this task until both are done, until the first
/// error, or (with `after`) until the download backs up. Ends like `copy_bidirectional`.
async fn pump(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    to_guest: &mut Pump,
    to_client: &mut Pump,
    after: Option<usize>,
) -> io::Result<Pumped> {
    std::future::poll_fn(|cx| {
        // Only a backed-up download (guest → client) moves the connection; uploads stay inline.
        let sent = to_guest.poll(cx, &mut *client, &mut *upstream, None);
        let received = to_client.poll(cx, &mut *upstream, &mut *client, after);
        match (sent, received) {
            (Poll::Ready(Err(error)), _) | (_, Poll::Ready(Err(error))) => Poll::Ready(Err(error)),
            (Poll::Ready(Ok(Pumped::Backlog)), _) | (_, Poll::Ready(Ok(Pumped::Backlog))) => {
                Poll::Ready(Ok(Pumped::Backlog))
            }
            (Poll::Ready(Ok(Pumped::Done)), Poll::Ready(Ok(Pumped::Done))) => {
                Poll::Ready(Ok(Pumped::Done))
            }
            _ => Poll::Pending,
        }
    })
    .await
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
    let Some(upstream) = connect_guest(&client, guest).await else {
        return;
    };
    let (client, upstream) = match (client.into_std(), upstream.into_std()) {
        (Ok(client), Ok(upstream)) => (client, upstream),
        (Err(error), _) | (_, Err(error)) => {
            tracing::debug!(%error, "cannot hand a forwarded connection to its threads");
            return;
        }
    };
    copy_on_threads(
        client,
        upstream,
        &pool,
        guest,
        (Handover::default(), Handover::default()),
        Chunks::default(),
        None,
    )
    .await;
}

/// Where one direction of a connection stands when the copy threads take it over.
#[derive(Debug, Default)]
struct Handover {
    /// Read from the source, not yet written to the destination: written first.
    pending: Option<Chunk>,
    /// The source reached EOF: nothing more is read from it.
    eof: bool,
    /// The destination's write half is already shut down: not again.
    shut: bool,
}

/// Copies a connection on two threads of `pool`, the client's socket on one, the guest's on the
/// other, starting from where each direction stands. Ends like `copy_bidirectional`: when both
/// directions reached EOF (each passed on as a write shutdown), or at the first error, which
/// closes both sockets.
async fn copy_on_threads(
    client: std::net::TcpStream,
    upstream: std::net::TcpStream,
    pool: &CopyPool,
    guest: SocketAddr,
    (mut to_guest, mut to_client): (Handover, Handover),
    chunks: Chunks,
    lease: Option<Arc<lease::Lease>>,
) {
    let (client_out, from_client) = mpsc::channel(chunks.count);
    let (guest_out, from_guest) = mpsc::channel(chunks.count);
    let (client_recycle, client_buffers) = mpsc::channel(chunks.count);
    let (guest_recycle, guest_buffers) = mpsc::channel(chunks.count);
    let client_in = Inbound::new(
        client_out,
        client_buffers,
        &mut to_guest,
        chunks.up,
        chunks.count,
    );
    let guest_in = Inbound::new(
        guest_out,
        guest_buffers,
        &mut to_client,
        chunks.down,
        chunks.count,
    );
    let (near, far) = pool.pair();
    let near = Side(near.spawn(copy_socket(
        client,
        client_in,
        Outbound {
            incoming: from_guest,
            recycle: guest_recycle,
            shut: to_client.shut,
        },
        lease.clone(),
    )));
    let far = Side(far.spawn(copy_socket(
        upstream,
        guest_in,
        Outbound {
            incoming: from_client,
            recycle: client_recycle,
            shut: to_guest.shut,
        },
        lease,
    )));
    if let Err(error) = tokio::try_join!(near, far) {
        tracing::debug!(%guest, %error, "forwarded connection closed");
    }
}

/// What a socket's task reads from it, and where that goes ([`receive`]).
struct Inbound {
    /// Chunks for the other socket.
    out: mpsc::Sender<Chunk>,
    /// Chunks the other socket has written, to fill again.
    buffers: mpsc::Receiver<Box<[u8]>>,
    /// The socket reached EOF before the threads took over.
    eof: bool,
    /// Buffers of this direction that exist already (the one handed over).
    allocated: usize,
    /// Size of this direction's buffers, and how many it may have.
    size: usize,
    count: usize,
}

impl Inbound {
    /// Queues what `handover` holds for the other socket, ahead of anything read later.
    fn new(
        out: mpsc::Sender<Chunk>,
        buffers: mpsc::Receiver<Box<[u8]>>,
        handover: &mut Handover,
        size: usize,
        count: usize,
    ) -> Self {
        let mut allocated = 0;
        if let Some(chunk) = handover.pending.take() {
            // A new channel of `CHUNKS` places always takes the first chunk.
            let queued = out.try_send(chunk);
            debug_assert!(queued.is_ok(), "the handed-over chunk was not queued");
            allocated = 1;
        }
        Self {
            out,
            buffers,
            eof: handover.eof,
            allocated,
            size,
            count,
        }
    }
}

/// What a socket's task writes to it ([`send`]).
struct Outbound {
    /// Chunks from the other socket.
    incoming: mpsc::Receiver<Chunk>,
    /// Written chunks, back to the other socket.
    recycle: mpsc::Sender<Box<[u8]>>,
    /// The write half was shut down before the threads took over.
    shut: bool,
}

/// One socket of a forwarded connection: what it receives goes to the other socket in chunks,
/// what the other socket received is written to it. Runs on one pool thread; the socket is
/// registered with that thread's runtime. Holds the connection's `lease`, if any, until the
/// task is gone with its buffers (also when it is aborted).
async fn copy_socket(
    stream: std::net::TcpStream,
    inbound: Inbound,
    outbound: Outbound,
    lease: Option<Arc<lease::Lease>>,
) -> io::Result<()> {
    let _lease = lease;
    let stream = TcpStream::from_std(stream)?;
    tokio::try_join!(receive(&stream, inbound), send(&stream, outbound))?;
    Ok(())
}

/// Reads `stream` into chunks for the other socket until EOF, which drops `out`.
async fn receive(stream: &TcpStream, inbound: Inbound) -> io::Result<()> {
    let Inbound {
        out,
        mut buffers,
        eof,
        mut allocated,
        size,
        count,
    } = inbound;
    if eof {
        return Ok(());
    }
    if allocated == 0 && stream.peek(&mut [0; 1]).await? == 0 {
        // EOF before any data. Readiness can be reported without data (right after the socket
        // is registered), so the first buffer waits for a byte.
        return Ok(());
    }
    let mut spare: Option<Box<[u8]>> = None;
    loop {
        // No buffer is taken (or allocated) while the connection is idle.
        stream.readable().await?;
        let mut buffer = match spare.take() {
            Some(buffer) => buffer,
            None => match buffers.try_recv() {
                Ok(buffer) => buffer,
                Err(_) if allocated < count => {
                    allocated += 1;
                    vec![0; size].into_boxed_slice()
                }
                // Every buffer is on its way to the other socket: wait for the writer (the
                // backpressure that keeps a slow receiver from filling memory).
                Err(_) => match buffers.recv().await {
                    Some(buffer) => buffer,
                    None => return Ok(()),
                },
            },
        };
        if buffer.len() != size {
            // The inline copy's buffer, handed over: freed before a chunk-sized one replaces
            // it, so a direction never holds more than `count` buffers.
            drop(buffer);
            buffer = vec![0; size].into_boxed_slice();
        }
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
async fn send(stream: &TcpStream, outbound: Outbound) -> io::Result<()> {
    let Outbound {
        mut incoming,
        recycle,
        shut,
    } = outbound;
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
    if shut {
        return Ok(());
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

    const TWO: NonZeroUsize = NonZeroUsize::new(2).expect("two");

    /// Offload to `engine` after `after` bytes, with two threads and the default chunks.
    const fn offload_mode(after: usize, engine: Engine) -> TcpCopy {
        TcpCopy::Offload(Offload {
            threads: TWO,
            after,
            engine,
            chunks: Chunks::DEFAULT,
        })
    }

    /// Large download chunks with the smallest upload chunks, at a threshold of 0.
    const fn asymmetric(engine: Engine) -> TcpCopy {
        TcpCopy::Offload(Offload {
            threads: TWO,
            after: 0,
            engine,
            chunks: Chunks {
                down: 8192 * 1024,
                up: 64 * 1024,
                count: 2,
            },
        })
    }

    /// Every way of copying; each behavior test runs in all of them. `after: 0` moves each
    /// connection to the threads at its first read from the guest, with that read's data not yet
    /// written, so every test with data from the guest also covers the handover. Both engines
    /// of a moved connection are covered, also with download chunks of 8 MiB and upload chunks
    /// smaller than the handed-over buffer.
    const MODES: [TcpCopy; 8] = [
        TcpCopy::Inline,
        TcpCopy::Threads(TWO),
        offload_mode(0, Engine::Pool),
        offload_mode(256 * 1024, Engine::Pool),
        offload_mode(0, Engine::Blocking),
        offload_mode(256 * 1024, Engine::Blocking),
        asymmetric(Engine::Pool),
        asymmetric(Engine::Blocking),
    ];

    /// `Offload::tuned` with `pairs` as its environment.
    fn tune(pairs: &[(&str, &str)]) -> Result<Offload, String> {
        let TcpCopy::Offload(base) = TcpCopy::offload(2) else {
            unreachable!("offload with two threads")
        };
        base.tuned(|name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn offload_tunables_are_bounded() {
        let TcpCopy::Offload(base) = TcpCopy::offload(2) else {
            unreachable!("offload with two threads")
        };
        assert_eq!(tune(&[]), Ok(base), "nothing set keeps the defaults");
        assert_eq!(base.engine, Engine::Pool);
        assert_eq!(base.chunks, Chunks::DEFAULT);
        let tuned = tune(&[
            ("HAFEN_FORWARD_ENGINE", "blocking"),
            ("HAFEN_FORWARD_CHUNK_KIB", "512"),
            ("HAFEN_FORWARD_CHUNKS", "4"),
            ("HAFEN_FORWARD_OFFLOAD_AFTER_KIB", "0"),
        ])
        .expect("valid");
        assert_eq!(tuned.engine, Engine::Blocking);
        assert_eq!(
            tuned.chunks,
            Chunks {
                down: 512 * 1024,
                up: 512 * 1024,
                count: 4
            }
        );
        assert_eq!(tuned.after, 0);
        assert_eq!(tuned.threads, base.threads);
        for bad in [
            ("HAFEN_FORWARD_ENGINE", "fast"),
            ("HAFEN_FORWARD_CHUNK_KIB", "32"),
            ("HAFEN_FORWARD_CHUNK_KIB", "8193"),
            ("HAFEN_FORWARD_UP_CHUNK_KIB", "63"),
            ("HAFEN_FORWARD_UP_CHUNK_KIB", "16384"),
            ("HAFEN_FORWARD_CHUNKS", "1"),
            ("HAFEN_FORWARD_CHUNKS", "5"),
            ("HAFEN_FORWARD_OFFLOAD_AFTER_KIB", "1048577"),
            ("HAFEN_FORWARD_OFFLOAD_AFTER_KIB", "-1"),
        ] {
            let error = tune(&[bad]).expect_err("out of bounds");
            assert!(error.starts_with(bad.0), "{error}");
        }
    }

    #[test]
    fn offload_chunks_stay_within_the_connection_bound() {
        // The measured reference of HFTCP01: 4 MiB × 2 in both directions.
        let reference = tune(&[
            ("HAFEN_FORWARD_CHUNK_KIB", "4096"),
            ("HAFEN_FORWARD_CHUNKS", "2"),
        ])
        .expect("valid");
        assert_eq!(reference.chunks.down, 4096 * 1024);
        assert_eq!(reference.chunks.up, 4096 * 1024);
        // Larger downloads with a small upload side, and 8 MiB both ways at two chunks: within
        // the per-connection bound of 32 MiB.
        let asymmetric = tune(&[
            ("HAFEN_FORWARD_CHUNK_KIB", "8192"),
            ("HAFEN_FORWARD_UP_CHUNK_KIB", "256"),
            ("HAFEN_FORWARD_CHUNKS", "3"),
        ])
        .expect("valid");
        assert_eq!(
            asymmetric.chunks,
            Chunks {
                down: 8192 * 1024,
                up: 256 * 1024,
                count: 3
            }
        );
        assert_eq!(asymmetric.chunks.bytes(), 3 * (8192 + 256) * 1024);
        let both = tune(&[("HAFEN_FORWARD_CHUNK_KIB", "8192")]).expect("valid");
        assert_eq!(both.chunks.bytes(), CONNECTION_BYTES);
        // The handed-over inline buffer counts where it is larger than a chunk.
        let small_up = tune(&[("HAFEN_FORWARD_UP_CHUNK_KIB", "64")]).expect("valid");
        assert_eq!(small_up.chunks.bytes(), 2 * (1024 + 256) * 1024);
        // 3 × 16 MiB, 4 × 9 MiB and 3 × 12 MiB: each over 32 MiB.
        let over: [&[(&str, &str)]; 3] = [
            &[
                ("HAFEN_FORWARD_CHUNK_KIB", "8192"),
                ("HAFEN_FORWARD_CHUNKS", "3"),
            ],
            &[
                ("HAFEN_FORWARD_UP_CHUNK_KIB", "8192"),
                ("HAFEN_FORWARD_CHUNKS", "4"),
            ],
            &[
                ("HAFEN_FORWARD_CHUNK_KIB", "4096"),
                ("HAFEN_FORWARD_UP_CHUNK_KIB", "8192"),
                ("HAFEN_FORWARD_CHUNKS", "3"),
            ],
        ];
        for pairs in over {
            let error = tune(pairs).expect_err("over the bound");
            assert!(error.contains("per connection"), "{pairs:?}: {error}");
        }
    }

    #[test]
    fn leases_are_bounded() {
        let moved = Arc::default();
        let small = 1024 * 1024;
        let places: Vec<_> = (0..lease::MAX_BLOCKING)
            .map(|_| lease::Lease::take(&moved, small, true).expect("a place"))
            .collect();
        assert!(
            lease::Lease::take(&moved, small, true).is_none(),
            "every blocking place is taken"
        );
        // Without blocking threads only the bytes count.
        let pooled = lease::Lease::take(&moved, small, false).expect("room for the pool");
        assert_eq!(moved.blocking(), lease::MAX_BLOCKING);
        drop(places);
        drop(pooled);
        assert_eq!((moved.bytes(), moved.blocking()), (0, 0));

        let most = lease::Lease::take(&moved, lease::BUDGET - small, false).expect("room");
        assert!(
            lease::Lease::take(&moved, small + 1, true).is_none(),
            "over the budget"
        );
        assert_eq!(moved.blocking(), 0, "a refused lease takes no place");
        let last = lease::Lease::take(&moved, small, true).expect("exactly the budget");
        assert!(lease::Lease::take(&moved, 1, false).is_none());
        drop((most, last));
        assert_eq!((moved.bytes(), moved.blocking()), (0, 0));
    }

    /// A connection that finds the budget used up stays on the inline copy, intact, and asks
    /// again at its next backlog; once room is back, bulk connections move again.
    #[tokio::test]
    async fn offload_waits_inline_while_the_budget_is_used_up() {
        for engine in [Engine::Pool, Engine::Blocking] {
            let copy = offload_mode(256 * 1024, engine);
            let (forwarder, port) = publish(copy, echo_guest().await);
            let holding = Arc::clone(&forwarder.pool.as_ref().expect("pool").holding);
            let hog = lease::Lease::take(&holding, lease::BUDGET, false).expect("everything");
            let data = pattern(16 * 1024 * 1024, 23);
            let echo = |data: Vec<u8>| async move {
                let (mut read, mut write) = connect(port).await.into_split();
                let sent = data.clone();
                let writer = tokio::spawn(async move {
                    write.write_all(&sent).await.expect("write");
                    write.shutdown().await.expect("shutdown");
                });
                let mut echoed = Vec::new();
                tokio::time::timeout(Duration::from_secs(60), read.read_to_end(&mut echoed))
                    .await
                    .expect("echoed in time")
                    .expect("read");
                writer.await.expect("writer");
                assert!(echoed == data, "{engine:?}: the echo lost data");
            };
            echo(data.clone()).await;
            assert_eq!(forwarder.moved(), 0, "{engine:?}: no room, stays inline");
            drop(hog);
            echo(data).await;
            assert_eq!(forwarder.moved(), 1, "{engine:?}: room again, moves");
            // Every lease is given back with its connection.
            for _ in 0..500 {
                if holding.bytes() == 0 && holding.threads() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!((holding.bytes(), holding.blocking()), (0, 0), "{engine:?}");
            assert_eq!(holding.threads(), 0, "{engine:?}");
        }
    }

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

    /// Two connected sockets on loopback.
    async fn socket_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let near = TcpStream::connect(listener.local_addr().expect("addr"))
            .await
            .expect("connect");
        let (far, _) = listener.accept().await.expect("accept");
        (near, far)
    }

    /// The inline copy holds no buffer for a direction without traffic, nor for one whose small
    /// messages the destination took at once. A direction takes its buffer for a large message.
    #[tokio::test]
    async fn the_inline_copy_takes_buffers_for_bulk_data_only() {
        let (mut app, mut client) = socket_pair().await;
        let (mut upstream, mut server) = socket_pair().await;
        let mut to_guest = Pump::default();
        let mut to_client = Pump::default();
        let idle = tokio::time::timeout(
            Duration::from_millis(100),
            pump(
                &mut client,
                &mut upstream,
                &mut to_guest,
                &mut to_client,
                None,
            ),
        )
        .await;
        assert!(idle.is_err(), "an idle connection keeps being copied");
        assert!(to_guest.buffer.is_none() && to_client.buffer.is_none());

        for message in [pattern(7, 1), pattern(4 * SMALL_READ, 2)] {
            app.write_all(&message).await.expect("send");
            let received = async {
                let mut copy = vec![0; message.len()];
                server.read_exact(&mut copy).await.expect("receive");
                copy
            };
            tokio::select! {
                copied = pump(&mut client, &mut upstream, &mut to_guest, &mut to_client, None) => {
                    panic!("the copy ended early: {copied:?}");
                }
                copy = received => assert_eq!(copy, message),
            }
            let bulk = message.len() > SMALL_READ;
            assert_eq!(to_guest.buffer.is_some(), bulk, "{} bytes", message.len());
            assert!(to_client.buffer.is_none(), "no reply, so no buffer for it");
        }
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
            assert_moved_at_once(copy, &forwarder, 8);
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
            let (forwarder, port) = publish(copy, guest_addr);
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
            // An upload never moves a connection, however backed up.
            assert_moved_at_once(copy, &forwarder, 0);
        }
    }

    /// A client that does not read stalls the guest the same way, also across the handover to
    /// the threads.
    #[tokio::test]
    async fn slow_client_pushes_back() {
        for copy in MODES {
            let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
            let guest_addr = guest.local_addr().expect("addr");
            let (stalled, mut sent) = mpsc::channel(1);
            tokio::spawn(async move {
                let (mut stream, _) = guest.accept().await.expect("accept");
                let chunk = vec![7; 64 * 1024];
                let mut total = 0_usize;
                while let Ok(written) =
                    tokio::time::timeout(Duration::from_millis(500), stream.write(&chunk)).await
                {
                    total += written.expect("write");
                    assert!(
                        total < 256 * 1024 * 1024,
                        "{copy:?}: no backpressure after {total} bytes"
                    );
                }
                stream.shutdown().await.expect("shutdown");
                stalled.send(total).await.expect("report");
            });
            let (forwarder, port) = publish(copy, guest_addr);
            let mut client = connect(port).await;
            let total = tokio::time::timeout(Duration::from_secs(60), sent.recv())
                .await
                .expect("the guest stalled in time")
                .expect("report");
            let mut all = Vec::new();
            tokio::time::timeout(PROMPT, client.read_to_end(&mut all))
                .await
                .expect("drained in time")
                .expect("read");
            assert_eq!(all.len(), total, "{copy:?}");
            assert_moved_at_once(copy, &forwarder, 1);
        }
    }

    /// With `after: 0`, exactly `connections` connections were moved to the threads: every one
    /// that carried data from the guest.
    fn assert_moved_at_once(copy: TcpCopy, forwarder: &Forwarder, connections: usize) {
        if let TcpCopy::Offload(Offload { after: 0, .. }) = copy {
            assert_eq!(forwarder.moved(), connections, "{copy:?}");
        }
    }

    /// Offload with a threshold of a few bytes: reads of fewer bytes stay inline.
    fn offload_after(after: usize) -> TcpCopy {
        offload_mode(after, Engine::Pool)
    }

    /// The client's direction ends inline (EOF passed on as a shutdown), then the download moves
    /// the connection: the threads neither read the finished side again nor shut it down twice,
    /// and the download carries everything, followed by its own EOF. When the guest's direction
    /// ends first, the upload that follows stays inline.
    #[tokio::test]
    async fn offload_takes_over_after_an_eof_inline() {
        // The guest finishes first; the upload after it does not move the connection.
        let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
        let guest_addr = guest.local_addr().expect("addr");
        let (received, mut count) = mpsc::channel(1);
        tokio::spawn(async move {
            let (mut stream, _) = guest.accept().await.expect("accept");
            stream.write_all(b"hi").await.expect("write");
            stream.shutdown().await.expect("shutdown");
            let mut all = Vec::new();
            stream.read_to_end(&mut all).await.expect("read");
            received.send(all).await.expect("report");
        });
        let (forwarder, port) = publish(offload_after(6), guest_addr);
        let mut client = connect(port).await;
        let mut greeting = Vec::new();
        tokio::time::timeout(PROMPT, client.read_to_end(&mut greeting))
            .await
            .expect("EOF in time")
            .expect("read");
        assert_eq!(greeting, b"hi");
        assert_eq!(forwarder.moved(), 0, "two bytes stay inline");
        let data = pattern(3 * 1024 * 1024, 3);
        client.write_all(&data).await.expect("write");
        client.shutdown().await.expect("shutdown");
        let got = tokio::time::timeout(PROMPT, count.recv())
            .await
            .expect("guest saw EOF in time")
            .expect("report");
        assert!(
            got == data,
            "the guest got {} of {} bytes",
            got.len(),
            data.len()
        );
        assert_eq!(forwarder.moved(), 0, "an upload stays inline");

        // The client finishes first.
        let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
        let guest_addr = guest.local_addr().expect("addr");
        let reply = pattern(3 * 1024 * 1024, 5);
        let sent = reply.clone();
        tokio::spawn(async move {
            let (mut stream, _) = guest.accept().await.expect("accept");
            let mut all = Vec::new();
            stream.read_to_end(&mut all).await.expect("read");
            assert_eq!(all, b"hi");
            stream.write_all(&sent).await.expect("reply");
        });
        let (forwarder, port) = publish(offload_after(6), guest_addr);
        let mut client = connect(port).await;
        client.write_all(b"hi").await.expect("write");
        client.shutdown().await.expect("shutdown");
        let mut all = Vec::new();
        tokio::time::timeout(PROMPT, client.read_to_end(&mut all))
            .await
            .expect("reply and EOF in time")
            .expect("read");
        assert!(
            all == reply,
            "the client got {} of {} bytes",
            all.len(),
            reply.len()
        );
        assert_eq!(forwarder.moved(), 1);
    }

    /// With the default threshold an exchange of small messages stays inline, a bulk transfer
    /// moves, and the threads stop once no moved connection is left.
    #[tokio::test]
    async fn offload_moves_bulk_transfers_only() {
        let (forwarder, port) = publish(TcpCopy::offload(2), echo_guest().await);
        let mut client = connect(port).await;
        for round in 0..200_u8 {
            let message = pattern(1000, round);
            client.write_all(&message).await.expect("write");
            let mut echoed = vec![0; message.len()];
            client.read_exact(&mut echoed).await.expect("echo");
            assert_eq!(echoed, message);
        }
        drop(client);
        assert_eq!(forwarder.moved(), 0, "interactive traffic stays inline");
        let pool = Arc::clone(forwarder.pool.as_ref().expect("pool"));
        assert!(pool.running.lock().expect("lock").upgrade().is_none());

        let data = pattern(64 * 1024 * 1024, 9);
        let (mut read, mut write) = connect(port).await.into_split();
        let sent = data.clone();
        let writer = tokio::spawn(async move {
            write.write_all(&sent).await.expect("write");
            write.shutdown().await.expect("shutdown");
        });
        let mut echoed = Vec::new();
        tokio::time::timeout(Duration::from_secs(60), read.read_to_end(&mut echoed))
            .await
            .expect("echoed in time")
            .expect("read");
        writer.await.expect("writer");
        assert!(echoed == data, "the bulk transfer lost data");
        assert_eq!(forwarder.moved(), 1, "the bulk transfer moved");
        // The connection is over: its threads stop.
        for _ in 0..100 {
            if pool.running.lock().expect("lock").upgrade().is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the copy threads kept running after the last moved connection");
    }

    /// Uploads stay inline at any threshold, however large; downloads move once they back up.
    #[tokio::test]
    async fn offload_moves_downloads_only() {
        for copy in [TcpCopy::offload(2), offload_after(0)] {
            // A pure upload into a guest that only reads.
            let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
            let guest_addr = guest.local_addr().expect("addr");
            let (received, mut count) = mpsc::channel(1);
            tokio::spawn(async move {
                let (mut stream, _) = guest.accept().await.expect("accept");
                let mut all = Vec::new();
                stream.read_to_end(&mut all).await.expect("read");
                received.send(all).await.expect("report");
            });
            let (forwarder, port) = publish(copy, guest_addr);
            let mut client = connect(port).await;
            let data = pattern(32 * 1024 * 1024, 11);
            client.write_all(&data).await.expect("write");
            client.shutdown().await.expect("shutdown");
            let got = tokio::time::timeout(Duration::from_secs(60), count.recv())
                .await
                .expect("the guest saw EOF in time")
                .expect("report");
            assert!(got == data, "{copy:?}: the upload lost data");
            let mut rest = Vec::new();
            tokio::time::timeout(PROMPT, client.read_to_end(&mut rest))
                .await
                .expect("EOF in time")
                .expect("read");
            assert!(rest.is_empty(), "{copy:?}");
            assert_eq!(forwarder.moved(), 0, "{copy:?}: the upload stays inline");

            // A pure download from a guest that only writes.
            let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
            let guest_addr = guest.local_addr().expect("addr");
            let data = pattern(32 * 1024 * 1024, 13);
            let sent = data.clone();
            tokio::spawn(async move {
                let (mut stream, _) = guest.accept().await.expect("accept");
                stream.write_all(&sent).await.expect("write");
                stream.shutdown().await.expect("shutdown");
                let mut rest = Vec::new();
                stream.read_to_end(&mut rest).await.expect("read");
                assert_eq!(rest, b"", "the client sent nothing");
            });
            let (forwarder, port) = publish(copy, guest_addr);
            let mut client = connect(port).await;
            let mut got = Vec::new();
            tokio::time::timeout(Duration::from_secs(60), client.read_to_end(&mut got))
                .await
                .expect("downloaded in time")
                .expect("read");
            assert!(got == data, "{copy:?}: the download lost data");
            client.shutdown().await.expect("shutdown");
            assert_eq!(forwarder.moved(), 1, "{copy:?}: the download moves");
        }
    }

    /// A download moves the connection while the upload is backed up, with bytes read from the
    /// client and not yet written to the guest: the threads write those first, then go on with
    /// the upload, both with the client still sending (`duplex`) and after its EOF (half-close).
    #[tokio::test]
    async fn offload_hands_over_a_pending_upload() {
        for duplex in [false, true] {
            let guest = TcpListener::bind("127.0.0.1:0").await.expect("guest");
            let guest_addr = guest.local_addr().expect("addr");
            let (accepted, mut accept) = mpsc::channel(1);
            tokio::spawn(async move {
                let (stream, _) = guest.accept().await.expect("accept");
                accepted.send(stream).await.ok();
            });
            let (forwarder, port) = publish(offload_after(256 * 1024), guest_addr);
            let (mut client_read, mut client_write) = connect(port).await.into_split();
            let guest_stream = tokio::time::timeout(PROMPT, accept.recv())
                .await
                .expect("accepted in time")
                .expect("stream");

            // Fill the upload path while the guest does not read: the inline copy holds bytes
            // it cannot write.
            let upload = pattern(256 * 1024 * 1024, 17);
            let mut filled = 0_usize;
            while let Ok(written) = tokio::time::timeout(
                Duration::from_millis(500),
                client_write.write(&upload[filled..filled + 64 * 1024]),
            )
            .await
            {
                filled += written.expect("write");
                assert!(
                    filled + 64 * 1024 <= upload.len() / 2,
                    "no backpressure after {filled} bytes"
                );
            }
            assert_eq!(forwarder.moved(), 0, "a backed-up upload stays inline");
            if !duplex {
                client_write.shutdown().await.expect("shutdown");
            }

            // The guest's download moves the connection.
            let download = pattern(16 * 1024 * 1024, 19);
            let (guest_read, mut guest_write) = guest_stream.into_split();
            let sent = download.clone();
            let guest_writer = tokio::spawn(async move {
                guest_write.write_all(&sent).await.expect("download");
                guest_write.shutdown().await.expect("shutdown");
            });
            let mut got = vec![0; download.len()];
            tokio::time::timeout(Duration::from_secs(60), client_read.read_exact(&mut got))
                .await
                .expect("downloaded in time")
                .expect("read");
            assert!(got == download, "duplex {duplex}: the download lost data");
            assert_eq!(forwarder.moved(), 1, "duplex {duplex}: the download moved");
            guest_writer.await.expect("guest writer");

            // The guest reads the upload: the pending bytes first, then the rest.
            let total = if duplex {
                upload.len() / 2 + 12_345
            } else {
                filled
            };
            let reader = tokio::spawn(async move {
                let mut guest_read = guest_read;
                let mut all = Vec::new();
                guest_read.read_to_end(&mut all).await.expect("read");
                all
            });
            if duplex {
                client_write
                    .write_all(&upload[filled..total])
                    .await
                    .expect("write after the move");
                client_write.shutdown().await.expect("shutdown");
            }
            let all = tokio::time::timeout(Duration::from_secs(60), reader)
                .await
                .expect("the guest saw EOF in time")
                .expect("reader");
            assert!(
                all[..] == upload[..total],
                "duplex {duplex}: the guest got {} of {total} bytes, or other bytes",
                all.len()
            );
            let mut rest = Vec::new();
            tokio::time::timeout(PROMPT, client_read.read_to_end(&mut rest))
                .await
                .expect("EOF in time")
                .expect("read");
            assert!(rest.is_empty(), "duplex {duplex}");
        }
    }

    /// Forwarding throughput on this machine's loopback, for `bench/network.md` (#79). Not a
    /// test: `cargo test --release -p hafend -- --ignored --nocapture forward_throughput`.
    ///
    /// A stand-in guest (sink and source on `127.0.0.1`) behind the forwarder on a
    /// single-threaded runtime of its own thread, as in `hafend`; clients on their own threads.
    /// The configurations alternate in ABBA order per round. Environment: `FWD_SECONDS` per
    /// sample (default 2), `FWD_ROUNDS` (default 6), `FWD_STREAMS` (default 1), `FWD_BUFFER`
    /// client buffer in bytes (default 1 MiB), `FWD_THREADS` for the threaded mode (default 2),
    /// `FWD_CONFIGS` the configurations, comma-separated (default `inline,threads<FWD_THREADS>`):
    /// `inline`, `threads<N>` (`--forward-threads`) or `offload<N>` (`--forward-offload`), the
    /// latter optionally with `-pool` or `-blocking` and tunables of its own, e.g.
    /// `offload2-blocking+chunk=8192+up=256+count=2` (`chunk`, `up`, `after` in KiB).
    #[test]
    #[ignore = "benchmark; run explicitly"]
    fn forward_throughput() {
        bench::run();
    }

    /// Round-trip latency of small messages through the forwarder, for `bench/network.md`
    /// (#79): interactive traffic must not pay for the bulk copy. Not a test:
    /// `cargo test --release -p hafend -- --ignored --nocapture forward_latency`.
    ///
    /// A stand-in guest echoes on `127.0.0.1` behind the forwarder, as in
    /// [`forward_throughput`]. Per configuration and round (ABBA): `FWD_SHORT` short
    /// connections (default 2000; connect, 64 bytes there and back, close) and `FWD_PINGS`
    /// round trips of 64 bytes on one connection (default 20000). `FWD_ROUNDS` (default 6) and
    /// `FWD_CONFIGS` (default `inline`) as there. With `FWD_LOAD` (default 0), that many
    /// downloads from a stand-in source as in [`forward_throughput`] run through the same
    /// forwarder meanwhile: how long bulk traffic keeps other connections waiting
    /// (`bench/forward-fairness.md`). Then per configuration the memory of 256 kept-alive
    /// connections after one round trip each.
    #[test]
    #[ignore = "benchmark; run explicitly"]
    fn forward_latency() {
        bench::latency();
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
            ticks += bulk::exited::TICKS.load(Ordering::Relaxed);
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
            Some(total + bulk::exited::SWITCHES.load(Ordering::Relaxed))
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

        /// `inline`, `threads<N>` or `offload<N>`.
        fn config(spec: &str) -> TcpCopy {
            let count = |n: &str| n.parse().expect("thread count");
            if spec == "inline" {
                TcpCopy::Inline
            } else if let Some(n) = spec.strip_prefix("threads") {
                TcpCopy::from_threads(count(n))
            } else if let Some(rest) = spec.strip_prefix("offload") {
                // `+chunk=KiB`, `+up=KiB`, `+count=N`: tunables of this configuration only.
                let mut parts = rest.split('+');
                let rest = parts.next().unwrap_or_default();
                let own: Vec<(String, String)> = parts
                    .map(|part| {
                        let (key, value) = part.split_once('=').expect("key=value");
                        let name = match key {
                            "chunk" => "HAFEN_FORWARD_CHUNK_KIB",
                            "up" => "HAFEN_FORWARD_UP_CHUNK_KIB",
                            "count" => "HAFEN_FORWARD_CHUNKS",
                            "after" => "HAFEN_FORWARD_OFFLOAD_AFTER_KIB",
                            _ => panic!("unknown tunable {key:?} in {spec:?}"),
                        };
                        (name.to_owned(), value.to_owned())
                    })
                    .collect();
                let (n, engine) = match rest.split_once('-') {
                    Some((n, "blocking")) => (n, Some(Engine::Blocking)),
                    Some((n, "pool")) => (n, Some(Engine::Pool)),
                    None => (rest, None),
                    Some(_) => panic!("unknown engine in {spec:?}"),
                };
                match TcpCopy::offload(count(n)) {
                    // The daemon's tunables apply here too (`HAFEN_FORWARD_CHUNK_KIB` …).
                    TcpCopy::Offload(offload) => {
                        let mut offload = offload
                            .tuned(|name| {
                                own.iter()
                                    .find(|(key, _)| key == name)
                                    .map(|(_, value)| value.clone())
                                    .or_else(|| std::env::var(name).ok())
                            })
                            .expect("valid HAFEN_FORWARD_* tunables");
                        if let Some(engine) = engine {
                            offload.engine = engine;
                        }
                        TcpCopy::Offload(offload)
                    }
                    other => other,
                }
            } else {
                panic!("unknown configuration {spec:?}")
            }
        }

        const FORWARDER_THREADS: [&str; 2] = ["fwd-daemon", "hafend-fwd"];
        /// Connections held open per mode for the idle check.
        const IDLE: usize = 256;

        /// The published ports of one mode: sink, source, idle holder.
        type Ports = [u16; 3];

        /// Publishes `targets` once per configuration on the daemon's runtime: one thread, as
        /// `hafend`'s `main`.
        fn daemon(targets: [SocketAddr; 3], configs: Vec<TcpCopy>) -> Vec<Ports> {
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
                        for copy in configs {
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
                        // Offload's threads exit after each moved connection, and with them
                        // their CPU time in `/proc/self/task`: keep them for the measurement.
                        let _kept: Vec<_> = forwarders
                            .iter()
                            .filter(|f| matches!(f.copy, TcpCopy::Offload(_)))
                            .filter_map(|f| f.pool.as_ref()?.get())
                            .collect();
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

        /// Per configuration: upload and download Gbit/s, upload and download forwarder CPU s
        /// per GB, upload and download forwarder wakeups (context switches) per GB.
        fn throughput(
            modes: &[Ports],
            names: &[String],
            load: &Load,
            rounds: usize,
        ) -> Vec<[Vec<f64>; 6]> {
            let mut results = vec![<[Vec<f64>; 6]>::default(); modes.len()];
            // Warm-up, not counted.
            for &[up, down, _] in modes {
                let warm = Duration::from_millis(500);
                sample(up, true, load.streams, load.buffer, warm);
                sample(down, false, load.streams, load.buffer, warm);
            }
            for round in 0..rounds {
                let mut order: Vec<usize> = (0..modes.len()).collect();
                if round % 2 == 1 {
                    order.reverse();
                }
                for index in order {
                    let [up, down, _] = modes[index];
                    for (slot, upload, port) in [(0, true, up), (1, false, down)] {
                        let before = cpu(&FORWARDER_THREADS);
                        let woken = switches(&FORWARDER_THREADS);
                        let start = Instant::now();
                        let gbits = sample(port, upload, load.streams, load.buffer, load.seconds);
                        let gigabytes = gbits / 8.0 * start.elapsed().as_secs_f64();
                        let cpu_per_gb = before
                            .zip(cpu(&FORWARDER_THREADS))
                            .map_or(f64::NAN, |(a, b)| (b - a) / gigabytes);
                        #[expect(clippy::cast_precision_loss, reason = "a count, far below 2^52")]
                        let wakeups_per_gb = woken
                            .zip(switches(&FORWARDER_THREADS))
                            .map_or(f64::NAN, |(a, b)| (b - a) as f64 / gigabytes);
                        results[index][slot].push(gbits);
                        results[index][slot + 2].push(cpu_per_gb);
                        results[index][slot + 4].push(wakeups_per_gb);
                        println!(
                            "round {round} {:>9} {:>8} {gbits:7.2} Gbit/s  {cpu_per_gb:5.3} CPU-s/GB  \
                             {wakeups_per_gb:6.0} wakeups/GB",
                            names[index],
                            if upload { "Mac→ctr" } else { "ctr→Mac" },
                        );
                    }
                }
            }
            results
        }

        /// Open connections without data: memory per connection, and no wakeups.
        fn idle(modes: &[Ports], names: &[String]) {
            // Freed memory is reused by the next mode, so each mode's first measurement in a
            // process is the one to compare: `FWD_IDLE_FIRST=<configuration>` measures that one
            // first (`threads` names the second configuration, as before).
            let mut order: Vec<usize> = (0..modes.len()).collect();
            if let Ok(first) = std::env::var("FWD_IDLE_FIRST") {
                let first = names
                    .iter()
                    .position(|name| *name == first)
                    .or_else(|| (first == "threads").then_some(1))
                    .filter(|&index| index < modes.len());
                if let Some(first) = first {
                    order.retain(|&index| index != first);
                    order.insert(0, first);
                }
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
                    "idle {:>9}: {IDLE} open connections, RSS {grown} KiB, \
                     forwarder wakeups in 5 s: {woken}",
                    names[index],
                );
                drop(held);
            }
        }

        /// Downloads through the forwarder on threads of their own, from their start until
        /// [`Background::finish`]: bulk load while small messages are timed.
        struct Background {
            stop: Arc<std::sync::atomic::AtomicBool>,
            streams: Vec<thread::JoinHandle<u64>>,
            start: Instant,
        }

        impl Background {
            /// `count` downloads from `port`, past offload's threshold before this returns.
            fn downloads(port: u16, count: usize) -> Self {
                let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let start = Instant::now();
                let streams = (0..count)
                    .map(|_| {
                        let stop = Arc::clone(&stop);
                        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
                        thread::spawn(move || {
                            let mut buf = vec![0; 1 << 20];
                            let mut bytes = 0;
                            while !stop.load(Ordering::Relaxed) {
                                let n = stream.read(&mut buf).expect("download");
                                assert_ne!(n, 0, "source closed");
                                bytes += n as u64;
                            }
                            bytes
                        })
                    })
                    .collect();
                if count > 0 {
                    thread::sleep(Duration::from_millis(200));
                }
                Self {
                    stop,
                    streams,
                    start,
                }
            }

            /// Stops the downloads: their rate in Gbit/s since their start, together (0 without
            /// any).
            fn finish(mut self) -> f64 {
                self.stop.store(true, Ordering::Relaxed);
                let seconds = self.start.elapsed().as_secs_f64();
                let bytes: u64 = self
                    .streams
                    .drain(..)
                    .map(|stream| stream.join().expect("download"))
                    .sum();
                #[expect(clippy::cast_precision_loss, reason = "a rate, far below 2^52 bytes")]
                let bits = bytes as f64 * 8e-9;
                bits / seconds
            }
        }

        impl Drop for Background {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Relaxed);
                for stream in self.streams.drain(..) {
                    let _ = stream.join();
                }
            }
        }

        /// A guest that echoes every connection on a thread of its own.
        fn echo() -> SocketAddr {
            let echo = TcpListener::bind("127.0.0.1:0").expect("echo");
            let addr = echo.local_addr().expect("addr");
            thread::spawn(move || {
                for stream in echo.incoming() {
                    let mut stream = stream.expect("accept");
                    thread::spawn(move || {
                        let _ = stream.set_nodelay(true);
                        let mut buf = [0; 4096];
                        while let Ok(n @ 1..) = stream.read(&mut buf) {
                            if stream.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                    });
                }
            });
            addr
        }

        /// One 64-byte round trip on `stream`, in µs.
        fn round_trip(stream: &mut TcpStream) -> f64 {
            let mut buf = [7; 64];
            let start = Instant::now();
            stream.write_all(&buf).expect("ping");
            stream.read_exact(&mut buf).expect("pong");
            start.elapsed().as_secs_f64() * 1e6
        }

        /// The value below which `share` of `values` lie (sorts them).
        fn percentile(values: &mut [f64], share: f64) -> f64 {
            values.sort_by(f64::total_cmp);
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss,
                reason = "an index into a short list"
            )]
            let index = ((values.len() as f64 * share) as usize).min(values.len() - 1);
            values[index]
        }

        pub(super) fn latency() {
            let rounds = env("FWD_ROUNDS", 6);
            let short = env("FWD_SHORT", 2000);
            let pings = env("FWD_PINGS", 20_000);
            let names: Vec<String> = std::env::var("FWD_CONFIGS")
                .unwrap_or_else(|_| "inline".to_owned())
                .split(',')
                .map(str::to_owned)
                .collect();
            let load = env("FWD_LOAD", 0);
            let guest = echo();
            let [_, source, _] = self::guest(1 << 20);
            // Per configuration: the echo port, the bulk source, the echo port again (unused).
            let modes = daemon(
                [guest, source, guest],
                names.iter().map(|name| config(name)).collect(),
            );
            println!(
                "forward_latency: {short} short connections and {pings} round trips of 64 bytes \
                 per configuration and round, {rounds} rounds (ABBA), {load} download(s) through \
                 the same forwarder meanwhile; µs"
            );
            for round in 0..rounds {
                let mut order: Vec<usize> = (0..modes.len()).collect();
                if round % 2 == 1 {
                    order.reverse();
                }
                for index in order {
                    let port = modes[index][0];
                    let background = Background::downloads(modes[index][1], load);
                    let mut connections: Vec<f64> = (0..short)
                        .map(|_| {
                            let start = Instant::now();
                            let mut stream =
                                TcpStream::connect(("127.0.0.1", port)).expect("connect");
                            stream.set_nodelay(true).expect("nodelay");
                            round_trip(&mut stream);
                            drop(stream);
                            start.elapsed().as_secs_f64() * 1e6
                        })
                        .collect();
                    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
                    stream.set_nodelay(true).expect("nodelay");
                    let mut trips: Vec<f64> = (0..pings).map(|_| round_trip(&mut stream)).collect();
                    let gbits = background.finish();
                    println!(
                        "latency {round} {:>9} short p50 {:7.1} p99 {:7.1}  round trip p50 {:6.1} \
                         p99 {:6.1}  load {gbits:6.2} Gbit/s",
                        names[index],
                        percentile(&mut connections, 0.5),
                        percentile(&mut connections, 0.99),
                        percentile(&mut trips, 0.5),
                        percentile(&mut trips, 0.99),
                    );
                }
            }
            // Kept-alive connections after a request each: what they hold while idle.
            for (index, name) in names.iter().enumerate() {
                let before = rss_kib();
                let held: Vec<_> = (0..IDLE)
                    .map(|_| {
                        let mut stream =
                            TcpStream::connect(("127.0.0.1", modes[index][0])).expect("connect");
                        round_trip(&mut stream);
                        stream
                    })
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
                    "kept-alive {name:>9}: {IDLE} connections after one round trip each, RSS \
                     {grown} KiB, forwarder wakeups in 5 s: {woken}"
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
            let names: Vec<String> = std::env::var("FWD_CONFIGS")
                .unwrap_or_else(|_| format!("inline,threads{}", env("FWD_THREADS", 2)))
                .split(',')
                .map(str::to_owned)
                .collect();
            let modes = daemon(
                guest(load.buffer),
                names.iter().map(|name| config(name)).collect(),
            );
            println!(
                "forward_throughput: {} stream(s), {} s per sample, {} KiB client buffer, \
                 {rounds} rounds (ABBA); forwarder CPU in s per GB (Linux only)",
                load.streams,
                load.seconds.as_secs(),
                load.buffer / 1024
            );
            let mut results = throughput(&modes, &names, &load, rounds);
            if rounds > 0 {
                println!(
                    "median    config  Mac→ctr  ctr→Mac (Gbit/s)  CPU-s/GB up / down  \
                     wakeups/GB up / down  min, max"
                );
                for (name, [up, down, cpu_up, cpu_down, woken_up, woken_down]) in
                    names.iter().zip(&mut results)
                {
                    let (low, high) = (
                        |v: &[f64]| v.iter().copied().fold(f64::INFINITY, f64::min),
                        |v: &[f64]| v.iter().copied().fold(0.0, f64::max),
                    );
                    println!(
                        "median {name:>9} {:8.2} {:8.2}          {:5.3} / {:5.3}  \
                         {:6.0} / {:6.0}  up {:.2}–{:.2}, down {:.2}–{:.2}",
                        median(up),
                        median(down),
                        median(cpu_up),
                        median(cpu_down),
                        median(woken_up),
                        median(woken_down),
                        low(up),
                        high(up),
                        low(down),
                        high(down),
                    );
                }
            }
            idle(&modes, &names);
        }
    }
}
