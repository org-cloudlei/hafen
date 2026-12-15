//! The `DHCPv4` messages of a minimal client (RFC 2131, options RFC 2132): DISCOVER → OFFER →
//! REQUEST → ACK, enough to get an address from Virtualization.framework's NAT (macOS `bootpd`).
//!
//! No renewal: the benchmark VM lives far shorter than a lease. Every request sets the broadcast
//! flag, so the server broadcasts its answers and a client without an address receives them on
//! an ordinary UDP socket.

use std::net::Ipv4Addr;

/// UDP port of the server.
pub const SERVER_PORT: u16 = 67;
/// UDP port of the client.
pub const CLIENT_PORT: u16 = 68;

const OP_REQUEST: u8 = 1;
const OP_REPLY: u8 = 2;
const HTYPE_ETHERNET: u8 = 1;
const FLAG_BROADCAST: u16 = 0x8000;
const MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];
/// Fixed part of a message up to and including the magic cookie.
const FIXED_LEN: usize = 240;
/// BOOTP's minimum message size; some servers drop shorter ones.
const MIN_LEN: usize = 300;

const OPTION_PAD: u8 = 0;
const OPTION_SUBNET_MASK: u8 = 1;
const OPTION_ROUTER: u8 = 3;
const OPTION_DNS: u8 = 6;
const OPTION_REQUESTED_ADDRESS: u8 = 50;
const OPTION_MESSAGE_TYPE: u8 = 53;
const OPTION_SERVER_ID: u8 = 54;
const OPTION_PARAMETERS: u8 = 55;
const OPTION_END: u8 = 255;

/// DHCP message type (option 53).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageType {
    Discover = 1,
    Offer = 2,
    Request = 3,
    Decline = 4,
    Ack = 5,
    Nak = 6,
    Release = 7,
    Inform = 8,
}

impl MessageType {
    fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Discover,
            2 => Self::Offer,
            3 => Self::Request,
            4 => Self::Decline,
            5 => Self::Ack,
            6 => Self::Nak,
            7 => Self::Release,
            8 => Self::Inform,
            _ => return None,
        })
    }
}

/// A DHCPDISCOVER.
#[must_use]
pub fn discover(xid: u32, mac: [u8; 6]) -> Vec<u8> {
    message(xid, mac, MessageType::Discover, &[])
}

/// A DHCPREQUEST for the `address` that `server` offered.
#[must_use]
pub fn request(xid: u32, mac: [u8; 6], address: Ipv4Addr, server: Ipv4Addr) -> Vec<u8> {
    message(
        xid,
        mac,
        MessageType::Request,
        &[
            (OPTION_REQUESTED_ADDRESS, &address.octets()),
            (OPTION_SERVER_ID, &server.octets()),
        ],
    )
}

fn message(xid: u32, mac: [u8; 6], kind: MessageType, options: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = vec![0; FIXED_LEN];
    out[0] = OP_REQUEST;
    out[1] = HTYPE_ETHERNET;
    out[2] = 6; // hardware address length
    out[4..8].copy_from_slice(&xid.to_be_bytes());
    out[10..12].copy_from_slice(&FLAG_BROADCAST.to_be_bytes());
    out[28..34].copy_from_slice(&mac);
    out[236..240].copy_from_slice(&MAGIC_COOKIE);
    out.extend_from_slice(&[OPTION_MESSAGE_TYPE, 1, kind as u8]);
    for (code, value) in options {
        out.push(*code);
        out.push(u8::try_from(value.len()).expect("DHCP options are short"));
        out.extend_from_slice(value);
    }
    out.extend_from_slice(&[
        OPTION_PARAMETERS,
        3,
        OPTION_SUBNET_MASK,
        OPTION_ROUTER,
        OPTION_DNS,
    ]);
    out.push(OPTION_END);
    if out.len() < MIN_LEN {
        out.resize(MIN_LEN, OPTION_PAD);
    }
    out
}

/// The parts of a server's answer the client uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reply {
    /// Message type (option 53).
    pub kind: MessageType,
    /// The address offered or assigned (`yiaddr`).
    pub address: Ipv4Addr,
    /// The server identifier (option 54).
    pub server: Option<Ipv4Addr>,
    /// The subnet mask (option 1).
    pub netmask: Option<Ipv4Addr>,
}

/// Parses a server's answer to this client: `None` unless it is a well-formed BOOTREPLY with
/// transaction id `xid` for hardware address `mac` and a message type.
#[must_use]
pub fn parse(packet: &[u8], xid: u32, mac: [u8; 6]) -> Option<Reply> {
    if packet.len() < FIXED_LEN
        || packet[0] != OP_REPLY
        || packet[4..8] != xid.to_be_bytes()
        || packet[28..34] != mac
        || packet[236..240] != MAGIC_COOKIE
    {
        return None;
    }
    let address = ipv4(&packet[16..20])?;
    let mut kind = None;
    let mut server = None;
    let mut netmask = None;
    let mut options = &packet[FIXED_LEN..];
    while let Some((&code, rest)) = options.split_first() {
        match code {
            OPTION_PAD => {
                options = rest;
                continue;
            }
            OPTION_END => break,
            _ => {}
        }
        let (&len, rest) = rest.split_first()?;
        let value = rest.get(..usize::from(len))?;
        match code {
            OPTION_MESSAGE_TYPE => kind = value.first().copied().and_then(MessageType::from_u8),
            OPTION_SERVER_ID => server = ipv4(value),
            OPTION_SUBNET_MASK => netmask = ipv4(value),
            _ => {}
        }
        options = &rest[usize::from(len)..];
    }
    Some(Reply {
        kind: kind?,
        address,
        server,
        netmask,
    })
}

fn ipv4(bytes: &[u8]) -> Option<Ipv4Addr> {
    let octets: [u8; 4] = bytes.try_into().ok()?;
    Some(Ipv4Addr::from(octets))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
    const XID: u32 = 0xdead_beef;

    /// A server answer as `bootpd` sends it: the client's header with op 2 and yiaddr set.
    fn answer(kind: MessageType, options: &[u8]) -> Vec<u8> {
        let mut packet = vec![0; FIXED_LEN];
        packet[0] = OP_REPLY;
        packet[1] = HTYPE_ETHERNET;
        packet[2] = 6;
        packet[4..8].copy_from_slice(&XID.to_be_bytes());
        packet[16..20].copy_from_slice(&[192, 168, 64, 7]);
        packet[28..34].copy_from_slice(&MAC);
        packet[236..240].copy_from_slice(&MAGIC_COOKIE);
        packet.extend_from_slice(&[OPTION_MESSAGE_TYPE, 1, kind as u8]);
        packet.extend_from_slice(options);
        packet.push(OPTION_END);
        packet
    }

    #[test]
    fn discover_is_a_broadcast_bootrequest() {
        let packet = discover(XID, MAC);
        assert_eq!(packet.len(), MIN_LEN);
        assert_eq!(&packet[..4], &[OP_REQUEST, HTYPE_ETHERNET, 6, 0]);
        assert_eq!(&packet[4..8], &XID.to_be_bytes());
        assert_eq!(&packet[10..12], &[0x80, 0]);
        assert_eq!(&packet[28..34], &MAC);
        assert_eq!(&packet[236..240], &MAGIC_COOKIE);
        assert_eq!(&packet[240..243], &[OPTION_MESSAGE_TYPE, 1, 1]);
        assert_eq!(&packet[243..248], &[OPTION_PARAMETERS, 3, 1, 3, 6]);
        assert_eq!(packet[248], OPTION_END);
    }

    #[test]
    fn request_names_address_and_server() {
        let packet = request(
            XID,
            MAC,
            Ipv4Addr::new(192, 168, 64, 7),
            Ipv4Addr::new(192, 168, 64, 1),
        );
        assert_eq!(
            &packet[240..255],
            &[
                OPTION_MESSAGE_TYPE,
                1,
                3,
                OPTION_REQUESTED_ADDRESS,
                4,
                192,
                168,
                64,
                7,
                OPTION_SERVER_ID,
                4,
                192,
                168,
                64,
                1
            ]
        );
    }

    #[test]
    fn parses_an_offer() {
        let packet = answer(
            MessageType::Offer,
            &[
                OPTION_PAD,
                OPTION_SERVER_ID,
                4,
                192,
                168,
                64,
                1,
                OPTION_SUBNET_MASK,
                4,
                255,
                255,
                255,
                0,
                51, // lease time, ignored
                4,
                0,
                1,
                81,
                128,
            ],
        );
        assert_eq!(
            parse(&packet, XID, MAC),
            Some(Reply {
                kind: MessageType::Offer,
                address: Ipv4Addr::new(192, 168, 64, 7),
                server: Some(Ipv4Addr::new(192, 168, 64, 1)),
                netmask: Some(Ipv4Addr::new(255, 255, 255, 0)),
            })
        );
    }

    #[test]
    fn ignores_answers_for_others_and_garbage() {
        let packet = answer(MessageType::Ack, &[]);
        assert!(parse(&packet, XID, MAC).is_some());
        assert_eq!(parse(&packet, XID + 1, MAC), None, "other transaction");
        assert_eq!(parse(&packet, XID, [0; 6]), None, "other client");
        assert_eq!(parse(&packet[..100], XID, MAC), None, "truncated");
        assert_eq!(parse(&discover(XID, MAC), XID, MAC), None, "a request");

        let mut no_type = answer(MessageType::Ack, &[]);
        no_type[240..243].fill(OPTION_PAD);
        assert_eq!(parse(&no_type, XID, MAC), None, "no message type");

        // An option that claims more bytes than the packet has.
        let mut overlong = answer(MessageType::Ack, &[]);
        overlong.pop();
        overlong.extend_from_slice(&[OPTION_SERVER_ID, 200, 1]);
        assert_eq!(parse(&overlong, XID, MAC), None);
    }
}
