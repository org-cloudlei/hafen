//! The guest's uplink (Linux only): brings up `lo` and the virtio-net interface, leases an IPv4
//! address by DHCP from Virtualization.framework's NAT, sets the address, the default route and
//! `/run/resolv.conf`, and renews the lease.
//!
//! Everything runs on one dedicated thread, so PID 1's event loop never waits for the network.
//! The thread sleeps until the renewal time T1 of the lease (no polling); failed attempts are
//! retried with [`Backoff`] (at most one per second). An infinite lease ends the thread once it
//! is applied. Without an `eth*` interface (a VM without a network device) the thread logs that
//! and ends.
//!
//! With `hafen.uplink_napi=threaded` (experimental, #79) the uplink's receive processing is
//! switched to kernel threads once, right after the interface comes up ([`crate::napi`]).
//!
//! The pure parts (messages, lease, timing, `resolv.conf`) live in [`crate::dhcp`] and
//! [`crate::network`]. `unsafe` is limited to the `SIOC*` interface and route ioctls, which have
//! no safe wrapper in `nix`.

#![allow(unsafe_code)]
#![warn(clippy::undocumented_unsafe_blocks)]

use std::ffi::{CString, OsString};
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::{AsRawFd, OwnedFd};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nix::errno::Errno;
use nix::libc;
use nix::net::if_::if_nameindex;
use nix::sys::socket::{
    AddressFamily, SockFlag, SockType, SockaddrIn, bind, setsockopt, socket, sockopt,
};
use tracing::{debug, error, info, warn};

use crate::dhcp::{self, MessageType, Reply};
use crate::napi::{self, UplinkNapi};
use crate::network::{Backoff, Lease, RESOLV_CONF, resolv_conf, uplink_interface};

/// How long each attempt of DISCOVER → ACK waits for an answer before sending again; after the
/// last one the exchange counts as failed and [`Backoff`] starts. The first waits are short:
/// right after the interface comes up, VZ drops the first packet now and then, and a lost
/// DISCOVER would otherwise delay the network by a second at every boot.
const RETRANSMIT: [Duration; 5] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// How long a renewal waits for its answer.
const RENEW_TIMEOUT: Duration = Duration::from_secs(2);

/// Switches `interface` to threaded NAPI and logs the outcome, with the NAPI threads' process
/// IDs and the online CPUs, so a benchmark can check from the console log that the switch took
/// effect. Failures keep the kernel's default.
fn threaded_napi(interface: &str) {
    let online = fs::read_to_string("/sys/devices/system/cpu/online")
        .map_or_else(|_| String::new(), |cpus| cpus.trim().to_owned());
    match napi::enable_threaded(std::path::Path::new("/sys"), interface) {
        Ok(enabled) => {
            let threads =
                napi::napi_threads(std::path::Path::new("/proc"), interface).unwrap_or_default();
            // forward-ab-report.py looks for "threaded NAPI on uplink <interface> ".
            info!(
                ?enabled,
                ?threads,
                cpus = %online,
                "threaded NAPI on uplink {interface} ({})",
                napi::BOOT_OPTION
            );
        }
        Err(error) => warn!(cpus = %online, "{error}; the uplink keeps softirq NAPI"),
    }
}

/// Starts the uplink thread. Never blocks; failures are logged (the guest then has no network,
/// but containers that need none still run).
pub fn start(napi: UplinkNapi) {
    let spawned =
        thread::Builder::new()
            .name("uplink".into())
            .spawn(move || match Uplink::open(napi) {
                Ok(Some(uplink)) => uplink.run(),
                Ok(None) => info!("no network interface: the guest has no network"),
                Err(error) => error!("network setup failed: {error}"),
            });
    if let Err(error) = spawned {
        error!(%error, "cannot start the network thread: the guest has no network");
    }
}

/// The uplink interface and a socket for its ioctls.
struct Uplink {
    /// `AF_INET` datagram socket, only used for ioctls.
    control: OwnedFd,
    name: String,
    mac: [u8; 6],
}

impl Uplink {
    /// Brings up `lo` and the first `eth*` interface, with `napi` for its receive processing;
    /// `None` if there is none.
    fn open(napi: UplinkNapi) -> Result<Option<Self>, String> {
        let control = socket(
            AddressFamily::Inet,
            SockType::Datagram,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .map_err(|e| format!("socket: {e}"))?;
        // The kernel gives `lo` 127.0.0.1/8 (and ::1) when it comes up.
        if let Err(error) = set_up(&control, "lo") {
            warn!("{error}");
        }
        let interfaces = if_nameindex().map_err(|e| format!("listing interfaces: {e}"))?;
        let names: Vec<String> = interfaces
            .iter()
            .map(|i| i.name().to_string_lossy().into_owned())
            .collect();
        let Some(name) = uplink_interface(names.iter().map(String::as_str)).map(str::to_owned)
        else {
            return Ok(None);
        };
        set_up(&control, &name)?;
        if napi == UplinkNapi::Threaded {
            threaded_napi(&name);
        }
        let mac = hardware_address(&control, &name)?;
        Ok(Some(Self { control, name, mac }))
    }

    /// Leases, applies and renews, forever (or until an infinite lease is applied).
    fn run(self) {
        let (mut lease, mut bound) = self.acquire();
        self.apply(None, &lease);
        loop {
            let Some(timing) = lease.timing else {
                debug!(interface = %self.name, "infinite DHCP lease: no renewal");
                return;
            };
            thread::sleep((bound + timing.renew).saturating_duration_since(Instant::now()));
            let (next, at) = self.extend(&lease, bound).unwrap_or_else(|| {
                warn!(interface = %self.name, "DHCP lease lost; asking for a new one");
                self.acquire()
            });
            self.apply(Some(&lease), &next);
            lease = next;
            bound = at;
        }
    }

    /// DISCOVER → OFFER → REQUEST → ACK until it succeeds, with [`Backoff`] between failed
    /// exchanges. Returns the lease and when its REQUEST was sent.
    fn acquire(&self) -> (Lease, Instant) {
        let mut backoff = Backoff::new();
        loop {
            match self.discover() {
                Ok(acquired) => return acquired,
                Err(error) => {
                    let delay = backoff.next_delay();
                    warn!(interface = %self.name, %error, retry_in = ?delay, "DHCP failed");
                    thread::sleep(delay);
                }
            }
        }
    }

    fn discover(&self) -> Result<(Lease, Instant), String> {
        let socket = self.dhcp_socket()?;
        let xid = transaction_id();
        let broadcast = SocketAddrV4::new(Ipv4Addr::BROADCAST, dhcp::SERVER_PORT);
        let mut last_error = String::from("no answer from a DHCP server");
        for timeout in RETRANSMIT {
            send(&socket, &dhcp::discover(xid, self.mac), broadcast)?;
            let Some(offer) = receive(&socket, xid, self.mac, MessageType::Offer, timeout)
                .filter(|reply| reply.kind == MessageType::Offer)
            else {
                continue;
            };
            let Some(server) = offer.server else {
                last_error = "DHCP offer without a server identifier".into();
                continue;
            };
            let sent = Instant::now();
            send(
                &socket,
                &dhcp::request(xid, self.mac, offer.address, server),
                broadcast,
            )?;
            match receive(&socket, xid, self.mac, MessageType::Ack, timeout) {
                Some(ack) => return Lease::from_ack(&ack, server).map(|lease| (lease, sent)),
                None => last_error = format!("no DHCP ACK for {}", offer.address),
            }
        }
        Err(last_error)
    }

    /// Renews `lease` (granted at `bound`): unicast to its server until T2, then broadcast until
    /// it expires, with [`Backoff`] between attempts. `None` when the server refused or the
    /// lease expired.
    fn extend(&self, lease: &Lease, bound: Instant) -> Option<(Lease, Instant)> {
        let timing = lease.timing?;
        let mut backoff = Backoff::new();
        loop {
            let now = Instant::now();
            if now >= bound + timing.expiry {
                return None;
            }
            let rebinding = now >= bound + timing.rebind;
            let server = if rebinding {
                Ipv4Addr::BROADCAST
            } else {
                lease.server
            };
            match self.renew(lease.address, server) {
                Ok(Some(reply)) => match Lease::from_ack(&reply, lease.server) {
                    Ok(renewed) => {
                        debug!(interface = %self.name, address = %renewed.address, "DHCP lease renewed");
                        return Some((renewed, now));
                    }
                    Err(error) => {
                        warn!(interface = %self.name, %error, "DHCP renewal refused");
                        return None;
                    }
                },
                Ok(None) => {
                    debug!(interface = %self.name, %server, "no answer to the DHCP renewal");
                }
                Err(error) => debug!(interface = %self.name, %error, "DHCP renewal failed"),
            }
            let deadline = bound
                + if rebinding {
                    timing.expiry
                } else {
                    timing.rebind
                };
            let delay = backoff.next_delay();
            let wait = delay.min(deadline.saturating_duration_since(Instant::now()));
            thread::sleep(wait);
        }
    }

    /// One renewal REQUEST from `address` to `server`: the ACK or NAK, or `None` without an
    /// answer.
    fn renew(&self, address: Ipv4Addr, server: Ipv4Addr) -> Result<Option<Reply>, String> {
        let socket = self.dhcp_socket()?;
        let xid = transaction_id();
        send(
            &socket,
            &dhcp::renew(xid, self.mac, address),
            SocketAddrV4::new(server, dhcp::SERVER_PORT),
        )?;
        Ok(receive(
            &socket,
            xid,
            self.mac,
            MessageType::Ack,
            RENEW_TIMEOUT,
        ))
    }

    /// A UDP socket on port 68 of the uplink interface, for one exchange. `SO_REUSEADDR`: the
    /// test-only `hafen-netbench` runs its own DHCP client at the same time.
    fn dhcp_socket(&self) -> Result<UdpSocket, String> {
        let error = |e: Errno| format!("DHCP socket on {}: {e}", self.name);
        let fd = socket(
            AddressFamily::Inet,
            SockType::Datagram,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .map_err(error)?;
        setsockopt(&fd, sockopt::ReuseAddr, &true).map_err(error)?;
        setsockopt(&fd, sockopt::Broadcast, &true).map_err(error)?;
        setsockopt(&fd, sockopt::BindToDevice, &OsString::from(&self.name)).map_err(error)?;
        bind(
            fd.as_raw_fd(),
            &SockaddrIn::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, dhcp::CLIENT_PORT)),
        )
        .map_err(error)?;
        Ok(UdpSocket::from(fd))
    }

    /// Configures `lease` on the interface, the default route and the resolver, changing only
    /// what differs from `old`, and logs the result.
    fn apply(&self, old: Option<&Lease>, lease: &Lease) {
        if old.is_some_and(|old| old.same_network(lease)) {
            return;
        }
        let name = &self.name;
        let mut ok = true;
        if !old.is_some_and(|old| old.same_address(lease))
            && let Err(error) = self.set_address(lease)
        {
            error!("{error}");
            ok = false;
        }
        // Changing the address removes the routes through the old one, so the route is (re)added
        // after every change; an existing one is fine.
        if let Some(old_router) = old.and_then(|old| old.router)
            && Some(old_router) != lease.router
            && let Err(error) = self.route(libc::SIOCDELRT, old_router)
            && error.raw_os_error() != Some(libc::ESRCH)
        {
            warn!(%error, gateway = %old_router, "cannot remove the old default route");
        }
        if let Some(router) = lease.router {
            if let Err(error) = self.route(libc::SIOCADDRT, router)
                && error.raw_os_error() != Some(libc::EEXIST)
            {
                error!(%error, gateway = %router, "cannot add the default route");
                ok = false;
            }
        } else {
            warn!(interface = %name, "the DHCP server sent no router: no default route");
        }
        if old.is_none_or(|old| old.dns != lease.dns)
            && let Err(error) = write_resolv_conf(name, &lease.dns)
        {
            error!(%error, path = RESOLV_CONF, "cannot write the resolver configuration");
            ok = false;
        }
        crate::network::set_current_lease(Some(lease.clone()));
        let (address, gateway, dns) = lease.describe();
        if ok {
            info!(interface = %name, %address, %gateway, %dns, "network configured");
        } else {
            warn!(interface = %name, %address, %gateway, %dns, "network partly configured");
        }
    }

    fn set_address(&self, lease: &Lease) -> Result<(), String> {
        let name = &self.name;
        let mut request = ifreq(name)?;
        request.ifr_ifru.ifru_addr = inet_sockaddr(lease.address);
        // SAFETY: SIOCSIFADDR reads a `struct ifreq`.
        unsafe { ioctl(&self.control, libc::SIOCSIFADDR, &mut request) }
            .map_err(|e| format!("setting the address of {name}: {e}"))?;
        let mut request = ifreq(name)?;
        request.ifr_ifru.ifru_netmask = inet_sockaddr(lease.netmask);
        // SAFETY: SIOCSIFNETMASK reads a `struct ifreq`.
        unsafe { ioctl(&self.control, libc::SIOCSIFNETMASK, &mut request) }
            .map_err(|e| format!("setting the netmask of {name}: {e}"))
    }

    /// Adds (`SIOCADDRT`) or deletes (`SIOCDELRT`) the default route via `gateway` on the
    /// uplink interface.
    fn route(&self, request: libc::c_ulong, gateway: Ipv4Addr) -> io::Result<()> {
        let device = CString::new(self.name.as_str())
            .map_err(|_| io::Error::other("interface name with a NUL byte"))?;
        // SAFETY: `rtentry` is plain old data (integers, sockaddrs and a pointer); all zeroes is
        // a valid value of every member (a null `rt_dev` means any device).
        let mut route: libc::rtentry = unsafe { std::mem::zeroed() };
        route.rt_dst = inet_sockaddr(Ipv4Addr::UNSPECIFIED);
        route.rt_genmask = inet_sockaddr(Ipv4Addr::UNSPECIFIED);
        route.rt_gateway = inet_sockaddr(gateway);
        route.rt_flags = libc::RTF_UP | libc::RTF_GATEWAY;
        route.rt_dev = device.as_ptr().cast_mut();
        // SAFETY: SIOCADDRT and SIOCDELRT read a `struct rtentry`; `rt_dev` points to a
        // NUL-terminated name (`device`) that outlives the call and that the kernel only reads.
        unsafe { ioctl(&self.control, request, &mut route) }
    }
}

/// Writes `/run/resolv.conf` atomically (temporary file + rename), so a resolver never reads a
/// half-written file.
fn write_resolv_conf(interface: &str, dns: &[Ipv4Addr]) -> io::Result<()> {
    let temporary = format!("{RESOLV_CONF}.tmp");
    fs::write(&temporary, resolv_conf(interface, dns))?;
    fs::rename(&temporary, RESOLV_CONF)
}

fn send(socket: &UdpSocket, packet: &[u8], to: SocketAddrV4) -> Result<(), String> {
    socket
        .send_to(packet, to)
        .map(drop)
        .map_err(|e| format!("sending a DHCP message to {to}: {e}"))
}

/// Waits up to `timeout` for an answer of kind `want` (or a NAK) to this client.
fn receive(
    socket: &UdpSocket,
    xid: u32,
    mac: [u8; 6],
    want: MessageType,
    timeout: Duration,
) -> Option<Reply> {
    let until = Instant::now() + timeout;
    let mut buffer = [0; 1500];
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || socket.set_read_timeout(Some(left)).is_err() {
            return None;
        }
        match socket.recv(&mut buffer) {
            Ok(len) => {
                if let Some(reply) = dhcp::parse(&buffer[..len], xid, mac)
                    && (reply.kind == want || reply.kind == MessageType::Nak)
                {
                    return Some(reply);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None, // timeout
        }
    }
}

/// A fresh transaction id per exchange (RFC 2131: random, so answers to an earlier exchange are
/// ignored).
fn transaction_id() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x6861_6665, |d| d.subsec_nanos())
}

/// Sets `IFF_UP` on interface `name`.
fn set_up(control: &OwnedFd, name: &str) -> Result<(), String> {
    let mut request = ifreq(name)?;
    // SAFETY: SIOCGIFFLAGS writes the flags member of a `struct ifreq`.
    unsafe { ioctl(control, libc::SIOCGIFFLAGS, &mut request) }
        .map_err(|e| format!("{name}: {e}"))?;
    // SAFETY: SIOCGIFFLAGS filled in the flags member.
    let flags = unsafe { request.ifr_ifru.ifru_flags };
    #[allow(
        clippy::cast_possible_truncation,
        reason = "IFF_UP (1) fits the short flags field"
    )]
    let up = libc::IFF_UP as libc::c_short;
    request.ifr_ifru.ifru_flags = flags | up;
    // SAFETY: SIOCSIFFLAGS reads a `struct ifreq`.
    unsafe { ioctl(control, libc::SIOCSIFFLAGS, &mut request) }
        .map_err(|e| format!("bringing up {name}: {e}"))
}

fn hardware_address(control: &OwnedFd, name: &str) -> Result<[u8; 6], String> {
    let mut request = ifreq(name)?;
    // SAFETY: SIOCGIFHWADDR writes the hardware address member of a `struct ifreq`.
    unsafe { ioctl(control, libc::SIOCGIFHWADDR, &mut request) }
        .map_err(|e| format!("{name}: {e}"))?;
    // SAFETY: SIOCGIFHWADDR filled in the hardware address member.
    let data = unsafe { request.ifr_ifru.ifru_hwaddr.sa_data };
    let mut mac = [0; 6];
    for (byte, c) in mac.iter_mut().zip(data) {
        *byte = c.to_ne_bytes()[0];
    }
    Ok(mac)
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

/// `ioctl(fd, request, arg)`.
///
/// # Safety
///
/// `request` must be an ioctl that reads and writes only a `T` (and memory `T` points to that
/// the caller keeps valid for the call).
unsafe fn ioctl<T>(fd: &OwnedFd, request: libc::c_ulong, arg: &mut T) -> io::Result<()> {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::useless_conversion,
        reason = "the SIOC* numbers fit the request type, which is c_int on musl"
    )]
    let request = request as libc::Ioctl;
    // SAFETY: `arg` is a valid, exclusively borrowed `T` that outlives the call; the caller
    // guarantees that `request` only accesses it (and what it points to).
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), request, std::ptr::from_mut(arg)) };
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
