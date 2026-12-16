//! Moby's network events (`LogNetworkEvent`): the actor is the network's ID, the attributes its
//! `name` and `type` (driver), plus the `container` for `connect` and `disconnect`.
//!
//! As in Moby, a container connects to its networks when it starts and disconnects when its
//! run ends (`allocateNetwork`, `releaseNetwork`); `docker network connect`/`disconnect` of a
//! running container connects or disconnects at once, of a stopped one only changes its
//! configuration and publishes nothing. `--network host` and `none` connect to those
//! networks; `container:<id>` joins no network of its own.

use std::collections::BTreeMap;

use hafen_core::events::{Event, EventType};

use super::network::{Active, Mode, NetState};
use super::{Containers, Error};
use crate::containers::runtime::ContainerRuntime;
use crate::networks::driver::NetworkDriver;
use crate::networks::{CreateNetwork, Driver, Network};
use crate::query::Filters;

/// What a network event names about its network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NetworkRef {
    pub id: String,
    pub name: String,
    pub driver: Driver,
}

impl From<&Network> for NetworkRef {
    fn from(network: &Network) -> Self {
        Self {
            id: network.id.clone(),
            name: network.name.clone(),
            driver: network.driver,
        }
    }
}

/// A network event; `container` for `connect` and `disconnect`.
pub(super) fn event(network: &NetworkRef, action: &str, container: Option<&str>) -> Event {
    let mut attributes = BTreeMap::from([
        ("name".to_owned(), network.name.clone()),
        ("type".to_owned(), network.driver.as_str().to_owned()),
    ]);
    if let Some(container) = container {
        attributes.insert("container".to_owned(), container.to_owned());
    }
    Event::now(EventType::Network, action, network.id.clone(), attributes)
}

impl<R: ContainerRuntime, N: NetworkDriver> Containers<R, N> {
    fn publish_network(&self, network: &NetworkRef, action: &str, container: Option<&str>) {
        self.events.publish(event(network, action, container));
    }

    /// The networks a run with `active` is connected to: one per interface on bridge networks,
    /// the `host` or `none` network otherwise.
    pub(super) fn run_networks(&self, state: &NetState, active: &Active) -> Vec<NetworkRef> {
        let predefined = |name: &str| {
            self.networks
                .get(name)
                .ok()
                .map(|network| NetworkRef::from(&network))
        };
        match &state.mode {
            Mode::Bridge => active
                .interfaces
                .iter()
                .map(|interface| NetworkRef {
                    id: interface.endpoint.network_id.clone(),
                    name: interface.endpoint.network_name.clone(),
                    driver: Driver::Bridge,
                })
                .collect(),
            Mode::Host => predefined("host").into_iter().collect(),
            Mode::None => predefined("none").into_iter().collect(),
            Mode::Container(_) => Vec::new(),
        }
    }

    /// Publishes `connect` (or `disconnect`) of container `id` for each network.
    pub(super) fn publish_connections(&self, id: &str, networks: &[NetworkRef], connect: bool) {
        let action = if connect { "connect" } else { "disconnect" };
        for network in networks {
            self.publish_network(network, action, Some(id));
        }
    }

    /// `POST /networks/create`: creates the network and publishes `create`.
    pub fn create_network(&self, body: CreateNetwork) -> Result<String, Error> {
        let id = self.networks.create(body)?;
        if let Ok(network) = self.networks.get(&id) {
            self.publish_network(&NetworkRef::from(&network), "create", None);
        }
        Ok(id)
    }

    /// Publishes `destroy` for a removed network.
    pub(super) fn network_destroyed(&self, network: &Network) {
        self.publish_network(&NetworkRef::from(network), "destroy", None);
    }

    /// `POST /networks/prune`: removes the unused networks `filters` selects, publishes
    /// `destroy` for each and then `prune`, and returns their names.
    pub fn prune_networks(&self, filters: &Filters) -> Result<Vec<String>, Error> {
        let removed = self.networks.prune_networks(filters)?;
        for network in &removed {
            self.network_destroyed(network);
        }
        // Moby reports nothing reclaimed for networks.
        self.events.publish(Event::now(
            EventType::Network,
            "prune",
            "",
            BTreeMap::from([("reclaimed".to_owned(), "0".to_owned())]),
        ));
        Ok(removed.into_iter().map(|network| network.name).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_name_the_network_and_its_driver() {
        let network = NetworkRef {
            id: "n1".to_owned(),
            name: "web".to_owned(),
            driver: Driver::Bridge,
        };
        let created = event(&network, "create", None);
        assert_eq!(created.kind, EventType::Network);
        assert_eq!(created.actor_id, "n1");
        assert_eq!(
            created.attributes,
            BTreeMap::from([
                ("name".to_owned(), "web".to_owned()),
                ("type".to_owned(), "bridge".to_owned()),
            ])
        );
        let connected = event(&network, "connect", Some("c1"));
        assert_eq!(connected.attributes["container"], "c1");
        let none = NetworkRef {
            driver: Driver::Null,
            ..network
        };
        assert_eq!(
            event(&none, "connect", Some("c1")).attributes["type"],
            "null"
        );
    }
}
