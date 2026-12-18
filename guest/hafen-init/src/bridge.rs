//! Docker's bridge networks in the guest (pure logic, no system calls).
//!
//! The host owns the Docker state (networks, IPAM, which container is on which network) and
//! sends the desired state; [`Networking`] compares it with what is applied and performs the
//! difference through a [`NetSystem`]: Linux bridges, a network namespace per container
//! (Docker's sandbox), veth pairs from the bridges into the namespaces, the default route, the
//! container's `hostname`/`hosts`/`resolv.conf` and the embedded DNS server. The Linux runtime
//! is `crate::netdev`; tests use a fake that records the calls.
//!
//! All requests are idempotent: sending the same state twice changes nothing.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;

use hafen_guest_api::v1;

use crate::dns;

/// Longest interface name Linux accepts (`IFNAMSIZ` - 1).
pub const MAX_INTERFACE_NAME: usize = 15;

/// Upper bound for the number of networks, so a misbehaving host cannot make PID 1 grow without
/// limit. Docker's default address pools hold 31 networks.
pub const MAX_NETWORKS: usize = 256;

/// Upper bound for the endpoints of one sandbox.
pub const MAX_ENDPOINTS: usize = 64;

/// Upper bound for the size of one container file (`hosts`, `resolv.conf`, `hostname`).
pub const MAX_FILE_LEN: usize = 64 << 10;

/// Wire fallback for a zero MTU, also the MTU of the VZ NAT uplink.
pub const DEFAULT_MTU: u32 = 1500;

/// An IPv4 network in CIDR notation; the address is the network address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ipv4Net {
    /// The network address (host bits zero).
    pub address: Ipv4Addr,
    /// The prefix length, 0..=32.
    pub prefix: u8,
}

impl Ipv4Net {
    /// The network of `address`/`prefix` (host bits cleared). `None` for a prefix above 32.
    #[must_use]
    pub fn new(address: Ipv4Addr, prefix: u8) -> Option<Self> {
        (prefix <= 32).then(|| Self {
            address: Ipv4Addr::from_bits(address.to_bits() & mask(prefix)),
            prefix,
        })
    }

    /// The netmask as an integer.
    #[must_use]
    pub fn mask(self) -> u32 {
        mask(self.prefix)
    }

    /// Whether `address` lies in the network.
    #[must_use]
    pub fn contains(self, address: Ipv4Addr) -> bool {
        address.to_bits() & self.mask() == self.address.to_bits()
    }

    /// Whether the two networks share an address.
    #[must_use]
    pub fn overlaps(self, other: Self) -> bool {
        self.contains(other.address) || other.contains(self.address)
    }

    /// The broadcast address.
    #[must_use]
    pub fn broadcast(self) -> Ipv4Addr {
        Ipv4Addr::from_bits(self.address.to_bits() | !self.mask())
    }
}

fn mask(prefix: u8) -> u32 {
    match prefix {
        0 => 0,
        p => u32::MAX << (32 - u32::from(p.min(32))),
    }
}

impl fmt::Display for Ipv4Net {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

/// Parses `a.b.c.d/n` into the address (not normalized) and the prefix length.
///
/// # Errors
///
/// The text is not an IPv4 address with a prefix length of at most 32.
pub fn parse_cidr(text: &str) -> Result<(Ipv4Addr, u8), String> {
    let invalid = || format!("invalid IPv4 CIDR {text:?}");
    let (address, prefix) = text.split_once('/').ok_or_else(invalid)?;
    let address = Ipv4Addr::from_str(address).map_err(|_| invalid())?;
    let prefix: u8 = prefix.parse().map_err(|_| invalid())?;
    if prefix > 32 {
        return Err(invalid());
    }
    Ok((address, prefix))
}

/// One bridge network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bridge {
    /// Interface name of the bridge.
    pub name: String,
    /// The network.
    pub subnet: Ipv4Net,
    /// The bridge's own address: the containers' gateway.
    pub gateway: Ipv4Addr,
    /// No traffic in or out of the network.
    pub internal: bool,
    /// Masquerade traffic that leaves through the uplink.
    pub masquerade: bool,
    /// MTU of the bridge and its veth pairs.
    pub mtu: u32,
}

impl Bridge {
    /// Parses and checks a network from the host.
    ///
    /// # Errors
    ///
    /// What is wrong with it.
    pub fn from_wire(network: &v1::BridgeNetwork) -> Result<Self, String> {
        check_interface_name(&network.bridge)?;
        let (address, prefix) = parse_cidr(&network.subnet)?;
        let subnet = Ipv4Net::new(address, prefix).ok_or("invalid prefix")?;
        if subnet.address != address {
            return Err(format!(
                "subnet {} has host bits set (network {subnet})",
                network.subnet
            ));
        }
        if !(8..=30).contains(&prefix) {
            return Err(format!("subnet {subnet}: the prefix must be /8 to /30"));
        }
        let gateway = Ipv4Addr::from_str(&network.gateway)
            .map_err(|_| format!("invalid gateway {:?}", network.gateway))?;
        if !subnet.contains(gateway) || gateway == subnet.address || gateway == subnet.broadcast() {
            return Err(format!(
                "gateway {gateway} is not a host address of {subnet}"
            ));
        }
        let mtu = match network.mtu {
            0 => DEFAULT_MTU,
            mtu @ 68..=65535 => mtu,
            mtu => return Err(format!("invalid MTU {mtu}")),
        };
        Ok(Self {
            name: network.bridge.clone(),
            subnet,
            gateway,
            internal: network.internal,
            masquerade: network.masquerade,
            mtu,
        })
    }

    /// Whether the bridge device itself has to be recreated to go from `self` to `other` (the
    /// rest only changes rules).
    fn same_device(&self, other: &Self) -> bool {
        self.name == other.name
            && self.subnet == other.subnet
            && self.gateway == other.gateway
            && self.mtu == other.mtu
    }
}

/// Checks an interface name: 1 to 15 bytes of `[A-Za-z0-9_.-]`, not `.` or `..`.
///
/// # Errors
///
/// What is wrong with it.
pub fn check_interface_name(name: &str) -> Result<(), String> {
    let valid = !name.is_empty()
        && name.len() <= MAX_INTERFACE_NAME
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-');
    if valid {
        Ok(())
    } else {
        Err(format!("invalid interface name {name:?}"))
    }
}

/// A container's interface on one network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// The network's bridge.
    pub bridge: String,
    /// Interface name in the container.
    pub interface: String,
    /// Its MAC address.
    pub mac: [u8; 6],
    /// Its address.
    pub address: Ipv4Addr,
    /// The network's prefix length.
    pub prefix: u8,
    /// The container's default route goes through this network's gateway.
    pub default_route: bool,
    /// The network's name (`<name>.<network>` lookups).
    pub network_name: String,
    /// Names the embedded DNS resolves to `address`, lower case.
    pub dns_names: Vec<String>,
}

impl Endpoint {
    /// Whether the link itself (veth pair, address) is the same; DNS names and the default
    /// route can change without replacing it.
    fn same_link(&self, other: &Self) -> bool {
        self.bridge == other.bridge
            && self.interface == other.interface
            && self.mac == other.mac
            && self.address == other.address
            && self.prefix == other.prefix
    }
}

/// Parses `02:42:ac:11:00:02`.
///
/// # Errors
///
/// Not six hex bytes separated by colons, or a multicast address.
pub fn parse_mac(text: &str) -> Result<[u8; 6], String> {
    let invalid = || format!("invalid MAC address {text:?}");
    let mut mac = [0; 6];
    let mut parts = text.split(':');
    for byte in &mut mac {
        let part = parts.next().filter(|p| p.len() == 2).ok_or_else(invalid)?;
        *byte = u8::from_str_radix(part, 16).map_err(|_| invalid())?;
    }
    if parts.next().is_some() || mac[0] & 1 == 1 || mac == [0; 6] {
        return Err(invalid());
    }
    Ok(mac)
}

/// The container's `/etc/hostname`, `/etc/hosts` and `/etc/resolv.conf`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Files {
    /// `/etc/hostname`.
    pub hostname: String,
    /// `/etc/hosts`.
    pub hosts: String,
    /// `/etc/resolv.conf`.
    pub resolv_conf: String,
}

impl Files {
    /// The files with their names in the container files directory.
    #[must_use]
    pub fn entries(&self) -> [(&'static str, &str); 3] {
        [
            ("hostname", &self.hostname),
            ("hosts", &self.hosts),
            ("resolv.conf", &self.resolv_conf),
        ]
    }
}

/// The network side of one container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sandbox {
    /// Container ID, 64 hex digits.
    pub id: String,
    /// Shares the guest's network namespace.
    pub host_network: bool,
    /// The endpoints, at most one with `default_route`.
    pub endpoints: Vec<Endpoint>,
    /// The container's files.
    pub files: Files,
    /// Serve the embedded DNS on 127.0.0.11:53.
    pub embedded_dns: bool,
    /// Upstream DNS servers; empty: the guest's.
    pub dns_upstream: Vec<SocketAddr>,
}

/// Only traffic leaving the subnet needs to fit the VZ NAT uplink.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DefaultRoute {
    pub interface: String,
    pub gateway: Ipv4Addr,
    pub mtu: Option<u32>,
}

impl Sandbox {
    /// Parses and checks a sandbox from the host against the configured `bridges`.
    ///
    /// # Errors
    ///
    /// What is wrong with it.
    pub fn from_wire(
        sandbox: &v1::Sandbox,
        bridges: &BTreeMap<String, Bridge>,
    ) -> Result<Self, String> {
        check_id(&sandbox.id)?;
        if sandbox.host_network && (!sandbox.endpoints.is_empty() || sandbox.embedded_dns) {
            return Err("a sandbox on the host network has no endpoints or embedded DNS".into());
        }
        if sandbox.endpoints.len() > MAX_ENDPOINTS {
            return Err(format!("more than {MAX_ENDPOINTS} endpoints"));
        }
        let mut endpoints: Vec<Endpoint> = Vec::with_capacity(sandbox.endpoints.len());
        for wire in &sandbox.endpoints {
            let bridge = bridges
                .get(&wire.bridge)
                .ok_or_else(|| format!("network {:?} is not configured", wire.bridge))?;
            check_interface_name(&wire.interface)?;
            if wire.interface == "lo" {
                return Err("interface name lo is reserved".into());
            }
            let (address, prefix) = parse_cidr(&wire.address)?;
            if prefix != bridge.subnet.prefix
                || !bridge.subnet.contains(address)
                || address == bridge.gateway
                || address == bridge.subnet.address
                || address == bridge.subnet.broadcast()
            {
                return Err(format!(
                    "address {} is not a free host address of {}",
                    wire.address, bridge.subnet
                ));
            }
            let endpoint = Endpoint {
                bridge: wire.bridge.clone(),
                interface: wire.interface.clone(),
                mac: parse_mac(&wire.mac_address)?,
                address,
                prefix,
                default_route: wire.default_route,
                network_name: wire.network_name.clone(),
                dns_names: wire
                    .dns_names
                    .iter()
                    .map(|name| name.trim_end_matches('.').to_ascii_lowercase())
                    .filter(|name| !name.is_empty())
                    .collect(),
            };
            if endpoints.iter().any(|e| e.interface == endpoint.interface) {
                return Err(format!("interface {} appears twice", endpoint.interface));
            }
            if endpoints.iter().any(|e| e.bridge == endpoint.bridge) {
                return Err(format!(
                    "two endpoints on network {}",
                    endpoint.network_name
                ));
            }
            endpoints.push(endpoint);
        }
        if endpoints.iter().filter(|e| e.default_route).count() > 1 {
            return Err("more than one endpoint carries the default route".into());
        }
        let files = Files {
            hostname: sandbox.hostname.clone(),
            hosts: sandbox.hosts.clone(),
            resolv_conf: sandbox.resolv_conf.clone(),
        };
        if files.entries().iter().any(|(_, c)| c.len() > MAX_FILE_LEN) {
            return Err(format!(
                "a container file is larger than {MAX_FILE_LEN} bytes"
            ));
        }
        let dns_upstream = sandbox
            .dns_upstream
            .iter()
            .map(|server| parse_server(server))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            id: sandbox.id.clone(),
            host_network: sandbox.host_network,
            endpoints,
            files,
            embedded_dns: sandbox.embedded_dns,
            dns_upstream,
        })
    }

    /// The interface and gateway of the default route, if any.
    fn default_route(&self, bridges: &BTreeMap<String, Bridge>) -> Option<DefaultRoute> {
        self.endpoints
            .iter()
            .find(|e| e.default_route)
            .and_then(|e| {
                bridges.get(&e.bridge).map(|bridge| DefaultRoute {
                    interface: e.interface.clone(),
                    gateway: bridge.gateway,
                    mtu: (bridge.mtu > DEFAULT_MTU).then_some(DEFAULT_MTU),
                })
            })
    }
}

/// `ip` (port 53) or `ip:port`.
fn parse_server(text: &str) -> Result<SocketAddr, String> {
    if let Ok(address) = text.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(address, dns::PORT));
    }
    text.parse()
        .map_err(|_| format!("invalid DNS server {text:?}"))
}

/// A container ID: 64 lower-case hex digits (it becomes a file name).
///
/// # Errors
///
/// It is not one.
pub fn check_id(id: &str) -> Result<(), String> {
    if id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(format!("invalid container ID {id:?}"))
    }
}

/// The name of the host-side veth of `interface` in sandbox `id`: `veth` and 11 hex digits of a
/// hash, so it is the same on every request (idempotent) and fits `IFNAMSIZ`.
#[must_use]
pub fn host_veth_name(id: &str, interface: &str) -> String {
    // FNV-1a, 64 bit.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in id.bytes().chain(*b"/").chain(interface.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("veth{:011x}", hash >> 20)
}

/// Why a request was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NetError {
    /// The request is malformed.
    #[error("invalid network request: {0}")]
    Invalid(String),
    /// The request collides with the applied state.
    #[error("network conflict: {0}")]
    Conflict(String),
    /// The kernel refused an operation.
    #[error("network setup failed: {0}")]
    System(String),
}

/// The system operations behind [`Networking`]. Every method reports failures as text.
pub trait NetSystem {
    /// Creates the bridge with its address and brings it up.
    fn create_bridge(&mut self, bridge: &Bridge) -> Result<(), String>;
    /// Deletes a bridge.
    fn delete_bridge(&mut self, name: &str) -> Result<(), String>;
    /// Replaces the forwarding rules (masquerade, isolation) for exactly `bridges`.
    fn apply_rules(&mut self, bridges: &[Bridge]) -> Result<(), String>;
    /// Creates the network namespace of sandbox `id` with `lo` up.
    fn create_namespace(&mut self, id: &str) -> Result<(), String>;
    /// Deletes the network namespace of sandbox `id`.
    fn delete_namespace(&mut self, id: &str) -> Result<(), String>;
    /// Creates a veth pair: `host_veth` on `bridge`, the peer as `endpoint.interface` in the
    /// namespace of `id`, with its MAC and address, up.
    fn add_endpoint(
        &mut self,
        id: &str,
        host_veth: &str,
        endpoint: &Endpoint,
        bridge: &Bridge,
    ) -> Result<(), String>;
    /// Deletes a veth pair by its host side.
    fn remove_endpoint(&mut self, host_veth: &str) -> Result<(), String>;
    /// Sets (or with `None` removes) the default route in the namespace of `id`.
    fn set_default_route(&mut self, id: &str, route: Option<&DefaultRoute>) -> Result<(), String>;
    /// Writes the container's files (in place: they are bind-mounted).
    fn write_files(&mut self, id: &str, files: &Files) -> Result<(), String>;
    /// Removes the container's files.
    fn remove_files(&mut self, id: &str) -> Result<(), String>;
    /// Starts the embedded DNS listeners in the namespace of `id`.
    fn start_dns(&mut self, id: &str) -> Result<(), String>;
    /// Stops them.
    fn stop_dns(&mut self, id: &str);
    /// Hands the embedded DNS server the current records.
    fn update_dns(&mut self, table: dns::Table);
}

/// What is applied for one sandbox.
#[derive(Debug, Clone)]
struct Applied {
    sandbox: Sandbox,
    /// Endpoints that exist, in creation order.
    endpoints: Vec<Endpoint>,
    route: Option<DefaultRoute>,
    dns: bool,
}

/// The guest's bridge networks and sandboxes.
#[derive(Debug)]
pub struct Networking<S> {
    bridges: BTreeMap<String, Bridge>,
    sandboxes: BTreeMap<String, Applied>,
    /// The bridges the forwarding rules were last applied for successfully; `None` before the
    /// first time and after a failure.
    rules: Option<Vec<Bridge>>,
    system: S,
}

impl<S: NetSystem> Networking<S> {
    /// Nothing configured yet.
    pub fn new(system: S) -> Self {
        Self {
            bridges: BTreeMap::new(),
            sandboxes: BTreeMap::new(),
            rules: None,
            system,
        }
    }

    /// The system, e.g. to inspect a fake one in tests.
    pub fn system(&self) -> &S {
        &self.system
    }

    /// Sets the networks to exactly `networks`.
    ///
    /// # Errors
    ///
    /// [`NetError::Invalid`] for a malformed or overlapping network, [`NetError::Conflict`] if
    /// a network to delete or change has endpoints, [`NetError::System`] if the kernel refused.
    pub fn configure_networks(&mut self, networks: &[v1::BridgeNetwork]) -> Result<(), NetError> {
        if networks.len() > MAX_NETWORKS {
            return Err(NetError::Invalid(format!(
                "more than {MAX_NETWORKS} networks"
            )));
        }
        let mut wanted: BTreeMap<String, Bridge> = BTreeMap::new();
        for network in networks {
            let bridge = Bridge::from_wire(network).map_err(NetError::Invalid)?;
            if let Some(other) = wanted
                .values()
                .find(|other| other.name == bridge.name || other.subnet.overlaps(bridge.subnet))
            {
                return Err(NetError::Invalid(format!(
                    "network {} ({}) collides with {} ({})",
                    bridge.name, bridge.subnet, other.name, other.subnet
                )));
            }
            wanted.insert(bridge.name.clone(), bridge);
        }
        let stale: Vec<String> = self
            .bridges
            .values()
            .filter(|old| {
                wanted
                    .get(&old.name)
                    .is_none_or(|new| !new.same_device(old))
            })
            .map(|old| old.name.clone())
            .collect();
        for name in &stale {
            if let Some(sandbox) = self
                .sandboxes
                .values()
                .find(|s| s.endpoints.iter().any(|e| &e.bridge == name))
            {
                return Err(NetError::Conflict(format!(
                    "network {name} still has an endpoint of container {}",
                    sandbox.sandbox.id
                )));
            }
        }
        for name in stale {
            self.system.delete_bridge(&name).map_err(NetError::System)?;
            self.bridges.remove(&name);
        }
        for bridge in wanted.values() {
            if !self.bridges.contains_key(&bridge.name) {
                self.system
                    .create_bridge(bridge)
                    .map_err(NetError::System)?;
            }
            // Rule-only changes (internal, masquerade) take effect with the rules below.
            self.bridges.insert(bridge.name.clone(), bridge.clone());
        }
        let all: Vec<Bridge> = self.bridges.values().cloned().collect();
        // The host sends every network before each container start: rules that are applied
        // already stay as they are, the kernel's table is not rebuilt for nothing.
        if self.rules.as_ref() == Some(&all) {
            return Ok(());
        }
        self.rules = None;
        self.system.apply_rules(&all).map_err(NetError::System)?;
        self.rules = Some(all);
        Ok(())
    }

    /// Creates or updates a sandbox and returns the path of its network namespace (`None` on the
    /// host network). A new sandbox that fails half-way is removed again.
    ///
    /// # Errors
    ///
    /// [`NetError::Invalid`] for a malformed sandbox, [`NetError::System`] if the kernel refused.
    pub fn configure_sandbox(&mut self, wire: &v1::Sandbox) -> Result<Option<String>, NetError> {
        let sandbox = Sandbox::from_wire(wire, &self.bridges).map_err(NetError::Invalid)?;
        let id = sandbox.id.clone();
        let is_new = !self.sandboxes.contains_key(&id);
        if let Some(applied) = self.sandboxes.get(&id)
            && applied.sandbox.host_network != sandbox.host_network
        {
            return Err(NetError::Invalid(format!(
                "container {id} cannot switch between the host network and its own"
            )));
        }
        if is_new {
            if !sandbox.host_network {
                self.system
                    .create_namespace(&id)
                    .map_err(NetError::System)?;
            }
            self.sandboxes.insert(
                id.clone(),
                Applied {
                    sandbox: sandbox.clone(),
                    endpoints: Vec::new(),
                    route: None,
                    dns: false,
                },
            );
        }
        let result = self.reconcile(&sandbox);
        if result.is_err() && is_new {
            let _ = self.remove_sandbox(&id);
        } else {
            self.publish_dns();
        }
        result.map(|()| (!sandbox.host_network).then(|| hafen_guest_api::netns_path(&id)))
    }

    /// Brings an existing (applied) sandbox to `sandbox`, recording every step.
    fn reconcile(&mut self, sandbox: &Sandbox) -> Result<(), NetError> {
        let system = &mut self.system;
        let bridges = &self.bridges;
        let applied = self
            .sandboxes
            .get_mut(&sandbox.id)
            .expect("reconcile is called for an applied sandbox");
        let id = sandbox.id.as_str();

        // Endpoints that went away or changed their link.
        let mut index = 0;
        while index < applied.endpoints.len() {
            let old = &applied.endpoints[index];
            if sandbox.endpoints.iter().any(|new| new.same_link(old)) {
                index += 1;
                continue;
            }
            if applied
                .route
                .as_ref()
                .is_some_and(|route| route.interface == old.interface)
            {
                system
                    .set_default_route(id, None)
                    .map_err(NetError::System)?;
                applied.route = None;
            }
            system
                .remove_endpoint(&host_veth_name(id, &old.interface))
                .map_err(NetError::System)?;
            applied.endpoints.remove(index);
        }
        // New endpoints; changed DNS names or routes only update the record.
        for new in &sandbox.endpoints {
            if let Some(old) = applied.endpoints.iter_mut().find(|old| old.same_link(new)) {
                old.clone_from(new);
            } else {
                let bridge = &bridges[&new.bridge];
                system
                    .add_endpoint(id, &host_veth_name(id, &new.interface), new, bridge)
                    .map_err(NetError::System)?;
                applied.endpoints.push(new.clone());
            }
        }
        let route = sandbox.default_route(bridges);
        if route != applied.route {
            system
                .set_default_route(id, route.as_ref())
                .map_err(NetError::System)?;
            applied.route = route;
        }
        // Always rewritten (three small files): the host renders `/etc/hosts` from the endpoints,
        // so it changes with every connect and disconnect.
        system
            .write_files(id, &sandbox.files)
            .map_err(NetError::System)?;
        if sandbox.embedded_dns && !applied.dns {
            system.start_dns(id).map_err(NetError::System)?;
            applied.dns = true;
        } else if !sandbox.embedded_dns && applied.dns {
            system.stop_dns(id);
            applied.dns = false;
        }
        applied.sandbox = sandbox.clone();
        Ok(())
    }

    /// Removes a sandbox; an unknown one is not an error. Continues after failures and reports
    /// the first.
    ///
    /// # Errors
    ///
    /// [`NetError::Invalid`] for a malformed ID, [`NetError::System`] if the kernel refused a
    /// step (the sandbox is forgotten anyway).
    pub fn remove_sandbox(&mut self, id: &str) -> Result<(), NetError> {
        check_id(id).map_err(NetError::Invalid)?;
        let Some(applied) = self.sandboxes.remove(id) else {
            return Ok(());
        };
        let mut first = None;
        let mut note = |result: Result<(), String>| {
            if let Err(error) = result {
                first.get_or_insert(error);
            }
        };
        if applied.dns {
            self.system.stop_dns(id);
        }
        for endpoint in &applied.endpoints {
            note(
                self.system
                    .remove_endpoint(&host_veth_name(id, &endpoint.interface)),
            );
        }
        if !applied.sandbox.host_network {
            note(self.system.delete_namespace(id));
        }
        note(self.system.remove_files(id));
        self.publish_dns();
        first.map_or(Ok(()), |error| Err(NetError::System(error)))
    }

    /// The DNS records of every endpoint, by network, and the networks of every sandbox.
    #[must_use]
    pub fn dns_table(&self) -> dns::Table {
        let mut table = dns::Table::default();
        for applied in self.sandboxes.values() {
            let sandbox = &applied.sandbox;
            for endpoint in &applied.endpoints {
                if !endpoint.dns_names.is_empty() {
                    table.add_record(
                        &endpoint.bridge,
                        &endpoint.network_name,
                        endpoint.dns_names.clone(),
                        endpoint.address,
                    );
                }
            }
            if applied.dns {
                table.add_sandbox(
                    &sandbox.id,
                    applied.endpoints.iter().map(|e| e.bridge.clone()).collect(),
                    sandbox.dns_upstream.clone(),
                );
            }
        }
        table
    }

    fn publish_dns(&mut self) {
        let table = self.dns_table();
        self.system.update_dns(table);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const ID2: &str = "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// Records calls; fails a call whose text starts with `fail`.
    #[derive(Debug, Default)]
    struct Fake {
        calls: Vec<String>,
        fail: Option<String>,
        dns: Option<dns::Table>,
    }

    impl Fake {
        fn call(&mut self, text: String) -> Result<(), String> {
            let failing = self.fail.as_ref().is_some_and(|f| text.starts_with(f));
            self.calls.push(text);
            if failing {
                Err("kernel says no".into())
            } else {
                Ok(())
            }
        }
    }

    impl NetSystem for Fake {
        fn create_bridge(&mut self, bridge: &Bridge) -> Result<(), String> {
            self.call(format!("create-bridge {} {}", bridge.name, bridge.subnet))
        }
        fn delete_bridge(&mut self, name: &str) -> Result<(), String> {
            self.call(format!("delete-bridge {name}"))
        }
        fn apply_rules(&mut self, bridges: &[Bridge]) -> Result<(), String> {
            let names: Vec<&str> = bridges.iter().map(|b| b.name.as_str()).collect();
            self.call(format!("rules {}", names.join(",")))
        }
        fn create_namespace(&mut self, id: &str) -> Result<(), String> {
            self.call(format!("create-ns {}", &id[..2]))
        }
        fn delete_namespace(&mut self, id: &str) -> Result<(), String> {
            self.call(format!("delete-ns {}", &id[..2]))
        }
        fn add_endpoint(
            &mut self,
            id: &str,
            host_veth: &str,
            endpoint: &Endpoint,
            bridge: &Bridge,
        ) -> Result<(), String> {
            assert_eq!(host_veth, host_veth_name(id, &endpoint.interface));
            self.call(format!(
                "add-endpoint {} {} {}/{} on {}",
                &id[..2],
                endpoint.interface,
                endpoint.address,
                endpoint.prefix,
                bridge.name
            ))
        }
        fn remove_endpoint(&mut self, host_veth: &str) -> Result<(), String> {
            self.call(format!("remove-endpoint {}", host_veth.len()))
        }
        fn set_default_route(
            &mut self,
            id: &str,
            route: Option<&DefaultRoute>,
        ) -> Result<(), String> {
            self.call(match route {
                Some(DefaultRoute {
                    interface, gateway, ..
                }) => {
                    format!("route {} via {gateway} dev {interface}", &id[..2])
                }
                None => format!("route {} none", &id[..2]),
            })
        }
        fn write_files(&mut self, id: &str, files: &Files) -> Result<(), String> {
            self.call(format!("files {} {}", &id[..2], files.hostname.trim()))
        }
        fn remove_files(&mut self, id: &str) -> Result<(), String> {
            self.call(format!("remove-files {}", &id[..2]))
        }
        fn start_dns(&mut self, id: &str) -> Result<(), String> {
            self.call(format!("start-dns {}", &id[..2]))
        }
        fn stop_dns(&mut self, id: &str) {
            let _ = self.call(format!("stop-dns {}", &id[..2]));
        }
        fn update_dns(&mut self, table: dns::Table) {
            self.dns = Some(table);
        }
    }

    fn network(bridge: &str, subnet: &str, gateway: &str) -> v1::BridgeNetwork {
        v1::BridgeNetwork {
            bridge: bridge.into(),
            subnet: subnet.into(),
            gateway: gateway.into(),
            internal: false,
            masquerade: true,
            mtu: 0,
        }
    }

    fn endpoint(bridge: &str, interface: &str, address: &str, route: bool) -> v1::Endpoint {
        v1::Endpoint {
            bridge: bridge.into(),
            interface: interface.into(),
            mac_address: "02:42:ac:12:00:02".into(),
            address: address.into(),
            default_route: route,
            network_name: format!("net-{bridge}"),
            dns_names: vec!["Web".into(), "abc".into()],
        }
    }

    fn sandbox(id: &str, endpoints: Vec<v1::Endpoint>) -> v1::Sandbox {
        v1::Sandbox {
            id: id.into(),
            host_network: false,
            endpoints,
            hostname: "web\n".into(),
            hosts: "127.0.0.1\tlocalhost\n".into(),
            resolv_conf: "nameserver 127.0.0.11\n".into(),
            embedded_dns: true,
            dns_upstream: Vec::new(),
        }
    }

    fn networking() -> Networking<Fake> {
        let mut net = Networking::new(Fake::default());
        net.configure_networks(&[
            network("docker0", "172.17.0.0/16", "172.17.0.1"),
            network("br-a", "172.18.0.0/16", "172.18.0.1"),
        ])
        .expect("networks");
        net.system.calls.clear();
        net
    }

    #[test]
    fn cidr_math() {
        let net = Ipv4Net::new(Ipv4Addr::new(172, 18, 3, 4), 16).expect("net");
        assert_eq!(net.to_string(), "172.18.0.0/16");
        assert_eq!(net.broadcast(), Ipv4Addr::new(172, 18, 255, 255));
        assert!(net.contains(Ipv4Addr::new(172, 18, 200, 1)));
        assert!(!net.contains(Ipv4Addr::new(172, 19, 0, 1)));
        let small = Ipv4Net::new(Ipv4Addr::new(172, 18, 5, 0), 24).expect("net");
        assert!(net.overlaps(small) && small.overlaps(net));
        assert!(Ipv4Net::new(Ipv4Addr::UNSPECIFIED, 33).is_none());
        assert_eq!(
            Ipv4Net::new(Ipv4Addr::new(10, 1, 2, 3), 0)
                .expect("net")
                .to_string(),
            "0.0.0.0/0"
        );
        assert_eq!(
            parse_cidr("10.0.0.1/8"),
            Ok((Ipv4Addr::new(10, 0, 0, 1), 8))
        );
        assert!(parse_cidr("10.0.0.1").is_err());
        assert!(parse_cidr("10.0.0.1/33").is_err());
    }

    #[test]
    fn macs_and_names() {
        assert_eq!(
            parse_mac("02:42:AC:11:00:02"),
            Ok([2, 0x42, 0xac, 0x11, 0, 2])
        );
        assert!(parse_mac("01:00:5e:00:00:01").is_err(), "multicast");
        assert!(parse_mac("02:42:ac:11:00").is_err());
        assert!(parse_mac("02:42:ac:11:00:02:03").is_err());
        assert!(check_interface_name("br-0123456789ab").is_ok());
        assert!(
            check_interface_name("br-0123456789abc").is_err(),
            "16 bytes"
        );
        assert!(check_interface_name("a/b").is_err());
        let veth = host_veth_name(ID, "eth0");
        assert_eq!(veth.len(), 15);
        assert!(veth.starts_with("veth"));
        assert_eq!(veth, host_veth_name(ID, "eth0"), "stable");
        assert_ne!(veth, host_veth_name(ID, "eth1"));
        assert_ne!(veth, host_veth_name(ID2, "eth0"));
    }

    #[test]
    fn creates_networks_and_rules() {
        let mut net = Networking::new(Fake::default());
        net.configure_networks(&[network("docker0", "172.17.0.0/16", "172.17.0.1")])
            .expect("networks");
        assert_eq!(
            net.system.calls,
            ["create-bridge docker0 172.17.0.0/16", "rules docker0"]
        );
        // The same state again (before every container start): nothing to do.
        net.configure_networks(&[network("docker0", "172.17.0.0/16", "172.17.0.1")])
            .expect("again");
        assert_eq!(net.system.calls.len(), 2);
        // An internal flag is a rule change, a new subnet a new bridge.
        let mut internal = network("docker0", "172.17.0.0/16", "172.17.0.1");
        internal.internal = true;
        net.configure_networks(&[internal]).expect("internal");
        assert_eq!(net.system.calls[2..], ["rules docker0"]);
        net.configure_networks(&[network("docker0", "10.10.0.0/24", "10.10.0.1")])
            .expect("new subnet");
        assert_eq!(
            net.system.calls[3..],
            [
                "delete-bridge docker0",
                "create-bridge docker0 10.10.0.0/24",
                "rules docker0"
            ]
        );
        // Masquerading is a rule change on the same device.
        let mut plain = network("docker0", "10.10.0.0/24", "10.10.0.1");
        plain.masquerade = false;
        net.configure_networks(&[plain]).expect("no masquerade");
        assert_eq!(net.system.calls[6..], ["rules docker0"]);
        net.configure_networks(&[]).expect("none");
        assert_eq!(net.system.calls[7..], ["delete-bridge docker0", "rules "]);
        net.configure_networks(&[]).expect("none again");
        assert_eq!(net.system.calls.len(), 9);
    }

    #[test]
    fn rules_that_failed_are_applied_again() {
        let mut net = Networking::new(Fake {
            fail: Some("rules".into()),
            ..Fake::default()
        });
        let docker0 = || [network("docker0", "172.17.0.0/16", "172.17.0.1")];
        assert!(matches!(
            net.configure_networks(&docker0()),
            Err(NetError::System(_))
        ));
        net.system.fail = None;
        net.configure_networks(&docker0()).expect("retry");
        net.configure_networks(&docker0()).expect("unchanged");
        assert_eq!(
            net.system.calls,
            [
                "create-bridge docker0 172.17.0.0/16",
                "rules docker0",
                "rules docker0"
            ]
        );
        // A failure after a success forgets the applied rules, too.
        let mut internal = docker0();
        internal[0].internal = true;
        net.system.fail = Some("rules".into());
        assert!(net.configure_networks(&internal).is_err());
        net.system.fail = None;
        net.configure_networks(&docker0()).expect("back");
        assert_eq!(net.system.calls[3..], ["rules docker0", "rules docker0"]);
    }

    #[test]
    fn rejects_bad_networks() {
        let mut net = Networking::new(Fake::default());
        for (bad, why) in [
            (
                network("br-x", "172.18.0.0/16", "172.19.0.1"),
                "gateway outside",
            ),
            (network("br-x", "172.18.0.1/16", "172.18.0.2"), "host bits"),
            (
                network("br-x", "172.18.0.0/16", "172.18.0.0"),
                "network address",
            ),
            (network("br-x", "172.18.0.0/31", "172.18.0.1"), "too small"),
            (network("bad name!", "172.18.0.0/16", "172.18.0.1"), "name"),
            (network("br-x", "fd00::/64", "fd00::1"), "IPv6"),
        ] {
            assert!(
                matches!(net.configure_networks(&[bad]), Err(NetError::Invalid(_))),
                "{why}"
            );
        }
        let overlap = [
            network("br-a", "172.18.0.0/16", "172.18.0.1"),
            network("br-b", "172.18.5.0/24", "172.18.5.1"),
        ];
        assert!(matches!(
            net.configure_networks(&overlap),
            Err(NetError::Invalid(_))
        ));
        assert_eq!(net.system.calls, Vec::<String>::new());
    }

    #[test]
    fn only_large_links_need_an_uplink_mtu_on_the_default_route() {
        for (mtu, expected) in [
            (0, None),
            (1280, None),
            (1500, None),
            (9000, Some(1500)),
            (65_535, Some(1500)),
        ] {
            let mut net = Networking::new(Fake::default());
            let mut bridge = network("br-a", "172.18.0.0/16", "172.18.0.1");
            bridge.mtu = mtu;
            net.configure_networks(&[bridge]).expect("network");
            net.configure_sandbox(&sandbox(
                ID,
                vec![endpoint("br-a", "eth0", "172.18.0.2/16", true)],
            ))
            .expect("sandbox");
            assert_eq!(
                net.sandboxes[ID].route.as_ref().expect("route").mtu,
                expected
            );
        }
    }

    #[test]
    fn sandbox_lifecycle() {
        let mut net = networking();
        let path = net
            .configure_sandbox(&sandbox(
                ID,
                vec![endpoint("br-a", "eth0", "172.18.0.2/16", true)],
            ))
            .expect("sandbox");
        assert_eq!(path, Some(format!("/run/hafen/netns/{ID}")));
        assert_eq!(
            net.system.calls,
            [
                "create-ns 01",
                "add-endpoint 01 eth0 172.18.0.2/16 on br-a",
                "route 01 via 172.18.0.1 dev eth0",
                "files 01 web",
                "start-dns 01",
            ]
        );
        // Unchanged: only the files are rewritten.
        net.system.calls.clear();
        net.configure_sandbox(&sandbox(
            ID,
            vec![endpoint("br-a", "eth0", "172.18.0.2/16", true)],
        ))
        .expect("again");
        assert_eq!(net.system.calls, ["files 01 web"]);

        // A network is connected; the route stays on eth0.
        net.system.calls.clear();
        let mut second = endpoint("docker0", "eth1", "172.17.0.2/16", false);
        second.dns_names.clear();
        net.configure_sandbox(&sandbox(
            ID,
            vec![
                endpoint("br-a", "eth0", "172.18.0.2/16", true),
                second.clone(),
            ],
        ))
        .expect("connect");
        assert_eq!(
            net.system.calls,
            [
                "add-endpoint 01 eth1 172.17.0.2/16 on docker0",
                "files 01 web"
            ]
        );

        // The first network is disconnected: the route moves to eth1.
        net.system.calls.clear();
        second.default_route = true;
        net.configure_sandbox(&sandbox(ID, vec![second]))
            .expect("disconnect");
        assert_eq!(
            net.system.calls,
            [
                "route 01 none",
                "remove-endpoint 15",
                "route 01 via 172.17.0.1 dev eth1",
                "files 01 web"
            ]
        );

        net.system.calls.clear();
        net.remove_sandbox(ID).expect("remove");
        assert_eq!(
            net.system.calls,
            [
                "stop-dns 01",
                "remove-endpoint 15",
                "delete-ns 01",
                "remove-files 01"
            ]
        );
        net.remove_sandbox(ID).expect("unknown is fine");
    }

    #[test]
    fn networks_with_endpoints_cannot_go() {
        let mut net = networking();
        net.configure_sandbox(&sandbox(
            ID,
            vec![endpoint("br-a", "eth0", "172.18.0.2/16", true)],
        ))
        .expect("sandbox");
        let result = net.configure_networks(&[network("docker0", "172.17.0.0/16", "172.17.0.1")]);
        assert!(matches!(result, Err(NetError::Conflict(_))), "{result:?}");
        net.remove_sandbox(ID).expect("remove");
        net.configure_networks(&[network("docker0", "172.17.0.0/16", "172.17.0.1")])
            .expect("now it can go");
    }

    #[test]
    fn rejects_bad_sandboxes() {
        let mut net = networking();
        for (endpoints, why) in [
            (
                vec![endpoint("br-zz", "eth0", "172.18.0.2/16", true)],
                "unknown bridge",
            ),
            (
                vec![endpoint("br-a", "eth0", "172.19.0.2/16", true)],
                "outside",
            ),
            (
                vec![endpoint("br-a", "eth0", "172.18.0.1/16", true)],
                "the gateway",
            ),
            (
                vec![endpoint("br-a", "eth0", "172.18.0.2/24", true)],
                "wrong prefix",
            ),
            (vec![endpoint("br-a", "lo", "172.18.0.2/16", true)], "lo"),
            (
                vec![
                    endpoint("br-a", "eth0", "172.18.0.2/16", true),
                    endpoint("docker0", "eth0", "172.17.0.2/16", false),
                ],
                "same interface",
            ),
            (
                vec![
                    endpoint("br-a", "eth0", "172.18.0.2/16", true),
                    endpoint("docker0", "eth1", "172.17.0.2/16", true),
                ],
                "two routes",
            ),
        ] {
            assert!(
                matches!(
                    net.configure_sandbox(&sandbox(ID, endpoints)),
                    Err(NetError::Invalid(_))
                ),
                "{why}"
            );
        }
        assert!(matches!(
            net.configure_sandbox(&sandbox("../etc", Vec::new())),
            Err(NetError::Invalid(_))
        ));
        let mut host = sandbox(ID, vec![endpoint("br-a", "eth0", "172.18.0.2/16", true)]);
        host.host_network = true;
        assert!(matches!(
            net.configure_sandbox(&host),
            Err(NetError::Invalid(_))
        ));
        assert_eq!(net.system.calls, Vec::<String>::new());
    }

    #[test]
    fn host_network_sandbox_has_files_only() {
        let mut net = networking();
        let mut host = sandbox(ID, Vec::new());
        host.host_network = true;
        host.embedded_dns = false;
        assert_eq!(net.configure_sandbox(&host), Ok(None));
        assert_eq!(net.system.calls, ["files 01 web"]);
        let own = sandbox(ID, Vec::new());
        assert!(matches!(
            net.configure_sandbox(&own),
            Err(NetError::Invalid(_))
        ));
        net.system.calls.clear();
        net.remove_sandbox(ID).expect("remove");
        assert_eq!(net.system.calls, ["remove-files 01"]);
    }

    #[test]
    fn failed_new_sandbox_is_rolled_back() {
        let mut net = networking();
        net.system.fail = Some("add-endpoint".into());
        let result = net.configure_sandbox(&sandbox(
            ID,
            vec![endpoint("br-a", "eth0", "172.18.0.2/16", true)],
        ));
        assert!(matches!(result, Err(NetError::System(_))), "{result:?}");
        assert_eq!(
            net.system.calls,
            [
                "create-ns 01",
                "add-endpoint 01 eth0 172.18.0.2/16 on br-a",
                "delete-ns 01",
                "remove-files 01"
            ]
        );
        assert!(net.sandboxes.is_empty());
    }

    #[test]
    fn dns_table_follows_the_sandboxes() {
        let mut net = networking();
        net.configure_sandbox(&sandbox(
            ID,
            vec![endpoint("br-a", "eth0", "172.18.0.2/16", true)],
        ))
        .expect("web");
        let mut db = endpoint("br-a", "eth0", "172.18.0.3/16", true);
        db.dns_names = vec!["db".into()];
        db.mac_address = "02:42:ac:12:00:03".into();
        let mut other = sandbox(ID2, vec![db]);
        other.dns_upstream = vec!["1.1.1.1".into(), "9.9.9.9:5353".into()];
        net.configure_sandbox(&other).expect("db");
        let table = net.system.dns.clone().expect("table");
        assert_eq!(
            table.lookup(ID, "db"),
            Some(vec![Ipv4Addr::new(172, 18, 0, 3)])
        );
        assert_eq!(
            table.lookup(ID2, "web.net-br-a"),
            Some(vec![Ipv4Addr::new(172, 18, 0, 2)])
        );
        assert_eq!(
            table.upstream(ID2),
            Some(
                &[
                    "1.1.1.1:53".parse().expect("addr"),
                    "9.9.9.9:5353".parse().expect("addr")
                ][..]
            )
        );
        net.remove_sandbox(ID2).expect("remove");
        let table = net.system.dns.clone().expect("table");
        assert_eq!(table.lookup(ID, "db"), None);
    }
}
