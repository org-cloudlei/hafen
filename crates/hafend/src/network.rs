//! Container networking for the Docker API ([`NetworkDriver`]): `hafen-init` builds bridges,
//! network namespaces and the embedded DNS server, and forwards published ports from the guest's
//! address with nftables DNAT; [`crate::forward`] adds the listeners on the Mac. With
//! `--route-helper`, [`crate::routes`] also routes the container networks from the Mac.
//!
//! Guest requests go over the link's control connections, like reading root file system files
//! ([`GuestLink::control`]), which keeps idle ones open for the next request.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use hafen_api_docker::networks::driver::{
    BridgeSpec, NetworkDriver, NetworkError, SandboxPaths, SandboxSpec, Uplink,
};
use hafen_api_docker::networks::ipam::{Ipv4Net, parse_cidr};
use hafen_api_docker::networks::ports::{PortBinding, PortRequest, Protocol};
use hafen_guest_api::client::{ClientError, GuestErrorCode};
use hafen_guest_api::v1::{
    BridgeNetwork, Endpoint, PortMapping, PortProtocol, Sandbox, UplinkStatus,
};
use hafen_guest_api::{container_file_path, netns_path};

use crate::containerd::GuestLink;
use crate::forward::{self, Forwarder, TcpCopy};
use crate::routes::{self, HostRoutes};

/// How long one network request may take, handshake included.
const TIMEOUT: Duration = Duration::from_secs(10);

/// How long publishing ports and registry requests ([`crate::registry`]) wait for the guest's
/// uplink address. The guest gets it by DHCP on its own thread, possibly only after containerd
/// answers, so a container with published ports started right after boot (a restart policy, or
/// `docker run -p` just after `hafend` started) would otherwise fail.
const ADDRESS_WAIT: Duration = Duration::from_secs(10);

/// How often the uplink is asked again while waiting for its address (only during a start).
const ADDRESS_POLL: Duration = Duration::from_millis(100);

/// Container networking through the guest.
#[derive(Debug, Clone)]
pub(crate) struct GuestNetwork {
    link: GuestLink,
    forwarder: Arc<Forwarder>,
    routes: Option<HostRoutes>,
}

impl GuestNetwork {
    pub(crate) fn new(link: GuestLink) -> Self {
        Self {
            link,
            forwarder: Arc::new(Forwarder::default()),
            routes: None,
        }
    }

    /// Copies forwarded TCP connections as `copy` says (`--forward-threads`, `--forward-offload`).
    pub(crate) fn with_tcp_copy(mut self, copy: TcpCopy) -> Self {
        self.forwarder = Arc::new(Forwarder::new(copy));
        self
    }

    /// Also keeps host routes to the container networks through the route helper.
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "the route helper only exists on macOS")
    )]
    pub(crate) fn with_routes(mut self, routes: HostRoutes) -> Self {
        self.routes = Some(routes);
        self
    }

    async fn uplink_status(&self) -> Result<Option<UplinkStatus>, NetworkError> {
        self.link
            .guest_info(TIMEOUT)
            .await
            .map(|info| info.uplink.map(|uplink| *uplink))
            .map_err(NetworkError)
    }

    /// The guest's uplink address, waiting (bounded) until DHCP gave it one. Fails at once if
    /// the guest does not answer.
    pub(crate) async fn wait_for_uplink(&self) -> Result<Ipv4Addr, NetworkError> {
        wait_for_address(|| self.uplink_status(), ADDRESS_WAIT, ADDRESS_POLL).await
    }
}

/// The guest's address on its uplink, once DHCP gave it one.
fn guest_address(status: Option<&UplinkStatus>) -> Option<Ipv4Addr> {
    status
        .and_then(|s| parse_cidr(&s.address).ok())
        .map(|(address, _)| address)
}

/// Asks `fetch` for the uplink until it has an address, for at most `wait`. An error of `fetch`
/// (the VM is gone or stopping) ends the wait at once.
async fn wait_for_address<F, Fut>(
    mut fetch: F,
    wait: Duration,
    poll: Duration,
) -> Result<Ipv4Addr, NetworkError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Option<UplinkStatus>, NetworkError>>,
{
    let started = tokio::time::Instant::now();
    // Include the control calls themselves in the deadline. The final one may stall.
    tokio::time::timeout(wait, async {
        loop {
            if let Some(address) = guest_address(fetch().await?.as_ref()) {
                let waited = started.elapsed();
                if waited >= poll {
                    tracing::debug!(%address, waited_ms = waited.as_millis(), "the guest network is up");
                }
                return Ok(address);
            }
            tokio::time::sleep(poll).await;
        }
    })
    .await
    .map_err(|_| NetworkError(format!("the VM has no network address after {} s", wait.as_secs())))?
}

/// The uplink as the Docker API needs it.
pub(crate) fn uplink(status: Option<&UplinkStatus>) -> Uplink {
    let Some(status) = status else {
        return Uplink::default();
    };
    Uplink {
        subnet: parse_cidr(&status.address)
            .ok()
            .and_then(|(address, prefix)| Ipv4Net::new(address, prefix)),
        gateway: status.gateway.parse().ok(),
        nameservers: status.nameservers.clone(),
    }
}

fn bridge(spec: BridgeSpec) -> BridgeNetwork {
    BridgeNetwork {
        bridge: spec.bridge,
        subnet: spec.subnet.to_string(),
        gateway: spec.gateway.to_string(),
        internal: spec.internal,
        masquerade: spec.masquerade,
        mtu: spec.mtu,
    }
}

fn sandbox(spec: SandboxSpec) -> Sandbox {
    Sandbox {
        id: spec.id,
        host_network: spec.host_network,
        endpoints: spec
            .endpoints
            .into_iter()
            .map(|endpoint| Endpoint {
                bridge: endpoint.bridge,
                interface: endpoint.interface,
                mac_address: endpoint.mac_address,
                address: format!("{}/{}", endpoint.address, endpoint.prefix),
                default_route: endpoint.default_route,
                network_name: endpoint.network_name,
                dns_names: endpoint.dns_names,
            })
            .collect(),
        hostname: spec.hostname,
        hosts: spec.hosts,
        resolv_conf: spec.resolv_conf,
        embedded_dns: spec.embedded_dns,
        dns_upstream: spec.dns_upstream,
    }
}

fn protocol(protocol: Protocol) -> PortProtocol {
    match protocol {
        Protocol::Tcp => PortProtocol::Tcp,
        Protocol::Udp => PortProtocol::Udp,
    }
}

impl NetworkDriver for GuestNetwork {
    fn paths(&self, id: &str) -> Option<SandboxPaths> {
        Some(SandboxPaths {
            netns: netns_path(id),
            hostname: container_file_path(id, "hostname"),
            hosts: container_file_path(id, "hosts"),
            resolv_conf: container_file_path(id, "resolv.conf"),
        })
    }

    async fn uplink(&self) -> Result<Uplink, NetworkError> {
        Ok(uplink(self.uplink_status().await?.as_ref()))
    }

    async fn configure_networks(&self, networks: Vec<BridgeSpec>) -> Result<(), NetworkError> {
        let destinations = routes::destinations(&networks);
        let networks: Vec<BridgeNetwork> = networks.into_iter().map(bridge).collect();
        self.link
            .control(TIMEOUT, move |client| {
                client
                    .configure_networks(networks)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(NetworkError)?;
        // Best effort: the networks work without host routes.
        if let Some(routes) = &self.routes {
            // The uplink may come up after containerd (bounded wait, as for published ports).
            match self.wait_for_uplink().await {
                Ok(gateway) => routes.sync(gateway, destinations).await,
                Err(error) => tracing::warn!(%error, "no host routes to container networks"),
            }
        }
        Ok(())
    }

    async fn configure_sandbox(&self, spec: SandboxSpec) -> Result<(), NetworkError> {
        let sandbox = sandbox(spec);
        self.link
            .control(TIMEOUT, move |client| {
                client
                    .configure_sandbox(sandbox)
                    .map(drop)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(NetworkError)
    }

    async fn remove_sandbox(&self, id: &str) -> Result<(), NetworkError> {
        let id = id.to_owned();
        self.link
            .control(TIMEOUT, move |client| {
                client.remove_sandbox(id).map_err(|error| error.to_string())
            })
            .await
            .map_err(NetworkError)
    }

    async fn publish(
        &self,
        owner: &str,
        target: Ipv4Addr,
        ports: Vec<PortRequest>,
    ) -> Result<Vec<PortBinding>, NetworkError> {
        // Before any host socket is bound: nothing to clean up if the address never comes.
        let guest_address = self.wait_for_uplink().await?;

        // Host sockets first: a port taken on the Mac fails the start, as in Docker.
        let mut bound = Vec::new();
        for request in &ports {
            bound.push(forward::bind(request).map_err(NetworkError)?);
        }
        let mappings: Vec<PortMapping> = ports
            .iter()
            .zip(&bound)
            .map(|(request, bound)| PortMapping {
                protocol: protocol(request.port.protocol).into(),
                published_port: u32::from(bound.port),
                target_address: target.to_string(),
                target_port: u32::from(request.port.number),
                owner: owner.to_owned(),
            })
            .collect();
        let applied = self
            .link
            .control(TIMEOUT, move |client| {
                match client.add_port_mappings(mappings.clone()) {
                    // The guest port is only an internal hop: any free one does when the same
                    // number is taken there (another host address publishes it).
                    Err(ClientError::Guest(error)) if error.code == GuestErrorCode::Conflict => {
                        let any = mappings
                            .into_iter()
                            .map(|m| PortMapping {
                                published_port: 0,
                                ..m
                            })
                            .collect();
                        client.add_port_mappings(any)
                    }
                    other => other,
                }
                .map_err(|error| error.to_string())
            })
            .await
            .map_err(NetworkError)?;

        let mut bindings = Vec::new();
        for ((request, bound), mapping) in ports.iter().zip(bound).zip(&applied) {
            let guest_port = u16::try_from(mapping.published_port).unwrap_or_default();
            for host_ip in bound.addresses() {
                bindings.push(PortBinding {
                    port: request.port,
                    host_ip,
                    host_port: bound.port,
                });
            }
            let guest = SocketAddr::new(IpAddr::V4(guest_address), guest_port);
            if let Err(error) = self.forwarder.start(owner, bound.listeners, guest) {
                self.forwarder.stop(owner);
                let _ = self.unpublish_guest(owner).await;
                return Err(NetworkError(format!(
                    "cannot forward published ports: {error}"
                )));
            }
        }
        tracing::info!(container = %owner, ports = bindings.len(), "ports published");
        Ok(bindings)
    }

    async fn unpublish(&self, owner: &str) -> Result<(), NetworkError> {
        self.forwarder.stop(owner);
        self.unpublish_guest(owner).await
    }
}

impl GuestNetwork {
    async fn unpublish_guest(&self, owner: &str) -> Result<(), NetworkError> {
        let owner = owner.to_owned();
        self.link
            .control(TIMEOUT, move |client| {
                client
                    .remove_port_mappings(Vec::new(), owner)
                    .map(drop)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(NetworkError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_the_uplink() {
        assert_eq!(uplink(None), Uplink::default());
        let status = UplinkStatus {
            address: "192.168.64.5/24".to_owned(),
            gateway: "192.168.64.1".to_owned(),
            nameservers: vec!["192.168.64.1".to_owned()],
        };
        let uplink = uplink(Some(&status));
        assert_eq!(
            uplink.subnet.map(|s| s.to_string()).as_deref(),
            Some("192.168.64.0/24")
        );
        assert_eq!(uplink.gateway, Some(Ipv4Addr::new(192, 168, 64, 1)));
        assert_eq!(uplink.nameservers, ["192.168.64.1"]);
    }

    fn status(address: &str) -> UplinkStatus {
        UplinkStatus {
            address: address.to_owned(),
            gateway: String::new(),
            nameservers: Vec::new(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn publishing_waits_for_the_uplink_address() {
        let mut calls = 0;
        let started = tokio::time::Instant::now();
        let address = wait_for_address(
            || {
                calls += 1;
                // No uplink, then one without an address, then the DHCP lease.
                let answer = match calls {
                    1 => None,
                    2 => Some(status("")),
                    _ => Some(status("192.168.64.5/24")),
                };
                async move { Ok(answer) }
            },
            ADDRESS_WAIT,
            ADDRESS_POLL,
        )
        .await
        .expect("address");
        assert_eq!(address, Ipv4Addr::new(192, 168, 64, 5));
        assert_eq!(calls, 3);
        assert_eq!(started.elapsed(), ADDRESS_POLL * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_for_the_address_is_bounded() {
        let started = tokio::time::Instant::now();
        let error = wait_for_address(|| async { Ok(None) }, ADDRESS_WAIT, ADDRESS_POLL)
            .await
            .expect_err("no address");
        assert!(error.0.contains("no network address"), "{error:?}");
        assert!(started.elapsed() <= ADDRESS_WAIT, "{:?}", started.elapsed());
        assert!(started.elapsed() >= ADDRESS_WAIT.saturating_sub(ADDRESS_POLL));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_control_call_cannot_extend_the_deadline() {
        let started = tokio::time::Instant::now();
        let error = wait_for_address(std::future::pending, ADDRESS_WAIT, ADDRESS_POLL)
            .await
            .expect_err("no answer");
        assert!(error.0.contains("no network address"), "{error:?}");
        assert_eq!(started.elapsed(), ADDRESS_WAIT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_guest_ends_the_wait_at_once() {
        let mut calls = 0;
        let started = tokio::time::Instant::now();
        let error = wait_for_address(
            || {
                calls += 1;
                async { Err(NetworkError("the VM is not running".to_owned())) }
            },
            ADDRESS_WAIT,
            ADDRESS_POLL,
        )
        .await
        .expect_err("VM gone");
        assert_eq!(error.0, "the VM is not running");
        assert_eq!(calls, 1);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[test]
    fn maps_sandboxes() {
        let spec = SandboxSpec {
            id: "c1".to_owned(),
            host_network: false,
            endpoints: vec![hafen_api_docker::networks::driver::EndpointSpec {
                bridge: "docker0".to_owned(),
                interface: "eth0".to_owned(),
                mac_address: "02:42:ac:11:00:02".to_owned(),
                address: Ipv4Addr::new(172, 17, 0, 2),
                prefix: 16,
                default_route: true,
                network_name: "bridge".to_owned(),
                dns_names: Vec::new(),
            }],
            hostname: "c1\n".to_owned(),
            hosts: String::new(),
            resolv_conf: String::new(),
            embedded_dns: false,
            dns_upstream: Vec::new(),
        };
        let sandbox = sandbox(spec);
        assert_eq!(sandbox.endpoints[0].address, "172.17.0.2/16");
        assert!(sandbox.endpoints[0].default_route);
        let network = bridge(BridgeSpec {
            bridge: "docker0".to_owned(),
            subnet: "172.17.0.0/16".parse().expect("subnet"),
            gateway: Ipv4Addr::new(172, 17, 0, 1),
            internal: false,
            masquerade: true,
            mtu: 1500,
        });
        assert_eq!(network.subnet, "172.17.0.0/16");
        assert_eq!(network.gateway, "172.17.0.1");
    }

    #[test]
    fn paths_are_the_guests() {
        let paths = GuestNetwork::new(GuestLink::default())
            .paths("abc")
            .expect("paths");
        assert_eq!(paths.netns, "/run/hafen/netns/abc");
        assert_eq!(paths.resolv_conf, "/run/hafen/containers/abc/resolv.conf");
    }
}
