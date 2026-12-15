//! The embedded DNS server of user-defined networks (Linux only): one thread that answers
//! queries on 127.0.0.11:53 inside every sandbox that asked for it, from the records in
//! [`dns::Table`], and forwards everything else to the upstream servers.
//!
//! The listening sockets are created inside each sandbox's network namespace (`crate::netdev`)
//! and handed to the thread, so the thread knows which container asked: every sandbox resolves
//! only the names on its own networks, as with Docker. The thread itself stays in the guest's
//! namespace, where its upstream socket reaches the guest's resolvers (VZ's NAT) or `--dns`.
//!
//! UDP queries are multiplexed with `poll`: a forwarded query gets a fresh message ID, and the
//! upstream answer is matched by ID and server address, rewritten and sent back. Queries that get
//! no answer within [`UPSTREAM_TIMEOUT`] are answered with `SERVFAIL`. `poll` only has a timeout
//! while forwarded queries are pending, so the thread sleeps when idle. TCP connections (clients
//! retry over TCP after a truncated answer) are rare and get a thread each.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read as _, Write as _};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixDatagram;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use tracing::{debug, info, warn};

use crate::dns::{self, Action, Table};
use crate::network;

/// How long a forwarded query waits for its upstream answer.
pub const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound for forwarded queries in flight; the oldest is dropped beyond it.
const MAX_PENDING: usize = 1024;

/// Upper bound for concurrent TCP connections.
const MAX_TCP: usize = 64;

/// Large enough for EDNS answers over UDP.
const BUFFER_LEN: usize = 4096;

/// How long a TCP client may stay silent.
const TCP_IDLE: Duration = Duration::from_secs(10);

enum Command {
    Listen {
        id: String,
        udp: UdpSocket,
        tcp: TcpListener,
    },
    Stop(String),
    Table(Table),
}

/// Handle of the server thread.
#[derive(Debug)]
pub struct DnsServer {
    commands: Sender<Command>,
    wake: UnixDatagram,
}

impl DnsServer {
    /// Starts the thread.
    ///
    /// # Errors
    ///
    /// The wakeup socket pair or the upstream socket cannot be created, or the thread cannot
    /// start.
    pub fn start() -> io::Result<Self> {
        let (wake, woken) = UnixDatagram::pair()?;
        woken.set_nonblocking(true)?;
        let upstream = UdpSocket::bind((IpAddr::from([0, 0, 0, 0]), 0))?;
        upstream.set_nonblocking(true)?;
        let (commands, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("dns".into())
            .spawn(move || Server::new(woken, upstream, receiver).run())?;
        info!("embedded DNS server ready");
        Ok(Self { commands, wake })
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_ok() {
            // A full socket buffer already means a pending wakeup.
            let _ = self.wake.send(&[1]);
        }
    }

    /// Serves sandbox `id` on these sockets (bound to 127.0.0.11:53 in its namespace).
    pub fn listen(&self, id: &str, udp: UdpSocket, tcp: TcpListener) {
        self.send(Command::Listen {
            id: id.to_owned(),
            udp,
            tcp,
        });
    }

    /// Stops serving sandbox `id` (closes its sockets).
    pub fn stop(&self, id: &str) {
        self.send(Command::Stop(id.to_owned()));
    }

    /// Replaces the records.
    pub fn update(&self, table: Table) {
        self.send(Command::Table(table));
    }
}

struct Listener {
    id: String,
    udp: UdpSocket,
    tcp: TcpListener,
}

struct Pending {
    sandbox: String,
    client: SocketAddr,
    id: u16,
    server: SocketAddr,
    query: Vec<u8>,
    deadline: Instant,
}

struct Server {
    woken: UnixDatagram,
    upstream: UdpSocket,
    commands: Receiver<Command>,
    listeners: Vec<Listener>,
    table: Arc<Table>,
    pending: HashMap<u16, Pending>,
    next_id: u16,
    rotation: usize,
    /// Every TCP connection thread holds a clone; the count limits them.
    connections: Arc<()>,
}

impl Server {
    fn new(woken: UnixDatagram, upstream: UdpSocket, commands: Receiver<Command>) -> Self {
        Self {
            woken,
            upstream,
            commands,
            listeners: Vec::new(),
            table: Arc::new(Table::default()),
            pending: HashMap::new(),
            next_id: 1,
            rotation: 0,
            connections: Arc::new(()),
        }
    }

    fn run(mut self) {
        loop {
            let timeout = self.pending.values().map(|p| p.deadline).min().map_or(
                PollTimeout::NONE,
                |deadline| {
                    let left = deadline.saturating_duration_since(Instant::now());
                    // Round up, so the deadline has passed when poll returns.
                    let ms = u16::try_from(left.as_millis() + 1).unwrap_or(u16::MAX);
                    PollTimeout::from(ms)
                },
            );
            let mut fds = Vec::with_capacity(2 + 2 * self.listeners.len());
            fds.push(PollFd::new(self.woken.as_fd(), PollFlags::POLLIN));
            fds.push(PollFd::new(self.upstream.as_fd(), PollFlags::POLLIN));
            for listener in &self.listeners {
                fds.push(PollFd::new(listener.udp.as_fd(), PollFlags::POLLIN));
                fds.push(PollFd::new(listener.tcp.as_fd(), PollFlags::POLLIN));
            }
            match poll(&mut fds, timeout) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(error) => {
                    warn!(%error, "embedded DNS server: poll failed; stopping");
                    return;
                }
            }
            let ready: Vec<bool> = fds
                .iter()
                .map(|fd| fd.revents().is_some_and(|r| !r.is_empty()))
                .collect();
            drop(fds);

            if ready[1] {
                self.answers_from_upstream();
            }
            for (index, chunk) in ready[2..].chunks(2).enumerate() {
                if chunk[0] {
                    self.queries(index);
                }
                if chunk[1] {
                    self.accept(index);
                }
            }
            if ready[0] {
                let mut drain = [0_u8; 64];
                while self.woken.recv(&mut drain).is_ok() {}
                if !self.commands() {
                    return;
                }
            }
            self.expire();
        }
    }

    /// Applies queued commands; `false` once the handle is gone.
    fn commands(&mut self) -> bool {
        loop {
            match self.commands.try_recv() {
                Ok(Command::Listen { id, udp, tcp }) => {
                    self.listeners.retain(|l| l.id != id);
                    debug!(container = %id, "embedded DNS listening");
                    self.listeners.push(Listener { id, udp, tcp });
                }
                Ok(Command::Stop(id)) => {
                    self.listeners.retain(|l| l.id != id);
                    self.pending.retain(|_, p| p.sandbox != id);
                }
                Ok(Command::Table(table)) => self.table = Arc::new(table),
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(mpsc::TryRecvError::Disconnected) => return false,
            }
        }
    }

    /// Reads every query waiting on listener `index`.
    fn queries(&mut self, index: usize) {
        let mut buf = [0_u8; BUFFER_LEN];
        loop {
            let listener = &self.listeners[index];
            let (len, client) = match listener.udp.recv_from(&mut buf) {
                Ok(received) => received,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    debug!(%error, "embedded DNS: receive failed");
                    return;
                }
            };
            let query = &buf[..len];
            match self.table.handle(&listener.id, query) {
                Action::Reply(reply) => {
                    let _ = listener.udp.send_to(&reply, client);
                }
                Action::Drop => {}
                Action::Forward => {
                    let sandbox = listener.id.clone();
                    self.forward(&sandbox, client, query.to_vec());
                }
            }
        }
    }

    /// The upstream servers of `sandbox`: its own, or the guest's from the DHCP lease.
    fn servers(&self, sandbox: &str) -> Vec<SocketAddr> {
        match self.table.upstream(sandbox) {
            Some(servers) if !servers.is_empty() => servers.to_vec(),
            _ => guest_resolvers(),
        }
    }

    fn forward(&mut self, sandbox: &str, client: SocketAddr, mut query: Vec<u8>) {
        let servers = self.servers(sandbox);
        let Some(original) = dns::message_id(&query) else {
            return;
        };
        if servers.is_empty() {
            self.reply(sandbox, client, dns::servfail(&query));
            return;
        }
        let server = servers[self.rotation % servers.len()];
        self.rotation = self.rotation.wrapping_add(1);
        if self.pending.len() >= MAX_PENDING
            && let Some(oldest) = self
                .pending
                .iter()
                .min_by_key(|(_, p)| p.deadline)
                .map(|(id, _)| *id)
        {
            self.pending.remove(&oldest);
        }
        let mut id = self.next_id;
        while self.pending.contains_key(&id) {
            id = id.wrapping_add(1);
        }
        self.next_id = id.wrapping_add(1);
        let saved = query.clone();
        dns::set_message_id(&mut query, id);
        if let Err(error) = self.upstream.send_to(&query, server) {
            debug!(%error, %server, "embedded DNS: cannot forward");
            self.reply(sandbox, client, dns::servfail(&saved));
            return;
        }
        self.pending.insert(
            id,
            Pending {
                sandbox: sandbox.to_owned(),
                client,
                id: original,
                server,
                query: saved,
                deadline: Instant::now() + UPSTREAM_TIMEOUT,
            },
        );
    }

    fn answers_from_upstream(&mut self) {
        let mut buf = [0_u8; BUFFER_LEN];
        loop {
            let (len, from) = match self.upstream.recv_from(&mut buf) {
                Ok(received) => received,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    debug!(%error, "embedded DNS: upstream receive failed");
                    return;
                }
            };
            let answer = &mut buf[..len];
            let Some(id) = dns::message_id(answer).filter(|_| dns::is_response(answer)) else {
                continue;
            };
            // Only the server the query went to may answer it.
            if self.pending.get(&id).is_none_or(|p| p.server != from) {
                continue;
            }
            let Some(pending) = self.pending.remove(&id) else {
                continue;
            };
            dns::set_message_id(answer, pending.id);
            let answer = answer.to_vec();
            self.reply(&pending.sandbox, pending.client, Some(answer));
        }
    }

    fn reply(&self, sandbox: &str, client: SocketAddr, message: Option<Vec<u8>>) {
        let Some(message) = message else {
            return;
        };
        if let Some(listener) = self.listeners.iter().find(|l| l.id == sandbox) {
            let _ = listener.udp.send_to(&message, client);
        }
    }

    /// Answers queries whose upstream server stayed silent with `SERVFAIL`.
    fn expire(&mut self) {
        let now = Instant::now();
        let expired: Vec<u16> = self
            .pending
            .iter()
            .filter(|(_, p)| p.deadline <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            if let Some(pending) = self.pending.remove(&id) {
                debug!(server = %pending.server, "embedded DNS: upstream timeout");
                self.reply(
                    &pending.sandbox,
                    pending.client,
                    dns::servfail(&pending.query),
                );
            }
        }
    }

    /// Accepts TCP connections on listener `index`, one thread each.
    fn accept(&mut self, index: usize) {
        loop {
            let listener = &self.listeners[index];
            let stream = match listener.tcp.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    debug!(%error, "embedded DNS: accept failed");
                    return;
                }
            };
            if Arc::strong_count(&self.connections) > MAX_TCP {
                continue;
            }
            let token = Arc::clone(&self.connections);
            let table = Arc::clone(&self.table);
            let sandbox = listener.id.clone();
            let servers = self.servers(&sandbox);
            let spawned = thread::Builder::new()
                .name("dns-tcp".into())
                .spawn(move || {
                    if let Err(error) = serve_tcp(stream, &table, &sandbox, &servers) {
                        debug!(%error, "embedded DNS: TCP connection ended");
                    }
                    drop(token);
                });
            if let Err(error) = spawned {
                debug!(%error, "embedded DNS: cannot start a TCP thread");
            }
        }
    }
}

/// The guest's resolvers from the uplink's DHCP lease.
fn guest_resolvers() -> Vec<SocketAddr> {
    network::current_lease().map_or_else(Vec::new, |lease| {
        lease
            .dns
            .iter()
            .map(|&server| SocketAddr::new(server.into(), dns::PORT))
            .collect()
    })
}

fn read_message(stream: &mut TcpStream) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0_u8; 2];
    match stream.read_exact(&mut len) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut message = vec![0; usize::from(u16::from_be_bytes(len))];
    stream.read_exact(&mut message)?;
    Ok(Some(message))
}

fn write_message(stream: &mut TcpStream, message: &[u8]) -> io::Result<()> {
    let len = u16::try_from(message.len()).map_err(|_| io::Error::other("message too long"))?;
    let mut framed = Vec::with_capacity(2 + message.len());
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(message);
    stream.write_all(&framed)
}

/// Answers queries on one TCP connection until the client closes it or stays silent.
fn serve_tcp(
    mut stream: TcpStream,
    table: &Table,
    sandbox: &str,
    servers: &[SocketAddr],
) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(TCP_IDLE))?;
    stream.set_write_timeout(Some(TCP_IDLE))?;
    let mut upstreams: BTreeMap<SocketAddr, TcpStream> = BTreeMap::new();
    while let Some(query) = read_message(&mut stream)? {
        let answer = match table.handle(sandbox, &query) {
            Action::Reply(reply) => Some(reply),
            Action::Drop => None,
            Action::Forward => Some(
                forward_tcp(&query, servers, &mut upstreams)
                    .or_else(|| dns::servfail(&query))
                    .unwrap_or_default(),
            ),
        };
        if let Some(answer) = answer.filter(|a| !a.is_empty()) {
            write_message(&mut stream, &answer)?;
        }
    }
    Ok(())
}

/// Sends `query` to the first upstream server that answers over TCP.
fn forward_tcp(
    query: &[u8],
    servers: &[SocketAddr],
    connections: &mut BTreeMap<SocketAddr, TcpStream>,
) -> Option<Vec<u8>> {
    for &server in servers {
        let exchange = |connections: &mut BTreeMap<SocketAddr, TcpStream>| -> io::Result<Vec<u8>> {
            let connection = match connections.entry(server) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let stream = TcpStream::connect_timeout(&server, UPSTREAM_TIMEOUT)?;
                    stream.set_read_timeout(Some(UPSTREAM_TIMEOUT))?;
                    stream.set_write_timeout(Some(UPSTREAM_TIMEOUT))?;
                    entry.insert(stream)
                }
            };
            write_message(connection, query)?;
            read_message(connection)?.ok_or_else(|| io::Error::other("upstream closed"))
        };
        match exchange(connections) {
            Ok(answer) => return Some(answer),
            Err(error) => {
                debug!(%error, %server, "embedded DNS: TCP upstream failed");
                connections.remove(&server);
            }
        }
    }
    None
}
