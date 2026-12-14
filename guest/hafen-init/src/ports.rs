//! Published ports (`docker run -p`/`-P`): the guest's table of port mappings (pure logic).
//!
//! A mapping forwards TCP or UDP traffic that arrives on one of the guest's own addresses at the
//! published port to a target address and port (a container), with nftables DNAT in the kernel
//! (see [`crate::nftables`]). There is no user-space proxy (PLAN.md chapter 9).
//!
//! [`PortForwarding`] keeps the desired state and pushes the complete set of mappings to a
//! [`Firewall`] after every change. A change is all-or-nothing: when validation or the firewall
//! fails, the state stays as it was.

use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;
use std::ops::RangeInclusive;

/// Ports handed out for mappings that ask for any free port (`-P`). The Linux default of
/// `net.ipv4.ip_local_port_range`, which Docker uses for the same purpose.
pub const EPHEMERAL_PORTS: RangeInclusive<u16> = 32768..=60999;

/// Upper bound for the number of mappings, so a misbehaving host cannot make PID 1 grow without
/// limit. Docker port ranges stay far below it.
pub const MAX_MAPPINGS: usize = 4096;

/// Longest accepted owner label in bytes.
pub const MAX_OWNER_LEN: usize = 128;

/// Transport protocol of a mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Protocol {
    /// TCP.
    Tcp,
    /// UDP.
    Udp,
}

impl Protocol {
    /// IANA protocol number, as in the IP header.
    #[must_use]
    pub fn number(self) -> u8 {
        match self {
            Self::Tcp => 6,
            Self::Udp => 17,
        }
    }

    /// Name in nftables syntax.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

/// Address family of a mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Family {
    /// IPv4.
    Ipv4,
    /// IPv6.
    Ipv6,
}

impl Family {
    /// Family of `address`.
    #[must_use]
    pub fn of(address: IpAddr) -> Self {
        match address {
            IpAddr::V4(_) => Self::Ipv4,
            IpAddr::V6(_) => Self::Ipv6,
        }
    }
}

/// Identifies a mapping: at most one mapping per protocol, family and published port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key {
    /// Transport protocol.
    pub protocol: Protocol,
    /// Address family.
    pub family: Family,
    /// Published port.
    pub port: u16,
}

/// A mapping as requested by the host, before a port is allocated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Transport protocol.
    pub protocol: Protocol,
    /// Published port; `None` asks for any free port from [`EPHEMERAL_PORTS`].
    pub published_port: Option<u16>,
    /// Address the traffic goes to.
    pub target_address: IpAddr,
    /// Port the traffic goes to.
    pub target_port: u16,
    /// Label chosen by the host (e.g. a container ID); may be empty.
    pub owner: String,
}

/// One published port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    /// Transport protocol.
    pub protocol: Protocol,
    /// Destination port on the guest's own addresses.
    pub published_port: u16,
    /// Address the traffic goes to; its family is the mapping's family.
    pub target_address: IpAddr,
    /// Port the traffic goes to.
    pub target_port: u16,
    /// Label chosen by the host; may be empty.
    pub owner: String,
}

impl Mapping {
    /// Address family, taken from the target address.
    #[must_use]
    pub fn family(&self) -> Family {
        Family::of(self.target_address)
    }

    /// The key that identifies this mapping.
    #[must_use]
    pub fn key(&self) -> Key {
        Key {
            protocol: self.protocol,
            family: self.family(),
            port: self.published_port,
        }
    }
}

/// Selects mappings to remove.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selector {
    /// Transport protocol.
    pub protocol: Protocol,
    /// Address family; `None` matches both.
    pub family: Option<Family>,
    /// Published port.
    pub port: u16,
}

impl Selector {
    fn matches(self, key: Key) -> bool {
        key.protocol == self.protocol
            && key.port == self.port
            && self.family.is_none_or(|family| family == key.family)
    }
}

/// Why a change was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PortError {
    /// The request itself is malformed.
    #[error("invalid port mapping: {0}")]
    Invalid(String),
    /// The request collides with the existing mappings.
    #[error("port mapping conflict: {0}")]
    Conflict(String),
    /// The firewall could not apply the new state; nothing changed.
    #[error("cannot apply port mappings: {0}")]
    Firewall(String),
}

/// Applies the complete set of mappings to the kernel.
pub trait Firewall {
    /// Replaces whatever was applied before with `mappings`, atomically: on error, the previous
    /// state must still be in effect.
    ///
    /// # Errors
    ///
    /// A description of what failed.
    fn apply(&mut self, mappings: &[Mapping]) -> Result<(), String>;
}

/// The guest's published ports and the firewall that enforces them.
#[derive(Debug)]
pub struct PortForwarding<F> {
    mappings: BTreeMap<Key, Mapping>,
    firewall: F,
}

impl<F: Firewall> PortForwarding<F> {
    /// No mappings yet. Nothing is applied until the first change.
    pub fn new(firewall: F) -> Self {
        Self {
            mappings: BTreeMap::new(),
            firewall,
        }
    }

    /// The firewall, e.g. to inspect a fake one in tests.
    pub fn firewall(&self) -> &F {
        &self.firewall
    }

    /// Every mapping, ordered by key.
    #[must_use]
    pub fn list(&self) -> Vec<Mapping> {
        self.mappings.values().cloned().collect()
    }

    /// Adds `requests` (all or nothing) and returns the resulting mappings in request order.
    ///
    /// A request that matches an existing mapping exactly (same key, target and owner) succeeds
    /// without a change, so retries are safe. Free ports are allocated in ascending order.
    ///
    /// # Errors
    ///
    /// [`PortError::Invalid`] for a malformed request, [`PortError::Conflict`] when a port is
    /// taken or none is free, [`PortError::Firewall`] when the kernel refused the new state.
    pub fn add(&mut self, requests: Vec<Request>) -> Result<Vec<Mapping>, PortError> {
        let mut next = self.mappings.clone();
        let mut added = Vec::with_capacity(requests.len());
        let mut cursors: BTreeMap<(Protocol, Family), u16> = BTreeMap::new();
        for request in requests {
            validate(&request)?;
            let family = Family::of(request.target_address);
            let port = match request.published_port {
                Some(port) => port,
                None => allocate(&next, &mut cursors, request.protocol, family)?,
            };
            let mapping = Mapping {
                protocol: request.protocol,
                published_port: port,
                target_address: request.target_address,
                target_port: request.target_port,
                owner: request.owner,
            };
            let key = mapping.key();
            match next.get(&key) {
                // Unchanged and already applied (or requested twice): nothing to do.
                Some(existing) if *existing == mapping => {}
                Some(existing) => {
                    return Err(PortError::Conflict(format!(
                        "{} port {port} is already published to {}",
                        key.protocol.name(),
                        target(existing),
                    )));
                }
                None => {
                    next.insert(key, mapping.clone());
                }
            }
            added.push(mapping);
        }
        if next.len() > MAX_MAPPINGS {
            return Err(PortError::Invalid(format!(
                "more than {MAX_MAPPINGS} port mappings"
            )));
        }
        self.commit(next)?;
        Ok(added)
    }

    /// Removes every mapping that matches one of `selectors` or belongs to `owner` (if not
    /// empty) and returns the removed mappings. Matching nothing is not an error.
    ///
    /// # Errors
    ///
    /// [`PortError::Firewall`] when the kernel refused the new state.
    pub fn remove(
        &mut self,
        selectors: &[Selector],
        owner: &str,
    ) -> Result<Vec<Mapping>, PortError> {
        let (removed, kept): (BTreeMap<_, _>, BTreeMap<_, _>) = self
            .mappings
            .clone()
            .into_iter()
            .partition(|(key, mapping)| {
                (!owner.is_empty() && mapping.owner == owner)
                    || selectors.iter().any(|selector| selector.matches(*key))
            });
        if !removed.is_empty() {
            self.commit(kept)?;
        }
        Ok(removed.into_values().collect())
    }

    fn commit(&mut self, next: BTreeMap<Key, Mapping>) -> Result<(), PortError> {
        if next == self.mappings {
            return Ok(());
        }
        let mappings: Vec<Mapping> = next.values().cloned().collect();
        self.firewall
            .apply(&mappings)
            .map_err(PortError::Firewall)?;
        self.mappings = next;
        Ok(())
    }
}

fn validate(request: &Request) -> Result<(), PortError> {
    let address = request.target_address;
    if address.is_unspecified() || address.is_loopback() || address.is_multicast() {
        return Err(PortError::Invalid(format!(
            "target address {address} is not a unicast address of another host"
        )));
    }
    if request.target_port == 0 {
        return Err(PortError::Invalid("target port 0".to_owned()));
    }
    if request.published_port == Some(0) {
        return Err(PortError::Invalid(
            "published port 0 (use None to allocate one)".to_owned(),
        ));
    }
    if request.owner.len() > MAX_OWNER_LEN {
        return Err(PortError::Invalid(format!(
            "owner longer than {MAX_OWNER_LEN} bytes"
        )));
    }
    Ok(())
}

/// Allocates a free port for a mapping without a published port.
///
/// `cursors` holds, per protocol and family, where the previous search of this request stopped:
/// all ports below it are taken, so allocating many ports stays linear.
fn allocate(
    mappings: &BTreeMap<Key, Mapping>,
    cursors: &mut BTreeMap<(Protocol, Family), u16>,
    protocol: Protocol,
    family: Family,
) -> Result<u16, PortError> {
    let cursor = cursors
        .entry((protocol, family))
        .or_insert(*EPHEMERAL_PORTS.start());
    let port = free_port(mappings, protocol, family, *cursor).ok_or_else(|| {
        PortError::Conflict(format!(
            "no free {} port left in {}-{}",
            protocol.name(),
            EPHEMERAL_PORTS.start(),
            EPHEMERAL_PORTS.end()
        ))
    })?;
    *cursor = port;
    Ok(port)
}

/// Lowest port in [`EPHEMERAL_PORTS`], starting at `from`, that no mapping of this protocol and
/// family uses.
fn free_port(
    mappings: &BTreeMap<Key, Mapping>,
    protocol: Protocol,
    family: Family,
    from: u16,
) -> Option<u16> {
    (from.max(*EPHEMERAL_PORTS.start())..=*EPHEMERAL_PORTS.end()).find(|&port| {
        !mappings.contains_key(&Key {
            protocol,
            family,
            port,
        })
    })
}

/// `address:port`, with brackets around IPv6 addresses.
fn target(mapping: &Mapping) -> impl fmt::Display {
    std::net::SocketAddr::new(mapping.target_address, mapping.target_port)
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    /// Records every applied state; fails while `fail` is set.
    #[derive(Debug, Default)]
    struct FakeFirewall {
        applied: Vec<Vec<Mapping>>,
        fail: bool,
    }

    impl Firewall for FakeFirewall {
        fn apply(&mut self, mappings: &[Mapping]) -> Result<(), String> {
            if self.fail {
                return Err("kernel says no".to_owned());
            }
            self.applied.push(mappings.to_vec());
            Ok(())
        }
    }

    fn tcp(published: Option<u16>, target: &str, port: u16) -> Request {
        Request {
            protocol: Protocol::Tcp,
            published_port: published,
            target_address: target.parse().expect("address"),
            target_port: port,
            owner: "c1".to_owned(),
        }
    }

    fn udp(published: Option<u16>, target: &str, port: u16) -> Request {
        Request {
            protocol: Protocol::Udp,
            ..tcp(published, target, port)
        }
    }

    fn forwarding() -> PortForwarding<FakeFirewall> {
        PortForwarding::new(FakeFirewall::default())
    }

    fn ports(mappings: &[Mapping]) -> Vec<u16> {
        mappings.iter().map(|m| m.published_port).collect()
    }

    #[test]
    fn adds_and_applies_tcp_and_udp() {
        let mut forwarding = forwarding();
        let added = forwarding
            .add(vec![
                tcp(Some(8080), "10.88.0.2", 80),
                udp(Some(8080), "10.88.0.2", 53),
            ])
            .expect("add");
        assert_eq!(ports(&added), [8080, 8080]);
        assert_eq!(forwarding.list(), added);
        assert_eq!(forwarding.firewall().applied, [added]);
    }

    #[test]
    fn same_port_in_both_families_is_two_mappings() {
        let mut forwarding = forwarding();
        forwarding
            .add(vec![
                tcp(Some(80), "10.88.0.2", 80),
                tcp(Some(80), "fd00:88::2", 80),
            ])
            .expect("add");
        let families: Vec<Family> = forwarding.list().iter().map(Mapping::family).collect();
        assert_eq!(families, [Family::Ipv4, Family::Ipv6]);
    }

    #[test]
    fn allocates_free_ports_for_publish_all() {
        let mut forwarding = forwarding();
        forwarding
            .add(vec![tcp(Some(32768), "10.88.0.2", 22)])
            .expect("add");
        let added = forwarding
            .add(vec![
                tcp(None, "10.88.0.3", 80),
                tcp(None, "10.88.0.3", 443),
                udp(None, "10.88.0.3", 53),
            ])
            .expect("add");
        assert_eq!(ports(&added), [32769, 32770, 32768]);
    }

    #[test]
    fn allocates_many_ports_in_one_request() {
        let mut forwarding = forwarding();
        forwarding
            .add(vec![tcp(Some(32770), "10.88.0.2", 22)])
            .expect("add");
        let requests = (0..2000).map(|_| tcp(None, "10.88.0.3", 80)).collect();
        let added = forwarding.add(requests).expect("add");
        let expected: Vec<u16> = (32768..=32769).chain(32771..=34768).collect();
        assert_eq!(ports(&added), expected);
    }

    #[test]
    fn reports_exhausted_ephemeral_range_as_conflict() {
        let mut forwarding = forwarding();
        let requests = EPHEMERAL_PORTS
            .take(MAX_MAPPINGS)
            .map(|port| tcp(Some(port), "10.88.0.2", 80))
            .collect();
        forwarding.add(requests).expect("fill");
        // The range is larger than MAX_MAPPINGS, so the limit hits first.
        assert!(matches!(
            forwarding.add(vec![tcp(None, "10.88.0.3", 80)]),
            Err(PortError::Invalid(_))
        ));
        let full: BTreeMap<Key, Mapping> = EPHEMERAL_PORTS
            .map(|port| {
                let m = Mapping {
                    protocol: Protocol::Tcp,
                    published_port: port,
                    target_address: Ipv4Addr::new(10, 88, 0, 2).into(),
                    target_port: 80,
                    owner: String::new(),
                };
                (m.key(), m)
            })
            .collect();
        assert_eq!(free_port(&full, Protocol::Tcp, Family::Ipv4, 0), None);
        assert_eq!(
            free_port(&full, Protocol::Udp, Family::Ipv4, 0),
            Some(32768)
        );
    }

    #[test]
    fn identical_add_is_idempotent() {
        let mut forwarding = forwarding();
        forwarding
            .add(vec![tcp(Some(8080), "10.88.0.2", 80)])
            .expect("add");
        let again = forwarding
            .add(vec![tcp(Some(8080), "10.88.0.2", 80)])
            .expect("retry");
        assert_eq!(ports(&again), [8080]);
        assert_eq!(
            forwarding.firewall().applied.len(),
            1,
            "nothing to re-apply"
        );
    }

    #[test]
    fn taken_port_is_a_conflict_and_changes_nothing() {
        let mut forwarding = forwarding();
        forwarding
            .add(vec![tcp(Some(8080), "10.88.0.2", 80)])
            .expect("add");
        let error = forwarding
            .add(vec![
                tcp(Some(9090), "10.88.0.3", 80),
                tcp(Some(8080), "10.88.0.3", 80),
            ])
            .expect_err("conflict");
        assert_eq!(
            error,
            PortError::Conflict("tcp port 8080 is already published to 10.88.0.2:80".into())
        );
        assert_eq!(ports(&forwarding.list()), [8080], "all or nothing");
        assert_eq!(forwarding.firewall().applied.len(), 1);
    }

    #[test]
    fn duplicate_within_one_request_is_a_conflict() {
        let mut forwarding = forwarding();
        assert!(matches!(
            forwarding.add(vec![
                tcp(Some(8080), "10.88.0.2", 80),
                tcp(Some(8080), "10.88.0.2", 81),
            ]),
            Err(PortError::Conflict(_))
        ));
        assert_eq!(forwarding.list().len(), 0);
    }

    #[test]
    fn rejects_invalid_requests() {
        let mut forwarding = forwarding();
        for request in [
            tcp(Some(80), "127.0.0.1", 80),
            tcp(Some(80), "::1", 80),
            tcp(Some(80), "0.0.0.0", 80),
            tcp(Some(80), "224.0.0.1", 80),
            tcp(Some(80), "10.88.0.2", 0),
            tcp(Some(0), "10.88.0.2", 80),
            Request {
                owner: "x".repeat(MAX_OWNER_LEN + 1),
                ..tcp(Some(80), "10.88.0.2", 80)
            },
        ] {
            assert!(
                matches!(
                    forwarding.add(vec![request.clone()]),
                    Err(PortError::Invalid(_))
                ),
                "{request:?}"
            );
        }
        assert_eq!(forwarding.firewall().applied.len(), 0);
    }

    #[test]
    fn firewall_failure_keeps_the_previous_state() {
        let mut forwarding = forwarding();
        forwarding
            .add(vec![tcp(Some(8080), "10.88.0.2", 80)])
            .expect("add");
        forwarding.firewall.fail = true;
        assert!(matches!(
            forwarding.add(vec![tcp(Some(9090), "10.88.0.2", 90)]),
            Err(PortError::Firewall(_))
        ));
        assert!(matches!(
            forwarding.remove(&[], "c1"),
            Err(PortError::Firewall(_))
        ));
        assert_eq!(ports(&forwarding.list()), [8080]);
    }

    #[test]
    fn removes_by_key_and_by_owner() {
        let mut forwarding = forwarding();
        forwarding
            .add(vec![
                tcp(Some(80), "10.88.0.2", 80),
                tcp(Some(80), "fd00:88::2", 80),
                udp(Some(80), "10.88.0.2", 80),
                Request {
                    owner: "c2".to_owned(),
                    ..tcp(Some(443), "10.88.0.3", 443)
                },
                Request {
                    owner: "c2".to_owned(),
                    ..tcp(Some(8443), "10.88.0.3", 8443)
                },
            ])
            .expect("add");

        let removed = forwarding
            .remove(
                &[Selector {
                    protocol: Protocol::Tcp,
                    family: None,
                    port: 80,
                }],
                "",
            )
            .expect("remove");
        let families: Vec<Family> = removed.iter().map(Mapping::family).collect();
        assert_eq!(families, [Family::Ipv4, Family::Ipv6]);

        let removed = forwarding.remove(&[], "c2").expect("remove");
        assert_eq!(ports(&removed), [443, 8443]);

        let left = forwarding.list();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].protocol, Protocol::Udp);
    }

    #[test]
    fn selector_with_family_matches_only_that_family() {
        let mut forwarding = forwarding();
        forwarding
            .add(vec![
                tcp(Some(80), "10.88.0.2", 80),
                tcp(Some(80), "fd00:88::2", 80),
            ])
            .expect("add");
        let removed = forwarding
            .remove(
                &[Selector {
                    protocol: Protocol::Tcp,
                    family: Some(Family::Ipv6),
                    port: 80,
                }],
                "",
            )
            .expect("remove");
        assert_eq!(
            removed[0].target_address,
            IpAddr::from(Ipv6Addr::new(0xfd00, 0x88, 0, 0, 0, 0, 0, 2))
        );
        assert_eq!(forwarding.list()[0].family(), Family::Ipv4);
    }

    #[test]
    fn removing_nothing_applies_nothing() {
        let mut forwarding = forwarding();
        let removed = forwarding
            .remove(
                &[Selector {
                    protocol: Protocol::Udp,
                    family: None,
                    port: 53,
                }],
                "nobody",
            )
            .expect("remove");
        assert_eq!(removed.len(), 0);
        assert_eq!(forwarding.firewall().applied.len(), 0);
    }

    #[test]
    fn removing_the_last_mapping_applies_an_empty_set() {
        let mut forwarding = forwarding();
        forwarding
            .add(vec![tcp(Some(80), "10.88.0.2", 80)])
            .expect("add");
        forwarding.remove(&[], "c1").expect("remove");
        assert_eq!(forwarding.firewall().applied.last(), Some(&Vec::new()));
    }
}
