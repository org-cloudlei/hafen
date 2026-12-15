//! A [`NetworkDriver`] for tests: records what it is asked to do and keeps the guest's state
//! (bridges, sandboxes, published ports) in memory.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard};

use super::driver::{BridgeSpec, NetworkDriver, NetworkError, SandboxPaths, SandboxSpec, Uplink};
use super::ports::{PortBinding, PortRequest, host_addresses};

#[derive(Debug, Default)]
pub(crate) struct Inner {
    pub bridges: Vec<BridgeSpec>,
    pub sandboxes: BTreeMap<String, SandboxSpec>,
    /// By owner: target and bindings.
    pub published: BTreeMap<String, (Ipv4Addr, Vec<PortBinding>)>,
    next_port: u16,
    /// Host ports that are "taken" on the Mac.
    pub taken: Vec<u16>,
    /// Fail the next `configure_sandbox`.
    pub fail_sandbox: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FakeNetwork(Arc<Mutex<Inner>>);

impl FakeNetwork {
    pub(crate) fn inner(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().expect("fake network lock")
    }

    pub(crate) fn sandbox(&self, id: &str) -> Option<SandboxSpec> {
        self.inner().sandboxes.get(id).cloned()
    }
}

impl NetworkDriver for FakeNetwork {
    fn paths(&self, id: &str) -> Option<SandboxPaths> {
        Some(SandboxPaths {
            netns: format!("/run/hafen/netns/{id}"),
            hostname: format!("/run/hafen/containers/{id}/hostname"),
            hosts: format!("/run/hafen/containers/{id}/hosts"),
            resolv_conf: format!("/run/hafen/containers/{id}/resolv.conf"),
        })
    }

    fn uplink(&self) -> impl Future<Output = Result<Uplink, NetworkError>> + Send {
        std::future::ready(Ok(Self::uplink_now()))
    }

    fn configure_networks(
        &self,
        networks: Vec<BridgeSpec>,
    ) -> impl Future<Output = Result<(), NetworkError>> + Send {
        std::future::ready(self.configure_networks_now(networks))
    }

    fn configure_sandbox(
        &self,
        sandbox: SandboxSpec,
    ) -> impl Future<Output = Result<(), NetworkError>> + Send {
        std::future::ready(self.configure_sandbox_now(sandbox))
    }

    fn remove_sandbox(&self, id: &str) -> impl Future<Output = Result<(), NetworkError>> + Send {
        self.inner().sandboxes.remove(id);
        std::future::ready(Ok(()))
    }

    fn publish(
        &self,
        owner: &str,
        target: Ipv4Addr,
        ports: Vec<PortRequest>,
    ) -> impl Future<Output = Result<Vec<PortBinding>, NetworkError>> + Send {
        std::future::ready(self.publish_now(owner, target, ports))
    }

    fn unpublish(&self, owner: &str) -> impl Future<Output = Result<(), NetworkError>> + Send {
        self.inner().published.remove(owner);
        std::future::ready(Ok(()))
    }
}

impl FakeNetwork {
    fn uplink_now() -> Uplink {
        Uplink {
            subnet: Some(super::VZ_NAT_SUBNET),
            gateway: Some(Ipv4Addr::new(192, 168, 64, 1)),
            nameservers: vec!["192.168.64.1".to_owned()],
        }
    }

    fn configure_networks_now(&self, networks: Vec<BridgeSpec>) -> Result<(), NetworkError> {
        let mut inner = self.inner();
        // The guest refuses to remove a bridge with interfaces.
        for sandbox in inner.sandboxes.values() {
            for endpoint in &sandbox.endpoints {
                if !networks.iter().any(|n| n.bridge == endpoint.bridge) {
                    return Err(NetworkError(format!("{} has endpoints", endpoint.bridge)));
                }
            }
        }
        inner.bridges = networks;
        Ok(())
    }

    fn configure_sandbox_now(&self, sandbox: SandboxSpec) -> Result<(), NetworkError> {
        let mut inner = self.inner();
        if std::mem::take(&mut inner.fail_sandbox) {
            return Err(NetworkError("sandbox failed".to_owned()));
        }
        for endpoint in &sandbox.endpoints {
            if !inner.bridges.iter().any(|b| b.bridge == endpoint.bridge) {
                return Err(NetworkError(format!("no bridge {}", endpoint.bridge)));
            }
        }
        inner.sandboxes.insert(sandbox.id.clone(), sandbox);
        Ok(())
    }

    fn publish_now(
        &self,
        owner: &str,
        target: Ipv4Addr,
        ports: Vec<PortRequest>,
    ) -> Result<Vec<PortBinding>, NetworkError> {
        let mut inner = self.inner();
        let mut bindings = Vec::new();
        for request in ports {
            let port = match request.host_ports {
                Some((first, _)) if inner.taken.contains(&first) => {
                    return Err(NetworkError(format!(
                        "Bind for 0.0.0.0:{first} failed: port is already allocated"
                    )));
                }
                Some((first, _)) => first,
                None => {
                    inner.next_port += 1;
                    32_767 + inner.next_port
                }
            };
            for host_ip in host_addresses(&request) {
                bindings.push(PortBinding {
                    port: request.port,
                    host_ip,
                    host_port: port,
                });
            }
        }
        inner
            .published
            .insert(owner.to_owned(), (target, bindings.clone()));
        Ok(bindings)
    }
}
