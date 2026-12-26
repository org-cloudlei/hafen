//! Docker networks (`docker network …`) with the `bridge` driver, CNI-free: the daemon keeps
//! the state (networks, IPAM, endpoints), the guest builds one Linux bridge per network and a
//! veth pair per container endpoint ([`driver`]).
//!
//! As in Docker, the predefined networks `bridge` (`docker0`, `172.17.0.0/16`), `host` and
//! `none` always exist; user-defined networks get the next free subnet of Docker's default
//! pools ([`ipam`]). Containers get their addresses when they start and give them back when
//! they stop, so a network's endpoints are its running containers.
//!
//! State is kept in memory and every network written through to a [`NetworkStore`] (`hafend`:
//! the state database), from which [`Networks::load`] reads them again; the predefined networks
//! keep their IDs across restarts, as in Docker. Endpoints are not stored: a container gets its
//! addresses again when it starts.

pub mod driver;
pub mod ipam;
pub mod ports;

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use hafen_core::state::NetworkRow;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use self::driver::BridgeSpec;
use self::ipam::{Ipv4Net, Pool};
use crate::containers::Error;
use crate::containers::names;
use crate::query::Filters;
use crate::serde_util::null_default;
use crate::time::rfc3339_nanos;

/// The predefined networks; they cannot be created or removed.
pub const PREDEFINED: [&str; 3] = ["bridge", "host", "none"];

/// Name of the default network's bridge.
pub const DEFAULT_BRIDGE: &str = "docker0";

pub use self::ipam::VZ_NAT_SUBNET;

const OPT_BRIDGE_NAME: &str = "com.docker.network.bridge.name";
const OPT_MTU: &str = "com.docker.network.driver.mtu";
const OPT_MASQUERADE: &str = "com.docker.network.bridge.enable_ip_masquerade";
// VZ can deliver full-size IPv4 datagrams from the Mac. Keep them intact through
// the bridge and veth pair. The guest limits the outbound default route separately.
const DEFAULT_MTU: u32 = 65_535;
const MAX_IFNAME_LEN: usize = 15;

/// A network driver, as `Driver` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Driver {
    Bridge,
    Host,
    Null,
}

impl Driver {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bridge => "bridge",
            Self::Host => "host",
            Self::Null => "null",
        }
    }
}

/// One IPAM configuration of a network, as configured or allocated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpamConfig {
    pub subnet: Ipv4Net,
    pub ip_range: Option<Ipv4Net>,
    pub gateway: Ipv4Addr,
    pub aux: BTreeMap<String, Ipv4Addr>,
}

/// A network (also its document in the state database).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors Docker's network, whose flags are separate fields"
)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub created: SystemTime,
    pub driver: Driver,
    pub internal: bool,
    pub attachable: bool,
    pub options: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
    pub ipam_options: BTreeMap<String, String>,
    pub ipam: Option<IpamConfig>,
    /// The subnet was given by the user, so containers may ask for addresses (`--ip`).
    pub user_subnet: bool,
    /// The guest's bridge device.
    pub bridge: String,
    pub mtu: u32,
    pub masquerade: bool,
}

impl Network {
    #[must_use]
    pub fn predefined(&self) -> bool {
        PREDEFINED.contains(&self.name.as_str())
    }

    /// Whether this is the default `bridge` network (no embedded DNS, legacy fields).
    #[must_use]
    pub fn is_default_bridge(&self) -> bool {
        self.driver == Driver::Bridge && self.bridge == DEFAULT_BRIDGE
    }

    fn bridge_spec(&self) -> Option<BridgeSpec> {
        let ipam = self.ipam.as_ref()?;
        (self.driver == Driver::Bridge).then(|| BridgeSpec {
            bridge: self.bridge.clone(),
            subnet: ipam.subnet,
            gateway: ipam.gateway,
            internal: self.internal,
            masquerade: self.masquerade && !self.internal,
            mtu: self.mtu,
        })
    }
}

/// A container's interface on a network, while the container runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub id: String,
    pub network_id: String,
    pub network_name: String,
    /// Without the leading `/`.
    pub container_name: String,
    pub address: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
    pub mac_address: String,
    pub bridge: String,
    pub internal: bool,
    /// The network is the default `bridge` network.
    pub default_bridge: bool,
}

#[derive(Debug)]
struct Entry {
    network: Network,
    pool: Option<Pool>,
    /// By container ID.
    endpoints: BTreeMap<String, Endpoint>,
}

#[derive(Debug)]
struct Store {
    /// In creation order.
    entries: Vec<Entry>,
    /// Subnets networks must not use (the guest's uplink).
    avoid: Vec<Ipv4Net>,
}

impl Store {
    fn position(&self, reference: &str) -> Result<usize, Error> {
        let not_found = || Error::NoSuchNetwork(reference.to_owned());
        if reference.is_empty() {
            return Err(not_found());
        }
        if let Some(i) = self.entries.iter().position(|e| e.network.id == reference) {
            return Ok(i);
        }
        if let Some(i) = self
            .entries
            .iter()
            .position(|e| e.network.name == reference)
        {
            return Ok(i);
        }
        let matches: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.network.id.starts_with(reference))
            .map(|(i, _)| i)
            .collect();
        match matches.as_slice() {
            [i] => Ok(*i),
            [] => Err(not_found()),
            many => Err(Error::InvalidParameter(format!(
                "network {reference} is ambiguous ({} matches found based on ID prefix)",
                many.len()
            ))),
        }
    }

    fn subnets(&self) -> Vec<Ipv4Net> {
        self.entries
            .iter()
            .filter_map(|e| e.network.ipam.as_ref().map(|ipam| ipam.subnet))
            .chain(self.avoid.iter().copied())
            .collect()
    }
}

/// The body of `POST /networks/create` (`network.CreateRequest`).
#[derive(Debug, Clone, Default, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the Moby type, whose flags are separate JSON fields"
)]
#[serde(rename_all = "PascalCase")]
pub struct CreateNetwork {
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub driver: String,
    #[serde(default, deserialize_with = "null_default")]
    pub scope: String,
    #[serde(default)]
    pub internal: bool,
    #[serde(default)]
    pub attachable: bool,
    #[serde(default)]
    pub ingress: bool,
    #[serde(default)]
    pub config_only: bool,
    #[serde(default)]
    pub config_from: Option<Value>,
    #[serde(default, rename = "IPAM")]
    pub ipam: Option<IpamBody>,
    #[serde(default, rename = "EnableIPv4")]
    pub enable_ipv4: Option<bool>,
    #[serde(default, rename = "EnableIPv6")]
    pub enable_ipv6: Option<bool>,
    #[serde(default, deserialize_with = "null_default")]
    pub options: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "null_default")]
    pub labels: BTreeMap<String, String>,
}

/// `network.IPAM`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct IpamBody {
    #[serde(default, deserialize_with = "null_default")]
    pub driver: String,
    #[serde(default, deserialize_with = "null_default")]
    pub config: Vec<IpamConfigBody>,
    #[serde(default, deserialize_with = "null_default")]
    pub options: BTreeMap<String, String>,
}

/// `network.IPAMConfig`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct IpamConfigBody {
    #[serde(default, deserialize_with = "null_default")]
    pub subnet: String,
    #[serde(default, rename = "IPRange", deserialize_with = "null_default")]
    pub ip_range: String,
    #[serde(default, deserialize_with = "null_default")]
    pub gateway: String,
    #[serde(default, deserialize_with = "null_default")]
    pub auxiliary_addresses: BTreeMap<String, String>,
}

/// Persistent storage of networks. The methods block briefly (a local SQLite write).
pub trait NetworkStore: Send + Sync + 'static {
    /// Every stored network.
    fn load(&self) -> Result<Vec<NetworkRow>, String>;

    /// Stores a network (or replaces it).
    fn put(&self, row: &NetworkRow) -> Result<(), String>;

    /// Forgets a network.
    fn remove(&self, id: &str) -> Result<(), String>;
}

impl NetworkStore for hafen_core::state::Store {
    fn load(&self) -> Result<Vec<NetworkRow>, String> {
        self.networks().map_err(|e| e.to_string())
    }

    fn put(&self, row: &NetworkRow) -> Result<(), String> {
        self.put_network(row).map_err(|e| e.to_string())
    }

    fn remove(&self, id: &str) -> Result<(), String> {
        self.delete_network(id).map(drop).map_err(|e| e.to_string())
    }
}

/// All networks of the daemon.
pub struct Networks {
    store: Mutex<Store>,
    /// Where networks are written through to; `None`: kept in memory only.
    persist: Option<Arc<dyn NetworkStore>>,
}

impl std::fmt::Debug for Networks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Networks")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

impl Default for Networks {
    fn default() -> Self {
        Self::new()
    }
}

fn random_id() -> Result<String, Error> {
    names::random_id().map_err(|error| Error::Internal(error.to_string()))
}

impl Networks {
    /// The predefined networks.
    ///
    /// # Panics
    ///
    /// If the system cannot produce random IDs.
    #[must_use]
    pub fn new() -> Self {
        let created = SystemTime::now();
        let id = || names::random_id().expect("the system provides random numbers");
        let subnet = ipam::DEFAULT_BRIDGE_SUBNET;
        let gateway = subnet.first_host();
        let base = |name: &str, driver| Network {
            id: id(),
            name: name.to_owned(),
            created,
            driver,
            internal: false,
            attachable: false,
            options: BTreeMap::new(),
            labels: BTreeMap::new(),
            ipam_options: BTreeMap::new(),
            ipam: None,
            user_subnet: false,
            bridge: String::new(),
            mtu: DEFAULT_MTU,
            masquerade: false,
        };
        let bridge = Network {
            options: [
                ("com.docker.network.bridge.default_bridge", "true"),
                ("com.docker.network.bridge.enable_icc", "true"),
                (OPT_MASQUERADE, "true"),
                ("com.docker.network.bridge.host_binding_ipv4", "0.0.0.0"),
                (OPT_BRIDGE_NAME, DEFAULT_BRIDGE),
                (OPT_MTU, &DEFAULT_MTU.to_string()),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
            ipam: Some(IpamConfig {
                subnet,
                ip_range: None,
                gateway,
                aux: BTreeMap::new(),
            }),
            bridge: DEFAULT_BRIDGE.to_owned(),
            masquerade: true,
            ..base("bridge", Driver::Bridge)
        };
        let pool = Pool::new(subnet, gateway, None, []).expect("the default subnet is valid");
        let entry = |network, pool| Entry {
            network,
            pool,
            endpoints: BTreeMap::new(),
        };
        Self {
            store: Mutex::new(Store {
                entries: vec![
                    entry(bridge, Some(pool)),
                    entry(base("host", Driver::Host), None),
                    entry(base("none", Driver::Null), None),
                ],
                avoid: vec![VZ_NAT_SUBNET],
            }),
            persist: None,
        }
    }

    /// The networks in `persist`, kept there: the predefined ones with their stored IDs (stored
    /// now if they are not yet), and the user's networks with their subnets. Rows that cannot be
    /// read are logged and skipped.
    pub fn load(persist: Arc<dyn NetworkStore>) -> Result<Self, String> {
        let mut networks = Self::new();
        let mut stored: Vec<Network> = Vec::new();
        for row in persist.load()? {
            match serde_json::from_str::<Network>(&row.config) {
                Ok(network) if network.id == row.id && network.name == row.name => {
                    stored.push(network);
                }
                Ok(_) => {
                    tracing::error!(network = %row.id, "skipping a stored network whose ID or name does not match");
                }
                Err(error) => {
                    tracing::error!(network = %row.id, %error, "skipping a stored network");
                }
            }
        }
        stored.sort_by_key(|network| network.created);
        {
            let store = networks
                .store
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner);
            for network in stored {
                if let Some(entry) = store
                    .entries
                    .iter_mut()
                    .find(|entry| entry.network.name == network.name)
                {
                    if entry.network.predefined() {
                        entry.network.id = network.id;
                        entry.network.created = network.created;
                    } else {
                        tracing::error!(network = %network.name, "skipping a second stored network of this name");
                    }
                    continue;
                }
                let pool = match network.ipam.as_ref().map(|config| {
                    Pool::new(
                        config.subnet,
                        config.gateway,
                        config.ip_range,
                        config.aux.values().copied(),
                    )
                }) {
                    Some(Ok(pool)) => Some(pool),
                    None => None,
                    Some(Err(error)) => {
                        tracing::error!(network = %network.name, %error, "skipping a stored network");
                        continue;
                    }
                };
                store.entries.push(Entry {
                    network,
                    pool,
                    endpoints: BTreeMap::new(),
                });
            }
        }
        networks.persist = Some(persist);
        let predefined: Vec<Network> = networks
            .store()
            .entries
            .iter()
            .filter(|entry| entry.network.predefined())
            .map(|entry| entry.network.clone())
            .collect();
        for network in &predefined {
            networks.save(network);
        }
        tracing::info!(
            networks = networks.store().entries.len(),
            "loaded the stored networks"
        );
        Ok(networks)
    }

    /// Writes `network` to the store, if there is one.
    fn save(&self, network: &Network) {
        let Some(persist) = &self.persist else {
            return;
        };
        let row = serde_json::to_string(network)
            .map_err(|error| error.to_string())
            .and_then(|config| {
                persist.put(&NetworkRow {
                    id: network.id.clone(),
                    name: network.name.clone(),
                    config,
                })
            });
        if let Err(error) = row {
            tracing::warn!(network = %network.name, %error, "could not store the network");
        }
    }

    /// Deletes `network` from the store, if there is one.
    fn forget(&self, network: &Network) {
        if let Some(persist) = &self.persist
            && let Err(error) = persist.remove(&network.id)
        {
            tracing::warn!(network = %network.name, %error, "could not delete the stored network");
        }
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps networks out of `subnet` from now on (the guest's uplink).
    pub fn avoid(&self, subnet: Ipv4Net) {
        let mut store = self.store();
        if !store.avoid.contains(&subnet) {
            store.avoid.push(subnet);
        }
    }

    /// Finds a network as Docker does: full ID, name, then a unique ID prefix.
    pub fn get(&self, reference: &str) -> Result<Network, Error> {
        let store = self.store();
        let i = store.position(reference)?;
        Ok(store.entries[i].network.clone())
    }

    /// The endpoints of a network, by container ID.
    pub fn endpoints(&self, reference: &str) -> Result<BTreeMap<String, Endpoint>, Error> {
        let store = self.store();
        let i = store.position(reference)?;
        Ok(store.entries[i].endpoints.clone())
    }

    /// `POST /networks/create`: returns the new network's ID.
    pub fn create(&self, body: CreateNetwork) -> Result<String, Error> {
        let invalid = Error::InvalidParameter;
        let Checked {
            name,
            ipam_body,
            mtu,
            masquerade,
        } = check_create(&body)?;
        let id = random_id()?;
        let mut store = self.store();
        if store.entries.iter().any(|e| e.network.name == name) {
            return Err(Error::Conflict(format!(
                "network with name {name} already exists"
            )));
        }
        let bridge = match body.options.get(OPT_BRIDGE_NAME) {
            None => format!("br-{}", &id[..12]),
            Some(bridge) => {
                if bridge.is_empty()
                    || bridge.len() > MAX_IFNAME_LEN
                    || !bridge
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                {
                    return Err(invalid(format!("invalid bridge name: {bridge}")));
                }
                bridge.clone()
            }
        };
        if store.entries.iter().any(|e| e.network.bridge == bridge) {
            return Err(Error::Forbidden(format!(
                "bridge name {bridge} is used by another network"
            )));
        }
        let taken = store.subnets();
        let (config, user_subnet) = if let Some(config) = ipam_body.config.first() {
            (ipam_config(config, &taken)?, true)
        } else {
            let subnet = ipam::next_subnet(&taken).ok_or_else(|| {
                Error::Forbidden(
                    "all predefined address pools have been fully subnetted".to_owned(),
                )
            })?;
            let config = IpamConfig {
                subnet,
                ip_range: None,
                gateway: subnet.first_host(),
                aux: BTreeMap::new(),
            };
            (config, false)
        };
        let pool = Pool::new(
            config.subnet,
            config.gateway,
            config.ip_range,
            config.aux.values().copied(),
        )
        .map_err(invalid)?;
        let network = Network {
            id: id.clone(),
            name,
            created: SystemTime::now(),
            driver: Driver::Bridge,
            internal: body.internal,
            attachable: body.attachable,
            options: body.options,
            labels: body.labels,
            ipam_options: ipam_body.options,
            ipam: Some(config),
            user_subnet,
            bridge,
            mtu,
            masquerade,
        };
        tracing::info!(network = %network.name, id = %id, subnet = %pool.subnet(), "network created");
        self.save(&network);
        store.entries.push(Entry {
            network,
            pool: Some(pool),
            endpoints: BTreeMap::new(),
        });
        Ok(id)
    }

    /// `DELETE /networks/{id}`.
    pub fn remove(&self, reference: &str) -> Result<Network, Error> {
        let mut store = self.store();
        let i = store.position(reference)?;
        let entry = &store.entries[i];
        if entry.network.predefined() {
            return Err(Error::Forbidden(format!(
                "{} is a pre-defined network and cannot be removed",
                entry.network.name
            )));
        }
        if !entry.endpoints.is_empty() {
            return Err(Error::Forbidden(format!(
                "error while removing network: network {} id {} has active endpoints",
                entry.network.name, entry.network.id
            )));
        }
        let entry = store.entries.remove(i);
        self.forget(&entry.network);
        tracing::info!(network = %entry.network.name, "network removed");
        Ok(entry.network)
    }

    /// `POST /networks/prune`: removes user networks without endpoints that match `filters`;
    /// returns their names.
    pub fn prune(&self, filters: &Filters) -> Result<Vec<String>, Error> {
        Ok(self
            .prune_networks(filters)?
            .into_iter()
            .map(|network| network.name)
            .collect())
    }

    /// [`Self::prune`], returning the removed networks.
    pub fn prune_networks(&self, filters: &Filters) -> Result<Vec<Network>, Error> {
        if let Some(key) = filters.unknown_key(&["label", "label!", "until"]) {
            return Err(Error::InvalidParameter(format!("invalid filter '{key}'")));
        }
        if filters.contains("until") {
            return Err(Error::InvalidParameter(
                "filter 'until' is not supported by Hafen yet".to_owned(),
            ));
        }
        let mut store = self.store();
        let mut removed = Vec::new();
        store.entries.retain(|entry| {
            let network = &entry.network;
            let prune = !network.predefined()
                && entry.endpoints.is_empty()
                && filters
                    .values("label")
                    .iter()
                    .all(|f| label_matches(f, &network.labels))
                && !filters
                    .values("label!")
                    .iter()
                    .any(|f| label_matches(f, &network.labels));
            if prune {
                removed.push(network.clone());
            }
            !prune
        });
        drop(store);
        for network in &removed {
            self.forget(network);
        }
        Ok(removed)
    }

    /// Gives container `container_id` an address on network `network_id`: `address` if given
    /// (`--ip`), else the next free one.
    pub fn allocate(
        &self,
        network_id: &str,
        container_id: &str,
        container_name: &str,
        address: Option<Ipv4Addr>,
        mac_address: Option<&str>,
    ) -> Result<Endpoint, Error> {
        let endpoint_id = random_id()?;
        let mut store = self.store();
        let i = store
            .position(network_id)
            .map_err(|_| Error::NoSuchNetwork(network_id.to_owned()))?;
        let entry = &mut store.entries[i];
        let network = &entry.network;
        let Some(pool) = entry.pool.as_mut() else {
            return Err(Error::Internal(format!(
                "network {} has no addresses",
                network.name
            )));
        };
        if entry.endpoints.contains_key(container_id) {
            return Err(Error::Forbidden(format!(
                "endpoint with name {container_name} already exists in network {}",
                network.name
            )));
        }
        let address = match address {
            Some(address) => {
                if !network.user_subnet {
                    return Err(Error::InvalidParameter(
                        "user specified IP address is supported only when connecting to \
                         networks with user configured subnets"
                            .to_owned(),
                    ));
                }
                pool.take(address).map_err(Error::InvalidParameter)?;
                address
            }
            None => pool.allocate().map_err(Error::Internal)?,
        };
        let octets = address.octets();
        let mac_address = mac_address.filter(|mac| !mac.is_empty()).map_or_else(
            || {
                format!(
                    "02:42:{:02x}:{:02x}:{:02x}:{:02x}",
                    octets[0], octets[1], octets[2], octets[3]
                )
            },
            str::to_owned,
        );
        let endpoint = Endpoint {
            id: endpoint_id,
            network_id: network.id.clone(),
            network_name: network.name.clone(),
            container_name: container_name.trim_start_matches('/').to_owned(),
            address,
            prefix: pool.subnet().prefix(),
            gateway: pool.gateway(),
            mac_address,
            bridge: network.bridge.clone(),
            internal: network.internal,
            default_bridge: network.is_default_bridge(),
        };
        entry
            .endpoints
            .insert(container_id.to_owned(), endpoint.clone());
        Ok(endpoint)
    }

    /// Shows container `container_id` as `container_name` on every network it has an address
    /// on (`docker rename`).
    pub fn rename_endpoints(&self, container_id: &str, container_name: &str) {
        let name = container_name.trim_start_matches('/');
        for entry in &mut self.store().entries {
            if let Some(endpoint) = entry.endpoints.get_mut(container_id) {
                name.clone_into(&mut endpoint.container_name);
            }
        }
    }

    /// Takes container `container_id` off network `network_id`; unknown ones are ignored.
    pub fn release(&self, network_id: &str, container_id: &str) {
        let mut store = self.store();
        if let Some(entry) = store
            .entries
            .iter_mut()
            .find(|e| e.network.id == network_id)
            && let Some(endpoint) = entry.endpoints.remove(container_id)
            && let Some(pool) = entry.pool.as_mut()
        {
            pool.release(endpoint.address);
        }
    }

    /// Every network's bridge, for the guest.
    #[must_use]
    pub fn bridges(&self) -> Vec<BridgeSpec> {
        self.store()
            .entries
            .iter()
            .filter_map(|e| e.network.bridge_spec())
            .collect()
    }

    /// `GET /networks/{id}`.
    pub fn inspect(&self, reference: &str) -> Result<Value, Error> {
        let store = self.store();
        let i = store.position(reference)?;
        Ok(view(&store.entries[i]))
    }

    /// `GET /networks`.
    pub fn list(&self, filters: &Filters) -> Result<Vec<Value>, Error> {
        if let Some(key) =
            filters.unknown_key(&["dangling", "driver", "id", "label", "name", "scope", "type"])
        {
            return Err(Error::InvalidParameter(format!("invalid filter '{key}'")));
        }
        for value in filters.values("type") {
            if value != "custom" && value != "builtin" {
                return Err(Error::InvalidParameter(format!(
                    "invalid filter: 'type'='{value}'"
                )));
            }
        }
        let store = self.store();
        Ok(store
            .entries
            .iter()
            .filter(|entry| matches_filters(entry, filters))
            .map(|entry| {
                let mut body = view(entry);
                // The list does not report endpoints (API ≥ 1.28).
                body["Containers"] = json!({});
                body
            })
            .collect())
    }
}

/// What `POST /networks/create` takes from a body that passes the checks without state.
struct Checked {
    name: String,
    ipam_body: IpamBody,
    mtu: u32,
    masquerade: bool,
}

fn check_create(body: &CreateNetwork) -> Result<Checked, Error> {
    let invalid = Error::InvalidParameter;
    let name = body.name.trim().to_owned();
    if name.is_empty() {
        return Err(invalid("invalid name: name cannot be empty".to_owned()));
    }
    let valid = name
        .bytes()
        .enumerate()
        .all(|(i, b)| b.is_ascii_alphanumeric() || (i > 0 && b"_.-".contains(&b)));
    if !valid {
        return Err(invalid(format!(
            "invalid network name \"{name}\": only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed"
        )));
    }
    if PREDEFINED.contains(&name.as_str()) {
        return Err(Error::Forbidden(format!(
            "{name} is a pre-defined network and cannot be created"
        )));
    }
    match body.driver.as_str() {
        "" | "bridge" => {}
        driver @ ("host" | "null") => {
            return Err(Error::Forbidden(format!(
                "only one instance of \"{driver}\" network is allowed"
            )));
        }
        other => {
            return Err(invalid(format!(
                "network driver \"{other}\" is not supported by Hafen; use \"bridge\""
            )));
        }
    }
    if body.ingress || body.config_only || body.config_from.is_some() {
        return Err(invalid(
            "ingress, config-only and config-from networks are not supported by Hafen".to_owned(),
        ));
    }
    if !matches!(body.scope.as_str(), "" | "local") {
        return Err(invalid(format!(
            "scope \"{}\" is not supported by Hafen; networks are local",
            body.scope
        )));
    }
    if body.enable_ipv6 == Some(true) {
        return Err(invalid(
            "IPv6 networks are not supported by Hafen yet".to_owned(),
        ));
    }
    if body.enable_ipv4 == Some(false) {
        return Err(invalid(
            "networks without IPv4 are not supported by Hafen".to_owned(),
        ));
    }
    let ipam_body = body.ipam.clone().unwrap_or_default();
    if !matches!(ipam_body.driver.as_str(), "" | "default") {
        return Err(invalid(format!(
            "IPAM driver \"{}\" is not supported by Hafen",
            ipam_body.driver
        )));
    }
    if ipam_body.config.len() > 1 {
        return Err(invalid(
            "only one IPAM configuration (an IPv4 subnet) is supported by Hafen".to_owned(),
        ));
    }
    let mtu = match body.options.get(OPT_MTU) {
        None => DEFAULT_MTU,
        Some(text) => text
            .parse::<u32>()
            .ok()
            .filter(|mtu| (68..=65_535).contains(mtu))
            .ok_or_else(|| invalid(format!("invalid MTU: {text}")))?,
    };
    let masquerade = match body.options.get(OPT_MASQUERADE).map(String::as_str) {
        None | Some("true") => true,
        Some("false") => false,
        Some(other) => return Err(invalid(format!("invalid {OPT_MASQUERADE}: {other}"))),
    };

    Ok(Checked {
        name,
        ipam_body,
        mtu,
        masquerade,
    })
}

fn ipam_config(config: &IpamConfigBody, taken: &[Ipv4Net]) -> Result<IpamConfig, Error> {
    let invalid = Error::InvalidParameter;
    if config.subnet.contains(':') {
        return Err(invalid(
            "IPv6 subnets are not supported by Hafen yet".to_owned(),
        ));
    }
    if config.subnet.is_empty() {
        return Err(invalid("an IPAM configuration needs a subnet".to_owned()));
    }
    let subnet: Ipv4Net = config.subnet.parse().map_err(invalid)?;
    if taken.iter().any(|net| net.overlaps(subnet)) {
        return Err(Error::Forbidden(
            "invalid pool request: Pool overlaps with other one on this address space".to_owned(),
        ));
    }
    let ip_range = (!config.ip_range.is_empty())
        .then(|| config.ip_range.parse::<Ipv4Net>().map_err(invalid))
        .transpose()?;
    let gateway = if config.gateway.is_empty() {
        subnet.first_host()
    } else {
        config
            .gateway
            .parse()
            .map_err(|_| invalid(format!("invalid gateway address: {}", config.gateway)))?
    };
    let mut aux = BTreeMap::new();
    for (name, address) in &config.auxiliary_addresses {
        let address: Ipv4Addr = address
            .parse()
            .map_err(|_| invalid(format!("invalid auxiliary address {name}: {address}")))?;
        aux.insert(name.clone(), address);
    }
    Ok(IpamConfig {
        subnet,
        ip_range,
        gateway,
        aux,
    })
}

fn matches_filters(entry: &Entry, filters: &Filters) -> bool {
    let network = &entry.network;
    let any = |key: &str, test: &dyn Fn(&str) -> bool| {
        let values = filters.values(key);
        values.is_empty() || values.iter().any(|v| test(v))
    };
    let builtin = network.predefined();
    any("driver", &|v| v == network.driver.as_str())
        && any("id", &|v| network.id.starts_with(v))
        && any("name", &|v| network.name.contains(v))
        && any("scope", &|v| v == "local")
        && any("type", &|v| (v == "builtin") == builtin)
        && filters
            .values("label")
            .iter()
            .all(|v| label_matches(v, &network.labels))
        && any("dangling", &|v| {
            let dangling = matches!(v, "true" | "1");
            !builtin && entry.endpoints.is_empty() == dangling
        })
}

/// `key` or `key=value`.
fn label_matches(filter: &str, labels: &BTreeMap<String, String>) -> bool {
    match filter.split_once('=') {
        Some((key, value)) => labels.get(key).is_some_and(|v| v == value),
        None => labels.contains_key(filter),
    }
}

/// `network.Inspect`.
fn view(entry: &Entry) -> Value {
    let network = &entry.network;
    let config: Vec<Value> = network
        .ipam
        .iter()
        .map(|ipam| {
            let mut config = json!({
                "Subnet": ipam.subnet.to_string(),
                "Gateway": ipam.gateway.to_string(),
            });
            if let Some(range) = ipam.ip_range {
                config["IPRange"] = json!(range.to_string());
            }
            if !ipam.aux.is_empty() {
                config["AuxiliaryAddresses"] = json!(
                    ipam.aux
                        .iter()
                        .map(|(k, v)| (k.clone(), v.to_string()))
                        .collect::<BTreeMap<_, _>>()
                );
            }
            config
        })
        .collect();
    let containers: BTreeMap<&String, Value> = entry
        .endpoints
        .iter()
        .map(|(id, endpoint)| {
            (
                id,
                json!({
                    "Name": endpoint.container_name,
                    "EndpointID": endpoint.id,
                    "MacAddress": endpoint.mac_address,
                    "IPv4Address": format!("{}/{}", endpoint.address, endpoint.prefix),
                    "IPv6Address": "",
                }),
            )
        })
        .collect();
    let ipam_options = if network.predefined() && network.driver != Driver::Bridge {
        Value::Null
    } else {
        json!(network.ipam_options)
    };
    json!({
        "Name": network.name,
        "Id": network.id,
        "Created": rfc3339_nanos(network.created),
        "Scope": "local",
        "Driver": network.driver.as_str(),
        "EnableIPv4": true,
        "EnableIPv6": false,
        "IPAM": {"Driver": "default", "Options": ipam_options, "Config": config},
        "Internal": network.internal,
        "Attachable": network.attachable,
        "Ingress": false,
        "ConfigFrom": {"Network": ""},
        "ConfigOnly": false,
        "Containers": containers,
        "Options": network.options,
        "Labels": network.labels,
    })
}

#[cfg(test)]
mod api_tests;
#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod link_tests;
#[cfg(test)]
mod tests;
