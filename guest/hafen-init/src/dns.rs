//! The embedded DNS server of user-defined networks, pure part: the records, the resolution
//! rules and the DNS wire format (RFC 1035). The server thread is `crate::dns_server`.
//!
//! Docker's rules (`libnetwork/resolver.go`): a container on a user-defined network resolves the
//! names of the endpoints on the networks it is connected to: container name, network aliases,
//! short ID and hostname, also as `<name>.<network>`. Answers carry a TTL of 600 seconds. A known
//! name has only IPv4 records, so other types get an empty answer instead of going upstream.
//! Reverse lookups (`PTR`) of a container address answer `<name>.<network>`. Everything else
//! goes to the upstream servers: the container's `--dns`, or the guest's resolvers.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};

/// DNS port.
pub const PORT: u16 = 53;

/// TTL of local answers, as Docker's.
pub const TTL: u32 = 600;

/// Largest UDP message without EDNS (RFC 1035, 4.2.1).
pub const MAX_UDP_LEN: usize = 512;

const HEADER_LEN: usize = 12;
const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_ANY: u16 = 255;
const CLASS_IN: u16 = 1;
const FLAG_QR: u16 = 0x8000;
const FLAG_AA: u16 = 0x0400;
const FLAG_TC: u16 = 0x0200;
const FLAG_RD: u16 = 0x0100;
const FLAG_RA: u16 = 0x0080;
const OPCODE_MASK: u16 = 0x7800;
const RCODE_FORMERR: u16 = 1;
const RCODE_SERVFAIL: u16 = 2;
const RCODE_NOTIMP: u16 = 4;
const REVERSE_SUFFIX: &str = ".in-addr.arpa";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Network {
    /// The network's name, lower case.
    name: String,
    /// Names (lower case) and the address they resolve to.
    records: Vec<(Vec<String>, Ipv4Addr)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SandboxView {
    /// Bridges of the sandbox's networks.
    bridges: Vec<String>,
    /// Its upstream servers; empty: the guest's.
    upstream: Vec<SocketAddr>,
}

/// The records of all endpoints and the networks of every sandbox that runs the server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Table {
    networks: BTreeMap<String, Network>,
    sandboxes: BTreeMap<String, SandboxView>,
}

/// What to do with a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Send this answer.
    Reply(Vec<u8>),
    /// Not a local name: send the query to an upstream server.
    Forward,
    /// Not a DNS query at all: ignore it.
    Drop,
}

impl Table {
    /// Adds a record: `names` resolve to `address` on the network of `bridge`.
    pub fn add_record(
        &mut self,
        bridge: &str,
        network_name: &str,
        names: Vec<String>,
        address: Ipv4Addr,
    ) {
        let network = self.networks.entry(bridge.to_owned()).or_default();
        network.name = network_name.to_ascii_lowercase();
        network.records.push((names, address));
    }

    /// Registers a sandbox that serves DNS, on the networks of `bridges`.
    pub fn add_sandbox(&mut self, id: &str, bridges: Vec<String>, upstream: Vec<SocketAddr>) {
        self.sandboxes
            .insert(id.to_owned(), SandboxView { bridges, upstream });
    }

    /// The upstream servers of sandbox `id` (empty: the guest's); `None` for an unknown sandbox.
    #[must_use]
    pub fn upstream(&self, id: &str) -> Option<&[SocketAddr]> {
        self.sandboxes.get(id).map(|s| s.upstream.as_slice())
    }

    fn networks_of<'a>(&'a self, id: &str) -> impl Iterator<Item = &'a Network> + 'a {
        self.sandboxes
            .get(id)
            .into_iter()
            .flat_map(|s| s.bridges.iter())
            .filter_map(|bridge| self.networks.get(bridge))
    }

    /// The addresses `name` resolves to for sandbox `id`; `None` if it is not a local name.
    #[must_use]
    pub fn lookup(&self, id: &str, name: &str) -> Option<Vec<Ipv4Addr>> {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        let mut found = Vec::new();
        for network in self.networks_of(id) {
            let local = name
                .strip_suffix(&network.name)
                .and_then(|rest| rest.strip_suffix('.'));
            for (names, address) in &network.records {
                let matches = names
                    .iter()
                    .any(|n| *n == name || local.is_some_and(|local| local == n));
                if matches && !found.contains(address) {
                    found.push(*address);
                }
            }
        }
        (!found.is_empty()).then_some(found)
    }

    /// The name of `address` (`<name>.<network>`) for sandbox `id`, if it is a container on one
    /// of its networks.
    #[must_use]
    pub fn reverse(&self, id: &str, address: Ipv4Addr) -> Option<String> {
        self.networks_of(id).find_map(|network| {
            network
                .records
                .iter()
                .find(|(names, a)| *a == address && !names.is_empty())
                .map(|(names, _)| format!("{}.{}", names[0], network.name))
        })
    }

    /// Answers `packet` from sandbox `id` locally, or says to forward or drop it.
    #[must_use]
    pub fn handle(&self, id: &str, packet: &[u8]) -> Action {
        let question = match parse_question(packet) {
            Ok(question) => question,
            Err(Malformed::NotAQuery) => return Action::Drop,
            Err(Malformed::Unsupported(rcode)) => {
                return error_reply(packet, rcode).map_or(Action::Drop, Action::Reply);
            }
        };
        if question.qclass != CLASS_IN {
            return Action::Forward;
        }
        if question.qtype == TYPE_PTR
            && let Some(address) = reverse_address(&question.name)
        {
            return match self.reverse(id, address) {
                Some(name) => Action::Reply(reply(packet, &question, &[Answer::Ptr(&name)])),
                None => Action::Forward,
            };
        }
        match self.lookup(id, &question.name) {
            None => Action::Forward,
            Some(addresses) => {
                let answers: Vec<Answer<'_>> = if matches!(question.qtype, TYPE_A | TYPE_ANY) {
                    addresses.into_iter().map(Answer::A).collect()
                } else {
                    Vec::new()
                };
                Action::Reply(reply(packet, &question, &answers))
            }
        }
    }
}

/// A parsed question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    /// The name, lower case, without the final dot.
    pub name: String,
    /// The type.
    pub qtype: u16,
    /// The class.
    pub qclass: u16,
    /// Offset of the end of the question section.
    end: usize,
}

/// Why a packet has no usable question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Malformed {
    /// Too short, or a response: ignore it.
    NotAQuery,
    /// A query this server cannot parse: answer with this RCODE.
    Unsupported(u16),
}

fn read_u16(packet: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes([
        *packet.get(offset)?,
        *packet.get(offset + 1)?,
    ]))
}

fn parse_question(packet: &[u8]) -> Result<Question, Malformed> {
    let flags = read_u16(packet, 2).ok_or(Malformed::NotAQuery)?;
    if packet.len() < HEADER_LEN || flags & FLAG_QR != 0 {
        return Err(Malformed::NotAQuery);
    }
    if flags & OPCODE_MASK != 0 {
        return Err(Malformed::Unsupported(RCODE_NOTIMP));
    }
    if read_u16(packet, 4) != Some(1) {
        return Err(Malformed::Unsupported(RCODE_FORMERR));
    }
    let formerr = Malformed::Unsupported(RCODE_FORMERR);
    let mut offset = HEADER_LEN;
    let mut name = String::new();
    loop {
        let len = usize::from(*packet.get(offset).ok_or(formerr)?);
        offset += 1;
        if len == 0 {
            break;
        }
        // Compression pointers (and the reserved label types) do not occur in a question.
        if len > 63 {
            return Err(formerr);
        }
        let label = packet.get(offset..offset + len).ok_or(formerr)?;
        if !name.is_empty() {
            name.push('.');
        }
        for &byte in label {
            name.push(char::from(byte.to_ascii_lowercase()));
        }
        if name.len() > 253 {
            return Err(formerr);
        }
        offset += len;
    }
    let qtype = read_u16(packet, offset).ok_or(formerr)?;
    let qclass = read_u16(packet, offset + 2).ok_or(formerr)?;
    Ok(Question {
        name,
        qtype,
        qclass,
        end: offset + 4,
    })
}

/// `4.3.2.1.in-addr.arpa` → `1.2.3.4`.
fn reverse_address(name: &str) -> Option<Ipv4Addr> {
    let digits = name.strip_suffix(REVERSE_SUFFIX)?;
    let mut octets = [0_u8; 4];
    let mut parts = digits.split('.');
    for octet in octets.iter_mut().rev() {
        *octet = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then(|| Ipv4Addr::from(octets))
}

enum Answer<'a> {
    A(Ipv4Addr),
    Ptr(&'a str),
}

/// Encodes a domain name as labels (no compression).
fn encode_name(out: &mut Vec<u8>, name: &str) {
    for label in name
        .trim_end_matches('.')
        .split('.')
        .filter(|l| !l.is_empty())
    {
        let bytes = &label.as_bytes()[..label.len().min(63)];
        out.push(u8::try_from(bytes.len()).unwrap_or(63));
        out.extend_from_slice(bytes);
    }
    out.push(0);
}

/// An authoritative answer to `question` with `answers`.
fn reply(query: &[u8], question: &Question, answers: &[Answer<'_>]) -> Vec<u8> {
    let flags = read_u16(query, 2).unwrap_or(0);
    let mut out = Vec::with_capacity(question.end + answers.len() * 16);
    out.extend_from_slice(&query[..2]);
    let flags = FLAG_QR | (flags & OPCODE_MASK) | FLAG_AA | (flags & FLAG_RD) | FLAG_RA;
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&1_u16.to_be_bytes());
    let count = u16::try_from(answers.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&count.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&query[HEADER_LEN..question.end]);
    for answer in answers {
        // The name is a pointer to the question's name at offset 12.
        out.extend_from_slice(&[0xc0, 0x0c]);
        let (kind, data) = match answer {
            Answer::A(address) => (TYPE_A, address.octets().to_vec()),
            Answer::Ptr(name) => {
                let mut data = Vec::new();
                encode_name(&mut data, name);
                (TYPE_PTR, data)
            }
        };
        out.extend_from_slice(&kind.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
        out.extend_from_slice(&TTL.to_be_bytes());
        let len = u16::try_from(data.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&data);
    }
    if out.len() > MAX_UDP_LEN {
        // Only the question: a client that needs every address asks again over TCP.
        let mut truncated = reply(query, question, &[]);
        truncated[2] |= (FLAG_TC >> 8) as u8;
        return truncated;
    }
    out
}

/// An answer without records that carries `rcode` (no question section if the question cannot be
/// parsed). `None` if `query` has no header.
#[must_use]
pub fn error_reply(query: &[u8], rcode: u16) -> Option<Vec<u8>> {
    let flags = read_u16(query, 2)?;
    if query.len() < HEADER_LEN || flags & FLAG_QR != 0 {
        return None;
    }
    let question = parse_question(query).ok();
    let mut out = Vec::with_capacity(HEADER_LEN + 64);
    out.extend_from_slice(&query[..2]);
    let flags = FLAG_QR | (flags & OPCODE_MASK) | (flags & FLAG_RD) | FLAG_RA | rcode;
    out.extend_from_slice(&flags.to_be_bytes());
    let qdcount = u16::from(question.is_some());
    out.extend_from_slice(&qdcount.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    if let Some(question) = question {
        out.extend_from_slice(&query[HEADER_LEN..question.end]);
    }
    Some(out)
}

/// `SERVFAIL` for `query`, when no upstream server answers.
#[must_use]
pub fn servfail(query: &[u8]) -> Option<Vec<u8>> {
    error_reply(query, RCODE_SERVFAIL)
}

/// The message ID.
#[must_use]
pub fn message_id(packet: &[u8]) -> Option<u16> {
    read_u16(packet, 0)
}

/// Replaces the message ID (for forwarding).
pub fn set_message_id(packet: &mut [u8], id: u16) {
    if packet.len() >= 2 {
        packet[..2].copy_from_slice(&id.to_be_bytes());
    }
}

/// Whether `packet` is a response (from an upstream server).
#[must_use]
pub fn is_response(packet: &[u8]) -> bool {
    packet.len() >= HEADER_LEN && read_u16(packet, 2).is_some_and(|f| f & FLAG_QR != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WEB: &str = "web-sandbox";
    const DEFAULT_ONLY: &str = "default-sandbox";

    fn table() -> Table {
        let mut table = Table::default();
        table.add_record(
            "br-a",
            "Mynet",
            vec!["web".into(), "www".into(), "0123456789ab".into()],
            Ipv4Addr::new(172, 18, 0, 2),
        );
        table.add_record(
            "br-a",
            "Mynet",
            vec!["db".into()],
            Ipv4Addr::new(172, 18, 0, 3),
        );
        // Same alias on two containers: both addresses.
        table.add_record(
            "br-a",
            "Mynet",
            vec!["www".into()],
            Ipv4Addr::new(172, 18, 0, 4),
        );
        table.add_record(
            "br-b",
            "other",
            vec!["secret".into()],
            Ipv4Addr::new(172, 19, 0, 2),
        );
        table.add_sandbox(WEB, vec!["br-a".into()], Vec::new());
        table.add_sandbox(DEFAULT_ONLY, vec!["docker0".into()], Vec::new());
        table
    }

    /// A query as `dig`/musl send it.
    fn query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&FLAG_RD.to_be_bytes());
        out.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
        encode_name(&mut out, name);
        out.extend_from_slice(&qtype.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
        out
    }

    /// Answer records: type, TTL, data.
    type Records = Vec<(u16, u32, Vec<u8>)>;

    /// Header fields and answer records of a reply.
    fn decode(reply: &[u8]) -> (u16, u16, Records) {
        let flags = read_u16(reply, 2).expect("flags");
        let qdcount = read_u16(reply, 4).expect("qd");
        let ancount = read_u16(reply, 6).expect("an");
        let mut offset = HEADER_LEN;
        for _ in 0..qdcount {
            while reply[offset] != 0 {
                offset += usize::from(reply[offset]) + 1;
            }
            offset += 5;
        }
        let mut answers = Vec::new();
        for _ in 0..ancount {
            assert_eq!(&reply[offset..offset + 2], &[0xc0, 0x0c], "name pointer");
            let kind = read_u16(reply, offset + 2).expect("type");
            assert_eq!(read_u16(reply, offset + 4), Some(CLASS_IN));
            let ttl = u32::from_be_bytes(reply[offset + 6..offset + 10].try_into().expect("ttl"));
            let len = usize::from(read_u16(reply, offset + 10).expect("len"));
            answers.push((kind, ttl, reply[offset + 12..offset + 12 + len].to_vec()));
            offset += 12 + len;
        }
        assert_eq!(offset, reply.len(), "no trailing bytes");
        (flags, qdcount, answers)
    }

    fn reply_of(action: Action) -> Vec<u8> {
        match action {
            Action::Reply(reply) => reply,
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    #[test]
    fn resolves_names_on_shared_networks() {
        let table = table();
        assert_eq!(
            table.lookup(WEB, "DB"),
            Some(vec![Ipv4Addr::new(172, 18, 0, 3)])
        );
        assert_eq!(
            table.lookup(WEB, "db.mynet."),
            Some(vec![Ipv4Addr::new(172, 18, 0, 3)]),
            "<name>.<network>"
        );
        assert_eq!(
            table.lookup(WEB, "www"),
            Some(vec![
                Ipv4Addr::new(172, 18, 0, 2),
                Ipv4Addr::new(172, 18, 0, 4)
            ])
        );
        assert_eq!(table.lookup(WEB, "secret"), None, "other network");
        assert_eq!(table.lookup(WEB, "db.other"), None);
        assert_eq!(table.lookup(DEFAULT_ONLY, "db"), None);
        assert_eq!(table.lookup("unknown", "db"), None);
        assert_eq!(
            table.reverse(WEB, Ipv4Addr::new(172, 18, 0, 2)),
            Some("web.mynet".into())
        );
        assert_eq!(table.reverse(WEB, Ipv4Addr::new(172, 19, 0, 2)), None);
    }

    #[test]
    fn answers_a_queries() {
        let table = table();
        let reply = reply_of(table.handle(WEB, &query(0x1234, "www", TYPE_A)));
        assert_eq!(message_id(&reply), Some(0x1234));
        let (flags, qdcount, answers) = decode(&reply);
        assert_eq!(flags, FLAG_QR | FLAG_AA | FLAG_RD | FLAG_RA);
        assert_eq!(qdcount, 1);
        assert_eq!(
            answers,
            [
                (TYPE_A, TTL, vec![172, 18, 0, 2]),
                (TYPE_A, TTL, vec![172, 18, 0, 4])
            ]
        );
    }

    #[test]
    fn other_types_of_local_names_are_empty() {
        let table = table();
        let aaaa = 28;
        let (flags, _, answers) = decode(&reply_of(table.handle(WEB, &query(1, "db", aaaa))));
        assert_eq!(flags & 0xf, 0, "NOERROR");
        assert_eq!(answers, Records::new());
    }

    #[test]
    fn answers_reverse_lookups() {
        let table = table();
        let reply = reply_of(table.handle(WEB, &query(7, "3.0.18.172.in-addr.arpa", TYPE_PTR)));
        let (_, _, answers) = decode(&reply);
        let mut expected = Vec::new();
        encode_name(&mut expected, "db.mynet");
        assert_eq!(answers, [(TYPE_PTR, TTL, expected)]);
        assert_eq!(
            table.handle(WEB, &query(7, "8.8.8.8.in-addr.arpa", TYPE_PTR)),
            Action::Forward
        );
        assert_eq!(reverse_address("1.2.3.in-addr.arpa"), None);
    }

    #[test]
    fn forwards_unknown_names() {
        let table = table();
        assert_eq!(
            table.handle(WEB, &query(1, "example.com", TYPE_A)),
            Action::Forward
        );
        assert_eq!(
            table.handle(DEFAULT_ONLY, &query(1, "web", TYPE_A)),
            Action::Forward
        );
        let mut chaos = query(1, "web", TYPE_A);
        let len = chaos.len();
        chaos[len - 1] = 3; // class CH
        assert_eq!(table.handle(WEB, &chaos), Action::Forward);
    }

    #[test]
    fn malformed_queries() {
        let table = table();
        assert_eq!(table.handle(WEB, &[1, 2, 3]), Action::Drop);
        let mut response = query(1, "web", TYPE_A);
        response[2] |= 0x80;
        assert_eq!(table.handle(WEB, &response), Action::Drop, "a response");
        let mut truncated = query(9, "web", TYPE_A);
        truncated.truncate(truncated.len() - 3);
        let (flags, qdcount, _) = decode(&reply_of(table.handle(WEB, &truncated)));
        assert_eq!(flags & 0xf, RCODE_FORMERR);
        assert_eq!(qdcount, 0);
        let mut update = query(9, "web", TYPE_A);
        update[2] |= 0x28; // opcode 5 (UPDATE)
        let (flags, _, _) = decode(&reply_of(table.handle(WEB, &update)));
        assert_eq!(flags & 0xf, RCODE_NOTIMP);
        let mut pointer = query(9, "web", TYPE_A);
        pointer[HEADER_LEN] = 0xc0;
        assert!(matches!(table.handle(WEB, &pointer), Action::Reply(_)));
    }

    #[test]
    fn servfail_keeps_the_question() {
        let query = query(0xbeef, "example.com", TYPE_A);
        let reply = servfail(&query).expect("reply");
        let (flags, qdcount, answers) = decode(&reply);
        assert_eq!(message_id(&reply), Some(0xbeef));
        assert_eq!(flags, FLAG_QR | FLAG_RD | FLAG_RA | RCODE_SERVFAIL);
        assert_eq!(qdcount, 1);
        assert_eq!(answers, Records::new());
        assert!(is_response(&reply));
        assert!(!is_response(&query));
    }

    #[test]
    fn large_answers_are_truncated() {
        let mut table = Table::default();
        for i in 0..40 {
            table.add_record(
                "br-a",
                "n",
                vec!["many".into()],
                Ipv4Addr::new(10, 0, 0, i + 2),
            );
        }
        table.add_sandbox(WEB, vec!["br-a".into()], Vec::new());
        let reply = reply_of(table.handle(WEB, &query(1, "many", TYPE_A)));
        let (flags, _, answers) = decode(&reply);
        assert_ne!(flags & FLAG_TC, 0);
        assert_eq!(answers, Records::new());
    }

    #[test]
    fn rewrites_ids() {
        let mut packet = query(1, "example.com", TYPE_A);
        set_message_id(&mut packet, 0xabcd);
        assert_eq!(message_id(&packet), Some(0xabcd));
    }
}
