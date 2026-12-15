//! The guest's uplink, pure part: what a DHCP lease means for the interface, the default route
//! and the resolver, when to renew it, and how fast to retry.
//!
//! The Linux runtime (`crate::uplink`) runs the DHCP exchange ([`crate::dhcp`]) on its own
//! thread and applies the [`Lease`]. Everything here is tested on the host.

use std::fmt::{self, Display, Write as _};
use std::net::Ipv4Addr;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use crate::dhcp::{MessageType, Reply};

/// Where the resolver configuration goes; the rootfs links `/etc/resolv.conf` here, since `/`
/// is read-only and `/run` is a tmpfs.
pub const RESOLV_CONF: &str = "/run/resolv.conf";

/// The resolver reads at most three `nameserver` lines (`MAXNS`).
const MAX_NAMESERVERS: usize = 3;

/// The netmask when the server sends none: VZ's NAT network is a /24.
const DEFAULT_NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);

/// Lease time that means "forever" (RFC 2131, 3.3).
const INFINITE: u32 = u32::MAX;

/// The uplink interface: the first Ethernet interface (`eth*`), the virtio-net device. `lo` and
/// the `dummy0` that `CONFIG_DUMMY` creates exist, too.
#[must_use]
pub fn uplink_interface<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    names.into_iter().find(|name| name.starts_with("eth"))
}

/// The lease applied last, for `GetInfo` and the embedded DNS server's upstream servers.
static CURRENT: Mutex<Option<Lease>> = Mutex::new(None);

/// Records the lease the uplink applied (`None`: the uplink has none).
pub fn set_current_lease(lease: Option<Lease>) {
    *CURRENT.lock().unwrap_or_else(PoisonError::into_inner) = lease;
}

/// The lease the uplink applied last, if any.
#[must_use]
pub fn current_lease() -> Option<Lease> {
    CURRENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// A lease from an ACK: what the runtime configures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    /// The guest's address.
    pub address: Ipv4Addr,
    /// Its netmask.
    pub netmask: Ipv4Addr,
    /// The default gateway (option 3).
    pub router: Option<Ipv4Addr>,
    /// DNS servers for `/run/resolv.conf` (option 6), at most three.
    pub dns: Vec<Ipv4Addr>,
    /// The server that granted the lease: renewals go there.
    pub server: Ipv4Addr,
    /// When to renew; `None` for an infinite lease.
    pub timing: Option<Timing>,
}

impl Lease {
    /// The lease an ACK grants. `server` is where the request went, for an ACK without a server
    /// identifier. Fails for anything but an ACK.
    ///
    /// # Errors
    ///
    /// The reply is no ACK (a NAK, or an unexpected message type).
    pub fn from_ack(reply: &Reply, server: Ipv4Addr) -> Result<Self, String> {
        match reply.kind {
            MessageType::Ack => {}
            MessageType::Nak => return Err(format!("the DHCP server refused {}", reply.address)),
            kind => return Err(format!("unexpected DHCP answer {kind:?}")),
        }
        if reply.address.is_unspecified() {
            return Err("DHCP ACK without an address".into());
        }
        let mut dns = reply.dns.clone();
        dns.truncate(MAX_NAMESERVERS);
        Ok(Self {
            address: reply.address,
            netmask: reply.netmask.unwrap_or(DEFAULT_NETMASK),
            router: reply.router,
            dns,
            server: reply.server.unwrap_or(server),
            timing: Timing::new(reply.lease_time, reply.renewal_time, reply.rebinding_time),
        })
    }

    /// The prefix length of the netmask (`/24`).
    #[must_use]
    pub fn prefix_len(&self) -> u32 {
        self.netmask.to_bits().count_ones()
    }

    /// Whether `other` needs the interface address to change.
    #[must_use]
    pub fn same_address(&self, other: &Self) -> bool {
        self.address == other.address && self.netmask == other.netmask
    }

    /// Whether `other` configures the same network (address, route, resolver), so a renewal
    /// that returns it changes nothing.
    #[must_use]
    pub fn same_network(&self, other: &Self) -> bool {
        self.same_address(other) && self.router == other.router && self.dns == other.dns
    }

    /// The structured fields of the log line, `Display`ed: `192.168.64.5/24`, the gateway or
    /// `none`, the DNS servers comma-separated or `none`.
    #[must_use]
    pub fn describe(&self) -> (impl Display + '_, impl Display + '_, impl Display + '_) {
        (
            Cidr(self.address, self.prefix_len()),
            OrNone(self.router.as_slice()),
            OrNone(&self.dns),
        )
    }
}

struct Cidr(Ipv4Addr, u32);

impl Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.0, self.1)
    }
}

struct OrNone<'a>(&'a [Ipv4Addr]);

impl Display for OrNone<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("none");
        }
        for (i, address) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            write!(f, "{address}")?;
        }
        Ok(())
    }
}

/// When to renew a lease, counted from the moment the request was sent (RFC 2131, 4.4.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// T1: ask the granting server to extend the lease.
    pub renew: Duration,
    /// T2: ask any server (broadcast).
    pub rebind: Duration,
    /// The lease ends: start over with DISCOVER.
    pub expiry: Duration,
}

impl Timing {
    /// The timing from options 51, 58 and 59. `None` for an infinite lease, or when the server
    /// sends no lease time (RFC 2131 requires it in an ACK; without it there is nothing to
    /// renew against). T1 defaults to half the lease, T2 to 7/8; both are kept in order
    /// (T1 ≤ T2 ≤ lease) and T1 is at least a second, so a broken server cannot make the client
    /// spin.
    #[must_use]
    pub fn new(lease: Option<u32>, renew: Option<u32>, rebind: Option<u32>) -> Option<Self> {
        let lease = lease.filter(|&seconds| seconds != INFINITE)?;
        let lease = u64::from(lease).max(1);
        let rebind = rebind.map_or(lease * 7 / 8, u64::from).clamp(1, lease);
        let renew = renew.map_or(lease / 2, u64::from).clamp(1, rebind);
        Some(Self {
            renew: Duration::from_secs(renew),
            rebind: Duration::from_secs(rebind),
            expiry: Duration::from_secs(lease),
        })
    }
}

/// Bounded exponential back-off between failed attempts: 1 s, 2 s, 4 s, … up to a minute.
/// Never shorter than a second, so a broken network costs at most one wakeup per second.
#[derive(Debug, Clone)]
pub struct Backoff {
    next: Duration,
}

impl Backoff {
    /// The first delay.
    pub const MIN: Duration = Duration::from_secs(1);
    /// The longest delay.
    pub const MAX: Duration = Duration::from_secs(60);

    /// A back-off that starts at [`Self::MIN`].
    #[must_use]
    pub fn new() -> Self {
        Self { next: Self::MIN }
    }

    /// The delay before the next attempt; each call doubles the following one.
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(Self::MAX);
        delay
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

/// `/run/resolv.conf` for the DNS servers of the lease on `interface`.
#[must_use]
pub fn resolv_conf(interface: &str, dns: &[Ipv4Addr]) -> String {
    let mut out = format!("# Written by hafen-init from the DHCP lease on {interface}.\n");
    if dns.is_empty() {
        out.push_str("# The DHCP server sent no DNS servers.\n");
    }
    for server in dns.iter().take(MAX_NAMESERVERS) {
        writeln!(out, "nameserver {server}").expect("writing to a String cannot fail");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const GATEWAY: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 1);
    const ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 168, 64, 5);

    fn ack() -> Reply {
        Reply {
            kind: MessageType::Ack,
            address: ADDRESS,
            server: Some(GATEWAY),
            netmask: Some(Ipv4Addr::new(255, 255, 255, 0)),
            router: Some(GATEWAY),
            dns: vec![GATEWAY],
            lease_time: Some(86_400),
            renewal_time: None,
            rebinding_time: None,
        }
    }

    #[test]
    fn picks_the_first_ethernet_interface() {
        assert_eq!(
            uplink_interface(["lo", "dummy0", "eth0", "eth1"]),
            Some("eth0")
        );
        assert_eq!(uplink_interface(["lo", "dummy0"]), None);
    }

    #[test]
    fn a_lease_from_an_ack() {
        let lease = Lease::from_ack(&ack(), Ipv4Addr::BROADCAST).expect("lease");
        assert_eq!(lease.address, ADDRESS);
        assert_eq!(lease.prefix_len(), 24);
        assert_eq!(lease.router, Some(GATEWAY));
        assert_eq!(lease.dns, vec![GATEWAY]);
        assert_eq!(lease.server, GATEWAY);
        assert_eq!(
            lease.timing,
            Some(Timing {
                renew: Duration::from_hours(12),
                rebind: Duration::from_hours(21),
                expiry: Duration::from_hours(24),
            })
        );
        let (address, gateway, dns) = lease.describe();
        assert_eq!(
            format!("address={address} gateway={gateway} dns={dns}"),
            "address=192.168.64.5/24 gateway=192.168.64.1 dns=192.168.64.1"
        );
    }

    #[test]
    fn lease_defaults_and_limits() {
        let reply = Reply {
            server: None,
            netmask: None,
            router: None,
            dns: (1..=5).map(|i| Ipv4Addr::new(10, 0, 0, i)).collect(),
            ..ack()
        };
        let lease = Lease::from_ack(&reply, GATEWAY).expect("lease");
        assert_eq!(lease.server, GATEWAY, "where the request went");
        assert_eq!(lease.prefix_len(), 24);
        assert_eq!(lease.dns.len(), 3);
        let (_, gateway, dns) = lease.describe();
        assert_eq!(gateway.to_string(), "none");
        assert_eq!(dns.to_string(), "10.0.0.1,10.0.0.2,10.0.0.3");
    }

    #[test]
    fn only_an_ack_is_a_lease() {
        let nak = Reply {
            kind: MessageType::Nak,
            ..ack()
        };
        assert!(Lease::from_ack(&nak, GATEWAY).is_err());
        let offer = Reply {
            kind: MessageType::Offer,
            ..ack()
        };
        assert!(Lease::from_ack(&offer, GATEWAY).is_err());
        let empty = Reply {
            address: Ipv4Addr::UNSPECIFIED,
            ..ack()
        };
        assert!(Lease::from_ack(&empty, GATEWAY).is_err());
    }

    #[test]
    fn compares_what_a_renewal_changes() {
        let lease = Lease::from_ack(&ack(), GATEWAY).expect("lease");
        let mut renewed = lease.clone();
        renewed.timing = None;
        assert!(lease.same_network(&renewed), "timing alone changes nothing");
        renewed.dns = vec![Ipv4Addr::new(1, 1, 1, 1)];
        assert!(lease.same_address(&renewed));
        assert!(!lease.same_network(&renewed));
        renewed.address = Ipv4Addr::new(192, 168, 64, 6);
        assert!(!lease.same_address(&renewed));
    }

    #[test]
    fn renewal_timing() {
        let secs = Duration::from_secs;
        assert_eq!(
            Timing::new(Some(3600), Some(1000), Some(2000)),
            Some(Timing {
                renew: secs(1000),
                rebind: secs(2000),
                expiry: secs(3600),
            })
        );
        // Defaults: T1 = lease / 2, T2 = 7/8 lease.
        assert_eq!(
            Timing::new(Some(3600), None, None),
            Some(Timing {
                renew: secs(1800),
                rebind: secs(3150),
                expiry: secs(3600),
            })
        );
        // Out-of-order values are kept in order.
        assert_eq!(
            Timing::new(Some(100), Some(500), Some(50)),
            Some(Timing {
                renew: secs(50),
                rebind: secs(50),
                expiry: secs(100),
            })
        );
        // Never sooner than a second.
        assert_eq!(
            Timing::new(Some(0), Some(0), Some(0)),
            Some(Timing {
                renew: secs(1),
                rebind: secs(1),
                expiry: secs(1),
            })
        );
        assert_eq!(
            Timing::new(Some(u32::MAX), Some(10), None),
            None,
            "infinite"
        );
        assert_eq!(Timing::new(None, Some(10), None), None, "no lease time");
    }

    #[test]
    fn backoff_doubles_up_to_a_minute() {
        let mut backoff = Backoff::new();
        let delays: Vec<u64> = (0..9).map(|_| backoff.next_delay().as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
    }

    #[test]
    fn renders_resolv_conf() {
        assert_eq!(
            resolv_conf("eth0", &[GATEWAY, Ipv4Addr::new(1, 1, 1, 1)]),
            "# Written by hafen-init from the DHCP lease on eth0.\n\
             nameserver 192.168.64.1\n\
             nameserver 1.1.1.1\n"
        );
        assert_eq!(
            resolv_conf("eth0", &[]),
            "# Written by hafen-init from the DHCP lease on eth0.\n\
             # The DHCP server sent no DNS servers.\n"
        );
    }
}
