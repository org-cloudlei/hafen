//! IPv4 prefixes (`172.17.0.0/16`), parsed strictly: the helper's input is untrusted.

use std::fmt;
use std::net::Ipv4Addr;
use std::str::FromStr;

/// An IPv4 network: an address without host bits and a prefix length (0–32).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ipv4Prefix {
    address: Ipv4Addr,
    len: u8,
}

/// The netmask of a prefix length (0–32).
#[must_use]
pub fn mask(len: u8) -> u32 {
    match len {
        0 => 0,
        len if len >= 32 => u32::MAX,
        len => u32::MAX << (32 - u32::from(len)),
    }
}

/// The prefix length of a contiguous netmask, `None` for a mask with holes.
#[must_use]
pub fn mask_len(mask: Ipv4Addr) -> Option<u8> {
    let bits = u32::from(mask);
    let len = bits.leading_ones();
    (bits.checked_shl(len).unwrap_or(0) == 0).then(|| u8::try_from(len).unwrap_or(32))
}

impl Ipv4Prefix {
    /// The prefix `address/len`; `None` if `len` exceeds 32 or `address` has host bits set.
    #[must_use]
    pub fn new(address: Ipv4Addr, len: u8) -> Option<Self> {
        (len <= 32 && u32::from(address) & !mask(len) == 0).then_some(Self { address, len })
    }

    /// The network that contains `address` (host bits cleared).
    #[must_use]
    pub fn containing(address: Ipv4Addr, len: u8) -> Self {
        let len = len.min(32);
        Self {
            address: Ipv4Addr::from(u32::from(address) & mask(len)),
            len,
        }
    }

    /// The network address.
    #[must_use]
    pub fn address(self) -> Ipv4Addr {
        self.address
    }

    /// The prefix length.
    #[must_use]
    pub fn prefix_len(self) -> u8 {
        self.len
    }

    /// Whether this is `0.0.0.0/0`, the default route.
    #[must_use]
    pub fn is_default(self) -> bool {
        self.len == 0
    }

    /// The netmask.
    #[must_use]
    pub fn netmask(self) -> Ipv4Addr {
        Ipv4Addr::from(mask(self.len))
    }

    /// The highest address in the network.
    #[must_use]
    pub fn last(self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.address) | !mask(self.len))
    }

    /// Whether `address` lies in the network.
    #[must_use]
    pub fn contains(self, address: Ipv4Addr) -> bool {
        u32::from(address) & mask(self.len) == u32::from(self.address)
    }

    /// Whether `other` lies entirely in this network.
    #[must_use]
    pub fn covers(self, other: Self) -> bool {
        self.len <= other.len && self.contains(other.address)
    }

    /// Whether the two networks share an address (one covers the other).
    #[must_use]
    pub fn overlaps(self, other: Self) -> bool {
        self.covers(other) || other.covers(self)
    }

    /// Whether the network lies entirely in the private ranges of RFC 1918.
    #[must_use]
    pub fn is_private(self) -> bool {
        PRIVATE.iter().any(|range| range.covers(self))
    }
}

/// RFC 1918: `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`.
const PRIVATE: [Ipv4Prefix; 3] = [
    Ipv4Prefix {
        address: Ipv4Addr::new(10, 0, 0, 0),
        len: 8,
    },
    Ipv4Prefix {
        address: Ipv4Addr::new(172, 16, 0, 0),
        len: 12,
    },
    Ipv4Prefix {
        address: Ipv4Addr::new(192, 168, 0, 0),
        len: 16,
    },
];

impl fmt::Display for Ipv4Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.len)
    }
}

/// Why a prefix did not parse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrefixError {
    #[error("`{0}` is not an IPv4 prefix (`a.b.c.d/n`)")]
    Syntax(String),
    #[error("`{0}` has host bits set")]
    HostBits(String),
}

impl FromStr for Ipv4Prefix {
    type Err = PrefixError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let syntax = || PrefixError::Syntax(text.chars().take(64).collect());
        let (address, len) = text.split_once('/').ok_or_else(syntax)?;
        // `u8::from_str` accepts a leading `+`; only plain digits are a prefix length.
        if len.is_empty() || len.len() > 2 || !len.bytes().all(|b| b.is_ascii_digit()) {
            return Err(syntax());
        }
        let len: u8 = len.parse().map_err(|_| syntax())?;
        let address: Ipv4Addr = address.parse().map_err(|_| syntax())?;
        if len > 32 {
            return Err(syntax());
        }
        Self::new(address, len).ok_or_else(|| PrefixError::HostBits(text.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(text: &str) -> Ipv4Prefix {
        text.parse().expect("prefix")
    }

    #[test]
    fn parses_and_prints() {
        assert_eq!(p("172.17.0.0/16").to_string(), "172.17.0.0/16");
        assert_eq!(p("0.0.0.0/0").prefix_len(), 0);
        assert_eq!(p("10.1.2.3/32").last(), Ipv4Addr::new(10, 1, 2, 3));
        assert_eq!(
            p("192.168.64.0/24").last(),
            Ipv4Addr::new(192, 168, 64, 255)
        );
        assert_eq!(p("172.18.0.0/16").netmask(), Ipv4Addr::new(255, 255, 0, 0));
    }

    #[test]
    fn rejects_malformed_input() {
        for text in [
            "",
            "172.17.0.0",
            "172.17.0.0/",
            "172.17.0.0/+8",
            "172.17.0.0/33",
            "172.17.0.0/016",
            "172.17.0.0/1a",
            "172.17.0/16",
            "172.017.0.0/16",
            " 172.17.0.0/16",
            "172.17.0.0/16 ",
            "::/0",
            "172.17.0.0/16/1",
        ] {
            assert!(
                text.parse::<Ipv4Prefix>().is_err(),
                "{text:?} must not parse"
            );
        }
        assert_eq!(
            "172.17.0.1/16".parse::<Ipv4Prefix>(),
            Err(PrefixError::HostBits("172.17.0.1/16".to_owned()))
        );
    }

    #[test]
    fn containment_and_overlap() {
        assert!(p("172.16.0.0/12").covers(p("172.17.0.0/16")));
        assert!(!p("172.17.0.0/16").covers(p("172.16.0.0/12")));
        assert!(p("172.17.0.0/16").overlaps(p("172.16.0.0/12")));
        assert!(!p("172.17.0.0/16").overlaps(p("172.18.0.0/16")));
        assert!(p("0.0.0.0/0").overlaps(p("10.0.0.0/8")));
        assert!(p("192.168.64.0/24").contains(Ipv4Addr::new(192, 168, 64, 7)));
        assert_eq!(
            Ipv4Prefix::containing(Ipv4Addr::new(192, 168, 64, 7), 24),
            p("192.168.64.0/24")
        );
    }

    #[test]
    fn private_ranges() {
        assert!(p("172.17.0.0/16").is_private());
        assert!(p("10.0.0.0/8").is_private());
        assert!(p("192.168.0.0/20").is_private());
        assert!(!p("172.0.0.0/8").is_private());
        assert!(!p("8.8.8.0/24").is_private());
        assert!(!p("127.0.0.0/8").is_private());
        assert!(!p("169.254.0.0/16").is_private());
        assert!(!p("0.0.0.0/0").is_private());
    }

    #[test]
    fn mask_lengths() {
        assert_eq!(mask_len(Ipv4Addr::new(255, 255, 0, 0)), Some(16));
        assert_eq!(mask_len(Ipv4Addr::UNSPECIFIED), Some(0));
        assert_eq!(mask_len(Ipv4Addr::BROADCAST), Some(32));
        assert_eq!(mask_len(Ipv4Addr::new(255, 0, 255, 0)), None);
    }
}
