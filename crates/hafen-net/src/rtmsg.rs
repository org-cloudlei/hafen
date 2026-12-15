//! BSD routing messages as macOS (XNU) defines them in `<net/route.h>`: `RTM_ADD`/`RTM_DELETE`
//! for a `PF_ROUTE` socket, and the parser for the routing table that
//! `sysctl {CTL_NET, PF_ROUTE, 0, AF_INET, NET_RT_DUMP, 0}` returns.
//!
//! The helper speaks the routing socket directly instead of running `/sbin/route`: no process,
//! no argument quoting, and the route carries the helper's marker flags ([`MARKER`]), so it can
//! find and remove its own routes later, even after a crash.
//!
//! Layouts (all native-endian, arm64: little-endian; addresses in network byte order):
//! `rt_msghdr` is 92 bytes (`hafen-helper` checks this against `libc` on macOS), followed by
//! one `sockaddr` per bit of `rtm_addrs` in `RTA_*` order, each padded to 4 bytes.

use std::net::Ipv4Addr;

use crate::policy::Route;
use crate::prefix::{Ipv4Prefix, mask_len};

/// `RTM_VERSION`.
pub const VERSION: u8 = 5;
/// `sizeof(struct rt_msghdr)` on macOS.
pub const HEADER_LEN: usize = 92;

pub const RTM_ADD: u8 = 0x1;
pub const RTM_DELETE: u8 = 0x2;
pub const RTM_GET: u8 = 0x4;

pub const RTA_DST: i32 = 0x1;
pub const RTA_GATEWAY: i32 = 0x2;
pub const RTA_NETMASK: i32 = 0x4;
/// Number of `RTA_*` slots (`RTAX_MAX`).
const RTAX_MAX: u32 = 8;

pub const RTF_UP: i32 = 0x1;
pub const RTF_GATEWAY: i32 = 0x2;
pub const RTF_HOST: i32 = 0x4;
pub const RTF_STATIC: i32 = 0x800;
pub const RTF_PROTO2: i32 = 0x4000;
pub const RTF_PROTO1: i32 = 0x8000;
pub const RTF_WASCLONED: i32 = 0x2_0000;

/// The helper's routes carry both protocol-specific flags (`route -proto1 -proto2`); macOS sets
/// neither on its own routes.
pub const MARKER: i32 = RTF_PROTO1 | RTF_PROTO2;

const AF_INET: u8 = 2;
const SOCKADDR_IN_LEN: u8 = 16;

/// A route change for the routing socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Add,
    Delete,
}

fn sockaddr_in(address: Ipv4Addr) -> [u8; 16] {
    let mut sa = [0u8; 16];
    sa[0] = SOCKADDR_IN_LEN;
    sa[1] = AF_INET;
    sa[4..8].copy_from_slice(&address.octets());
    sa
}

/// The message that adds or deletes the marked static route `destination` via `gateway`.
#[must_use]
pub fn encode(change: Change, seq: i32, destination: Ipv4Prefix, gateway: Ipv4Addr) -> Vec<u8> {
    let addresses = [
        sockaddr_in(destination.address()),
        sockaddr_in(gateway),
        sockaddr_in(destination.netmask()),
    ];
    let len = HEADER_LEN + addresses.len() * 16;
    let mut message = vec![0u8; HEADER_LEN];
    message[0..2].copy_from_slice(&u16::try_from(len).unwrap_or(u16::MAX).to_ne_bytes());
    message[2] = VERSION;
    message[3] = match change {
        Change::Add => RTM_ADD,
        Change::Delete => RTM_DELETE,
    };
    let mut flags = RTF_UP | RTF_GATEWAY | RTF_STATIC | MARKER;
    if destination.prefix_len() == 32 {
        flags |= RTF_HOST;
    }
    message[8..12].copy_from_slice(&flags.to_ne_bytes());
    message[12..16].copy_from_slice(&(RTA_DST | RTA_GATEWAY | RTA_NETMASK).to_ne_bytes());
    message[20..24].copy_from_slice(&seq.to_ne_bytes());
    for address in addresses {
        message.extend_from_slice(&address);
    }
    message
}

/// One IPv4 route as the kernel lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawRoute {
    /// Interface index (`rtm_index`).
    pub index: u16,
    pub flags: i32,
    pub destination: Ipv4Prefix,
    /// `None` for a link-level gateway (a route on an interface's own network).
    pub gateway: Option<Ipv4Addr>,
}

impl RawRoute {
    /// The route for [`crate::policy`], with its interface's name.
    #[must_use]
    pub fn into_route(self, interface: Option<String>) -> Route {
        Route {
            destination: self.destination,
            gateway: self.gateway,
            interface,
            marked: self.flags & MARKER == MARKER,
            cloned: self.flags & RTF_WASCLONED != 0,
        }
    }
}

/// A routing table dump that does not parse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("malformed routing message at byte {0}")]
pub struct DumpError(pub usize);

/// `ROUNDUP32` of XNU's `rtsock.c`.
fn roundup(len: usize) -> usize {
    if len == 0 { 4 } else { 1 + ((len - 1) | 3) }
}

/// The IPv4 address in a (possibly truncated) `sockaddr`: bytes 4–7, missing bytes are zero.
fn address(sa: &[u8]) -> Ipv4Addr {
    let mut octets = [0u8; 4];
    for (i, octet) in octets.iter_mut().enumerate() {
        *octet = sa.get(4 + i).copied().unwrap_or(0);
    }
    Ipv4Addr::from(octets)
}

/// Parses a `NET_RT_DUMP` buffer. Routes that are not IPv4 or have a non-contiguous netmask are
/// skipped.
///
/// # Errors
///
/// If a message or address runs past the buffer or has the wrong version.
pub fn parse_dump(buffer: &[u8]) -> Result<Vec<RawRoute>, DumpError> {
    let mut routes = Vec::new();
    let mut offset = 0;
    while offset < buffer.len() {
        let header = buffer
            .get(offset..offset + HEADER_LEN)
            .ok_or(DumpError(offset))?;
        let len = usize::from(u16::from_ne_bytes([header[0], header[1]]));
        if len < HEADER_LEN || header[2] != VERSION {
            return Err(DumpError(offset));
        }
        let message = buffer.get(offset..offset + len).ok_or(DumpError(offset))?;
        let index = u16::from_ne_bytes([header[4], header[5]]);
        let flags = i32::from_ne_bytes([header[8], header[9], header[10], header[11]]);
        let addrs = i32::from_ne_bytes([header[12], header[13], header[14], header[15]]);

        let mut slots: [Option<&[u8]>; RTAX_MAX as usize] = [None; RTAX_MAX as usize];
        let mut at = HEADER_LEN;
        for (bit, slot) in slots.iter_mut().enumerate() {
            if addrs & (1 << bit) == 0 {
                continue;
            }
            let sa_len = usize::from(*message.get(at).ok_or(DumpError(offset + at))?);
            let sa = message.get(at..at + sa_len).ok_or(DumpError(offset + at))?;
            *slot = Some(sa);
            at += roundup(sa_len);
        }
        offset += len;

        let Some(dst) = slots[0].filter(|sa| sa.len() >= 8 && sa[1] == AF_INET) else {
            continue;
        };
        let gateway = slots[1]
            .filter(|sa| sa.len() >= 8 && sa[1] == AF_INET)
            .map(address);
        let prefix = match slots[2] {
            Some(mask) => mask_len(address(mask)),
            None => Some(32),
        };
        let Some(prefix) = prefix else {
            continue;
        };
        routes.push(RawRoute {
            index,
            flags,
            destination: Ipv4Prefix::containing(address(dst), prefix),
            gateway,
        });
    }
    Ok(routes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(text: &str) -> Ipv4Prefix {
        text.parse().expect("prefix")
    }

    /// A dump message as the kernel writes it: `type` `RTM_GET`, truncated netmasks, a link-level
    /// gateway.
    fn dump_message(index: u16, flags: i32, addresses: &[(i32, Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        let mut addrs = 0;
        for (bit, sa) in addresses {
            addrs |= bit;
            let mut sa = sa.clone();
            sa.resize(roundup(sa.len()), 0);
            body.extend_from_slice(&sa);
        }
        let mut message = vec![0u8; HEADER_LEN];
        let len = u16::try_from(HEADER_LEN + body.len()).expect("small");
        message[0..2].copy_from_slice(&len.to_ne_bytes());
        message[2] = VERSION;
        message[3] = RTM_GET;
        message[4..6].copy_from_slice(&index.to_ne_bytes());
        message[8..12].copy_from_slice(&flags.to_ne_bytes());
        message[12..16].copy_from_slice(&addrs.to_ne_bytes());
        message.extend_from_slice(&body);
        message
    }

    #[test]
    fn encodes_an_add_message() {
        let message = encode(
            Change::Add,
            7,
            p("172.17.0.0/16"),
            Ipv4Addr::new(192, 168, 64, 5),
        );
        assert_eq!(message.len(), HEADER_LEN + 48);
        assert_eq!(u16::from_ne_bytes([message[0], message[1]]), 140);
        assert_eq!(message[2], VERSION);
        assert_eq!(message[3], RTM_ADD);
        let flags = i32::from_ne_bytes(message[8..12].try_into().expect("4 bytes"));
        assert_eq!(flags, RTF_UP | RTF_GATEWAY | RTF_STATIC | MARKER);
        let addrs = i32::from_ne_bytes(message[12..16].try_into().expect("4 bytes"));
        assert_eq!(addrs, 0x7);
        assert_eq!(
            i32::from_ne_bytes(message[20..24].try_into().expect("4")),
            7
        );
        assert_eq!(&message[92..100], &[16, 2, 0, 0, 172, 17, 0, 0]);
        assert_eq!(&message[108..116], &[16, 2, 0, 0, 192, 168, 64, 5]);
        assert_eq!(&message[124..132], &[16, 2, 0, 0, 255, 255, 0, 0]);
        // The message the kernel echoes parses back into the same route.
        let routes = parse_dump(&message).expect("parses");
        assert_eq!(
            routes,
            [RawRoute {
                index: 0,
                flags,
                destination: p("172.17.0.0/16"),
                gateway: Some(Ipv4Addr::new(192, 168, 64, 5)),
            }]
        );
        assert!(routes[0].clone().into_route(None).marked);
        let delete = encode(
            Change::Delete,
            8,
            p("10.0.0.1/32"),
            Ipv4Addr::new(192, 168, 64, 5),
        );
        assert_eq!(delete[3], RTM_DELETE);
        let flags = i32::from_ne_bytes(delete[8..12].try_into().expect("4 bytes"));
        assert_ne!(flags & RTF_HOST, 0);
    }

    #[test]
    fn parses_a_dump_with_truncated_masks_and_link_gateways() {
        let mut dump = Vec::new();
        // default via 192.168.1.1, netmask of length 0.
        dump.extend(dump_message(
            4,
            RTF_UP | RTF_GATEWAY | RTF_STATIC,
            &[
                (RTA_DST, sockaddr_in(Ipv4Addr::UNSPECIFIED).to_vec()),
                (
                    RTA_GATEWAY,
                    sockaddr_in(Ipv4Addr::new(192, 168, 1, 1)).to_vec(),
                ),
                (RTA_NETMASK, Vec::new()),
            ],
        ));
        // 192.168.64.0/24 on bridge100: AF_LINK gateway, netmask truncated to 7 bytes.
        let mut link = vec![20, 18, 9, 0, 6, 3, 6, 0];
        link.extend_from_slice(b"bridge100\0\0\0");
        dump.extend(dump_message(
            9,
            RTF_UP,
            &[
                (
                    RTA_DST,
                    sockaddr_in(Ipv4Addr::new(192, 168, 64, 0)).to_vec(),
                ),
                (RTA_GATEWAY, link),
                (RTA_NETMASK, vec![7, 0, 0, 0, 255, 255, 255]),
            ],
        ));
        // A cloned host route without a netmask, and a marked one.
        dump.extend(dump_message(
            9,
            RTF_UP | RTF_HOST | RTF_WASCLONED | MARKER,
            &[
                (RTA_DST, sockaddr_in(Ipv4Addr::new(172, 17, 0, 2)).to_vec()),
                (
                    RTA_GATEWAY,
                    sockaddr_in(Ipv4Addr::new(192, 168, 64, 5)).to_vec(),
                ),
            ],
        ));
        // A non-contiguous mask is skipped.
        dump.extend(dump_message(
            9,
            RTF_UP,
            &[
                (RTA_DST, sockaddr_in(Ipv4Addr::new(10, 0, 0, 0)).to_vec()),
                (RTA_NETMASK, vec![8, 0, 0, 0, 255, 0, 255, 0]),
            ],
        ));
        let routes = parse_dump(&dump).expect("parses");
        assert_eq!(routes.len(), 3);
        assert_eq!(routes[0].destination, p("0.0.0.0/0"));
        assert_eq!(routes[0].gateway, Some(Ipv4Addr::new(192, 168, 1, 1)));
        assert_eq!(routes[1].destination, p("192.168.64.0/24"));
        assert_eq!(routes[1].gateway, None);
        assert_eq!(routes[1].index, 9);
        let cloned = routes[2].clone().into_route(Some("bridge100".into()));
        assert_eq!(cloned.destination, p("172.17.0.2/32"));
        assert!(cloned.cloned && cloned.marked);
    }

    #[test]
    fn refuses_truncated_dumps() {
        let message = encode(
            Change::Add,
            1,
            p("172.17.0.0/16"),
            Ipv4Addr::new(192, 168, 64, 5),
        );
        for cut in [1, 50, 91, 100, 139] {
            assert!(parse_dump(&message[..cut]).is_err(), "cut at {cut}");
        }
        let mut wrong_version = message.clone();
        wrong_version[2] = 4;
        assert_eq!(parse_dump(&wrong_version), Err(DumpError(0)));
        let mut short_len = message;
        short_len[0..2].copy_from_slice(&10u16.to_ne_bytes());
        assert_eq!(parse_dump(&short_len), Err(DumpError(0)));
        assert_eq!(parse_dump(&[]), Ok(Vec::new()));
    }
}
