//! rtnetlink messages for the bridge networks (pure encoding, no system calls): bridges, veth
//! pairs into a network namespace, addresses, links up, and the default route.
//!
//! Written by hand for the same reason as [`crate::nftables`]: the few messages needed are a
//! few hundred lines, while the crates bind C libraries, pull in an async runtime or shell out
//! to `ip`. The layout follows `include/uapi/linux/rtnetlink.h`, `if_link.h`, `if_addr.h` and
//! `veth.h`; unlike `nf_tables`, rtnetlink attributes are in host byte order. Every message asks
//! for an acknowledgement; [`crate::nftables::parse_replies`] reads it (`NLMSG_ERROR` is the same
//! for every netlink family). The socket I/O lives in `netdev` (Linux only).

use std::net::Ipv4Addr;

const NLA_HDRLEN: usize = 4;
const NLA_F_NESTED: u16 = 0x8000;

const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const NLM_F_REPLACE: u16 = 0x100;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;

/// `RTM_NEWLINK`.
pub const RTM_NEWLINK: u16 = 16;
/// `RTM_DELLINK`.
pub const RTM_DELLINK: u16 = 17;
/// `RTM_NEWADDR`.
pub const RTM_NEWADDR: u16 = 20;
/// `RTM_NEWROUTE`.
pub const RTM_NEWROUTE: u16 = 24;
/// `RTM_DELROUTE`.
pub const RTM_DELROUTE: u16 = 25;

const AF_UNSPEC: u8 = 0;
const AF_INET: u8 = 2;
const IFF_UP: u32 = 0x1;

const IFLA_ADDRESS: u16 = 1;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_MASTER: u16 = 10;
const IFLA_LINKINFO: u16 = 18;
const IFLA_NET_NS_FD: u16 = 28;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const VETH_INFO_PEER: u16 = 1;
/// `sizeof(struct ifinfomsg)`.
const IFINFOMSG_LEN: usize = 16;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_BROADCAST: u16 = 4;

const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_METRICS: u16 = 8;
const RTAX_MTU: u16 = 2;
const RT_TABLE_MAIN: u8 = 254;
const RTPROT_BOOT: u8 = 3;
const RT_SCOPE_UNIVERSE: u8 = 0;
const RTN_UNICAST: u8 = 1;

/// One rtnetlink message under construction.
struct Message {
    buf: Vec<u8>,
}

impl Message {
    /// A request of `kind` with `flags` (plus `NLM_F_REQUEST | NLM_F_ACK`) and sequence number
    /// `seq`, followed by the family header `header`.
    fn new(kind: u16, flags: u16, seq: u32, header: &[u8]) -> Self {
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(&0_u32.to_ne_bytes()); // length, set in finish()
        buf.extend_from_slice(&kind.to_ne_bytes());
        buf.extend_from_slice(&(flags | NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
        buf.extend_from_slice(&seq.to_ne_bytes());
        buf.extend_from_slice(&0_u32.to_ne_bytes()); // port id: the kernel fills it in
        buf.extend_from_slice(header);
        Self { buf }
    }

    fn attr(&mut self, kind: u16, value: &[u8]) {
        let len = u16::try_from(NLA_HDRLEN + value.len()).expect("netlink attribute too long");
        self.buf.extend_from_slice(&len.to_ne_bytes());
        self.buf.extend_from_slice(&kind.to_ne_bytes());
        self.buf.extend_from_slice(value);
        self.buf.resize(align(self.buf.len()), 0);
    }

    fn attr_str(&mut self, kind: u16, value: &str) {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        self.attr(kind, &bytes);
    }

    fn attr_u32(&mut self, kind: u16, value: u32) {
        self.attr(kind, &value.to_ne_bytes());
    }

    /// Starts a nested attribute (`nested`: with `NLA_F_NESTED`); returns its offset.
    fn begin(&mut self, kind: u16, nested: bool) -> usize {
        let start = self.buf.len();
        let kind = if nested { kind | NLA_F_NESTED } else { kind };
        self.buf.extend_from_slice(&0_u16.to_ne_bytes());
        self.buf.extend_from_slice(&kind.to_ne_bytes());
        start
    }

    fn end(&mut self, start: usize) {
        let len = u16::try_from(self.buf.len() - start).expect("nested attribute too long");
        self.buf[start..start + 2].copy_from_slice(&len.to_ne_bytes());
    }

    fn finish(mut self) -> Vec<u8> {
        let len = u32::try_from(self.buf.len()).expect("netlink message too long");
        self.buf[..4].copy_from_slice(&len.to_ne_bytes());
        self.buf
    }
}

fn align(len: usize) -> usize {
    (len + 3) & !3
}

/// `struct ifinfomsg`.
fn ifinfomsg(index: u32, flags: u32, change: u32) -> [u8; IFINFOMSG_LEN] {
    let mut header = [0; IFINFOMSG_LEN];
    header[0] = AF_UNSPEC;
    header[4..8].copy_from_slice(&index.to_ne_bytes());
    header[8..12].copy_from_slice(&flags.to_ne_bytes());
    header[12..16].copy_from_slice(&change.to_ne_bytes());
    header
}

/// Creates bridge `name` with `mtu` (fails with `EEXIST` if the name is taken).
#[must_use]
pub fn new_bridge(seq: u32, name: &str, mtu: u32) -> Vec<u8> {
    let mut message = Message::new(
        RTM_NEWLINK,
        NLM_F_CREATE | NLM_F_EXCL,
        seq,
        &ifinfomsg(0, 0, 0),
    );
    message.attr_str(IFLA_IFNAME, name);
    message.attr_u32(IFLA_MTU, mtu);
    let info = message.begin(IFLA_LINKINFO, true);
    message.attr_str(IFLA_INFO_KIND, "bridge");
    message.end(info);
    message.finish()
}

/// The peer side of a veth pair: created directly in another network namespace.
#[derive(Debug, Clone, Copy)]
pub struct Peer<'a> {
    /// Its name in that namespace (`eth0`).
    pub name: &'a str,
    /// Its MAC address.
    pub mac: [u8; 6],
    /// A file descriptor of the target network namespace.
    pub netns_fd: u32,
}

/// Creates veth `host` on bridge `master` (an interface index) with its peer in another
/// namespace, both with `mtu`.
#[must_use]
pub fn new_veth(seq: u32, host: &str, master: u32, mtu: u32, peer: Peer<'_>) -> Vec<u8> {
    let mut message = Message::new(
        RTM_NEWLINK,
        NLM_F_CREATE | NLM_F_EXCL,
        seq,
        &ifinfomsg(0, 0, 0),
    );
    message.attr_str(IFLA_IFNAME, host);
    message.attr_u32(IFLA_MTU, mtu);
    message.attr_u32(IFLA_MASTER, master);
    let info = message.begin(IFLA_LINKINFO, true);
    message.attr_str(IFLA_INFO_KIND, "veth");
    let data = message.begin(IFLA_INFO_DATA, true);
    // VETH_INFO_PEER: a `struct ifinfomsg` followed by the peer's link attributes.
    let peer_attr = message.begin(VETH_INFO_PEER, false);
    message.buf.extend_from_slice(&ifinfomsg(0, 0, 0));
    message.attr_str(IFLA_IFNAME, peer.name);
    message.attr(IFLA_ADDRESS, &peer.mac);
    message.attr_u32(IFLA_MTU, mtu);
    message.attr_u32(IFLA_NET_NS_FD, peer.netns_fd);
    message.end(peer_attr);
    message.end(data);
    message.end(info);
    message.finish()
}

/// Sets interface `index` up.
#[must_use]
pub fn set_up(seq: u32, index: u32) -> Vec<u8> {
    Message::new(RTM_NEWLINK, 0, seq, &ifinfomsg(index, IFF_UP, IFF_UP)).finish()
}

/// Deletes interface `name` (a veth deletes its peer with it).
#[must_use]
pub fn delete_link(seq: u32, name: &str) -> Vec<u8> {
    let mut message = Message::new(RTM_DELLINK, 0, seq, &ifinfomsg(0, 0, 0));
    message.attr_str(IFLA_IFNAME, name);
    message.finish()
}

/// Adds (or replaces) `address/prefix` on interface `index`, with its broadcast address.
#[must_use]
pub fn add_address(seq: u32, index: u32, address: Ipv4Addr, prefix: u8) -> Vec<u8> {
    // struct ifaddrmsg { family, prefixlen, flags, scope, index }
    let mut header = [0_u8; 8];
    header[0] = AF_INET;
    header[1] = prefix;
    header[3] = RT_SCOPE_UNIVERSE;
    header[4..8].copy_from_slice(&index.to_ne_bytes());
    let mut message = Message::new(RTM_NEWADDR, NLM_F_CREATE | NLM_F_REPLACE, seq, &header);
    message.attr(IFA_LOCAL, &address.octets());
    message.attr(IFA_ADDRESS, &address.octets());
    let host_mask = match prefix {
        0 => u32::MAX,
        32.. => 0,
        p => u32::MAX >> p,
    };
    let broadcast = Ipv4Addr::from_bits(address.to_bits() | host_mask);
    message.attr(IFA_BROADCAST, &broadcast.octets());
    message.finish()
}

/// `struct rtmsg` of the IPv4 default route in the main table.
fn default_route_header() -> [u8; 12] {
    // family, dst_len, src_len, tos, table, protocol, scope, type, flags (u32)
    [
        AF_INET,
        0,
        0,
        0,
        RT_TABLE_MAIN,
        RTPROT_BOOT,
        RT_SCOPE_UNIVERSE,
        RTN_UNICAST,
        0,
        0,
        0,
        0,
    ]
}

/// Sets the default route to `gateway` through interface `index`, replacing any other.
#[must_use]
pub fn replace_default_route(seq: u32, gateway: Ipv4Addr, index: u32, mtu: Option<u32>) -> Vec<u8> {
    let mut message = Message::new(
        RTM_NEWROUTE,
        NLM_F_CREATE | NLM_F_REPLACE,
        seq,
        &default_route_header(),
    );
    message.attr(RTA_GATEWAY, &gateway.octets());
    message.attr_u32(RTA_OIF, index);
    if let Some(mtu) = mtu {
        // Leave the metric unlocked so path MTU discovery can lower it further.
        let metrics = message.begin(RTA_METRICS, true);
        message.attr_u32(RTAX_MTU, mtu);
        message.end(metrics);
    }
    message.finish()
}

/// Deletes the default route (`ESRCH` if there is none).
#[must_use]
pub fn delete_default_route(seq: u32) -> Vec<u8> {
    Message::new(RTM_DELROUTE, 0, seq, &default_route_header()).finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NLMSG_HDRLEN: usize = 16;

    #[derive(Debug, PartialEq)]
    enum Attr {
        Value(u16, Vec<u8>),
        Nested(u16, Vec<Attr>),
    }

    fn attrs(mut bytes: &[u8]) -> Vec<Attr> {
        let mut out = Vec::new();
        while bytes.len() >= NLA_HDRLEN {
            let len = usize::from(u16::from_ne_bytes([bytes[0], bytes[1]]));
            let kind = u16::from_ne_bytes([bytes[2], bytes[3]]);
            assert!(
                len >= NLA_HDRLEN && len <= bytes.len(),
                "bad attribute length"
            );
            let value = &bytes[NLA_HDRLEN..len];
            out.push(if kind & NLA_F_NESTED == 0 {
                Attr::Value(kind, value.to_vec())
            } else {
                Attr::Nested(kind & !NLA_F_NESTED, attrs(value))
            });
            bytes = &bytes[align(len).min(bytes.len())..];
        }
        out
    }

    struct Decoded {
        kind: u16,
        flags: u16,
        seq: u32,
        header: Vec<u8>,
        attrs: Vec<Attr>,
    }

    fn decode(bytes: &[u8], header_len: usize) -> Decoded {
        let len = u32::from_ne_bytes(bytes[..4].try_into().expect("len")) as usize;
        assert_eq!(len, bytes.len());
        assert_eq!(len % 4, 0);
        Decoded {
            kind: u16::from_ne_bytes([bytes[4], bytes[5]]),
            flags: u16::from_ne_bytes([bytes[6], bytes[7]]),
            seq: u32::from_ne_bytes(bytes[8..12].try_into().expect("seq")),
            header: bytes[NLMSG_HDRLEN..NLMSG_HDRLEN + header_len].to_vec(),
            attrs: attrs(&bytes[NLMSG_HDRLEN + header_len..]),
        }
    }

    fn name(text: &str) -> Vec<u8> {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        bytes
    }

    fn ne(value: u32) -> Vec<u8> {
        value.to_ne_bytes().to_vec()
    }

    #[test]
    fn bridge() {
        let message = decode(&new_bridge(7, "br-0123456789ab", 1500), IFINFOMSG_LEN);
        assert_eq!(message.kind, RTM_NEWLINK);
        assert_eq!(
            message.flags,
            NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL
        );
        assert_eq!(message.seq, 7);
        assert_eq!(message.header, [0; 16]);
        assert_eq!(
            message.attrs,
            [
                Attr::Value(IFLA_IFNAME, name("br-0123456789ab")),
                Attr::Value(IFLA_MTU, ne(1500)),
                Attr::Nested(
                    IFLA_LINKINFO,
                    vec![Attr::Value(IFLA_INFO_KIND, name("bridge"))]
                ),
            ]
        );
    }

    #[test]
    fn veth_with_peer_in_a_namespace() {
        let peer = Peer {
            name: "eth0",
            mac: [2, 0x42, 0xac, 0x12, 0, 2],
            netns_fd: 9,
        };
        let message = decode(
            &new_veth(1, "veth0123456789a", 4, 1500, peer),
            IFINFOMSG_LEN,
        );
        assert_eq!(
            message.attrs[..3],
            [
                Attr::Value(IFLA_IFNAME, name("veth0123456789a")),
                Attr::Value(IFLA_MTU, ne(1500)),
                Attr::Value(IFLA_MASTER, ne(4)),
            ]
        );
        let Attr::Nested(IFLA_LINKINFO, info) = &message.attrs[3] else {
            panic!("no link info");
        };
        assert_eq!(info[0], Attr::Value(IFLA_INFO_KIND, name("veth")));
        let Attr::Nested(IFLA_INFO_DATA, data) = &info[1] else {
            panic!("no info data");
        };
        let [Attr::Value(VETH_INFO_PEER, peer)] = data.as_slice() else {
            panic!("no peer: {data:?}");
        };
        assert_eq!(peer[..IFINFOMSG_LEN], [0; 16], "the peer's ifinfomsg");
        assert_eq!(
            attrs(&peer[IFINFOMSG_LEN..]),
            [
                Attr::Value(IFLA_IFNAME, name("eth0")),
                Attr::Value(IFLA_ADDRESS, vec![2, 0x42, 0xac, 0x12, 0, 2]),
                Attr::Value(IFLA_MTU, ne(1500)),
                Attr::Value(IFLA_NET_NS_FD, ne(9)),
            ]
        );
    }

    #[test]
    fn link_up_and_delete() {
        let up = decode(&set_up(3, 12), IFINFOMSG_LEN);
        assert_eq!(up.kind, RTM_NEWLINK);
        assert_eq!(up.flags, NLM_F_REQUEST | NLM_F_ACK);
        let mut header = vec![0; 16];
        header[4..8].copy_from_slice(&12_u32.to_ne_bytes());
        header[8..12].copy_from_slice(&1_u32.to_ne_bytes());
        header[12..16].copy_from_slice(&1_u32.to_ne_bytes());
        assert_eq!(up.header, header);
        assert_eq!(up.attrs, Vec::<Attr>::new());

        let delete = decode(&delete_link(4, "veth0"), IFINFOMSG_LEN);
        assert_eq!(delete.kind, RTM_DELLINK);
        assert_eq!(delete.attrs, [Attr::Value(IFLA_IFNAME, name("veth0"))]);
    }

    #[test]
    fn address_with_broadcast() {
        let message = decode(&add_address(5, 3, Ipv4Addr::new(172, 18, 0, 1), 16), 8);
        assert_eq!(message.kind, RTM_NEWADDR);
        assert_eq!(
            message.flags,
            NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE
        );
        let mut header = vec![AF_INET, 16, 0, 0];
        header.extend_from_slice(&3_u32.to_ne_bytes());
        assert_eq!(message.header, header);
        assert_eq!(
            message.attrs,
            [
                Attr::Value(IFA_LOCAL, vec![172, 18, 0, 1]),
                Attr::Value(IFA_ADDRESS, vec![172, 18, 0, 1]),
                Attr::Value(IFA_BROADCAST, vec![172, 18, 255, 255]),
            ]
        );
    }

    #[test]
    fn default_route() {
        let message = decode(
            &replace_default_route(6, Ipv4Addr::new(172, 18, 0, 1), 2, None),
            12,
        );
        assert_eq!(message.kind, RTM_NEWROUTE);
        assert_eq!(
            message.flags,
            NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE
        );
        assert_eq!(message.header, [2, 0, 0, 0, 254, 3, 0, 1, 0, 0, 0, 0]);
        assert_eq!(
            message.attrs,
            [
                Attr::Value(RTA_GATEWAY, vec![172, 18, 0, 1]),
                Attr::Value(RTA_OIF, ne(2)),
            ]
        );
        let capped = decode(
            &replace_default_route(7, Ipv4Addr::new(172, 18, 0, 1), 2, Some(1500)),
            12,
        );
        assert_eq!(
            capped.attrs[2],
            Attr::Nested(RTA_METRICS, vec![Attr::Value(RTAX_MTU, ne(1500))])
        );
        let delete = decode(&delete_default_route(8), 12);
        assert_eq!(delete.kind, RTM_DELROUTE);
        assert_eq!(delete.attrs, Vec::<Attr>::new());
    }
}
