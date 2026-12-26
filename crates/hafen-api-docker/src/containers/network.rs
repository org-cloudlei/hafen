//! A container's networking: its network mode and networks (from `HostConfig.NetworkMode` and
//! `NetworkingConfig`), the sandbox it gets while it runs, the files Docker writes for it
//! (`/etc/hostname`, `/etc/hosts`, `/etc/resolv.conf`) and `NetworkSettings`.
//!
//! As in Docker, a container gets its addresses when it starts and gives them back when it
//! stops; connecting a running container to another network adds an interface at once.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::{Config, HostConfig};
use super::network_events::NetworkRef;
use super::spec::SpecNetwork;
use super::{Container, Containers, Error, Record, Status, links, names};
use crate::containers::runtime::ContainerRuntime;
use crate::networks::driver::{
    EndpointSpec, NetworkDriver, NetworkError, SandboxPaths, SandboxSpec, Uplink,
};
use crate::networks::ports::{self, PortBinding};
use crate::networks::{Driver, Endpoint, Network, Networks};

/// The resolvers containers use when neither `--dns` nor the guest names one (Docker's
/// fallback).
const FALLBACK_NAMESERVERS: [&str; 2] = ["8.8.8.8", "8.8.4.4"];

/// The name of the default bridge network, the only one legacy links work on.
const DEFAULT_NETWORK: &str = "bridge";

/// The address of the embedded DNS server inside every container on a user network.
pub(crate) const EMBEDDED_DNS: &str = "127.0.0.11";

/// How a container is networked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Mode {
    /// Its own network namespace on bridge networks (`bridge`, user networks; `none` has
    /// none).
    Bridge,
    /// The guest's network namespace (`--network host`).
    Host,
    /// Its own network namespace with loopback only (`--network none`).
    None,
    /// The network namespace of another container (`--network container:<id>`).
    Container(String),
}

/// A network the container is connected to, with the client's endpoint settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Attachment {
    pub network_id: String,
    pub network_name: String,
    pub aliases: Vec<String>,
    pub ipv4: Option<Ipv4Addr>,
    pub mac_address: Option<String>,
    /// `IPAMConfig` as sent, reported by inspect.
    pub ipam_config: Value,
    pub driver_opts: Value,
}

/// An interface of a running container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Interface {
    pub endpoint: Endpoint,
    pub name: String,
    pub dns_names: Vec<String>,
}

/// A legacy link's line in the parent's `/etc/hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinkHost {
    pub alias: String,
    /// The names of the line ([`links::hosts_names`]).
    pub names: String,
    pub address: Ipv4Addr,
}

/// A legacy link of a starting container, resolved against its running child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Linked {
    pub host: LinkHost,
    /// The variables the parent's processes get for it ([`links::env_vars`]).
    pub env: Vec<String>,
}

/// What a running container has.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Active {
    pub interfaces: Vec<Interface>,
    pub ports: Vec<PortBinding>,
    /// Where published ports forward to.
    pub port_target: Option<Ipv4Addr>,
    /// The lines of its legacy links in `/etc/hosts`.
    pub links: Vec<LinkHost>,
}

/// A container's networking state.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NetState {
    pub mode: Mode,
    pub attachments: Vec<Attachment>,
    /// While the container runs with a sandbox of its own.
    pub active: Option<Active>,
}

impl NetState {
    /// No networking (driver without networks).
    pub(crate) fn isolated() -> Self {
        Self {
            mode: Mode::None,
            attachments: Vec::new(),
            active: None,
        }
    }
}

/// `EndpointSettings` as clients send them in `NetworkingConfig.EndpointsConfig` and to
/// `POST /networks/{id}/connect`.
fn parse_endpoint(network: &Network, settings: &Value) -> Result<Attachment, Error> {
    let invalid = |message: String| Error::InvalidParameter(message);
    let aliases = string_list(settings.get("Aliases"));
    if !aliases.is_empty() && network.is_default_bridge() {
        return Err(invalid(
            "network-scoped alias is supported only for containers in user defined networks"
                .to_owned(),
        ));
    }
    let ipam_config = settings.get("IPAMConfig").cloned().unwrap_or(Value::Null);
    let ipv4 = match ipam_config.get("IPv4Address").and_then(Value::as_str) {
        None | Some("") => None,
        Some(text) => Some(
            text.parse::<Ipv4Addr>()
                .map_err(|_| invalid(format!("invalid IPv4 address: {text}")))?,
        ),
    };
    if ipv4.is_some() && !network.user_subnet {
        return Err(invalid(
            "user specified IP address is supported only when connecting to networks with user \
             configured subnets"
                .to_owned(),
        ));
    }
    if ipam_config
        .get("IPv6Address")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return Err(invalid(
            "IPv6 addresses are not supported by Hafen yet".to_owned(),
        ));
    }
    let mac_address = match settings.get("MacAddress").and_then(Value::as_str) {
        None | Some("") => None,
        Some(mac) => {
            if !valid_mac(mac) {
                return Err(invalid(format!("invalid MAC address: {mac}")));
            }
            Some(mac.to_ascii_lowercase())
        }
    };
    Ok(Attachment {
        network_id: network.id.clone(),
        network_name: network.name.clone(),
        aliases,
        ipv4,
        mac_address,
        ipam_config,
        driver_opts: settings.get("DriverOpts").cloned().unwrap_or(Value::Null),
    })
}

/// A unicast MAC address `aa:bb:cc:dd:ee:ff`.
fn valid_mac(mac: &str) -> bool {
    let parts: Vec<&str> = mac.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
        && u8::from_str_radix(parts[0], 16).is_ok_and(|first| first & 1 == 0)
}

/// What `POST /containers/create` decides about networking. `other` resolves the container of
/// `container:<name>`.
pub(crate) fn plan(
    config: &Config,
    host: &mut HostConfig,
    networking_config: Option<&Value>,
    networks: &Networks,
    other: impl Fn(&str) -> Result<String, Error>,
    warnings: &mut Vec<String>,
) -> Result<NetState, Error> {
    let conflict =
        |message: &str| Error::InvalidParameter(format!("conflicting options: {message}"));
    if host.network_mode.is_empty() || host.network_mode == "default" {
        "bridge".clone_into(&mut host.network_mode);
    }
    let endpoints: BTreeMap<String, Value> = networking_config
        .and_then(|c| c.get("EndpointsConfig"))
        .and_then(Value::as_object)
        .map_or_else(BTreeMap::new, |map| {
            map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        });
    if let Some(reference) = host.network_mode.strip_prefix("container:") {
        if !config.hostname.is_empty() {
            return Err(conflict("hostname and the network mode"));
        }
        if !host.port_bindings.is_empty() || host.publish_all_ports {
            return Err(conflict(
                "port publishing and the container type network mode",
            ));
        }
        if !endpoints.is_empty() {
            return Err(conflict(
                "container sharing network namespace with another container cannot be connected \
                 to any other network",
            ));
        }
        return Ok(NetState {
            mode: Mode::Container(other(reference)?),
            attachments: Vec::new(),
            active: None,
        });
    }

    let primary = networks.get(&host.network_mode)?;
    let mode = match primary.driver {
        Driver::Bridge => Mode::Bridge,
        Driver::Host => Mode::Host,
        Driver::Null => Mode::None,
    };
    if mode == Mode::Host && (!host.port_bindings.is_empty() || host.publish_all_ports) {
        warnings.push("Published ports are discarded when using host network mode".to_owned());
    }
    let mut attachments = vec![parse_endpoint(&primary, &Value::Null)?];
    for (name, settings) in &endpoints {
        // The CLI names the default network `default`, as in `NetworkMode`.
        let network = if name == "default" {
            primary.clone()
        } else {
            networks.get(name)?
        };
        let attachment = parse_endpoint(&network, settings)?;
        if network.id == primary.id {
            attachments[0] = attachment;
        } else if mode != Mode::Bridge || network.driver != Driver::Bridge {
            return Err(conflict(
                "container cannot be disconnected from host network or connected to host network",
            ));
        } else if !attachments.iter().any(|a| a.network_id == network.id) {
            attachments.push(attachment);
        }
    }
    Ok(NetState {
        mode,
        attachments,
        active: None,
    })
}

/// The names a container answers to on a user network: its name, aliases, short ID and
/// hostname (Moby's `buildEndpointDNSNames`).
pub(crate) fn dns_names(record: &Record, aliases: &[String]) -> Vec<String> {
    let mut names = vec![record.name.bare()];
    names.extend(aliases.iter().cloned());
    names.push(record.id[..names::SHORT_ID_LEN].to_owned());
    if !record.config.hostname.is_empty() {
        names.push(record.config.hostname.clone());
    }
    let mut seen = std::collections::BTreeSet::new();
    names.retain(|name| seen.insert(name.clone()));
    names
}

fn strings(host: &HostConfig, key: &str) -> Vec<String> {
    string_list(host.extra.get(key))
}

/// The non-empty strings of a JSON list (`null` and other values: none).
fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
}

/// `/etc/hosts` as Docker writes it: loopback and IPv6 defaults, `--add-host` entries, the
/// container's own addresses with its hostname, then the containers it links to.
pub(crate) fn hosts_file(
    config: &Config,
    host: &HostConfig,
    addresses: &[Ipv4Addr],
    linked: &[LinkHost],
    uplink: &Uplink,
) -> Result<String, Error> {
    let mut out = String::from(
        "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\nfe00::\tip6-localnet\n\
         ff00::\tip6-mcastprefix\nff02::1\tip6-allnodes\nff02::2\tip6-allrouters\n",
    );
    for entry in strings(host, "ExtraHosts") {
        let (name, address) = entry
            .split_once('=')
            .or_else(|| entry.split_once(':'))
            .ok_or_else(|| Error::InvalidParameter(format!("invalid extra host: {entry}")))?;
        let address = address
            .strip_prefix('[')
            .and_then(|a| a.strip_suffix(']'))
            .unwrap_or(address);
        let address = if address == "host-gateway" {
            uplink.gateway.map_or_else(
                || {
                    crate::networks::ipam::DEFAULT_BRIDGE_SUBNET
                        .first_host()
                        .to_string()
                },
                |gateway| gateway.to_string(),
            )
        } else {
            address
                .parse::<IpAddr>()
                .map_err(|_| {
                    Error::InvalidParameter(format!("invalid IP address in add-host: {address}"))
                })?
                .to_string()
        };
        if name.is_empty() || name.contains(char::is_whitespace) {
            return Err(Error::InvalidParameter(format!(
                "invalid extra host: {entry}"
            )));
        }
        let _ = writeln!(out, "{address}\t{name}");
    }
    // Moby's `makeHostsRecs`: the full name (a FQDN hostname or one split across hostname and
    // domain name), then the bare hostname if they differ.
    let mut names = config.hostname.clone();
    if !config.domainname.is_empty() {
        names = format!("{names}.{}", config.domainname);
    }
    if let Some((bare, _)) = names.split_once('.') {
        names = format!("{names} {bare}");
    }
    for address in addresses {
        let _ = writeln!(out, "{address}\t{names}");
    }
    for link in linked {
        let _ = writeln!(out, "{}\t{}", link.address, link.names);
    }
    Ok(out)
}

/// `/etc/resolv.conf`: the embedded server on user networks, else `--dns` or the guest's
/// resolvers. `--dns-search` and `--dns-option` apply to both.
pub(crate) fn resolv_conf(host: &HostConfig, embedded: bool, upstream: &[String]) -> String {
    let dns = strings(host, "Dns");
    let search = strings(host, "DnsSearch");
    let user_options = strings(host, "DnsOptions");
    let mut out = String::from("# Generated by Hafen.\n");
    let nameservers: Vec<String> = if embedded {
        vec![EMBEDDED_DNS.to_owned()]
    } else if !dns.is_empty() {
        dns
    } else {
        let usable: Vec<String> = upstream
            .iter()
            .filter(|ns| ns.parse::<IpAddr>().is_ok_and(|ip| !ip.is_loopback()))
            .cloned()
            .collect();
        if usable.is_empty() {
            FALLBACK_NAMESERVERS.iter().map(|&s| s.to_owned()).collect()
        } else {
            usable
        }
    };
    for nameserver in nameservers {
        let _ = writeln!(out, "nameserver {nameserver}");
    }
    let search: Vec<&String> = search.iter().filter(|s| s.as_str() != ".").collect();
    if !search.is_empty() {
        let joined: Vec<&str> = search.iter().map(|s| s.as_str()).collect();
        let _ = writeln!(out, "search {}", joined.join(" "));
    }
    let mut options = Vec::new();
    if embedded && !user_options.iter().any(|o| o.starts_with("ndots:")) {
        options.push("ndots:0".to_owned());
    }
    options.extend(user_options);
    if !options.is_empty() {
        let _ = writeln!(out, "options {}", options.join(" "));
    }
    out
}

/// The sandbox of a container in `mode` with `interfaces`.
fn sandbox_spec(
    record: &Record,
    state: &NetState,
    active: &Active,
    uplink: &Uplink,
) -> Result<SandboxSpec, Error> {
    let interfaces = &active.interfaces;
    let host_network = state.mode == Mode::Host;
    let embedded = interfaces.iter().any(|i| !i.endpoint.default_bridge);
    let addresses: Vec<Ipv4Addr> = interfaces.iter().map(|i| i.endpoint.address).collect();
    let gateway = gateway_interface(interfaces);
    let endpoints = interfaces
        .iter()
        .enumerate()
        .map(|(index, interface)| EndpointSpec {
            bridge: interface.endpoint.bridge.clone(),
            interface: interface.name.clone(),
            mac_address: interface.endpoint.mac_address.clone(),
            address: interface.endpoint.address,
            prefix: interface.endpoint.prefix,
            default_route: Some(index) == gateway,
            network_name: interface.endpoint.network_name.clone(),
            dns_names: interface.dns_names.clone(),
        })
        .collect();
    let dns = strings(&record.host_config, "Dns");
    Ok(SandboxSpec {
        id: record.id.clone(),
        host_network,
        endpoints,
        hostname: format!("{}\n", record.config.hostname),
        hosts: hosts_file(
            &record.config,
            &record.host_config,
            &addresses,
            &active.links,
            uplink,
        )?,
        resolv_conf: resolv_conf(&record.host_config, embedded, &uplink.nameservers),
        embedded_dns: embedded,
        dns_upstream: if embedded { dns } else { Vec::new() },
    })
}

/// The interface the default route and published ports use: the first one on a network that
/// is not internal.
fn gateway_interface(interfaces: &[Interface]) -> Option<usize> {
    interfaces.iter().position(|i| !i.endpoint.internal)
}

/// The container's address on the default bridge network.
fn bridge_address(active: &Active) -> Option<Ipv4Addr> {
    active
        .interfaces
        .iter()
        .find(|interface| interface.endpoint.default_bridge)
        .map(|interface| interface.endpoint.address)
}

/// Moby's endpoint option for the interface's name inside the container (Compose's
/// `interface_name`); without it the interface gets the first free `ethN`.
const IFNAME_OPTION: &str = "com.docker.network.endpoint.ifname";

/// The interface name an endpoint asks for in its `DriverOpts`, if any.
fn requested_interface_name(attachment: &Attachment) -> Option<&str> {
    attachment
        .driver_opts
        .get(IFNAME_OPTION)
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
}

/// Whether Linux accepts `name` for a container's interface: 1 to 15 bytes (`IFNAMSIZ` - 1) of
/// `[A-Za-z0-9_.-]`, not `.`, `..` or the loopback's `lo` (the guest checks the same).
fn valid_interface_name(name: &str) -> bool {
    (1..16).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        && !matches!(name, "." | ".." | "lo")
}

/// The name of the interface for `attachment`, next to `interfaces`: the requested one, or the
/// first `ethN` that neither an interface nor a requested name in `reserved` uses (as Moby's
/// `generateIfaceName`).
fn interface_name(
    attachment: &Attachment,
    interfaces: &[Interface],
    reserved: &[&str],
) -> Result<String, Error> {
    let taken = |name: &str| interfaces.iter().any(|i| i.name == name);
    if let Some(name) = requested_interface_name(attachment) {
        if !valid_interface_name(name) {
            return Err(Error::InvalidParameter(format!(
                "invalid interface name {name:?} in {IFNAME_OPTION} of network {}",
                attachment.network_name
            )));
        }
        if taken(name) {
            return Err(Error::InvalidParameter(format!(
                "interface name {name} of network {} is already used in the container",
                attachment.network_name
            )));
        }
        return Ok(name.to_owned());
    }
    // One of the first `len + reserved + 1` names is free.
    Ok((0..=interfaces.len() + reserved.len())
        .map(|n| format!("eth{n}"))
        .find(|name| !taken(name) && !reserved.contains(&name.as_str()))
        .unwrap_or_default())
}

fn driver_error(error: &NetworkError) -> Error {
    Error::Internal(format!("failed to set up container networking: {error}"))
}

/// How the spec joins networking: the sandbox's namespace, the guest's, or none at all.
pub(super) fn spec_network<'a>(paths: Option<&'a SandboxPaths>, net: &NetState) -> SpecNetwork<'a> {
    match (paths, &net.mode) {
        (None, _) => SpecNetwork::Isolated,
        (Some(paths), Mode::Host) => SpecNetwork::Host(paths),
        (Some(paths), _) => SpecNetwork::Namespace(paths),
    }
}

impl<R: ContainerRuntime, N: NetworkDriver> Containers<R, N> {
    /// The guest's uplink; failures leave it unknown.
    async fn uplink(&self) -> Uplink {
        match self.driver.uplink().await {
            Ok(uplink) => {
                if let Some(subnet) = uplink.subnet {
                    self.networks.avoid(subnet);
                }
                uplink
            }
            Err(error) => {
                tracing::warn!(%error, "cannot read the guest's uplink");
                Uplink::default()
            }
        }
    }

    /// Gives a starting container its sandbox, addresses and published ports. The caller holds
    /// the container's operation lock.
    pub(super) async fn setup_network(&self, container: &Container) -> Result<(), Error> {
        if self.driver.paths(container.id()).is_none() {
            return Ok(());
        }
        let _ops = self.net_ops.lock().await;
        let state = container.net_state();
        if let Mode::Container(reference) = &state.mode {
            let owner = self.networked_container(container.id(), reference)?;
            // The spec, written at create, already joins the owner's namespace by id. A name kept
            // at create because no such container existed then has no namespace in the spec.
            if owner != *reference {
                return Err(Error::NotImplemented(format!(
                    "cannot join the network namespace of container {reference}: it was created \
                     after this container; create this container again"
                )));
            }
            return Ok(());
        }
        // Before anything is allocated; Moby fails the start for the same reasons a little later,
        // when it builds the spec.
        let linked = self.linked(container)?;
        let uplink = self.uplink().await;
        let record = &container.record;
        let mut interfaces = Vec::new();
        if state.mode == Mode::Bridge {
            // Requested names first, so a generated `ethN` never takes one of them.
            let reserved: Vec<&str> = state
                .attachments
                .iter()
                .filter_map(requested_interface_name)
                .collect();
            for attachment in &state.attachments {
                let name = match interface_name(attachment, &interfaces, &reserved) {
                    Ok(name) => name,
                    Err(error) => {
                        self.release(&record.id, &interfaces);
                        return Err(error);
                    }
                };
                match self.networks.allocate(
                    &attachment.network_id,
                    &record.id,
                    &record.name.get(),
                    attachment.ipv4,
                    attachment.mac_address.as_deref(),
                ) {
                    Ok(endpoint) => {
                        let dns_names = if endpoint.default_bridge {
                            Vec::new()
                        } else {
                            dns_names(record, &attachment.aliases)
                        };
                        interfaces.push(Interface {
                            endpoint,
                            name,
                            dns_names,
                        });
                    }
                    Err(error) => {
                        self.release(&record.id, &interfaces);
                        return Err(match error {
                            Error::NoSuchNetwork(_) => {
                                Error::NoSuchNetwork(attachment.network_name.clone())
                            }
                            other => other,
                        });
                    }
                }
            }
        }
        let mut active = Active {
            interfaces,
            links: linked.into_iter().map(|link| link.host).collect(),
            ..Active::default()
        };
        match self.apply(record, &state, &mut active, &uplink, true).await {
            Ok(()) => {
                let networks = self.run_networks(&state, &active);
                let address = bridge_address(&active);
                container.net_mut().active = Some(active);
                self.publish_connections(&record.id, &networks, true);
                if let Some(address) = address {
                    self.update_parents(container, address, &uplink).await;
                }
                Ok(())
            }
            Err(error) => {
                if let Err(error) = self.driver.remove_sandbox(&record.id).await {
                    tracing::warn!(container = %record.id, %error, "cannot remove the sandbox");
                }
                self.release(&record.id, &active.interfaces);
                Err(error)
            }
        }
    }

    /// Pushes networks, sandbox and (with `publish`, or when the target changed) ports to the
    /// driver.
    async fn apply(
        &self,
        record: &Record,
        state: &NetState,
        active: &mut Active,
        uplink: &Uplink,
        publish: bool,
    ) -> Result<(), Error> {
        self.driver
            .configure_networks(self.networks.bridges())
            .await
            .map_err(|error| driver_error(&error))?;
        let spec = sandbox_spec(record, state, active, uplink)?;
        self.driver
            .configure_sandbox(spec)
            .await
            .map_err(|error| driver_error(&error))?;
        let target =
            gateway_interface(&active.interfaces).map(|i| active.interfaces[i].endpoint.address);
        if !publish && target == active.port_target {
            return Ok(());
        }
        let host = &record.host_config;
        let requests = ports::requests(
            &host.port_bindings,
            &record.config.exposed_ports,
            host.publish_all_ports,
        )
        .map_err(Error::InvalidParameter)?;
        if !publish && !active.ports.is_empty() {
            self.driver
                .unpublish(&record.id)
                .await
                .map_err(|error| driver_error(&error))?;
            active.ports.clear();
        }
        active.port_target = target;
        if let Some(target) = target
            && !requests.is_empty()
            && state.mode == Mode::Bridge
        {
            active.ports = self
                .driver
                .publish(&record.id, target, requests)
                .await
                .map_err(|error| Error::Internal(error.to_string()))?;
        }
        Ok(())
    }

    /// The legacy links of `container`, resolved for a start or an exec (Moby's
    /// `addLegacyLinks` and `setupLinkedContainers`): each child must run on the default bridge
    /// network. None unless the container is on that network itself. The errors are system
    /// errors, as in Moby.
    pub(super) fn linked(&self, container: &Container) -> Result<Vec<Linked>, Error> {
        let on_bridge = |state: &NetState| {
            state.mode == Mode::Bridge
                && state
                    .attachments
                    .iter()
                    .any(|a| a.network_name == DEFAULT_NETWORK)
        };
        if !on_bridge(&container.net_state()) {
            return Ok(Vec::new());
        }
        let parent_name = container.record.name.get();
        let children = self.index().links.children(container.id());
        let mut linked = Vec::new();
        for (alias, link) in children {
            let name = links::full_name(&parent_name, &alias);
            let not_running = |child_name: &str| {
                Error::Internal(format!(
                    "Cannot link to a non running container: {child_name} AS {name}"
                ))
            };
            let Ok(child) = self.get_by_id(&link.child) else {
                return Err(not_running(&link.child_name));
            };
            let child_name = child.record.name.get();
            let child_net = child.net_state();
            if !on_bridge(&child_net) {
                return Err(Error::Internal(format!(
                    "Cannot link to {child_name}, as it does not belong to the default network"
                )));
            }
            if !child.state().active() {
                return Err(not_running(&child_name));
            }
            let Some(address) = child_net.active.as_ref().and_then(bridge_address) else {
                return Err(Error::Internal(format!(
                    "container {} not attached to default bridge network",
                    child.id()
                )));
            };
            linked.push(Linked {
                host: LinkHost {
                    names: links::hosts_names(&alias, &child.record.config.hostname, &child_name),
                    alias,
                    address,
                },
                env: links::env_vars(
                    address,
                    &name,
                    &child.record.config.env,
                    &child.record.config.exposed_ports,
                ),
            });
        }
        Ok(linked)
    }

    /// The variables of `container`'s legacy links, for its init process or an exec.
    pub(super) fn link_env(&self, container: &Container) -> Result<Vec<String>, Error> {
        Ok(self
            .linked(container)?
            .into_iter()
            .flat_map(|link| link.env)
            .collect())
    }

    /// Writes the new `address` of the started `child` into the `/etc/hosts` of the running
    /// containers that link to it (Moby's `UpdateHostsEntry` in `addLegacyLinks`). The caller
    /// holds the network lock. Failures are only logged.
    async fn update_parents(&self, child: &Container, address: Ipv4Addr, uplink: &Uplink) {
        let parents = self.index().links.parents(child.id());
        for (parent, alias) in parents {
            let Ok(parent) = self.get_by_id(&parent) else {
                continue;
            };
            let state = parent.net_state();
            let Some(mut active) = state.active.clone() else {
                continue;
            };
            let Some(link) = active.links.iter_mut().find(|link| link.alias == alias) else {
                continue;
            };
            if link.address == address {
                continue;
            }
            link.address = address;
            match self
                .apply(&parent.record, &state, &mut active, uplink, false)
                .await
            {
                Ok(()) => parent.net_mut().active = Some(active),
                Err(error) => {
                    tracing::warn!(container = %parent.id(), %alias, %error, "cannot update /etc/hosts for a link");
                }
            }
        }
    }

    /// Takes the line of the removed link `alias` out of the running `parent`'s `/etc/hosts`.
    /// Failures are only logged, as in Moby.
    pub(super) async fn unlink_network(&self, parent: &Container, alias: &str) {
        let _ops = self.net_ops.lock().await;
        let state = parent.net_state();
        let Some(mut active) = state.active.clone() else {
            return;
        };
        let before = active.links.len();
        active.links.retain(|link| link.alias != alias);
        if active.links.len() == before {
            return;
        }
        let uplink = self.uplink().await;
        match self
            .apply(&parent.record, &state, &mut active, &uplink, false)
            .await
        {
            Ok(()) => parent.net_mut().active = Some(active),
            Err(error) => {
                tracing::debug!(container = %parent.id(), %alias, %error, "could not update network to remove a link");
            }
        }
    }

    fn release(&self, id: &str, interfaces: &[Interface]) {
        for interface in interfaces {
            self.networks.release(&interface.endpoint.network_id, id);
        }
    }

    /// Takes a stopped container's sandbox, addresses and ports away.
    pub(super) async fn teardown_network(&self, container: &Container) {
        let _ops = self.net_ops.lock().await;
        let Some(active) = container.net_mut().active.take() else {
            return;
        };
        let id = container.id();
        let networks = self.run_networks(&container.net_state(), &active);
        if !active.ports.is_empty()
            && let Err(error) = self.driver.unpublish(id).await
        {
            tracing::warn!(container = %id, %error, "cannot unpublish ports");
        }
        if let Err(error) = self.driver.remove_sandbox(id).await {
            tracing::warn!(container = %id, %error, "cannot remove the sandbox");
        }
        self.release(id, &active.interfaces);
        self.publish_connections(id, &networks, false);
    }

    /// Gives a running container's interfaces the DNS names of its current name (after
    /// `rename`, as Moby's `UpdateDNSNames`) and shows the name on its networks' endpoints. The
    /// caller holds the container's operation lock. Without interfaces nothing changes.
    pub(super) async fn rename_network(&self, container: &Container) -> Result<(), Error> {
        let _ops = self.net_ops.lock().await;
        let state = container.net_state();
        let Some(mut active) = state.active.clone() else {
            return Ok(());
        };
        let record = &container.record;
        let mut changed = false;
        for interface in &mut active.interfaces {
            record
                .name
                .bare()
                .clone_into(&mut interface.endpoint.container_name);
            if interface.dns_names.is_empty() {
                continue;
            }
            let aliases = state
                .attachments
                .iter()
                .find(|a| a.network_id == interface.endpoint.network_id)
                .map_or(&[][..], |a| a.aliases.as_slice());
            let names = dns_names(record, aliases);
            if names != interface.dns_names {
                interface.dns_names = names;
                changed = true;
            }
        }
        if changed {
            let uplink = self.uplink().await;
            self.apply(record, &state, &mut active, &uplink, false)
                .await?;
        }
        self.networks
            .rename_endpoints(container.id(), &record.name.get());
        container.net_mut().active = Some(active);
        Ok(())
    }

    /// Pushes the running container's current interfaces to the driver again (after a failed
    /// rename was rolled back). Failures are only logged.
    pub(super) async fn reapply_network(&self, container: &Container) {
        let _ops = self.net_ops.lock().await;
        let state = container.net_state();
        let Some(mut active) = state.active.clone() else {
            return;
        };
        let uplink = self.uplink().await;
        if let Err(error) = self
            .apply(&container.record, &state, &mut active, &uplink, false)
            .await
        {
            tracing::warn!(container = %container.id(), %error, "cannot restore the sandbox");
        }
        self.networks
            .rename_endpoints(container.id(), &container.record.name.get());
    }

    /// `POST /networks/{id}/connect`.
    pub async fn connect(
        &self,
        network: &str,
        reference: &str,
        settings: &Value,
    ) -> Result<(), Error> {
        let network = self.networks.get(network)?;
        let container = self.get(reference)?;
        let _container_ops = container.ops.lock().await;
        let _ops = self.net_ops.lock().await;
        let state = container.net_state();
        if state.mode != Mode::Bridge || network.driver != Driver::Bridge {
            return Err(Error::Forbidden(
                "container sharing network namespace with another container or host cannot be \
                 connected to any other network"
                    .to_owned(),
            ));
        }
        let name = container.record.name.bare();
        if state.attachments.iter().any(|a| a.network_id == network.id) {
            return Err(Error::Forbidden(format!(
                "endpoint with name {name} already exists in network {}",
                network.name
            )));
        }
        let attachment = parse_endpoint(&network, settings)?;
        let mut next = state.clone();
        next.attachments.push(attachment.clone());
        let running = state.active.is_some();
        if let Some(mut active) = state.active.clone() {
            let name = interface_name(&attachment, &active.interfaces, &[])?;
            let endpoint = self.networks.allocate(
                &network.id,
                container.id(),
                &container.record.name.get(),
                attachment.ipv4,
                attachment.mac_address.as_deref(),
            )?;
            let dns_names = if endpoint.default_bridge {
                Vec::new()
            } else {
                dns_names(&container.record, &attachment.aliases)
            };
            let interface = Interface {
                endpoint,
                name,
                dns_names,
            };
            active.interfaces.push(interface.clone());
            let uplink = self.uplink().await;
            if let Err(error) = self
                .apply(&container.record, &next, &mut active, &uplink, false)
                .await
            {
                self.release(container.id(), std::slice::from_ref(&interface));
                return Err(error);
            }
            next.active = Some(active);
        }
        *container.net_mut() = next;
        self.persist(&container);
        tracing::info!(container = %container.id(), network = %network.name, "connected");
        if running {
            self.publish_connections(container.id(), &[NetworkRef::from(&network)], true);
        }
        Ok(())
    }

    /// `POST /networks/{id}/disconnect`.
    pub async fn disconnect(&self, network: &str, reference: &str) -> Result<(), Error> {
        let network = self.networks.get(network)?;
        let container = self.get(reference)?;
        let _container_ops = container.ops.lock().await;
        let _ops = self.net_ops.lock().await;
        let state = container.net_state();
        if state.mode != Mode::Bridge {
            return Err(Error::Forbidden(
                "container cannot be disconnected from host network or connected to host network"
                    .to_owned(),
            ));
        }
        if !state.attachments.iter().any(|a| a.network_id == network.id) {
            return Err(Error::Forbidden(format!(
                "container {} is not connected to network {}",
                container.id(),
                network.name
            )));
        }
        let mut next = state.clone();
        next.attachments.retain(|a| a.network_id != network.id);
        let running = state.active.is_some();
        if let Some(mut active) = state.active.clone() {
            let removed: Vec<Interface> = active
                .interfaces
                .iter()
                .filter(|i| i.endpoint.network_id == network.id)
                .cloned()
                .collect();
            active
                .interfaces
                .retain(|i| i.endpoint.network_id != network.id);
            let uplink = self.uplink().await;
            self.apply(&container.record, &next, &mut active, &uplink, false)
                .await?;
            self.release(container.id(), &removed);
            next.active = Some(active);
        }
        *container.net_mut() = next;
        self.persist(&container);
        tracing::info!(container = %container.id(), network = %network.name, "disconnected");
        if running {
            self.publish_connections(container.id(), &[NetworkRef::from(&network)], false);
        }
        Ok(())
    }

    /// Moby's `getNetworkedContainer` when a container with `container:<reference>` starts: the
    /// id of the running container whose network namespace it joins.
    fn networked_container(&self, id: &str, reference: &str) -> Result<String, Error> {
        let other = self.get(reference).map_err(|error| match error {
            // A system error: the name was only checked at create, as in Moby.
            Error::NoSuchContainer(_) => {
                Error::Internal(format!("joining network namespace of container: {error}"))
            }
            other => other,
        })?;
        if other.id() == id {
            return Err(Error::InvalidParameter(
                "cannot join own network namespace".to_owned(),
            ));
        }
        let state = other.state();
        if !state.active() {
            return Err(Error::Conflict(format!(
                "cannot join network namespace of a non running container: container {} is {}",
                other.record.name.get().trim_start_matches('/'),
                state.status.as_str()
            )));
        }
        if state.status == Status::Restarting {
            return Err(Error::Conflict(format!(
                "cannot join network namespace of container: Container {reference} is restarting, wait \
                 until the container is running"
            )));
        }
        Ok(other.id().to_owned())
    }

    /// Where the container's network namespace and files are (another container's with
    /// `container:<id>`); `None` without networking.
    pub(crate) fn sandbox_paths(&self, id: &str, state: &NetState) -> Option<SandboxPaths> {
        match &state.mode {
            Mode::Container(other) => self.driver.paths(&self.namespace_owner(other)?),
            _ => self.driver.paths(id),
        }
    }

    /// The container that owns the network namespace `container:<other>` joins: `other`, or
    /// the one it shares its own namespace with, along the chain (as Moby joins the namespace
    /// of `other`'s process, wherever that is).
    fn namespace_owner(&self, other: &str) -> Option<String> {
        let mut owner = other.to_owned();
        let mut visited = HashSet::new();
        // Only pinned IDs are eligible for guest paths. Unresolved names are kept for
        // validation at start, never interpolated into a bind mount or namespace path.
        while visited.insert(owner.clone()) {
            let container = self.get_by_id(&owner).ok()?;
            let Mode::Container(next) = container.net_state().mode else {
                return Some(owner);
            };
            owner = next;
        }
        None
    }

    /// Plans a new container's networking (`POST /containers/create`): checks its network
    /// mode, networks and port bindings, and exposes the published ports.
    pub(super) fn prepare_network(
        &self,
        id: &str,
        config: &mut Config,
        host: &mut HostConfig,
        networking_config: Option<&Value>,
        warnings: &mut Vec<String>,
    ) -> Result<NetState, Error> {
        let networking = self.driver.paths(id).is_some();
        let net = if networking {
            plan(
                config,
                host,
                networking_config,
                &self.networks,
                // As Moby's `adaptSharedNamespaceContainer`: an existing container is pinned by
                // id, any other reference is kept and checked at start.
                |reference| match self.get(reference) {
                    Ok(other) => Ok(other.id().to_owned()),
                    Err(Error::NoSuchContainer(_)) => Ok(reference.to_owned()),
                    Err(error) => Err(error),
                },
                warnings,
            )?
        } else {
            NetState::isolated()
        };
        for key in host.port_bindings.keys() {
            let port: ports::Port = key.parse().map_err(Error::InvalidParameter)?;
            config
                .exposed_ports
                .entry(port.to_string())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
        }
        if networking {
            // Rejects bad bindings now rather than at start.
            ports::requests(
                &host.port_bindings,
                &config.exposed_ports,
                host.publish_all_ports,
            )
            .map_err(Error::InvalidParameter)?;
        }
        // After `plan`: an explicit hostname conflicts with `container:` mode, the default not.
        if config.hostname.is_empty() {
            id[..names::SHORT_ID_LEN].clone_into(&mut config.hostname);
        }
        Ok(net)
    }

    /// The networks.
    #[must_use]
    pub fn networks(&self) -> &Networks {
        &self.networks
    }

    /// `DELETE /networks/{id}`: removes the network and its bridge in the guest.
    pub async fn remove_network(&self, reference: &str) -> Result<(), Error> {
        let _ops = self.net_ops.lock().await;
        let network = self.networks.remove(reference)?;
        if self.driver.paths(&network.id).is_some()
            && let Err(error) = self
                .driver
                .configure_networks(self.networks.bridges())
                .await
        {
            // The bridge goes with the VM, or with the next change.
            tracing::debug!(network = %network.name, %error, "cannot remove the bridge now");
        }
        self.network_destroyed(&network);
        Ok(())
    }
}

/// `NetworkSettings` of inspect.
pub(crate) fn settings(
    record: &Record,
    state: &NetState,
    paths: Option<&SandboxPaths>,
    running: bool,
) -> Value {
    let active = state.active.as_ref().filter(|_| running);
    let mut networks = serde_json::Map::new();
    for attachment in &state.attachments {
        let interface = active.and_then(|a| {
            a.interfaces
                .iter()
                .find(|i| i.endpoint.network_id == attachment.network_id)
        });
        networks.insert(
            attachment.network_name.clone(),
            endpoint_settings(attachment, interface),
        );
    }
    let bridge = active.and_then(|a| a.interfaces.iter().find(|i| i.endpoint.default_bridge));
    let field = |f: &dyn Fn(&Interface) -> Value, zero: Value| bridge.map_or(zero, f);
    let ports = match active {
        Some(active) => ports::settings(&record.config.exposed_ports, &active.ports),
        None => json!({}),
    };
    json!({
        "Bridge": "",
        "SandboxID": if active.is_some() { record.id.clone() } else { String::new() },
        "SandboxKey": active.and(paths).map_or_else(String::new, |p| p.netns.clone()),
        "Ports": ports,
        "HairpinMode": false,
        "LinkLocalIPv6Address": "",
        "LinkLocalIPv6PrefixLen": 0,
        "SecondaryIPAddresses": null,
        "SecondaryIPv6Addresses": null,
        "EndpointID": field(&|i| json!(i.endpoint.id), json!("")),
        "Gateway": field(&|i| json!(i.endpoint.gateway.to_string()), json!("")),
        "GlobalIPv6Address": "",
        "GlobalIPv6PrefixLen": 0,
        "IPAddress": field(&|i| json!(i.endpoint.address.to_string()), json!("")),
        "IPPrefixLen": field(&|i| json!(i.endpoint.prefix), json!(0)),
        "IPv6Gateway": "",
        "MacAddress": field(&|i| json!(i.endpoint.mac_address), json!("")),
        "Networks": networks,
    })
}

/// `EndpointSettings` of one network.
fn endpoint_settings(attachment: &Attachment, interface: Option<&Interface>) -> Value {
    let text = |f: &dyn Fn(&Interface) -> String| interface.map_or_else(String::new, f);
    json!({
        "IPAMConfig": attachment.ipam_config,
        "Links": null,
        "Aliases": if attachment.aliases.is_empty() { Value::Null } else { json!(attachment.aliases) },
        "MacAddress": text(&|i| i.endpoint.mac_address.clone()),
        "DriverOpts": attachment.driver_opts,
        "NetworkID": attachment.network_id,
        "EndpointID": text(&|i| i.endpoint.id.clone()),
        "Gateway": text(&|i| i.endpoint.gateway.to_string()),
        "IPAddress": text(&|i| i.endpoint.address.to_string()),
        "IPPrefixLen": interface.map_or(0, |i| i.endpoint.prefix),
        "IPv6Gateway": "",
        "GlobalIPv6Address": "",
        "GlobalIPv6PrefixLen": 0,
        "DNSNames": interface
            .filter(|i| !i.dns_names.is_empty())
            .map_or(Value::Null, |i| json!(i.dns_names)),
    })
}

/// `NetworkSettings.Networks` and `Ports` of the container list.
pub(crate) fn summary(record: &Record, state: &NetState, running: bool) -> (Value, Vec<Value>) {
    let settings = settings(record, state, None, running);
    let ports = match state.active.as_ref().filter(|_| running) {
        Some(active) => ports::summary(&record.config.exposed_ports, &active.ports),
        None => Vec::new(),
    };
    (settings["Networks"].clone(), ports)
}

/// The published and exposed ports of the container list as short texts
/// ([`ports::display`]); none unless the container runs with a sandbox of its own.
pub(crate) fn display_ports(record: &Record, state: &NetState, running: bool) -> Vec<String> {
    match state.active.as_ref().filter(|_| running) {
        Some(active) => ports::display(&record.config.exposed_ports, &active.ports),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(extra: Value) -> HostConfig {
        serde_json::from_value(extra).expect("host config")
    }

    #[test]
    fn resolv_conf_like_docker() {
        let upstream = vec!["192.168.64.1".to_owned()];
        assert_eq!(
            resolv_conf(&HostConfig::default(), false, &upstream),
            "# Generated by Hafen.\nnameserver 192.168.64.1\n"
        );
        assert_eq!(
            resolv_conf(&HostConfig::default(), true, &upstream),
            "# Generated by Hafen.\nnameserver 127.0.0.11\noptions ndots:0\n"
        );
        assert_eq!(
            resolv_conf(&HostConfig::default(), false, &["127.0.0.53".to_owned()]),
            "# Generated by Hafen.\nnameserver 8.8.8.8\nnameserver 8.8.4.4\n"
        );
        let custom = host(json!({
            "Dns": ["1.1.1.1"], "DnsSearch": ["corp.example"], "DnsOptions": ["ndots:2", "edns0"],
        }));
        assert_eq!(
            resolv_conf(&custom, false, &upstream),
            "# Generated by Hafen.\nnameserver 1.1.1.1\nsearch corp.example\noptions ndots:2 edns0\n"
        );
        assert_eq!(
            resolv_conf(&custom, true, &upstream),
            "# Generated by Hafen.\nnameserver 127.0.0.11\nsearch corp.example\noptions ndots:2 edns0\n"
        );
    }

    #[test]
    fn hosts_file_like_docker() {
        let config = Config {
            hostname: "web".to_owned(),
            ..Config::default()
        };
        let extra = host(json!({"ExtraHosts": [
            "db:10.0.0.5", "v6=::1", "host.docker.internal:host-gateway",
        ]}));
        let uplink = Uplink {
            gateway: Some(Ipv4Addr::new(192, 168, 64, 1)),
            ..Uplink::default()
        };
        let hosts = hosts_file(
            &config,
            &extra,
            &[Ipv4Addr::new(172, 18, 0, 2)],
            &[],
            &uplink,
        )
        .expect("hosts");
        assert_eq!(
            hosts,
            "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n\
             fe00::\tip6-localnet\nff00::\tip6-mcastprefix\nff02::1\tip6-allnodes\n\
             ff02::2\tip6-allrouters\n10.0.0.5\tdb\n::1\tv6\n\
             192.168.64.1\thost.docker.internal\n172.18.0.2\tweb\n"
        );
        let domain = Config {
            hostname: "web".to_owned(),
            domainname: "example.org".to_owned(),
            ..Config::default()
        };
        let hosts = hosts_file(
            &domain,
            &HostConfig::default(),
            &[Ipv4Addr::new(10, 0, 0, 2)],
            &[],
            &Uplink::default(),
        )
        .expect("hosts");
        assert!(
            hosts.ends_with("10.0.0.2\tweb.example.org web\n"),
            "{hosts}"
        );
        // Moby's TestRunHostnameFQDN: a FQDN hostname gets its bare name too.
        let fqdn = Config {
            hostname: "foobar.example.com".to_owned(),
            ..Config::default()
        };
        let hosts = hosts_file(
            &fqdn,
            &HostConfig::default(),
            &[Ipv4Addr::new(10, 0, 0, 2)],
            &[],
            &Uplink::default(),
        )
        .expect("hosts");
        assert!(
            hosts.ends_with("10.0.0.2\tfoobar.example.com foobar\n"),
            "{hosts}"
        );
        let bad = host(json!({"ExtraHosts": ["nohost"]}));
        assert!(hosts_file(&config, &bad, &[], &[], &uplink).is_err());
        let bad = host(json!({"ExtraHosts": ["x:not-an-ip"]}));
        assert!(hosts_file(&config, &bad, &[], &[], &uplink).is_err());
    }

    #[test]
    fn macs() {
        assert!(valid_mac("02:42:ac:11:00:02"));
        assert!(!valid_mac("01:42:ac:11:00:02"), "multicast");
        assert!(!valid_mac("02:42:ac:11:00"));
        assert!(!valid_mac("02:42:ac:11:00:zz"));
    }

    #[test]
    fn plans_network_modes() {
        let networks = Networks::new();
        let user = networks
            .create(serde_json::from_value(json!({"Name": "n"})).expect("body"))
            .expect("created");
        let no_other = |r: &str| Err(Error::NoSuchContainer(r.to_owned()));
        let plan_for = |mode: &str, endpoints: Value, ports: bool| {
            let mut host = HostConfig {
                network_mode: mode.to_owned(),
                publish_all_ports: ports,
                ..HostConfig::default()
            };
            let mut warnings = Vec::new();
            let networking = json!({"EndpointsConfig": endpoints});
            plan(
                &Config::default(),
                &mut host,
                Some(&networking),
                &networks,
                |r| {
                    if r == "other" {
                        Ok("o".repeat(64))
                    } else {
                        no_other(r)
                    }
                },
                &mut warnings,
            )
            .map(|state| (state, host.network_mode, warnings))
        };

        let (state, mode, _) = plan_for("default", json!({"default": {}}), false).expect("bridge");
        assert_eq!(mode, "bridge");
        assert_eq!(state.mode, Mode::Bridge);
        assert_eq!(state.attachments[0].network_name, "bridge");

        let (state, _, _) = plan_for(
            "n",
            json!({"n": {"Aliases": ["web"], "IPAMConfig": null}, "bridge": {}}),
            false,
        )
        .expect("user network");
        assert_eq!(state.attachments.len(), 2);
        assert_eq!(state.attachments[0].network_id, user);
        assert_eq!(state.attachments[0].aliases, ["web"]);
        assert_eq!(state.attachments[1].network_name, "bridge");

        let (state, _, warnings) = plan_for("host", json!({}), true).expect("host");
        assert_eq!(state.mode, Mode::Host);
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            plan_for("none", json!({}), false).expect("none").0.mode,
            Mode::None
        );
        let (state, _, _) = plan_for("container:other", json!({}), false).expect("container");
        assert_eq!(state.mode, Mode::Container("o".repeat(64)));

        for (mode, endpoints, ports) in [
            ("missing", json!({}), false),
            ("bridge", json!({"bridge": {"Aliases": ["x"]}}), false),
            ("bridge", json!({"missing": {}}), false),
            (
                "n",
                json!({"n": {"IPAMConfig": {"IPv4Address": "172.18.0.9"}}}),
                false,
            ),
            ("host", json!({"n": {}}), false),
            ("container:other", json!({}), true),
            ("container:missing", json!({}), false),
        ] {
            assert!(
                plan_for(mode, endpoints.clone(), ports).is_err(),
                "{mode} {endpoints}"
            );
        }
    }
}
