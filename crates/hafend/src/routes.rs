//! Host routes to container networks through the privileged route helper (opt-in,
//! `--route-helper`; #18, #20).
//!
//! With a route like `172.17.0.0/16 via <guest address>` on the Mac, container IPs are reachable
//! from the Mac directly: the guest forwards the traffic onto its bridges in the kernel, as a
//! Linux Docker host reaches its containers. Published ports keep working as before (the
//! `localhost` forwarder in [`crate::forward`] and the guest's DNAT); routes only add the direct
//! path. Nothing here is required: without the helper (not installed, not approved, refused) the
//! sync fails, is logged, and everything else behaves the same.
//!
//! The helper owns the routes per connection: when `hafend` exits or crashes, its connection
//! closes and the helper removes them.

use std::net::Ipv4Addr;
use std::sync::Arc;

use hafen_api_docker::networks::driver::BridgeSpec;
use hafen_net::Ipv4Prefix;
use hafen_net::protocol::{Reply, Request};

/// Something that applies [`Request`]s: the helper over XPC, or a fake in tests.
pub(crate) trait RouteHelper: Send + Sync + 'static {
    /// Sends one request and waits (blocking).
    fn call(&self, request: &Request) -> Result<Reply, String>;
}

/// The routes `hafend` keeps on the Mac.
#[derive(Clone)]
pub(crate) struct HostRoutes {
    helper: Arc<dyn RouteHelper>,
}

impl std::fmt::Debug for HostRoutes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostRoutes").finish_non_exhaustive()
    }
}

/// The destinations for `networks`: every bridge network that is reachable from outside the
/// guest (internal networks are not; the guest drops traffic into them).
pub(crate) fn destinations(networks: &[BridgeSpec]) -> Vec<Ipv4Prefix> {
    networks
        .iter()
        .filter(|n| !n.internal)
        .filter_map(|n| Ipv4Prefix::new(n.subnet.address(), n.subnet.prefix()))
        .collect()
}

impl HostRoutes {
    pub(crate) fn new(helper: Arc<dyn RouteHelper>) -> Self {
        Self { helper }
    }

    /// The installed helper, reached over XPC.
    #[cfg(target_os = "macos")]
    pub(crate) fn xpc() -> anyhow::Result<Self> {
        use anyhow::Context as _;
        let client = XpcHelper::connect().context("cannot set up the route helper connection")?;
        Ok(Self::new(Arc::new(XpcHelper(std::sync::Mutex::new(
            client,
        )))))
    }

    /// Makes the Mac's routes through `gateway` exactly `destinations`. Never fails: problems
    /// are logged, container networking does not depend on the routes.
    pub(crate) async fn sync(&self, gateway: Ipv4Addr, destinations: Vec<Ipv4Prefix>) {
        let helper = Arc::clone(&self.helper);
        let request = Request::Sync {
            gateway,
            destinations,
        };
        let result = tokio::task::spawn_blocking(move || helper.call(&request))
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
        match result {
            Ok(reply) => {
                let active: Vec<String> = reply.active.iter().map(ToString::to_string).collect();
                tracing::info!(%gateway, routes = ?active, "host routes to container networks");
                for (destination, why) in reply.rejected {
                    tracing::warn!(%destination, reason = %why, "no host route to this network");
                }
            }
            Err(error) => tracing::warn!(
                %error,
                "the route helper is unavailable; container IPs are not routed from the Mac \
                 (published ports still work)"
            ),
        }
    }
}

/// The XPC connection to the helper. A connection to a Mach service that does not exist (yet:
/// not installed or not approved) is invalid for good, so it is replaced after such an error;
/// the next sync then reaches a helper approved in the meantime. A connection with routes is
/// never replaced: dropping it would make the helper remove them.
#[cfg(target_os = "macos")]
struct XpcHelper(std::sync::Mutex<hafen_helper::xpc::Client>);

#[cfg(target_os = "macos")]
impl XpcHelper {
    fn connect() -> Result<hafen_helper::xpc::Client, hafen_helper::xpc::XpcError> {
        hafen_helper::xpc::Client::mach_service(
            hafen_helper::SERVICE_NAME,
            hafen_helper::HELPER_REQUIREMENT,
        )
    }
}

#[cfg(target_os = "macos")]
impl RouteHelper for XpcHelper {
    fn call(&self, request: &Request) -> Result<Reply, String> {
        use hafen_helper::xpc::XpcError;
        let mut client = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = client.call(request);
        if let Err(XpcError::Unavailable(_)) = &result
            && let Ok(fresh) = Self::connect()
        {
            *client = fresh;
        }
        result.map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use hafen_api_docker::networks::ipam::Ipv4Net;

    use super::*;

    #[derive(Default)]
    struct Fake {
        requests: Mutex<Vec<Request>>,
        fail: bool,
    }

    impl RouteHelper for Fake {
        fn call(&self, request: &Request) -> Result<Reply, String> {
            self.requests.lock().expect("lock").push(request.clone());
            if self.fail {
                return Err("the helper is not available (connection invalid)".into());
            }
            Ok(Reply::default())
        }
    }

    fn bridge(name: &str, subnet: [u8; 4], prefix: u8, internal: bool) -> BridgeSpec {
        let address = Ipv4Addr::from(subnet);
        BridgeSpec {
            bridge: name.to_owned(),
            subnet: Ipv4Net::new(address, prefix).expect("subnet"),
            gateway: Ipv4Addr::from(u32::from(address) + 1),
            internal,
            masquerade: !internal,
            mtu: 65535,
        }
    }

    #[test]
    fn routes_every_network_but_internal_ones() {
        let networks = [
            bridge("docker0", [172, 17, 0, 0], 16, false),
            bridge("br-a", [172, 18, 0, 0], 16, false),
            bridge("br-int", [172, 19, 0, 0], 16, true),
        ];
        let expected: Vec<Ipv4Prefix> = ["172.17.0.0/16", "172.18.0.0/16"]
            .iter()
            .map(|p| p.parse().expect("prefix"))
            .collect();
        assert_eq!(destinations(&networks), expected);
    }

    #[tokio::test]
    async fn sends_a_sync_and_survives_an_unavailable_helper() {
        for fail in [false, true] {
            let fake = Arc::new(Fake {
                fail,
                ..Fake::default()
            });
            let routes = HostRoutes::new(fake.clone());
            let gateway = Ipv4Addr::new(192, 168, 64, 11);
            let destinations = vec!["172.17.0.0/16".parse().expect("prefix")];
            routes.sync(gateway, destinations.clone()).await;
            assert_eq!(
                *fake.requests.lock().expect("lock"),
                [Request::Sync {
                    gateway,
                    destinations
                }]
            );
        }
    }
}
