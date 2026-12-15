//! What container networking needs from the daemon: the guest builds the networks and the
//! containers' network namespaces, the host publishes ports.
//!
//! Docker's state (networks, IPAM, endpoints, the files a container sees) lives in
//! [`Containers`](crate::containers::Containers) and [`Networks`](super::Networks); a driver
//! applies it. Every guest call is declarative, so repeating one is safe: `hafend` implements
//! it with `hafen-init`'s `ConfigureNetworks`/`ConfigureSandbox`/`RemoveSandbox` requests and
//! guest port mappings, plus a host-side forwarder for `localhost` ports.

use std::future::Future;
use std::net::Ipv4Addr;

use super::ipam::Ipv4Net;
use super::ports::{PortBinding, PortRequest};

/// A Linux bridge in the guest, one per network with the `bridge` driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeSpec {
    /// Device name (`docker0`, `br-<12 hex>`).
    pub bridge: String,
    pub subnet: Ipv4Net,
    pub gateway: Ipv4Addr,
    /// No traffic to or from outside the network.
    pub internal: bool,
    /// Outbound traffic is masqueraded behind the guest's uplink.
    pub masquerade: bool,
    pub mtu: u32,
}

/// One interface of a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointSpec {
    /// The bridge the interface is attached to.
    pub bridge: String,
    /// Name inside the container (`eth0`, …).
    pub interface: String,
    pub mac_address: String,
    pub address: Ipv4Addr,
    pub prefix: u8,
    /// The default route goes through this network's gateway.
    pub default_route: bool,
    /// For the embedded DNS server: the network's name and the container's names on it.
    pub network_name: String,
    pub dns_names: Vec<String>,
}

/// A container's network namespace and the files it sees as `/etc/hostname`, `/etc/hosts` and
/// `/etc/resolv.conf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSpec {
    /// The container ID.
    pub id: String,
    /// The container uses the guest's network namespace (`--network host`): files only.
    pub host_network: bool,
    pub endpoints: Vec<EndpointSpec>,
    pub hostname: String,
    pub hosts: String,
    pub resolv_conf: String,
    /// Serve the embedded DNS server (`127.0.0.11`) in the namespace.
    pub embedded_dns: bool,
    /// Where the embedded DNS server forwards other names (`ip` or `ip:port`); empty: the
    /// guest's resolvers.
    pub dns_upstream: Vec<String>,
}

/// Where a container's network namespace and files are, as paths in the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPaths {
    pub netns: String,
    pub hostname: String,
    pub hosts: String,
    pub resolv_conf: String,
}

/// The guest's own network connection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Uplink {
    /// The uplink's subnet; networks avoid it.
    pub subnet: Option<Ipv4Net>,
    /// The uplink's gateway: the Mac (`host-gateway`).
    pub gateway: Option<Ipv4Addr>,
    /// The guest's resolvers.
    pub nameservers: Vec<String>,
}

/// A failed driver operation; the text is shown to the client.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct NetworkError(pub String);

/// Applies container networking.
///
/// Calls for one container never overlap; [`Containers`](crate::containers::Containers)
/// serializes all `configure_*` and `remove_sandbox` calls, so the guest sees them in order.
pub trait NetworkDriver: Send + Sync + 'static {
    /// The paths of container `id`'s sandbox; `None` when the driver gives containers no
    /// network (they get an empty network namespace and the image's files, as without a VM).
    fn paths(&self, id: &str) -> Option<SandboxPaths>;

    /// The guest's uplink, as far as it is known.
    fn uplink(&self) -> impl Future<Output = Result<Uplink, NetworkError>> + Send;

    /// Makes the guest's bridges exactly `networks`.
    fn configure_networks(
        &self,
        networks: Vec<BridgeSpec>,
    ) -> impl Future<Output = Result<(), NetworkError>> + Send;

    /// Creates or updates a container's sandbox.
    fn configure_sandbox(
        &self,
        sandbox: SandboxSpec,
    ) -> impl Future<Output = Result<(), NetworkError>> + Send;

    /// Removes a container's sandbox; a missing one is no error.
    fn remove_sandbox(&self, id: &str) -> impl Future<Output = Result<(), NetworkError>> + Send;

    /// Publishes `ports` of container `owner`, forwarding to `target` (its address). Returns
    /// the bindings in request order; all or nothing.
    fn publish(
        &self,
        owner: &str,
        target: Ipv4Addr,
        ports: Vec<PortRequest>,
    ) -> impl Future<Output = Result<Vec<PortBinding>, NetworkError>> + Send;

    /// Unpublishes every port of `owner`.
    fn unpublish(&self, owner: &str) -> impl Future<Output = Result<(), NetworkError>> + Send;
}

/// No networking: containers get an empty network namespace (the behavior without a VM and in
/// tests that do not need networks).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoNetwork;

impl NetworkDriver for NoNetwork {
    fn paths(&self, _id: &str) -> Option<SandboxPaths> {
        None
    }

    fn uplink(&self) -> impl Future<Output = Result<Uplink, NetworkError>> + Send {
        std::future::ready(Ok(Uplink::default()))
    }

    fn configure_networks(
        &self,
        _networks: Vec<BridgeSpec>,
    ) -> impl Future<Output = Result<(), NetworkError>> + Send {
        std::future::ready(Ok(()))
    }

    fn configure_sandbox(
        &self,
        _sandbox: SandboxSpec,
    ) -> impl Future<Output = Result<(), NetworkError>> + Send {
        std::future::ready(Ok(()))
    }

    fn remove_sandbox(&self, _id: &str) -> impl Future<Output = Result<(), NetworkError>> + Send {
        std::future::ready(Ok(()))
    }

    fn publish(
        &self,
        _owner: &str,
        _target: Ipv4Addr,
        _ports: Vec<PortRequest>,
    ) -> impl Future<Output = Result<Vec<PortBinding>, NetworkError>> + Send {
        std::future::ready(Ok(Vec::new()))
    }

    fn unpublish(&self, _owner: &str) -> impl Future<Output = Result<(), NetworkError>> + Send {
        std::future::ready(Ok(()))
    }
}
