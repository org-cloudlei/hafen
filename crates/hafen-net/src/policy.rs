//! Which host routes the helper may add.
//!
//! The helper runs as root and its client is only as trustworthy as the code signature the XPC
//! connection checks, so every request is checked against the host's own state before a route is
//! touched:
//!
//! - The **gateway** must be a guest on a VM NAT network: a private address on an interface
//!   named `bridge*` (the bridge Virtualization.framework's NAT creates, `bridge100` and up), and
//!   neither that interface's own address nor its network or broadcast address. Routes through
//!   the Mac's LAN, a VPN tunnel or loopback are impossible.
//! - Every **destination** must be private (RFC 1918), between [`MIN_PREFIX`] and [`MAX_PREFIX`]
//!   long, and must not overlap a network of any interface (the LAN, the VM network itself) or
//!   any route the helper does not own (VPN routes, other VM tools, static routes). A conflict
//!   rejects that destination only; the reply names it and why.
//! - A client owns at most [`MAX_ROUTES`] routes, all through one gateway.
//!
//! The default route never conflicts: a container network is meant to be more specific than it.
//! Host routes the kernel clones from other routes (`RTF_WASCLONED`) are caches, not configuration,
//! and are ignored too.

use std::collections::BTreeSet;
use std::fmt;
use std::net::Ipv4Addr;

use crate::prefix::Ipv4Prefix;

/// Most routes one client may own.
pub const MAX_ROUTES: usize = 64;

/// Shortest destination prefix (`10.0.0.0/8` at most).
pub const MIN_PREFIX: u8 = 8;

/// Longest destination prefix.
pub const MAX_PREFIX: u8 = 30;

/// Name prefix of the interfaces a gateway may be on: the bridges of vmnet's shared (NAT) mode,
/// which `VZNATNetworkDeviceAttachment` uses.
pub const VM_BRIDGE_PREFIX: &str = "bridge";

/// An IPv4 address of a host interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub address: Ipv4Addr,
    pub prefix: u8,
}

impl Interface {
    /// The interface's network.
    #[must_use]
    pub fn network(&self) -> Ipv4Prefix {
        Ipv4Prefix::containing(self.address, self.prefix)
    }

    fn is_vm_bridge(&self) -> bool {
        self.name
            .strip_prefix(VM_BRIDGE_PREFIX)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }
}

/// One IPv4 route of the host's routing table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub destination: Ipv4Prefix,
    /// The next hop, `None` for a route on a link (an interface's own network).
    pub gateway: Option<Ipv4Addr>,
    /// The interface the route goes out of, if known.
    pub interface: Option<String>,
    /// Carries the helper's marker flags.
    pub marked: bool,
    /// Cloned by the kernel from another route (`RTF_WASCLONED`).
    pub cloned: bool,
}

/// What the helper sees of the host's network.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostNetwork {
    pub interfaces: Vec<Interface>,
    pub routes: Vec<Route>,
}

/// Why the gateway of a request is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GatewayError {
    #[error("gateway {0} is not on a VM network (no `bridge*` interface has it in its network)")]
    NotOnVmNetwork(Ipv4Addr),
    #[error("gateway {0} is the host's own, network or broadcast address of {1}")]
    Reserved(Ipv4Addr, String),
}

/// Checks `gateway` and returns the VM bridge it is on.
///
/// # Errors
///
/// If the gateway is not a guest address on a VM NAT bridge.
pub fn check_gateway(host: &HostNetwork, gateway: Ipv4Addr) -> Result<&Interface, GatewayError> {
    let bridge = host
        .interfaces
        .iter()
        .filter(|i| i.is_vm_bridge() && i.prefix <= MAX_PREFIX && i.network().is_private())
        .find(|i| i.network().contains(gateway))
        .ok_or(GatewayError::NotOnVmNetwork(gateway))?;
    let network = bridge.network();
    if gateway == bridge.address || gateway == network.address() || gateway == network.last() {
        return Err(GatewayError::Reserved(gateway, bridge.name.clone()));
    }
    Ok(bridge)
}

/// Why one destination is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    NotPrivate,
    PrefixLength,
    /// Overlaps an earlier destination of the same request.
    Duplicate(Ipv4Prefix),
    /// Overlaps the network of an interface.
    Interface(String, Ipv4Prefix),
    /// Overlaps a route the helper does not own (or another client owns).
    Route(Ipv4Prefix, String),
    /// More than [`MAX_ROUTES`] destinations.
    TooMany,
    /// The kernel refused the change.
    Kernel(String),
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPrivate => f.write_str("not a private (RFC 1918) network"),
            Self::PrefixLength => {
                write!(f, "prefix length outside /{MIN_PREFIX}–/{MAX_PREFIX}")
            }
            Self::Duplicate(other) => write!(f, "overlaps {other} of the same request"),
            Self::Interface(name, network) => {
                write!(f, "overlaps the network {network} of interface {name}")
            }
            Self::Route(destination, via) => write!(f, "overlaps the route {destination} {via}"),
            Self::TooMany => write!(f, "more than {MAX_ROUTES} routes"),
            Self::Kernel(error) => write!(f, "the kernel refused it: {error}"),
        }
    }
}

/// The changes that make a client's routes the requested ones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// Routes to delete (through the client's previous gateway).
    pub remove: Vec<Ipv4Prefix>,
    /// Routes to add (through the requested gateway).
    pub add: Vec<Ipv4Prefix>,
    /// Routes the client owns and keeps.
    pub keep: Vec<Ipv4Prefix>,
    pub rejected: Vec<(Ipv4Prefix, Rejection)>,
}

/// What one client owns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Owned {
    pub gateway: Option<Ipv4Addr>,
    pub routes: BTreeSet<Ipv4Prefix>,
}

fn describe(route: &Route) -> String {
    match (&route.gateway, &route.interface) {
        (Some(gateway), Some(interface)) => format!("via {gateway} on {interface}"),
        (Some(gateway), None) => format!("via {gateway}"),
        (None, Some(interface)) => format!("on {interface}"),
        (None, None) => "of the host".to_owned(),
    }
}

/// Plans how to turn `owned` (this client's routes) into routes to `desired` through `gateway`.
///
/// `others` are the routes other clients of the helper own: they conflict like foreign routes.
/// The gateway must already have passed [`check_gateway`].
#[must_use]
pub fn plan(
    host: &HostNetwork,
    owned: &Owned,
    others: &BTreeSet<Ipv4Prefix>,
    gateway: Ipv4Addr,
    desired: &[Ipv4Prefix],
) -> Plan {
    let mut accepted: Vec<Ipv4Prefix> = Vec::new();
    let mut rejected = Vec::new();
    let mut seen = BTreeSet::new();
    for &destination in desired {
        if !seen.insert(destination) {
            continue;
        }
        let rejection = if accepted.len() >= MAX_ROUTES {
            Some(Rejection::TooMany)
        } else if !destination.is_private() {
            Some(Rejection::NotPrivate)
        } else if !(MIN_PREFIX..=MAX_PREFIX).contains(&destination.prefix_len()) {
            Some(Rejection::PrefixLength)
        } else if let Some(other) = accepted.iter().find(|a| a.overlaps(destination)) {
            Some(Rejection::Duplicate(*other))
        } else if let Some(interface) = host
            .interfaces
            .iter()
            .find(|i| i.network().overlaps(destination))
        {
            Some(Rejection::Interface(
                interface.name.clone(),
                interface.network(),
            ))
        } else if let Some(other) = others.iter().find(|o| o.overlaps(destination)) {
            Some(Rejection::Route(
                *other,
                "of another helper client".to_owned(),
            ))
        } else {
            host.routes
                .iter()
                .filter(|r| !r.destination.is_default() && !r.cloned)
                .filter(|r| !(r.marked && owned.routes.contains(&r.destination)))
                .find(|r| r.destination.overlaps(destination))
                .map(|r| Rejection::Route(r.destination, describe(r)))
        };
        match rejection {
            Some(rejection) => rejected.push((destination, rejection)),
            None => accepted.push(destination),
        }
    }

    let same_gateway = owned.gateway == Some(gateway);
    let accepted_set: BTreeSet<_> = accepted.iter().copied().collect();
    let mut plan = Plan {
        rejected,
        ..Plan::default()
    };
    for &route in &owned.routes {
        if same_gateway && accepted_set.contains(&route) {
            plan.keep.push(route);
        } else {
            plan.remove.push(route);
        }
    }
    plan.add = accepted
        .into_iter()
        .filter(|d| !(same_gateway && owned.routes.contains(d)))
        .collect();
    plan
}

/// Routes with the helper's marker left behind by an earlier helper process (a crash, a reboot
/// does not keep routes): on a VM bridge, private, through a gateway. The helper removes them
/// when it starts, before it serves anyone.
#[must_use]
pub fn stale(host: &HostNetwork) -> Vec<(Ipv4Prefix, Ipv4Addr)> {
    host.routes
        .iter()
        .filter(|r| r.marked && !r.cloned && r.destination.is_private())
        .filter(|r| {
            r.interface
                .as_deref()
                .and_then(|name| name.strip_prefix(VM_BRIDGE_PREFIX))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .filter_map(|r| r.gateway.map(|gateway| (r.destination, gateway)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(text: &str) -> Ipv4Prefix {
        text.parse().expect("prefix")
    }

    fn ip(text: &str) -> Ipv4Addr {
        text.parse().expect("address")
    }

    fn interface(name: &str, address: &str, prefix: u8) -> Interface {
        Interface {
            name: name.to_owned(),
            address: ip(address),
            prefix,
        }
    }

    fn route(destination: &str, gateway: Option<&str>, interface: &str) -> Route {
        Route {
            destination: p(destination),
            gateway: gateway.map(ip),
            interface: Some(interface.to_owned()),
            marked: false,
            cloned: false,
        }
    }

    /// A Mac on a home LAN with a VZ NAT network and a VPN route for 10.20.0.0/16.
    fn host() -> HostNetwork {
        HostNetwork {
            interfaces: vec![
                interface("lo0", "127.0.0.1", 8),
                interface("en0", "192.168.1.23", 24),
                interface("bridge100", "192.168.64.1", 24),
                interface("utun4", "10.20.0.5", 32),
            ],
            routes: vec![
                route("0.0.0.0/0", Some("192.168.1.1"), "en0"),
                route("127.0.0.0/8", Some("127.0.0.1"), "lo0"),
                route("192.168.1.0/24", None, "en0"),
                route("192.168.64.0/24", None, "bridge100"),
                route("10.20.0.0/16", Some("10.20.0.5"), "utun4"),
                Route {
                    cloned: true,
                    ..route("172.20.5.9/32", Some("192.168.1.1"), "en0")
                },
            ],
        }
    }

    #[test]
    fn gateway_must_be_a_guest_on_a_vm_bridge() {
        let host = host();
        assert_eq!(
            check_gateway(&host, ip("192.168.64.5")).map(|i| i.name.as_str()),
            Ok("bridge100")
        );
        for gateway in ["192.168.1.1", "127.0.0.1", "10.20.0.5", "8.8.8.8"] {
            assert_eq!(
                check_gateway(&host, ip(gateway)),
                Err(GatewayError::NotOnVmNetwork(ip(gateway)))
            );
        }
        for reserved in ["192.168.64.1", "192.168.64.0", "192.168.64.255"] {
            assert!(matches!(
                check_gateway(&host, ip(reserved)),
                Err(GatewayError::Reserved(..))
            ));
        }
    }

    #[test]
    fn a_bridge_needs_a_number_and_a_private_network() {
        let mut host = host();
        host.interfaces = vec![
            interface("bridge", "192.168.70.1", 24),
            interface("bridgeX", "192.168.71.1", 24),
            interface("bridge101", "100.64.0.1", 24),
        ];
        for gateway in ["192.168.70.5", "192.168.71.5", "100.64.0.5"] {
            assert!(check_gateway(&host, ip(gateway)).is_err(), "{gateway}");
        }
    }

    #[test]
    fn plans_routes_for_container_networks() {
        let plan = plan(
            &host(),
            &Owned::default(),
            &BTreeSet::new(),
            ip("192.168.64.5"),
            &[p("172.17.0.0/16"), p("172.18.0.0/16")],
        );
        assert_eq!(plan.add, [p("172.17.0.0/16"), p("172.18.0.0/16")]);
        assert_eq!(
            (plan.remove.len(), plan.keep.len(), plan.rejected.len()),
            (0, 0, 0)
        );
    }

    #[test]
    fn refuses_conflicts_one_destination_at_a_time() {
        let plan = plan(
            &host(),
            &Owned::default(),
            &BTreeSet::from([p("172.30.0.0/16")]),
            ip("192.168.64.5"),
            &[
                p("172.17.0.0/16"),
                p("8.8.8.0/24"),
                p("192.168.0.0/20"),
                p("192.168.64.0/20"),
                p("10.20.0.0/24"),
                p("10.0.0.0/8"),
                p("172.17.1.0/24"),
                p("172.30.0.0/24"),
                p("172.20.0.0/16"),
                p("172.21.0.0/31"),
                p("172.0.0.0/7"),
            ],
        );
        assert_eq!(plan.add, [p("172.17.0.0/16"), p("172.20.0.0/16")]);
        let reasons: Vec<String> = plan
            .rejected
            .iter()
            .map(|(d, r)| format!("{d}: {r}"))
            .collect();
        assert_eq!(
            reasons,
            [
                "8.8.8.0/24: not a private (RFC 1918) network",
                "192.168.0.0/20: overlaps the network 192.168.1.0/24 of interface en0",
                "192.168.64.0/20: overlaps the network 192.168.64.0/24 of interface bridge100",
                "10.20.0.0/24: overlaps the network 10.20.0.5/32 of interface utun4",
                "10.0.0.0/8: overlaps the network 10.20.0.5/32 of interface utun4",
                "172.17.1.0/24: overlaps 172.17.0.0/16 of the same request",
                "172.30.0.0/24: overlaps the route 172.30.0.0/16 of another helper client",
                "172.21.0.0/31: prefix length outside /8–/30",
                "172.0.0.0/7: not a private (RFC 1918) network",
            ]
        );
    }

    #[test]
    fn refuses_overlap_with_foreign_routes_but_not_the_default_route() {
        let mut host = host();
        host.interfaces.retain(|i| i.name != "utun4");
        let plan = plan(
            &host,
            &Owned::default(),
            &BTreeSet::new(),
            ip("192.168.64.5"),
            &[p("10.0.0.0/8"), p("10.21.0.0/16")],
        );
        // A rejected destination does not block a narrower one that is fine.
        assert_eq!(plan.add, [p("10.21.0.0/16")]);
        assert_eq!(
            plan.rejected
                .iter()
                .map(|(d, r)| format!("{d}: {r}"))
                .collect::<Vec<_>>(),
            ["10.0.0.0/8: overlaps the route 10.20.0.0/16 via 10.20.0.5 on utun4"]
        );
    }

    #[test]
    fn keeps_adds_and_removes_on_resync() {
        let mut host = host();
        let owned = Owned {
            gateway: Some(ip("192.168.64.5")),
            routes: BTreeSet::from([p("172.17.0.0/16"), p("172.18.0.0/16")]),
        };
        for destination in ["172.17.0.0/16", "172.18.0.0/16"] {
            host.routes.push(Route {
                marked: true,
                ..route(destination, Some("192.168.64.5"), "bridge100")
            });
        }
        let plan = plan(
            &host,
            &owned,
            &BTreeSet::new(),
            ip("192.168.64.5"),
            &[p("172.17.0.0/16"), p("172.19.0.0/16")],
        );
        assert_eq!(plan.keep, [p("172.17.0.0/16")]);
        assert_eq!(plan.remove, [p("172.18.0.0/16")]);
        assert_eq!(plan.add, [p("172.19.0.0/16")]);
        assert_eq!(plan.rejected.len(), 0, "{:?}", plan.rejected);
    }

    #[test]
    fn a_new_gateway_moves_every_route() {
        let owned = Owned {
            gateway: Some(ip("192.168.64.5")),
            routes: BTreeSet::from([p("172.17.0.0/16")]),
        };
        let plan = plan(
            &host(),
            &owned,
            &BTreeSet::new(),
            ip("192.168.64.6"),
            &[p("172.17.0.0/16")],
        );
        assert_eq!(plan.remove, [p("172.17.0.0/16")]);
        assert_eq!(plan.add, [p("172.17.0.0/16")]);
        assert_eq!(plan.keep.len(), 0, "{:?}", plan.keep);
    }

    #[test]
    fn a_marked_route_of_someone_else_still_conflicts() {
        let mut host = host();
        host.routes.push(Route {
            marked: true,
            ..route("172.17.0.0/16", Some("192.168.64.9"), "bridge100")
        });
        let plan = plan(
            &host,
            &Owned::default(),
            &BTreeSet::new(),
            ip("192.168.64.5"),
            &[p("172.17.0.0/16")],
        );
        assert_eq!(plan.add.len(), 0, "{:?}", plan.add);
        assert_eq!(plan.rejected.len(), 1);
    }

    #[test]
    fn limits_the_number_of_routes() {
        let desired: Vec<Ipv4Prefix> = (0..=MAX_ROUTES)
            .map(|i| {
                let i = u8::try_from(i).expect("small");
                Ipv4Prefix::new(Ipv4Addr::new(10, 100, i, 0), 24).expect("prefix")
            })
            .collect();
        let plan = plan(
            &host(),
            &Owned::default(),
            &BTreeSet::new(),
            ip("192.168.64.5"),
            &desired,
        );
        assert_eq!(plan.add.len(), MAX_ROUTES);
        assert_eq!(plan.rejected, [(desired[MAX_ROUTES], Rejection::TooMany)]);
    }

    #[test]
    fn finds_stale_routes_only_on_vm_bridges() {
        let mut host = host();
        host.routes.push(Route {
            marked: true,
            ..route("172.17.0.0/16", Some("192.168.64.5"), "bridge100")
        });
        host.routes.push(Route {
            marked: true,
            ..route("172.18.0.0/16", Some("192.168.1.9"), "en0")
        });
        host.routes.push(Route {
            marked: true,
            cloned: true,
            ..route("172.17.0.2/32", Some("192.168.64.5"), "bridge100")
        });
        assert_eq!(stale(&host), [(p("172.17.0.0/16"), ip("192.168.64.5"))]);
    }
}
