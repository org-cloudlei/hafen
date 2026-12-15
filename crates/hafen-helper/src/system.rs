//! The real routing table on macOS: `PF_ROUTE` socket writes, the `NET_RT_DUMP` sysctl and
//! `getifaddrs`.
//!
//! Reading needs no privileges; adding or deleting a route needs root (the kernel answers
//! `EPERM` otherwise).

use std::ffi::CStr;
use std::io;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicI32, Ordering};

use hafen_net::Ipv4Prefix;
use hafen_net::policy::{HostNetwork, Interface};
use hafen_net::prefix::mask_len;
use hafen_net::rtmsg::{self, Change};
use socket2::{Domain, Socket, Type};

use crate::server::RouteTable;

/// The host's routing table.
#[derive(Debug, Default)]
pub struct SystemRoutes {
    seq: AtomicI32,
}

impl SystemRoutes {
    fn send(&self, change: Change, destination: Ipv4Prefix, gateway: Ipv4Addr) -> io::Result<()> {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let message = rtmsg::encode(change, seq, destination, gateway);
        let socket = Socket::new(
            Domain::from(libc::PF_ROUTE),
            Type::from(libc::SOCK_RAW),
            None,
        )?;
        // The routing socket takes one message per write; errors come back from the write.
        match socket.send(&message) {
            Ok(n) if n == message.len() => Ok(()),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short write to the routing socket",
            )),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {
                Err(io::Error::new(io::ErrorKind::NotFound, error))
            }
            Err(error) => Err(error),
        }
    }
}

impl RouteTable for SystemRoutes {
    fn snapshot(&self) -> io::Result<HostNetwork> {
        let interfaces = interfaces()?;
        let routes = rtmsg::parse_dump(&route_dump()?)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            .into_iter()
            .map(|route| {
                let name = interface_name(route.index);
                route.into_route(name)
            })
            .collect();
        Ok(HostNetwork { interfaces, routes })
    }

    fn add(&self, destination: Ipv4Prefix, gateway: Ipv4Addr) -> io::Result<()> {
        self.send(Change::Add, destination, gateway)
    }

    fn delete(&self, destination: Ipv4Prefix, gateway: Ipv4Addr) -> io::Result<()> {
        // Only a route that is still ours: same destination, gateway and marker.
        let ours = self.snapshot()?.routes.iter().any(|r| {
            r.marked && !r.cloned && r.destination == destination && r.gateway == Some(gateway)
        });
        if !ours {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        self.send(Change::Delete, destination, gateway)
    }
}

/// Whether this process runs as root (route changes need it).
#[must_use]
pub fn is_root() -> bool {
    // SAFETY: `geteuid` has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// The IPv4 routing table, `sysctl {CTL_NET, PF_ROUTE, 0, AF_INET, NET_RT_DUMP, 0}`.
fn route_dump() -> io::Result<Vec<u8>> {
    let mut mib = [
        libc::CTL_NET,
        libc::PF_ROUTE,
        0,
        libc::AF_INET,
        libc::NET_RT_DUMP,
        0,
    ];
    let count = libc::c_uint::try_from(mib.len()).unwrap_or(6);
    for _ in 0..4 {
        let mut len: libc::size_t = 0;
        // SAFETY: `mib` holds `count` integers; a null buffer asks for the size only.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                count,
                std::ptr::null_mut(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // The table can grow between the two calls.
        len += len / 2 + 4096;
        let mut buffer = vec![0u8; len];
        // SAFETY: `buffer` is writable for `len` bytes; the kernel updates `len` to what it wrote.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                count,
                buffer.as_mut_ptr().cast(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            buffer.truncate(len);
            return Ok(buffer);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ENOMEM) {
            return Err(error);
        }
    }
    Err(io::Error::other("the routing table keeps growing"))
}

fn ipv4(sockaddr: *const libc::sockaddr) -> Option<Ipv4Addr> {
    if sockaddr.is_null() {
        return None;
    }
    // SAFETY: non-null `sockaddr` from `getifaddrs`, valid until `freeifaddrs`; `sa_family` is
    // in the common header of every sockaddr.
    let family = unsafe { (*sockaddr).sa_family };
    if i32::from(family) != libc::AF_INET {
        return None;
    }
    // SAFETY: an `AF_INET` address is a `sockaddr_in`.
    let address = unsafe { (*sockaddr.cast::<libc::sockaddr_in>()).sin_addr.s_addr };
    Some(Ipv4Addr::from(u32::from_be(address)))
}

/// The host's IPv4 interface addresses.
fn interfaces() -> io::Result<Vec<Interface>> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` fills `list` with a linked list we free below.
    if unsafe { libc::getifaddrs(&raw mut list) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut interfaces = Vec::new();
    let mut entry = list;
    while !entry.is_null() {
        // SAFETY: `entry` is a node of the list `getifaddrs` returned, not yet freed.
        let ifa = unsafe { &*entry };
        if let (Some(address), Some(mask)) = (ipv4(ifa.ifa_addr), ipv4(ifa.ifa_netmask))
            && !ifa.ifa_name.is_null()
            && let Some(prefix) = mask_len(mask)
        {
            // SAFETY: `ifa_name` is a NUL-terminated string owned by the list.
            let name = unsafe { CStr::from_ptr(ifa.ifa_name) };
            interfaces.push(Interface {
                name: name.to_string_lossy().into_owned(),
                address,
                prefix,
            });
        }
        entry = ifa.ifa_next;
    }
    // SAFETY: `list` came from `getifaddrs` and is freed once.
    unsafe { libc::freeifaddrs(list) };
    Ok(interfaces)
}

fn interface_name(index: u16) -> Option<String> {
    if index == 0 {
        return None;
    }
    let mut name = [0 as libc::c_char; libc::IFNAMSIZ];
    // SAFETY: `name` has room for `IFNAMSIZ` bytes, as `if_indextoname` requires.
    let found = unsafe { libc::if_indextoname(u32::from(index), name.as_mut_ptr()) };
    if found.is_null() {
        return None;
    }
    // SAFETY: on success `name` holds a NUL-terminated string.
    let name = unsafe { CStr::from_ptr(name.as_ptr()) };
    Some(name.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_the_sdk() {
        assert_eq!(size_of::<libc::rt_msghdr>(), rtmsg::HEADER_LEN);
        assert_eq!(i32::from(rtmsg::VERSION), libc::RTM_VERSION);
        assert_eq!(i32::from(rtmsg::RTM_ADD), libc::RTM_ADD);
        assert_eq!(i32::from(rtmsg::RTM_DELETE), libc::RTM_DELETE);
        assert_eq!(i32::from(rtmsg::RTM_GET), libc::RTM_GET);
        assert_eq!(rtmsg::RTA_DST, libc::RTA_DST);
        assert_eq!(rtmsg::RTA_GATEWAY, libc::RTA_GATEWAY);
        assert_eq!(rtmsg::RTA_NETMASK, libc::RTA_NETMASK);
        assert_eq!(rtmsg::RTF_UP, libc::RTF_UP);
        assert_eq!(rtmsg::RTF_GATEWAY, libc::RTF_GATEWAY);
        assert_eq!(rtmsg::RTF_HOST, libc::RTF_HOST);
        assert_eq!(rtmsg::RTF_STATIC, libc::RTF_STATIC);
        assert_eq!(rtmsg::RTF_PROTO1, libc::RTF_PROTO1);
        assert_eq!(rtmsg::RTF_PROTO2, libc::RTF_PROTO2);
        assert_eq!(rtmsg::RTF_WASCLONED, libc::RTF_WASCLONED);
    }

    /// Reads the live table (no privileges, no changes).
    #[test]
    fn reads_the_host_table() {
        let host = SystemRoutes::default().snapshot().expect("snapshot");
        assert!(
            host.interfaces
                .iter()
                .any(|i| i.name == "lo0" && i.address == Ipv4Addr::LOCALHOST && i.prefix == 8),
            "{:?}",
            host.interfaces
        );
        assert!(
            host.routes.iter().any(|r| r.destination
                == "127.0.0.0/8".parse::<Ipv4Prefix>().expect("prefix")
                && r.interface.as_deref() == Some("lo0")),
            "{:?}",
            host.routes
        );
    }

    /// The whole server path on the live host, as a normal user: real snapshot, real policy,
    /// real routing socket, which refuses the change. Needs a VM NAT bridge (`bridge*`, any VM
    /// running); skipped without one.
    #[test]
    fn live_sync_as_a_normal_user_is_refused_per_route() {
        use hafen_net::protocol::Request;

        use crate::server::Server;

        if is_root() {
            eprintln!("running as root: skipped, this test must not change routes");
            return;
        }
        let server = Server::new(SystemRoutes::default());
        let host = server.table().snapshot().expect("snapshot");
        let Some(gateway) = host.interfaces.iter().find_map(|i| {
            let candidate = Ipv4Addr::from(u32::from(i.network().address()) + 2);
            hafen_net::policy::check_gateway(&host, candidate)
                .ok()
                .map(|_| candidate)
        }) else {
            eprintln!("no VM bridge on this host: skipped");
            return;
        };
        let destination: Ipv4Prefix = "172.31.254.0/24".parse().expect("prefix");
        if host
            .routes
            .iter()
            .any(|r| !r.destination.is_default() && r.destination.overlaps(destination))
        {
            eprintln!("{destination} is in use on this host: skipped");
            return;
        }
        let reply = server
            .handle(
                1,
                Request::Sync {
                    gateway,
                    destinations: vec![destination],
                },
            )
            .expect("the request is valid");
        assert_eq!(reply.active, Vec::new());
        assert_eq!(reply.rejected.len(), 1, "{:?}", reply.rejected);
        assert!(
            reply.rejected[0].1.contains("not permitted"),
            "{:?}",
            reply.rejected
        );
    }

    /// Without root the kernel refuses route changes. The route is harmless even if it were
    /// added: documentation addresses, through a gateway that is on no link.
    #[test]
    fn route_changes_need_root() {
        if is_root() {
            eprintln!("running as root: skipped, this test must not change routes");
            return;
        }
        let table = SystemRoutes::default();
        let destination: Ipv4Prefix = "198.51.100.0/24".parse().expect("prefix");
        let error = table
            .add(destination, Ipv4Addr::new(192, 0, 2, 1))
            .expect_err("non-root must not add routes");
        assert_eq!(error.raw_os_error(), Some(libc::EPERM), "{error}");
    }
}
