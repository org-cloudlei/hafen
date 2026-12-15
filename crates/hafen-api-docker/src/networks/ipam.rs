//! IPv4 address management with Docker's defaults: subnets for new networks come from the
//! default address pools, addresses inside a subnet are handed out serially.

use std::collections::BTreeSet;
use std::fmt;
use std::net::Ipv4Addr;
use std::str::FromStr;

/// An IPv4 subnet: network address and prefix length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ipv4Net {
    address: Ipv4Addr,
    prefix: u8,
}

impl Ipv4Net {
    /// The subnet containing `address` with `prefix` bits (host bits are cleared).
    #[must_use]
    pub fn new(address: Ipv4Addr, prefix: u8) -> Option<Self> {
        (prefix <= 32).then(|| Self {
            address: Ipv4Addr::from(u32::from(address) & mask(prefix)),
            prefix,
        })
    }

    /// The network address.
    #[must_use]
    pub fn address(self) -> Ipv4Addr {
        self.address
    }

    #[must_use]
    pub fn prefix(self) -> u8 {
        self.prefix
    }

    fn first(self) -> u32 {
        u32::from(self.address)
    }

    fn last(self) -> u32 {
        self.first() | !mask(self.prefix)
    }

    #[must_use]
    pub fn contains(self, address: Ipv4Addr) -> bool {
        u32::from(address) & mask(self.prefix) == self.first()
    }

    #[must_use]
    pub fn overlaps(self, other: Self) -> bool {
        self.contains(other.address) || other.contains(self.address)
    }

    /// Whether `other` lies completely inside this subnet.
    #[must_use]
    pub fn covers(self, other: Self) -> bool {
        other.prefix >= self.prefix && self.contains(other.address)
    }

    /// The broadcast address.
    #[must_use]
    pub fn broadcast(self) -> Ipv4Addr {
        Ipv4Addr::from(self.last())
    }

    /// The first host address (Docker's default gateway).
    #[must_use]
    pub fn first_host(self) -> Ipv4Addr {
        Ipv4Addr::from(self.first().saturating_add(1))
    }
}

fn mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

impl fmt::Display for Ipv4Net {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

impl serde::Serialize for Ipv4Net {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for Ipv4Net {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl FromStr for Ipv4Net {
    type Err = String;

    /// `a.b.c.d/n`; host bits must be zero, as Docker requires for subnets.
    fn from_str(text: &str) -> Result<Self, String> {
        let (address, prefix) = parse_cidr(text)?;
        let net = Self::new(address, prefix).ok_or_else(|| format!("invalid CIDR {text}"))?;
        if net.address != address {
            return Err(format!(
                "invalid subnet {text}: it should be {net} (host bits set)"
            ));
        }
        Ok(net)
    }
}

/// `a.b.c.d/n` with host bits allowed (an address in a subnet).
pub fn parse_cidr(text: &str) -> Result<(Ipv4Addr, u8), String> {
    let invalid = || format!("invalid CIDR address: {text}");
    let (address, prefix) = text.split_once('/').ok_or_else(invalid)?;
    let address: Ipv4Addr = address.parse().map_err(|_| invalid())?;
    let prefix: u8 = prefix.parse().map_err(|_| invalid())?;
    if prefix > 32 {
        return Err(invalid());
    }
    Ok((address, prefix))
}

/// The subnet of Docker's default `bridge` network.
pub const DEFAULT_BRIDGE_SUBNET: Ipv4Net = Ipv4Net {
    address: Ipv4Addr::new(172, 17, 0, 0),
    prefix: 16,
};

/// The VZ NAT subnet macOS gives the guest's uplink by default; networks never use it.
pub const VZ_NAT_SUBNET: Ipv4Net = Ipv4Net {
    address: Ipv4Addr::new(192, 168, 64, 0),
    prefix: 24,
};

/// Docker's default address pools, in the order Docker uses them: `172.17.0.0/16` to
/// `172.31.0.0/16`, then `192.168.0.0/16` in `/20` subnets.
pub fn default_pools() -> impl Iterator<Item = Ipv4Net> {
    let large = (17..=31).map(|b| Ipv4Net {
        address: Ipv4Addr::new(172, b, 0, 0),
        prefix: 16,
    });
    let small = (0..16).map(|i| Ipv4Net {
        address: Ipv4Addr::new(192, 168, i * 16, 0),
        prefix: 20,
    });
    large.chain(small)
}

/// The first default pool subnet that overlaps none of `taken`.
#[must_use]
pub fn next_subnet(taken: &[Ipv4Net]) -> Option<Ipv4Net> {
    default_pools().find(|pool| !taken.iter().any(|net| net.overlaps(*pool)))
}

/// Addresses of one subnet, handed out serially as Docker's default IPAM does: after the
/// address given out last, wrapping around, so a released address is not reused at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pool {
    subnet: Ipv4Net,
    /// Where dynamic addresses come from (`IPRange`; the subnet by default).
    range: Ipv4Net,
    gateway: Ipv4Addr,
    /// Never handed out: gateway and auxiliary addresses.
    reserved: BTreeSet<Ipv4Addr>,
    used: BTreeSet<Ipv4Addr>,
    last: Option<Ipv4Addr>,
}

impl Pool {
    /// A pool for `subnet` with its gateway. `range` defaults to the subnet.
    pub fn new(
        subnet: Ipv4Net,
        gateway: Ipv4Addr,
        range: Option<Ipv4Net>,
        aux: impl IntoIterator<Item = Ipv4Addr>,
    ) -> Result<Self, String> {
        if subnet.prefix > 30 {
            return Err(format!("subnet {subnet} is too small"));
        }
        if !subnet.contains(gateway) || gateway == subnet.address || gateway == subnet.broadcast() {
            return Err(format!(
                "gateway {gateway} is not a host address of {subnet}"
            ));
        }
        let range = range.unwrap_or(subnet);
        if !subnet.covers(range) {
            return Err(format!("ip range {range} is not inside subnet {subnet}"));
        }
        let mut reserved = BTreeSet::from([gateway]);
        for address in aux {
            if !subnet.contains(address) {
                return Err(format!(
                    "auxiliary address {address} is not inside subnet {subnet}"
                ));
            }
            reserved.insert(address);
        }
        Ok(Self {
            subnet,
            range,
            gateway,
            reserved,
            used: BTreeSet::new(),
            last: None,
        })
    }

    #[must_use]
    pub fn subnet(&self) -> Ipv4Net {
        self.subnet
    }

    #[must_use]
    pub fn range(&self) -> Ipv4Net {
        self.range
    }

    #[must_use]
    pub fn gateway(&self) -> Ipv4Addr {
        self.gateway
    }

    fn usable(&self, address: Ipv4Addr) -> bool {
        self.subnet.contains(address)
            && address != self.subnet.address
            && address != self.subnet.broadcast()
            && !self.reserved.contains(&address)
            && !self.used.contains(&address)
    }

    /// Takes `address`, which must be a free host address of the subnet (`--ip`).
    pub fn take(&mut self, address: Ipv4Addr) -> Result<(), String> {
        if !self.subnet.contains(address) {
            return Err(format!(
                "no configured subnet contains IP address {address}"
            ));
        }
        if !self.usable(address) {
            return Err(format!("Address already in use: {address}"));
        }
        self.used.insert(address);
        Ok(())
    }

    /// The next free address of the range.
    pub fn allocate(&mut self) -> Result<Ipv4Addr, String> {
        let (first, last) = (self.range.first(), self.range.last());
        let start = self
            .last
            .map(u32::from)
            .filter(|&a| a >= first && a < last)
            .map_or(first, |a| a + 1);
        let candidates = (start..=last).chain(first..start);
        for candidate in candidates {
            let address = Ipv4Addr::from(candidate);
            if self.usable(address) {
                self.used.insert(address);
                self.last = Some(address);
                return Ok(address);
            }
        }
        Err(format!(
            "no available addresses on network subnet {}",
            self.subnet
        ))
    }

    /// Gives `address` back.
    pub fn release(&mut self, address: Ipv4Addr) {
        self.used.remove(&address);
    }

    #[must_use]
    pub fn in_use(&self) -> usize {
        self.used.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(text: &str) -> Ipv4Net {
        text.parse().expect("subnet")
    }

    #[test]
    fn parses_and_formats_subnets() {
        assert_eq!(net("172.18.0.0/16").to_string(), "172.18.0.0/16");
        assert!("172.18.0.1/16".parse::<Ipv4Net>().is_err(), "host bits");
        assert!("172.18.0.0".parse::<Ipv4Net>().is_err());
        assert!("172.18.0.0/33".parse::<Ipv4Net>().is_err());
        assert!("fd00::/64".parse::<Ipv4Net>().is_err());
        assert_eq!(
            parse_cidr("10.0.0.5/24"),
            Ok((Ipv4Addr::new(10, 0, 0, 5), 24))
        );
        assert_eq!(net("10.0.0.0/24").broadcast(), Ipv4Addr::new(10, 0, 0, 255));
        assert!(net("10.0.0.0/8").covers(net("10.1.0.0/16")));
        assert!(!net("10.1.0.0/16").covers(net("10.0.0.0/8")));
        assert!(net("10.1.0.0/16").overlaps(net("10.0.0.0/8")));
        assert!(!net("10.1.0.0/16").overlaps(net("10.2.0.0/16")));
    }

    #[test]
    fn default_pools_like_docker() {
        let pools: Vec<String> = default_pools().map(|p| p.to_string()).collect();
        assert_eq!(pools[0], "172.17.0.0/16");
        assert_eq!(pools[14], "172.31.0.0/16");
        assert_eq!(pools[15], "192.168.0.0/20");
        assert_eq!(pools[16], "192.168.16.0/20");
        assert_eq!(pools.last().map(String::as_str), Some("192.168.240.0/20"));
        assert_eq!(pools.len(), 31);
    }

    #[test]
    fn next_subnet_skips_taken_ones() {
        assert_eq!(
            next_subnet(&[DEFAULT_BRIDGE_SUBNET]),
            Some(net("172.18.0.0/16"))
        );
        let mut taken: Vec<Ipv4Net> = (17..=31)
            .map(|b| Ipv4Net::new(Ipv4Addr::new(172, b, 0, 0), 16).expect("net"))
            .collect();
        taken.push(net("192.168.0.0/24"));
        // The VZ NAT subnet blocks the /20 it lies in.
        taken.push(net("192.168.64.0/24"));
        assert_eq!(next_subnet(&taken), Some(net("192.168.16.0/20")));
        let all: Vec<Ipv4Net> = default_pools().collect();
        assert_eq!(next_subnet(&all), None);
    }

    #[test]
    fn allocates_serially_and_wraps() {
        let subnet = net("10.0.0.0/29");
        let mut pool = Pool::new(subnet, subnet.first_host(), None, []).expect("pool");
        let a = |last| Ipv4Addr::new(10, 0, 0, last);
        // .0 network, .1 gateway, .7 broadcast.
        assert_eq!(pool.allocate(), Ok(a(2)));
        assert_eq!(pool.allocate(), Ok(a(3)));
        pool.release(a(2));
        // Not reused at once.
        assert_eq!(pool.allocate(), Ok(a(4)));
        assert_eq!(pool.allocate(), Ok(a(5)));
        assert_eq!(pool.allocate(), Ok(a(6)));
        // Wraps around to the released one.
        assert_eq!(pool.allocate(), Ok(a(2)));
        assert!(pool.allocate().is_err(), "full");
        assert_eq!(pool.in_use(), 5);
    }

    #[test]
    fn explicit_addresses_ranges_and_aux() {
        let subnet = net("10.0.0.0/24");
        let a = |last| Ipv4Addr::new(10, 0, 0, last);
        let mut pool =
            Pool::new(subnet, a(254), Some(net("10.0.0.128/25")), [a(130)]).expect("pool");
        assert_eq!(pool.allocate(), Ok(a(128)));
        assert_eq!(pool.allocate(), Ok(a(129)));
        assert_eq!(pool.allocate(), Ok(a(131)), "aux skipped");
        assert_eq!(
            pool.take(a(10)),
            Ok(()),
            "outside the range but inside the subnet"
        );
        assert!(pool.take(a(10)).is_err(), "taken");
        assert!(pool.take(a(254)).is_err(), "gateway");
        assert!(pool.take(Ipv4Addr::new(10, 0, 1, 1)).is_err(), "outside");
        assert!(
            Pool::new(subnet, a(0), None, []).is_err(),
            "network address"
        );
        assert!(Pool::new(subnet, Ipv4Addr::new(10, 0, 1, 1), None, []).is_err());
        assert!(Pool::new(subnet, a(1), Some(net("10.0.1.0/25")), []).is_err());
    }
}
