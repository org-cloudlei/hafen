//! The helper's request handling, independent of XPC and of the real routing table.
//!
//! Every request is checked by [`hafen_net::policy`] against a fresh snapshot of the host's
//! interfaces and routes. Routes belong to the client (XPC connection) that asked for them;
//! [`Server::disconnect`] removes them when it goes away, and [`Server::recover`] removes routes a
//! previous helper process left behind.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::net::Ipv4Addr;
use std::sync::{Mutex, PoisonError};

use hafen_net::Ipv4Prefix;
use hafen_net::policy::{self, HostNetwork, Owned, Rejection};
use hafen_net::protocol::{Reply, Request};

/// The host's routing table, as far as the helper touches it.
pub trait RouteTable: Send + Sync + 'static {
    /// The host's IPv4 interfaces and routes.
    ///
    /// # Errors
    ///
    /// If the kernel cannot be asked.
    fn snapshot(&self) -> io::Result<HostNetwork>;

    /// Adds the marked route `destination` via `gateway`.
    ///
    /// # Errors
    ///
    /// The kernel's refusal (`EEXIST`, `EPERM`, `ENETUNREACH`, …).
    fn add(&self, destination: Ipv4Prefix, gateway: Ipv4Addr) -> io::Result<()>;

    /// Deletes the marked route `destination` via `gateway`.
    ///
    /// # Errors
    ///
    /// The kernel's refusal; [`io::ErrorKind::NotFound`] if the route is gone.
    fn delete(&self, destination: Ipv4Prefix, gateway: Ipv4Addr) -> io::Result<()>;
}

/// Identifies one client connection.
pub type ClientId = u64;

/// The request handler, shared by every connection.
#[derive(Debug)]
pub struct Server<T> {
    table: T,
    clients: Mutex<HashMap<ClientId, Owned>>,
}

fn reply(owned: &Owned, rejected: Vec<(Ipv4Prefix, Rejection)>) -> Reply {
    Reply {
        gateway: owned.gateway.filter(|_| !owned.routes.is_empty()),
        active: owned.routes.iter().copied().collect(),
        rejected: rejected
            .into_iter()
            .map(|(destination, why)| (destination, why.to_string()))
            .collect(),
    }
}

impl<T: RouteTable> Server<T> {
    pub fn new(table: T) -> Self {
        Self {
            table,
            clients: Mutex::new(HashMap::new()),
        }
    }

    /// The routing table this server changes.
    pub fn table(&self) -> &T {
        &self.table
    }

    /// Removes marked routes left behind by an earlier helper process (crash recovery). Call it
    /// once at start, before serving. Returns the routes removed.
    ///
    /// # Errors
    ///
    /// If the routing table cannot be read.
    pub fn recover(&self) -> io::Result<Vec<(Ipv4Prefix, Ipv4Addr)>> {
        let host = self.table.snapshot()?;
        let mut removed = Vec::new();
        for (destination, gateway) in policy::stale(&host) {
            match self.table.delete(destination, gateway) {
                Ok(()) => removed.push((destination, gateway)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(%destination, %gateway, %error, "cannot remove a stale route");
                }
            }
        }
        Ok(removed)
    }

    /// Handles one request of `client`; `Err` is a message for the client.
    pub fn handle(&self, client: ClientId, request: Request) -> Result<Reply, String> {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        match request {
            Request::Status => Ok(reply(
                clients.get(&client).unwrap_or(&Owned::default()),
                Vec::new(),
            )),
            Request::Clear => {
                if let Some(owned) = clients.remove(&client) {
                    self.remove_all(client, &owned);
                }
                Ok(Reply::default())
            }
            Request::Sync {
                gateway,
                destinations,
            } => {
                let host = self
                    .table
                    .snapshot()
                    .map_err(|error| format!("cannot read the routing table: {error}"))?;
                policy::check_gateway(&host, gateway).map_err(|error| error.to_string())?;
                let others: BTreeSet<Ipv4Prefix> = clients
                    .iter()
                    .filter(|(id, _)| **id != client)
                    .flat_map(|(_, owned)| owned.routes.iter().copied())
                    .collect();
                let owned = clients.entry(client).or_default();
                let plan = policy::plan(&host, owned, &others, gateway, &destinations);
                let mut rejected = plan.rejected;
                if let Some(old) = owned.gateway {
                    for destination in plan.remove {
                        self.delete(client, destination, old);
                        owned.routes.remove(&destination);
                    }
                }
                owned.gateway = Some(gateway);
                for destination in plan.add {
                    match self.table.add(destination, gateway) {
                        Ok(()) => {
                            tracing::info!(client, %destination, %gateway, "route added");
                            owned.routes.insert(destination);
                        }
                        Err(error) => {
                            tracing::warn!(client, %destination, %gateway, %error, "route refused");
                            rejected.push((destination, Rejection::Kernel(error.to_string())));
                        }
                    }
                }
                let answer = reply(owned, rejected);
                if owned.routes.is_empty() {
                    clients.remove(&client);
                }
                Ok(answer)
            }
        }
    }

    /// Rolls back everything `client` added; returns how many clients remain.
    pub fn disconnect(&self, client: ClientId) -> usize {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(owned) = clients.remove(&client) {
            self.remove_all(client, &owned);
        }
        clients.len()
    }

    fn remove_all(&self, client: ClientId, owned: &Owned) {
        if let Some(gateway) = owned.gateway {
            for &destination in &owned.routes {
                self.delete(client, destination, gateway);
            }
        }
    }

    fn delete(&self, client: ClientId, destination: Ipv4Prefix, gateway: Ipv4Addr) {
        match self.table.delete(destination, gateway) {
            Ok(()) => tracing::info!(client, %destination, %gateway, "route removed"),
            // Gone with its interface (the VM's bridge goes away with the last VM).
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            // Left marked in the table: the next helper start removes it (`recover`).
            Err(error) => {
                tracing::warn!(client, %destination, %gateway, %error, "cannot remove a route");
            }
        }
    }
}

/// A routing table in memory, for tests of the server and of the XPC layer.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct MemoryTable {
    pub host: Mutex<HostNetwork>,
    /// Destinations whose `add` fails (simulated kernel refusal).
    pub refuse: Mutex<BTreeSet<Ipv4Prefix>>,
}

#[cfg(test)]
impl MemoryTable {
    /// A table with `interfaces` and their link routes.
    #[must_use]
    pub fn new(interfaces: Vec<policy::Interface>) -> Self {
        let routes = interfaces
            .iter()
            .map(|i| policy::Route {
                destination: i.network(),
                gateway: None,
                interface: Some(i.name.clone()),
                marked: false,
                cloned: false,
            })
            .collect();
        Self {
            host: Mutex::new(HostNetwork { interfaces, routes }),
            refuse: Mutex::default(),
        }
    }

    /// The marked routes in the table.
    #[must_use]
    pub fn marked(&self) -> Vec<(Ipv4Prefix, Ipv4Addr)> {
        let host = self.host.lock().unwrap_or_else(PoisonError::into_inner);
        host.routes
            .iter()
            .filter(|r| r.marked)
            .filter_map(|r| r.gateway.map(|g| (r.destination, g)))
            .collect()
    }
}

#[cfg(test)]
impl RouteTable for MemoryTable {
    fn snapshot(&self) -> io::Result<HostNetwork> {
        Ok(self
            .host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    fn add(&self, destination: Ipv4Prefix, gateway: Ipv4Addr) -> io::Result<()> {
        if self
            .refuse
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&destination)
        {
            return Err(io::Error::from_raw_os_error(51)); // ENETUNREACH on macOS
        }
        let mut host = self.host.lock().unwrap_or_else(PoisonError::into_inner);
        if host.routes.iter().any(|r| r.destination == destination) {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        let interface = host
            .interfaces
            .iter()
            .find(|i| i.network().contains(gateway))
            .map(|i| i.name.clone());
        host.routes.push(policy::Route {
            destination,
            gateway: Some(gateway),
            interface,
            marked: true,
            cloned: false,
        });
        Ok(())
    }

    fn delete(&self, destination: Ipv4Prefix, gateway: Ipv4Addr) -> io::Result<()> {
        let mut host = self.host.lock().unwrap_or_else(PoisonError::into_inner);
        let before = host.routes.len();
        host.routes
            .retain(|r| !(r.marked && r.destination == destination && r.gateway == Some(gateway)));
        if host.routes.len() == before {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hafen_net::policy::Interface;

    fn p(text: &str) -> Ipv4Prefix {
        text.parse().expect("prefix")
    }

    fn ip(text: &str) -> Ipv4Addr {
        text.parse().expect("address")
    }

    fn table() -> MemoryTable {
        MemoryTable::new(vec![
            Interface {
                name: "en0".into(),
                address: ip("192.168.1.23"),
                prefix: 24,
            },
            Interface {
                name: "bridge100".into(),
                address: ip("192.168.64.1"),
                prefix: 24,
            },
        ])
    }

    fn sync(gateway: &str, destinations: &[&str]) -> Request {
        Request::Sync {
            gateway: ip(gateway),
            destinations: destinations.iter().map(|d| p(d)).collect(),
        }
    }

    #[test]
    fn sync_adds_resync_replaces_and_disconnect_rolls_back() {
        let server = Server::new(table());
        let reply = server
            .handle(1, sync("192.168.64.5", &["172.17.0.0/16", "172.18.0.0/16"]))
            .expect("sync");
        assert_eq!(reply.gateway, Some(ip("192.168.64.5")));
        assert_eq!(reply.active, [p("172.17.0.0/16"), p("172.18.0.0/16")]);
        assert_eq!(server.table().marked().len(), 2);

        let reply = server
            .handle(1, sync("192.168.64.5", &["172.17.0.0/16", "172.19.0.0/16"]))
            .expect("resync");
        assert_eq!(reply.active, [p("172.17.0.0/16"), p("172.19.0.0/16")]);
        assert_eq!(
            server.table().marked(),
            [
                (p("172.17.0.0/16"), ip("192.168.64.5")),
                (p("172.19.0.0/16"), ip("192.168.64.5"))
            ]
        );

        // The VM got a new address: every route moves.
        server
            .handle(1, sync("192.168.64.6", &["172.17.0.0/16"]))
            .expect("new gateway");
        assert_eq!(
            server.table().marked(),
            [(p("172.17.0.0/16"), ip("192.168.64.6"))]
        );

        assert_eq!(server.disconnect(1), 0);
        assert_eq!(server.table().marked(), Vec::new());
    }

    #[test]
    fn refuses_bad_gateways_without_touching_routes() {
        let server = Server::new(table());
        for gateway in ["192.168.1.1", "192.168.64.1", "10.9.9.9"] {
            assert!(server.handle(1, sync(gateway, &["172.17.0.0/16"])).is_err());
        }
        assert_eq!(server.table().marked(), Vec::new());
    }

    #[test]
    fn clients_cannot_take_or_remove_each_others_routes() {
        let server = Server::new(table());
        server
            .handle(1, sync("192.168.64.5", &["172.17.0.0/16"]))
            .expect("client 1");
        let reply = server
            .handle(2, sync("192.168.64.7", &["172.17.0.0/16", "172.20.0.0/16"]))
            .expect("client 2");
        assert_eq!(reply.active, [p("172.20.0.0/16")]);
        assert_eq!(reply.rejected.len(), 1);
        assert_eq!(server.handle(2, Request::Clear), Ok(Reply::default()));
        assert_eq!(
            server.table().marked(),
            [(p("172.17.0.0/16"), ip("192.168.64.5"))]
        );
        assert_eq!(
            server.handle(2, Request::Status).expect("status").active,
            Vec::new()
        );
        assert_eq!(server.disconnect(2), 1);
        assert_eq!(server.disconnect(1), 0);
        assert_eq!(server.table().marked(), Vec::new());
    }

    #[test]
    fn kernel_refusals_are_reported_per_route() {
        let server = Server::new(table());
        server
            .table()
            .refuse
            .lock()
            .expect("lock")
            .insert(p("172.18.0.0/16"));
        let reply = server
            .handle(1, sync("192.168.64.5", &["172.17.0.0/16", "172.18.0.0/16"]))
            .expect("sync");
        assert_eq!(reply.active, [p("172.17.0.0/16")]);
        assert_eq!(reply.rejected[0].0, p("172.18.0.0/16"));
        assert!(
            reply.rejected[0].1.contains("kernel"),
            "{:?}",
            reply.rejected
        );
    }

    #[test]
    fn recover_removes_stale_marked_routes_only() {
        let table = table();
        table
            .add(p("172.17.0.0/16"), ip("192.168.64.5"))
            .expect("stale route");
        table.host.lock().expect("lock").routes.push(policy::Route {
            destination: p("10.20.0.0/16"),
            gateway: Some(ip("192.168.1.1")),
            interface: Some("en0".into()),
            marked: false,
            cloned: false,
        });
        let server = Server::new(table);
        assert_eq!(
            server.recover().expect("recover"),
            [(p("172.17.0.0/16"), ip("192.168.64.5"))]
        );
        assert_eq!(server.table().marked(), Vec::new());
        assert!(
            server
                .table()
                .snapshot()
                .expect("snapshot")
                .routes
                .iter()
                .any(|r| r.destination == p("10.20.0.0/16"))
        );
    }

    #[test]
    fn an_empty_sync_clears() {
        let server = Server::new(table());
        server
            .handle(1, sync("192.168.64.5", &["172.17.0.0/16"]))
            .expect("sync");
        let reply = server.handle(1, sync("192.168.64.5", &[])).expect("empty");
        assert_eq!(reply, Reply::default());
        assert_eq!(server.table().marked(), Vec::new());
        assert_eq!(server.disconnect(1), 0);
    }
}
