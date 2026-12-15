//! nftables ruleset for published ports (pure logic, no system calls).
//!
//! All published ports live in one table, `inet hafen`, with one NAT chain on the prerouting hook.
//! Each mapping is one rule:
//!
//! ```text
//! table inet hafen {
//!     chain prerouting {
//!         type nat hook prerouting priority dstnat; policy accept;
//!         meta nfproto ipv4 tcp dport 8080 fib daddr type local dnat ip to 10.88.0.2:80
//!     }
//! }
//! ```
//!
//! `fib daddr type local` limits DNAT to traffic addressed to the guest itself, so traffic that
//! containers send to other hosts on the same port is left alone (Docker's `addrtype LOCAL`).
//! Only the first packet of a connection passes the NAT chain; conntrack handles the rest, and the
//! replies go back through the guest, which undoes the translation.
//!
//! The ruleset is sent to the kernel as one nfnetlink batch ([`batch`]), which the kernel applies
//! atomically: the table is created (if missing), deleted and re-created with the new rules, so
//! every apply replaces the previous state completely and leaves other tables (iptables-nft,
//! containerd CNI plugins) alone. [`render`] produces the same ruleset in `nft` syntax for logs
//! and tests. The socket I/O lives in `netlink` (Linux only).
//!
//! The netlink encoding follows `include/uapi/linux/netfilter/nf_tables.h` and
//! `nfnetlink.h`. It is written by hand because the existing crates either bind the C libraries
//! (libnftnl, libmnl: GPL, dynamic linking) or shell out to the `nft` binary, which the guest
//! does not ship; the small subset needed here is a few hundred lines.

use std::fmt::Write as _;
use std::net::IpAddr;

use crate::ports::{Family, Mapping};

/// Name of the table that holds the published ports.
pub const TABLE: &str = "hafen";
/// Name of the NAT chain on the prerouting hook.
pub const CHAIN: &str = "prerouting";

// --- netlink and nfnetlink constants (linux/netlink.h, linux/netfilter/nfnetlink.h) -----------

const NLMSG_HDRLEN: usize = 16;
const NLA_HDRLEN: usize = 4;
const NFGENMSG_LEN: usize = 4;

/// `NLMSG_ERROR`: an error or an acknowledgement.
pub const NLMSG_ERROR: u16 = 2;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const NLM_F_CREATE: u16 = 0x400;
const NLM_F_APPEND: u16 = 0x800;
const NLA_F_NESTED: u16 = 0x8000;

const NFNL_MSG_BATCH_BEGIN: u16 = 0x10;
const NFNL_MSG_BATCH_END: u16 = 0x11;
const NFNL_SUBSYS_NFTABLES: u16 = 10;
const NFNETLINK_V0: u8 = 0;

const AF_UNSPEC: u8 = 0;
const NFPROTO_INET: u8 = 1;
const NFPROTO_IPV4: u8 = 2;
const NFPROTO_IPV6: u8 = 10;

// --- nf_tables constants (linux/netfilter/nf_tables.h) ----------------------------------------

const NFT_MSG_NEWTABLE: u16 = 0;
const NFT_MSG_DELTABLE: u16 = 2;
const NFT_MSG_NEWCHAIN: u16 = 3;
const NFT_MSG_NEWRULE: u16 = 6;

const NFTA_TABLE_NAME: u16 = 1;

const NFTA_CHAIN_TABLE: u16 = 1;
const NFTA_CHAIN_NAME: u16 = 3;
const NFTA_CHAIN_HOOK: u16 = 4;
const NFTA_CHAIN_POLICY: u16 = 5;
const NFTA_CHAIN_TYPE: u16 = 7;
const NFTA_HOOK_HOOKNUM: u16 = 1;
const NFTA_HOOK_PRIORITY: u16 = 2;
const NF_INET_PRE_ROUTING: u32 = 0;
/// `NF_IP_PRI_NAT_DST`, called `dstnat` in nft syntax.
const PRIORITY_DSTNAT: i32 = -100;
const NF_ACCEPT: u32 = 1;

const NFTA_RULE_TABLE: u16 = 1;
const NFTA_RULE_CHAIN: u16 = 2;
const NFTA_RULE_EXPRESSIONS: u16 = 4;
const NFTA_RULE_USERDATA: u16 = 7;
const NFTA_LIST_ELEM: u16 = 1;
const NFTA_EXPR_NAME: u16 = 1;
const NFTA_EXPR_DATA: u16 = 2;
const NFTA_DATA_VALUE: u16 = 1;
/// Rule comment inside `NFTA_RULE_USERDATA` (libnftnl `NFTNL_UDATA_RULE_COMMENT`).
const UDATA_RULE_COMMENT: u8 = 0;

/// 128-bit registers: an IPv6 address fits into one.
const NFT_REG_1: u32 = 1;
const NFT_REG_2: u32 = 2;

const NFTA_META_DREG: u16 = 1;
const NFTA_META_KEY: u16 = 2;
const NFT_META_NFPROTO: u32 = 15;
const NFT_META_L4PROTO: u32 = 16;

const NFTA_CMP_SREG: u16 = 1;
const NFTA_CMP_OP: u16 = 2;
const NFTA_CMP_DATA: u16 = 3;
const NFT_CMP_EQ: u32 = 0;

const NFTA_PAYLOAD_DREG: u16 = 1;
const NFTA_PAYLOAD_BASE: u16 = 2;
const NFTA_PAYLOAD_OFFSET: u16 = 3;
const NFTA_PAYLOAD_LEN: u16 = 4;
const NFT_PAYLOAD_TRANSPORT_HEADER: u32 = 2;
/// Destination port: bytes 2..4 of both the TCP and the UDP header.
const DPORT_OFFSET: u32 = 2;

const NFTA_FIB_DREG: u16 = 1;
const NFTA_FIB_RESULT: u16 = 2;
const NFTA_FIB_FLAGS: u16 = 3;
const NFT_FIB_RESULT_ADDRTYPE: u32 = 3;
const NFTA_FIB_F_DADDR: u32 = 1 << 1;
/// `RTN_LOCAL` (linux/rtnetlink.h): the address belongs to this host.
const RTN_LOCAL: u32 = 2;

const NFTA_IMMEDIATE_DREG: u16 = 1;
const NFTA_IMMEDIATE_DATA: u16 = 2;

const NFTA_NAT_TYPE: u16 = 1;
const NFTA_NAT_FAMILY: u16 = 2;
const NFTA_NAT_REG_ADDR_MIN: u16 = 3;
const NFTA_NAT_REG_PROTO_MIN: u16 = 5;
const NFT_NAT_DNAT: u32 = 1;

fn nfproto(family: Family) -> u8 {
    match family {
        Family::Ipv4 => NFPROTO_IPV4,
        Family::Ipv6 => NFPROTO_IPV6,
    }
}

/// Renders `mappings` in `nft` syntax, exactly as `nft list table inet hafen` prints them.
///
/// `tcp dport` stands for the two matches `meta l4proto tcp` and the destination port; `nft`
/// prints the pair that way.
#[must_use]
pub fn render(mappings: &[Mapping]) -> String {
    let mut out = format!(
        "table inet {TABLE} {{\n\tchain {CHAIN} {{\n\t\ttype nat hook prerouting priority dstnat; policy accept;\n"
    );
    for mapping in mappings {
        let (nfproto, family, address) = match mapping.target_address {
            IpAddr::V4(address) => ("ipv4", "ip", address.to_string()),
            IpAddr::V6(address) => ("ipv6", "ip6", format!("[{address}]")),
        };
        let protocol = mapping.protocol.name();
        let _ = write!(
            out,
            "\t\tmeta nfproto {nfproto} {protocol} dport {} \
             fib daddr type local dnat {family} to {address}:{}",
            mapping.published_port, mapping.target_port,
        );
        if let Some(comment) = comment(mapping) {
            let _ = write!(out, " comment \"{comment}\"");
        }
        out.push('\n');
    }
    out.push_str("\t}\n}\n");
    out
}

/// The rule comment: the owner, if it is safe to print in `nft` syntax.
fn comment(mapping: &Mapping) -> Option<&str> {
    let owner = mapping.owner.as_str();
    let printable = owner
        .bytes()
        .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\');
    (!owner.is_empty() && printable).then_some(owner)
}

/// Encodes the nfnetlink batch that replaces table `inet hafen` with `mappings`.
///
/// Messages get the sequence numbers `first_seq`, `first_seq + 1`, …; only the last one asks for
/// an acknowledgement (the kernel reports errors for every message anyway). Returns the batch
/// and the sequence number of that last message.
#[must_use]
pub fn batch(mappings: &[Mapping], first_seq: u32) -> (Vec<u8>, u32) {
    let mut out = Vec::new();
    let mut seq = first_seq;
    let mut next_seq = || {
        let current = seq;
        seq = seq.wrapping_add(1);
        current
    };

    let mut begin = Message::new(NFNL_MSG_BATCH_BEGIN, NLM_F_REQUEST, next_seq(), AF_UNSPEC);
    begin.set_res_id(NFNL_SUBSYS_NFTABLES);
    out.extend(begin.finish());

    // Create (if missing), delete and re-create: the batch then works whether the table exists
    // or not, and the kernel swaps the old rules for the new ones atomically.
    for kind in [NFT_MSG_NEWTABLE, NFT_MSG_DELTABLE, NFT_MSG_NEWTABLE] {
        let flags = if kind == NFT_MSG_NEWTABLE {
            NLM_F_REQUEST | NLM_F_CREATE
        } else {
            NLM_F_REQUEST
        };
        let mut table = Message::nft(kind, flags, next_seq());
        table.attr_str(NFTA_TABLE_NAME, TABLE);
        out.extend(table.finish());
    }

    let mut chain = Message::nft(NFT_MSG_NEWCHAIN, NLM_F_REQUEST | NLM_F_CREATE, next_seq());
    chain.attr_str(NFTA_CHAIN_TABLE, TABLE);
    chain.attr_str(NFTA_CHAIN_NAME, CHAIN);
    let hook = chain.begin_nested(NFTA_CHAIN_HOOK);
    chain.attr_u32(NFTA_HOOK_HOOKNUM, NF_INET_PRE_ROUTING);
    chain.attr_u32(NFTA_HOOK_PRIORITY, PRIORITY_DSTNAT.cast_unsigned());
    chain.end_nested(hook);
    chain.attr_u32(NFTA_CHAIN_POLICY, NF_ACCEPT);
    chain.attr_str(NFTA_CHAIN_TYPE, "nat");
    out.extend(chain.finish());

    for mapping in mappings {
        out.extend(rule(mapping, next_seq()).finish());
    }

    let mut end = Message::new(NFNL_MSG_BATCH_END, NLM_F_REQUEST, next_seq(), AF_UNSPEC);
    end.set_res_id(NFNL_SUBSYS_NFTABLES);
    out.extend(end.finish());

    // Ask for an acknowledgement of the last nf_tables message (the one before BATCH_END).
    let last = first_seq.wrapping_add(4 + u32::try_from(mappings.len()).unwrap_or(u32::MAX));
    set_ack(&mut out, last);
    (out, last)
}

/// Sets `NLM_F_ACK` on the message with sequence number `seq`.
fn set_ack(batch: &mut [u8], seq: u32) {
    let mut offset = 0;
    while offset + NLMSG_HDRLEN <= batch.len() {
        let len = u32::from_ne_bytes(read4(batch, offset)) as usize;
        let message_seq = u32::from_ne_bytes(read4(batch, offset + 8));
        if message_seq == seq {
            let flags = u16::from_ne_bytes([batch[offset + 6], batch[offset + 7]]) | NLM_F_ACK;
            batch[offset + 6..offset + 8].copy_from_slice(&flags.to_ne_bytes());
            return;
        }
        offset += align(len.max(NLMSG_HDRLEN));
    }
}

fn read4(bytes: &[u8], offset: usize) -> [u8; 4] {
    [
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ]
}

/// One rule: match family, protocol, destination port and a local destination, then DNAT.
fn rule(mapping: &Mapping, seq: u32) -> Message {
    let family = mapping.family();
    let mut message = Message::nft(
        NFT_MSG_NEWRULE,
        NLM_F_REQUEST | NLM_F_CREATE | NLM_F_APPEND,
        seq,
    );
    message.attr_str(NFTA_RULE_TABLE, TABLE);
    message.attr_str(NFTA_RULE_CHAIN, CHAIN);
    let expressions = message.begin_nested(NFTA_RULE_EXPRESSIONS);

    message.expr("meta", |m| {
        m.attr_u32(NFTA_META_KEY, NFT_META_NFPROTO);
        m.attr_u32(NFTA_META_DREG, NFT_REG_1);
    });
    message.cmp_eq(&[nfproto(family)]);
    message.expr("meta", |m| {
        m.attr_u32(NFTA_META_KEY, NFT_META_L4PROTO);
        m.attr_u32(NFTA_META_DREG, NFT_REG_1);
    });
    message.cmp_eq(&[mapping.protocol.number()]);
    message.expr("payload", |m| {
        m.attr_u32(NFTA_PAYLOAD_DREG, NFT_REG_1);
        m.attr_u32(NFTA_PAYLOAD_BASE, NFT_PAYLOAD_TRANSPORT_HEADER);
        m.attr_u32(NFTA_PAYLOAD_OFFSET, DPORT_OFFSET);
        m.attr_u32(NFTA_PAYLOAD_LEN, 2);
    });
    message.cmp_eq(&mapping.published_port.to_be_bytes());
    message.expr("fib", |m| {
        m.attr_u32(NFTA_FIB_DREG, NFT_REG_1);
        m.attr_u32(NFTA_FIB_RESULT, NFT_FIB_RESULT_ADDRTYPE);
        m.attr_u32(NFTA_FIB_FLAGS, NFTA_FIB_F_DADDR);
    });
    // The fib result is a host-endian u32 in the register.
    message.cmp_eq(&RTN_LOCAL.to_ne_bytes());

    let address = match mapping.target_address {
        IpAddr::V4(address) => address.octets().to_vec(),
        IpAddr::V6(address) => address.octets().to_vec(),
    };
    message.immediate(NFT_REG_1, &address);
    message.immediate(NFT_REG_2, &mapping.target_port.to_be_bytes());
    message.expr("nat", |m| {
        m.attr_u32(NFTA_NAT_TYPE, NFT_NAT_DNAT);
        m.attr_u32(NFTA_NAT_FAMILY, u32::from(nfproto(family)));
        m.attr_u32(NFTA_NAT_REG_ADDR_MIN, NFT_REG_1);
        m.attr_u32(NFTA_NAT_REG_PROTO_MIN, NFT_REG_2);
    });
    message.end_nested(expressions);

    if let Some(comment) = comment(mapping) {
        // TLV: type, length (including the NUL), value.
        let mut udata = vec![UDATA_RULE_COMMENT];
        udata.push(u8::try_from(comment.len() + 1).unwrap_or(u8::MAX));
        udata.extend_from_slice(comment.as_bytes());
        udata.push(0);
        message.attr(NFTA_RULE_USERDATA, &udata);
    }
    message
}

/// Builder for one netlink message with an `nfgenmsg` header and attributes.
struct Message {
    buf: Vec<u8>,
}

impl Message {
    fn new(kind: u16, flags: u16, seq: u32, family: u8) -> Self {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(&0_u32.to_ne_bytes()); // length, set in finish()
        buf.extend_from_slice(&kind.to_ne_bytes());
        buf.extend_from_slice(&flags.to_ne_bytes());
        buf.extend_from_slice(&seq.to_ne_bytes());
        buf.extend_from_slice(&0_u32.to_ne_bytes()); // port id: the kernel fills it in
        buf.extend_from_slice(&[family, NFNETLINK_V0, 0, 0]); // nfgenmsg, res_id 0
        Self { buf }
    }

    fn nft(kind: u16, flags: u16, seq: u32) -> Self {
        Self::new((NFNL_SUBSYS_NFTABLES << 8) | kind, flags, seq, NFPROTO_INET)
    }

    /// Sets `nfgenmsg.res_id` (big-endian), which batch messages use for the subsystem.
    fn set_res_id(&mut self, res_id: u16) {
        self.buf[NLMSG_HDRLEN + 2..NLMSG_HDRLEN + NFGENMSG_LEN]
            .copy_from_slice(&res_id.to_be_bytes());
    }

    fn attr(&mut self, kind: u16, value: &[u8]) {
        let len = u16::try_from(NLA_HDRLEN + value.len()).expect("netlink attribute too long");
        self.buf.extend_from_slice(&len.to_ne_bytes());
        self.buf.extend_from_slice(&kind.to_ne_bytes());
        self.buf.extend_from_slice(value);
        self.pad();
    }

    fn attr_str(&mut self, kind: u16, value: &str) {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        self.attr(kind, &bytes);
    }

    /// `nf_tables` integers are big-endian.
    fn attr_u32(&mut self, kind: u16, value: u32) {
        self.attr(kind, &value.to_be_bytes());
    }

    /// Starts a nested attribute; returns its offset for [`end_nested`](Self::end_nested).
    fn begin_nested(&mut self, kind: u16) -> usize {
        let start = self.buf.len();
        self.buf.extend_from_slice(&0_u16.to_ne_bytes());
        self.buf
            .extend_from_slice(&(kind | NLA_F_NESTED).to_ne_bytes());
        start
    }

    fn end_nested(&mut self, start: usize) {
        let len = u16::try_from(self.buf.len() - start).expect("nested attribute too long");
        self.buf[start..start + 2].copy_from_slice(&len.to_ne_bytes());
    }

    /// One `NFTA_LIST_ELEM` expression with its name and data.
    fn expr(&mut self, name: &str, data: impl FnOnce(&mut Self)) {
        let elem = self.begin_nested(NFTA_LIST_ELEM);
        self.attr_str(NFTA_EXPR_NAME, name);
        let nested = self.begin_nested(NFTA_EXPR_DATA);
        data(self);
        self.end_nested(nested);
        self.end_nested(elem);
    }

    /// `cmp eq` of register 1 against `value`.
    fn cmp_eq(&mut self, value: &[u8]) {
        self.expr("cmp", |m| {
            m.attr_u32(NFTA_CMP_SREG, NFT_REG_1);
            m.attr_u32(NFTA_CMP_OP, NFT_CMP_EQ);
            m.data(NFTA_CMP_DATA, value);
        });
    }

    fn immediate(&mut self, register: u32, value: &[u8]) {
        self.expr("immediate", |m| {
            m.attr_u32(NFTA_IMMEDIATE_DREG, register);
            m.data(NFTA_IMMEDIATE_DATA, value);
        });
    }

    /// A nested `NFTA_DATA_VALUE`.
    fn data(&mut self, kind: u16, value: &[u8]) {
        let nested = self.begin_nested(kind);
        self.attr(NFTA_DATA_VALUE, value);
        self.end_nested(nested);
    }

    fn pad(&mut self) {
        self.buf.resize(align(self.buf.len()), 0);
    }

    fn finish(mut self) -> Vec<u8> {
        let len = u32::try_from(self.buf.len()).expect("netlink message too long");
        self.buf[..4].copy_from_slice(&len.to_ne_bytes());
        self.buf
    }
}

/// Netlink aligns messages and attributes to 4 bytes.
fn align(len: usize) -> usize {
    (len + 3) & !3
}

/// What one netlink reply means for an applied batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    /// Acknowledgement or error for the message with this sequence number; `errno` is 0 for an
    /// acknowledgement.
    Ack {
        /// Sequence number of the message it answers.
        seq: u32,
        /// Positive errno, or 0.
        errno: i32,
    },
    /// Anything else (the kernel sends nothing else for a batch; ignored).
    Other,
}

/// Splits a buffer from `recv` into replies. Truncated trailing data is ignored.
#[must_use]
pub fn parse_replies(bytes: &[u8]) -> Vec<Reply> {
    let mut replies = Vec::new();
    let mut offset = 0;
    while offset + NLMSG_HDRLEN <= bytes.len() {
        let len = u32::from_ne_bytes(read4(bytes, offset)) as usize;
        if len < NLMSG_HDRLEN || offset + len > bytes.len() {
            break;
        }
        let kind = u16::from_ne_bytes([bytes[offset + 4], bytes[offset + 5]]);
        // struct nlmsgerr { int error; struct nlmsghdr msg; ... }: the original header follows.
        let payload = offset + NLMSG_HDRLEN;
        if kind == NLMSG_ERROR && len >= NLMSG_HDRLEN + 4 + NLMSG_HDRLEN {
            let error = i32::from_ne_bytes(read4(bytes, payload));
            let seq = u32::from_ne_bytes(read4(bytes, payload + 4 + 8));
            replies.push(Reply::Ack {
                seq,
                errno: error.saturating_neg(),
            });
        } else {
            replies.push(Reply::Other);
        }
        offset += align(len);
    }
    replies
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;
    use crate::ports::Protocol;

    fn mapping(protocol: Protocol, port: u16, target: &str, target_port: u16) -> Mapping {
        Mapping {
            protocol,
            published_port: port,
            target_address: target.parse().expect("address"),
            target_port,
            owner: "c1".to_owned(),
        }
    }

    /// A decoded netlink attribute tree, for assertions.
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
        family: u8,
        res_id: u16,
        attrs: Vec<Attr>,
    }

    fn messages(mut bytes: &[u8]) -> Vec<Decoded> {
        let mut out = Vec::new();
        while !bytes.is_empty() {
            let len = u32::from_ne_bytes(read4(bytes, 0)) as usize;
            assert_eq!(len % 4, 0, "messages are aligned");
            out.push(Decoded {
                kind: u16::from_ne_bytes([bytes[4], bytes[5]]),
                flags: u16::from_ne_bytes([bytes[6], bytes[7]]),
                seq: u32::from_ne_bytes(read4(bytes, 8)),
                family: bytes[16],
                res_id: u16::from_be_bytes([bytes[18], bytes[19]]),
                attrs: attrs(&bytes[NLMSG_HDRLEN + NFGENMSG_LEN..len]),
            });
            bytes = &bytes[len..];
        }
        out
    }

    fn string(attr: &Attr) -> &str {
        let Attr::Value(_, value) = attr else {
            panic!("expected a value");
        };
        std::str::from_utf8(value.strip_suffix(&[0]).expect("NUL")).expect("utf-8")
    }

    /// Names of the expressions of a rule message.
    fn expression_names(rule: &Decoded) -> Vec<&str> {
        let Some(Attr::Nested(_, expressions)) = rule
            .attrs
            .iter()
            .find(|a| matches!(a, Attr::Nested(NFTA_RULE_EXPRESSIONS, _)))
        else {
            panic!("rule without expressions");
        };
        expressions
            .iter()
            .map(|elem| {
                let Attr::Nested(NFTA_LIST_ELEM, parts) = elem else {
                    panic!("expected a list element");
                };
                string(&parts[0])
            })
            .collect()
    }

    /// Data attribute of the `index`-th expression, flattened to (type, value) pairs.
    fn expression_data(rule: &Decoded, index: usize) -> Vec<(u16, Vec<u8>)> {
        let Some(Attr::Nested(_, expressions)) = rule
            .attrs
            .iter()
            .find(|a| matches!(a, Attr::Nested(NFTA_RULE_EXPRESSIONS, _)))
        else {
            panic!("rule without expressions");
        };
        let Attr::Nested(_, parts) = &expressions[index] else {
            panic!("expected a list element");
        };
        let Attr::Nested(NFTA_EXPR_DATA, data) = &parts[1] else {
            panic!("expected expression data");
        };
        data.iter()
            .map(|attr| match attr {
                Attr::Value(kind, value) => (*kind, value.clone()),
                Attr::Nested(kind, inner) => match &inner[..] {
                    [Attr::Value(NFTA_DATA_VALUE, value)] => (*kind, value.clone()),
                    other => panic!("unexpected nested data {other:?}"),
                },
            })
            .collect()
    }

    #[test]
    fn batch_replaces_the_table_atomically() {
        let mappings = [mapping(Protocol::Tcp, 8080, "10.88.0.2", 80)];
        let (bytes, last) = batch(&mappings, 100);
        let messages = messages(&bytes);
        let kinds: Vec<u16> = messages.iter().map(|m| m.kind).collect();
        let nft = |kind| (NFNL_SUBSYS_NFTABLES << 8) | kind;
        assert_eq!(
            kinds,
            [
                NFNL_MSG_BATCH_BEGIN,
                nft(NFT_MSG_NEWTABLE),
                nft(NFT_MSG_DELTABLE),
                nft(NFT_MSG_NEWTABLE),
                nft(NFT_MSG_NEWCHAIN),
                nft(NFT_MSG_NEWRULE),
                NFNL_MSG_BATCH_END,
            ]
        );
        let seqs: Vec<u32> = messages.iter().map(|m| m.seq).collect();
        assert_eq!(seqs, (100..107).collect::<Vec<_>>());

        // Batch delimiters address the nf_tables subsystem; everything else is family inet.
        for message in [&messages[0], &messages[6]] {
            assert_eq!(
                (message.family, message.res_id),
                (AF_UNSPEC, NFNL_SUBSYS_NFTABLES)
            );
        }
        assert!(messages[1..6].iter().all(|m| m.family == NFPROTO_INET));

        // Only the last nf_tables message asks for an acknowledgement.
        assert_eq!(last, 105);
        let acked: Vec<u32> = messages
            .iter()
            .filter(|m| m.flags & NLM_F_ACK != 0)
            .map(|m| m.seq)
            .collect();
        assert_eq!(acked, [last]);
        for message in &messages[1..6] {
            assert_ne!(message.flags & NLM_F_REQUEST, 0);
        }
        assert_eq!(messages[2].flags & NLM_F_CREATE, 0, "DELTABLE");
        assert_eq!(string(&messages[1].attrs[0]), TABLE);
    }

    #[test]
    fn empty_ruleset_still_creates_the_chain_and_acks_it() {
        let (bytes, last) = batch(&[], 1);
        let messages = messages(&bytes);
        assert_eq!(messages.len(), 6);
        assert_eq!(messages[4].seq, last);
        assert_ne!(messages[4].flags & NLM_F_ACK, 0);
    }

    #[test]
    fn chain_is_a_nat_chain_on_prerouting_at_dstnat() {
        let (bytes, _) = batch(&[], 1);
        let chain = &messages(&bytes)[4];
        assert_eq!(
            chain.attrs,
            [
                Attr::Value(NFTA_CHAIN_TABLE, b"hafen\0".to_vec()),
                Attr::Value(NFTA_CHAIN_NAME, b"prerouting\0".to_vec()),
                Attr::Nested(
                    NFTA_CHAIN_HOOK,
                    vec![
                        Attr::Value(NFTA_HOOK_HOOKNUM, 0_u32.to_be_bytes().to_vec()),
                        Attr::Value(NFTA_HOOK_PRIORITY, (-100_i32).to_be_bytes().to_vec()),
                    ]
                ),
                Attr::Value(NFTA_CHAIN_POLICY, 1_u32.to_be_bytes().to_vec()),
                Attr::Value(NFTA_CHAIN_TYPE, b"nat\0".to_vec()),
            ]
        );
    }

    #[test]
    fn ipv4_tcp_rule_matches_and_translates() {
        let (bytes, _) = batch(&[mapping(Protocol::Tcp, 8080, "10.88.0.2", 80)], 1);
        let rule = &messages(&bytes)[5];
        assert_eq!(string(&rule.attrs[0]), TABLE);
        assert_eq!(string(&rule.attrs[1]), CHAIN);
        assert_eq!(
            expression_names(rule),
            [
                "meta",
                "cmp",
                "meta",
                "cmp",
                "payload",
                "cmp",
                "fib",
                "cmp",
                "immediate",
                "immediate",
                "nat"
            ]
        );
        let be = |v: u32| v.to_be_bytes().to_vec();
        // meta nfproto == ipv4
        assert_eq!(
            expression_data(rule, 0),
            [(NFTA_META_KEY, be(15)), (NFTA_META_DREG, be(1))]
        );
        assert_eq!(expression_data(rule, 1)[2], (NFTA_CMP_DATA, vec![2]));
        // meta l4proto == tcp
        assert_eq!(expression_data(rule, 3)[2], (NFTA_CMP_DATA, vec![6]));
        // th dport == 8080
        assert_eq!(
            expression_data(rule, 4),
            [
                (NFTA_PAYLOAD_DREG, be(1)),
                (NFTA_PAYLOAD_BASE, be(2)),
                (NFTA_PAYLOAD_OFFSET, be(2)),
                (NFTA_PAYLOAD_LEN, be(2)),
            ]
        );
        assert_eq!(
            expression_data(rule, 5)[2],
            (NFTA_CMP_DATA, 8080_u16.to_be_bytes().to_vec())
        );
        // fib daddr type == local
        assert_eq!(
            expression_data(rule, 7)[2],
            (NFTA_CMP_DATA, 2_u32.to_ne_bytes().to_vec())
        );
        // dnat ip to 10.88.0.2:80
        assert_eq!(
            expression_data(rule, 8),
            [
                (NFTA_IMMEDIATE_DREG, be(1)),
                (
                    NFTA_IMMEDIATE_DATA,
                    Ipv4Addr::new(10, 88, 0, 2).octets().to_vec()
                ),
            ]
        );
        assert_eq!(
            expression_data(rule, 9),
            [
                (NFTA_IMMEDIATE_DREG, be(2)),
                (NFTA_IMMEDIATE_DATA, 80_u16.to_be_bytes().to_vec()),
            ]
        );
        assert_eq!(
            expression_data(rule, 10),
            [
                (NFTA_NAT_TYPE, be(1)),
                (NFTA_NAT_FAMILY, be(2)),
                (NFTA_NAT_REG_ADDR_MIN, be(1)),
                (NFTA_NAT_REG_PROTO_MIN, be(2)),
            ]
        );
        // comment "c1"
        assert_eq!(
            rule.attrs[3],
            Attr::Value(NFTA_RULE_USERDATA, vec![0, 3, b'c', b'1', 0])
        );
    }

    #[test]
    fn ipv6_udp_rule_uses_ipv6_family_and_full_address() {
        let (bytes, _) = batch(&[mapping(Protocol::Udp, 53, "fd00:88::2", 5353)], 1);
        let rule = &messages(&bytes)[5];
        assert_eq!(expression_data(rule, 1)[2], (NFTA_CMP_DATA, vec![10]));
        assert_eq!(expression_data(rule, 3)[2], (NFTA_CMP_DATA, vec![17]));
        let address: std::net::Ipv6Addr = "fd00:88::2".parse().expect("address");
        assert_eq!(
            expression_data(rule, 8)[1],
            (NFTA_IMMEDIATE_DATA, address.octets().to_vec())
        );
        assert_eq!(
            expression_data(rule, 10)[1],
            (NFTA_NAT_FAMILY, 10_u32.to_be_bytes().to_vec())
        );
    }

    #[test]
    fn rules_follow_the_mapping_order() {
        let mappings = [
            mapping(Protocol::Tcp, 80, "10.88.0.2", 80),
            mapping(Protocol::Udp, 53, "10.88.0.3", 53),
        ];
        let (bytes, last) = batch(&mappings, 0);
        let messages = messages(&bytes);
        assert_eq!(messages.len(), 8);
        assert_eq!(last, 6);
        assert_eq!(
            expression_data(&messages[6], 5)[2],
            (NFTA_CMP_DATA, 53_u16.to_be_bytes().to_vec())
        );
    }

    #[test]
    fn unsafe_owner_is_not_used_as_comment() {
        let mut m = mapping(Protocol::Tcp, 80, "10.88.0.2", 80);
        m.owner = "a \"quoted\" name".to_owned();
        assert_eq!(comment(&m), None);
        let (bytes, _) = batch(&[m], 1);
        let rule = &messages(&bytes)[5];
        assert_eq!(rule.attrs.len(), 3, "no userdata");
        m = mapping(Protocol::Tcp, 80, "10.88.0.2", 80);
        m.owner = String::new();
        assert_eq!(comment(&m), None);
    }

    #[test]
    fn renders_nft_syntax() {
        let mut unlabeled = mapping(Protocol::Udp, 5353, "fd00:88::2", 53);
        unlabeled.owner = String::new();
        let text = render(&[mapping(Protocol::Tcp, 8080, "10.88.0.2", 80), unlabeled]);
        assert_eq!(
            text,
            "table inet hafen {\n\
             \tchain prerouting {\n\
             \t\ttype nat hook prerouting priority dstnat; policy accept;\n\
             \t\tmeta nfproto ipv4 tcp dport 8080 fib daddr type local dnat ip to 10.88.0.2:80 comment \"c1\"\n\
             \t\tmeta nfproto ipv6 udp dport 5353 fib daddr type local dnat ip6 to [fd00:88::2]:53\n\
             \t}\n\
             }\n"
        );
    }

    fn reply(kind: u16, error: i32, seq: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&36_u32.to_ne_bytes());
        bytes.extend_from_slice(&kind.to_ne_bytes());
        bytes.extend_from_slice(&[0; 10]);
        bytes.extend_from_slice(&error.to_ne_bytes());
        // The original header: length, type, flags, seq, port id.
        bytes.extend_from_slice(&[0; 8]);
        bytes.extend_from_slice(&seq.to_ne_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes
    }

    #[test]
    fn parses_acks_and_errors() {
        let mut bytes = reply(NLMSG_ERROR, -22, 7);
        bytes.extend(reply(NLMSG_ERROR, 0, 9));
        bytes.extend(reply(3, 0, 9));
        bytes.extend_from_slice(&[1, 2, 3]); // truncated
        assert_eq!(
            parse_replies(&bytes),
            [
                Reply::Ack { seq: 7, errno: 22 },
                Reply::Ack { seq: 9, errno: 0 },
                Reply::Other,
            ]
        );
    }
}
