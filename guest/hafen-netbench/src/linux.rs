//! The Linux runtime: fork + exec of `hafen-init`, interface setup by DHCP and the servers.
//!
//! `unsafe` is limited to `fork(2)` and the `SIOC*IF*` interface ioctls, which have no safe
//! wrapper in `nix`.

#![allow(unsafe_code)]
#![warn(clippy::undocumented_unsafe_blocks)]

use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nix::libc;
use nix::net::if_::if_nameindex;
use nix::sys::socket::{
    AddressFamily, Backlog, SockFlag, SockType, SockaddrIn, VsockAddr, accept, bind, listen,
    setsockopt, socket, sockopt,
};
use nix::unistd::{ForkResult, Pid, execv, fork, getpid};

use crate::INIT_PATH;
use crate::dhcp::{self, MessageType};
use crate::protocol::{Command, HEADER_LEN, PORT, info_reply};

/// Read and write size of the sink and the source.
const BUFFER: usize = 256 * 1024;
/// How long DHCP may take in total.
const DHCP_TIMEOUT: Duration = Duration::from_secs(20);
/// How long to wait for one answer before sending the request again.
const DHCP_RETRY: Duration = Duration::from_millis(500);
/// How long an `Info` request waits for the network.
const INFO_TIMEOUT: Duration = Duration::from_secs(30);

/// Entry point on Linux.
pub fn main() -> ExitCode {
    if getpid() == Pid::from_raw(1) {
        // SAFETY: nothing else runs in this process yet (no threads), so the child may do
        // anything after the fork.
        match unsafe { fork() } {
            Ok(ForkResult::Parent { .. }) => exec_init(),
            Ok(ForkResult::Child) => {}
            Err(error) => {
                log(&format!(
                    "fork failed ({error}); starting hafen-init without the server"
                ));
                exec_init();
            }
        }
    }
    match serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log(&format!("fatal: {error}"));
            ExitCode::FAILURE
        }
    }
}

/// Replaces this process (PID 1) with `hafen-init`, keeping the environment the kernel passed.
fn exec_init() -> ! {
    let path = CString::new(INIT_PATH).expect("INIT_PATH has no NUL byte");
    let Err(error) = execv(&path, &[&path]);
    log(&format!("cannot exec {INIT_PATH}: {error}"));
    // PID 1 exiting panics the kernel, which then reboots (`panic=-1`): the VM stops.
    std::process::exit(1)
}

/// Writes one line to the console (best effort: there may be none).
fn log(message: &str) {
    let _ = writeln!(io::stderr(), "hafen-netbench: {message}");
}

/// The guest's IPv4 address once DHCP is done, or why it failed.
type Address = Result<Ipv4Addr, String>;

#[derive(Default)]
struct Network {
    address: Mutex<Option<Address>>,
    done: Condvar,
}

impl Network {
    fn set(&self, address: Address) {
        *self.address.lock().unwrap_or_else(PoisonError::into_inner) = Some(address);
        self.done.notify_all();
    }

    fn wait(&self, timeout: Duration) -> Address {
        let guard = self.address.lock().unwrap_or_else(PoisonError::into_inner);
        let (guard, _) = self
            .done
            .wait_timeout_while(guard, timeout, |address| address.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        guard
            .clone()
            .unwrap_or_else(|| Err("the network is not configured yet".into()))
    }
}

fn serve() -> io::Result<()> {
    let network = Arc::new(Network::default());
    {
        let network = Arc::clone(&network);
        thread::Builder::new().name("dhcp".into()).spawn(move || {
            let started = Instant::now();
            let result = configure();
            match &result {
                Ok((name, address, prefix)) => log(&format!(
                    "{name} {address}/{prefix} by DHCP in {} ms",
                    started.elapsed().as_millis()
                )),
                Err(error) => log(&format!("network setup failed: {error}")),
            }
            network.set(result.map(|(_, address, _)| address));
        })?;
    }

    // TCP on every address: binding works before the interface has one.
    let tcp = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, PORT))?;
    {
        let network = Arc::clone(&network);
        thread::Builder::new().name("tcp".into()).spawn(move || {
            for stream in tcp.incoming() {
                match stream {
                    Ok(stream) => spawn_handler(stream, &network),
                    Err(error) => log(&format!("TCP accept: {error}")),
                }
            }
        })?;
    }

    let vsock = socket(
        AddressFamily::Vsock,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    bind(
        vsock.as_raw_fd(),
        &VsockAddr::new(libc::VMADDR_CID_ANY, u32::from(PORT)),
    )?;
    listen(&vsock, Backlog::new(16)?)?;
    log(&format!("listening on vsock and TCP port {PORT}"));
    loop {
        match accept(vsock.as_fd()) {
            Ok(fd) => spawn_handler(File::from(fd), &network),
            Err(error) => log(&format!("vsock accept: {error}")),
        }
    }
}

fn spawn_handler<S: Read + Write + Send + 'static>(stream: S, network: &Arc<Network>) {
    let network = Arc::clone(network);
    let spawned = thread::Builder::new()
        .name("connection".into())
        .spawn(move || {
            if let Err(error) = handle(stream, &network) {
                log(&format!("connection: {error}"));
            }
        });
    if let Err(error) = spawned {
        log(&format!("cannot start a connection thread: {error}"));
    }
}

/// Serves one connection (protocol: [`crate::protocol`]).
fn handle(mut stream: impl Read + Write, network: &Network) -> io::Result<()> {
    let mut header = [0; HEADER_LEN];
    stream.read_exact(&mut header)?;
    match Command::decode(&header) {
        Some(Command::Info) => {
            let line = info_reply(&network.wait(INFO_TIMEOUT));
            stream.write_all(format!("{line}\n").as_bytes())
        }
        Some(Command::Sink(bytes)) => {
            let mut buffer = vec![0; BUFFER];
            let mut total: u64 = 0;
            while total < bytes {
                let want = usize::try_from(bytes - total).map_or(BUFFER, |left| left.min(BUFFER));
                match stream.read(&mut buffer[..want]) {
                    Ok(0) => break,
                    Ok(n) => total += n as u64,
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            stream.write_all(&total.to_be_bytes())
        }
        Some(Command::Source(bytes)) => {
            let buffer = vec![0xa5; BUFFER];
            let mut left = bytes;
            while left > 0 {
                let chunk = usize::try_from(left).map_or(BUFFER, |left| left.min(BUFFER));
                stream.write_all(&buffer[..chunk])?;
                left -= chunk as u64;
            }
            stream.flush()
        }
        None => Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("unknown command {:?}", header[0]),
        )),
    }
}

/// Brings up the first Ethernet interface and configures its address by DHCP. Returns the
/// interface name, the address and the prefix length.
fn configure() -> Result<(String, Ipv4Addr, u32), String> {
    let name = interface()?;
    let control: OwnedFd = socket(
        AddressFamily::Inet,
        SockType::Datagram,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .map_err(|e| format!("socket: {e}"))?;

    let mut request = ifreq(&name)?;
    ioctl(&control, libc::SIOCGIFFLAGS, &mut request).map_err(|e| format!("{name}: {e}"))?;
    // SAFETY: SIOCGIFFLAGS filled in the flags member.
    let flags = unsafe { request.ifr_ifru.ifru_flags };
    #[allow(
        clippy::cast_possible_truncation,
        reason = "IFF_UP (1) fits the short flags field"
    )]
    let up = libc::IFF_UP as libc::c_short;
    request.ifr_ifru.ifru_flags = flags | up;
    ioctl(&control, libc::SIOCSIFFLAGS, &mut request)
        .map_err(|e| format!("bringing up {name}: {e}"))?;

    let mut request = ifreq(&name)?;
    ioctl(&control, libc::SIOCGIFHWADDR, &mut request).map_err(|e| format!("{name}: {e}"))?;
    // SAFETY: SIOCGIFHWADDR filled in the hardware address member.
    let data = unsafe { request.ifr_ifru.ifru_hwaddr.sa_data };
    let mut mac = [0; 6];
    for (byte, c) in mac.iter_mut().zip(data) {
        *byte = c.to_ne_bytes()[0];
    }

    let lease = lease(&name, mac)?;
    let netmask = lease.netmask.unwrap_or(Ipv4Addr::new(255, 255, 255, 0));

    let mut request = ifreq(&name)?;
    request.ifr_ifru.ifru_addr = inet_sockaddr(lease.address);
    ioctl(&control, libc::SIOCSIFADDR, &mut request)
        .map_err(|e| format!("setting the address of {name}: {e}"))?;
    let mut request = ifreq(&name)?;
    request.ifr_ifru.ifru_netmask = inet_sockaddr(netmask);
    ioctl(&control, libc::SIOCSIFNETMASK, &mut request)
        .map_err(|e| format!("setting the netmask of {name}: {e}"))?;
    Ok((name, lease.address, netmask.to_bits().count_ones()))
}

/// The first Ethernet interface (`eth*`): the virtio-net device. (`lo` and the `dummy0` that
/// `CONFIG_DUMMY` creates exist, too.)
fn interface() -> Result<String, String> {
    let interfaces = if_nameindex().map_err(|e| format!("listing interfaces: {e}"))?;
    interfaces
        .iter()
        .map(|i| i.name().to_string_lossy().into_owned())
        .find(|name| name.starts_with("eth"))
        .ok_or_else(|| "no network interface (is the VM's virtio-net device missing?)".into())
}

/// DISCOVER → OFFER → REQUEST → ACK, retried until [`DHCP_TIMEOUT`].
fn lease(name: &str, mac: [u8; 6]) -> Result<dhcp::Reply, String> {
    // `SO_REUSEADDR` and the device before `bind`, as hafen-init's uplink does: both clients
    // bind port 68 at the same time, and without the option on both, whichever binds second
    // fails with `EADDRINUSE`.
    let error = |e: nix::errno::Errno| format!("DHCP socket on {name}: {e}");
    let fd = socket(
        AddressFamily::Inet,
        SockType::Datagram,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .map_err(error)?;
    setsockopt(&fd, sockopt::ReuseAddr, &true).map_err(error)?;
    setsockopt(&fd, sockopt::BindToDevice, &OsString::from(name)).map_err(error)?;
    bind(
        fd.as_raw_fd(),
        &SockaddrIn::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, dhcp::CLIENT_PORT)),
    )
    .map_err(error)?;
    let socket = UdpSocket::from(fd);
    socket
        .set_broadcast(true)
        .and_then(|()| socket.set_read_timeout(Some(DHCP_RETRY)))
        .map_err(|e| format!("DHCP socket: {e}"))?;
    let server = SocketAddrV4::new(Ipv4Addr::BROADCAST, dhcp::SERVER_PORT);
    let xid = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x6861_6665, |d| d.subsec_nanos());

    let deadline = Instant::now() + DHCP_TIMEOUT;
    let mut last_error = String::from("no answer from a DHCP server");
    while Instant::now() < deadline {
        let send = |packet: &[u8]| {
            socket
                .send_to(packet, server)
                .map(drop)
                .map_err(|e| format!("sending a DHCP request on {name}: {e}"))
        };
        send(&dhcp::discover(xid, mac))?;
        let Some(offer) = receive(&socket, xid, mac, MessageType::Offer) else {
            continue;
        };
        let Some(server_id) = offer.server else {
            last_error = "DHCP offer without a server identifier".into();
            continue;
        };
        send(&dhcp::request(xid, mac, offer.address, server_id))?;
        match receive(&socket, xid, mac, MessageType::Ack) {
            Some(ack) if ack.kind == MessageType::Ack => return Ok(ack),
            Some(_) => last_error = format!("DHCP server refused {}", offer.address),
            None => {}
        }
    }
    Err(last_error)
}

/// Waits up to [`DHCP_RETRY`] for an answer of kind `want` (or a NAK) to this client.
fn receive(socket: &UdpSocket, xid: u32, mac: [u8; 6], want: MessageType) -> Option<dhcp::Reply> {
    let until = Instant::now() + DHCP_RETRY;
    let mut buffer = [0; 1500];
    while Instant::now() < until {
        let Ok(len) = socket.recv(&mut buffer) else {
            return None; // timeout
        };
        if let Some(reply) = dhcp::parse(&buffer[..len], xid, mac)
            && (reply.kind == want || reply.kind == MessageType::Nak)
        {
            return Some(reply);
        }
    }
    None
}

fn ifreq(name: &str) -> Result<libc::ifreq, String> {
    if name.len() >= libc::IFNAMSIZ {
        return Err(format!("interface name {name:?} is too long"));
    }
    // SAFETY: `ifreq` is plain old data (a name array and a union of integers, sockaddrs and a
    // pointer); all zeroes is a valid value of every member.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (c, byte) in request.ifr_name.iter_mut().zip(name.bytes()) {
        *c = libc::c_char::from_ne_bytes([byte]);
    }
    Ok(request)
}

fn ioctl(fd: &OwnedFd, request: libc::c_ulong, ifreq: &mut libc::ifreq) -> io::Result<()> {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::useless_conversion,
        reason = "the SIOC* numbers fit the request type, which is c_int on musl"
    )]
    let request = request as libc::Ioctl;
    // SAFETY: `ifreq` is a valid, exclusively borrowed `struct ifreq` that outlives the call;
    // the SIOC*IF* requests used here read and write only that struct.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), request, std::ptr::from_mut(ifreq)) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// `struct sockaddr` for an IPv4 address (the layout of `sockaddr_in`, port 0).
fn inet_sockaddr(address: Ipv4Addr) -> libc::sockaddr {
    let mut data = [0; 14];
    for (c, byte) in data[2..6].iter_mut().zip(address.octets()) {
        *c = libc::c_char::from_ne_bytes([byte]);
    }
    libc::sockaddr {
        #[allow(clippy::cast_possible_truncation, reason = "AF_INET is 2")]
        sa_family: libc::AF_INET as libc::sa_family_t,
        sa_data: data,
    }
}
